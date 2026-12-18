//! Folder-isolated filesystem access and streaming I/O.
//!
//! Every path that arrives from the network must go through
//! [`resolve_safe_path`] (or [`resolve_under_canonical_root`] with a cached
//! canonical root). The resolver:
//!
//! * rejects absolute paths, drive letters, UNC prefixes, `..` segments,
//!   NUL bytes, control characters, `:` (alternate data streams on Windows)
//!   and Windows reserved device names,
//! * accepts both `/` and `\` as separators on every platform (so a Windows
//!   style `..\..\secret` can never slip through on Linux either),
//! * canonicalizes the nearest existing ancestor and verifies that it is
//!   still inside the canonical shared root, which defeats symlink and
//!   junction escapes for existing paths and for not-yet-existing targets
//!   below a symlinked directory.
//!
//! Uploads are streamed into `<name>.part` and renamed onto the destination
//! only after the whole body has been written. The `.part` file is removed
//! on error and when the future is cancelled (client disconnect).

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::error::LinkError;
use crate::protocol::FileEntry;

/// Buffer size used while streaming uploads (64 KiB).
const COPY_BUFFER_SIZE: usize = 64 * 1024;

/// Canonicalize the shared root folder (it must already exist).
pub fn canonical_root(root: &Path) -> Result<PathBuf, LinkError> {
    std::fs::canonicalize(root).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => LinkError::NotFound(root.display().to_string()),
        _ => LinkError::Io(e),
    })
}

/// Resolve `rel` inside `root` and guarantee that the result stays inside the
/// shared root folder. `root` does not have to be canonical; it is
/// canonicalized on every call.
///
/// Returns the canonical root itself for an empty, `.` or `/` path.
pub fn resolve_safe_path(root: &Path, rel: &str) -> Result<PathBuf, LinkError> {
    let root = canonical_root(root)?;
    resolve_under_canonical_root(&root, rel)
}

/// Normalize a relative path to its canonical textual form (`a/b/c`, or the
/// empty string for the root). Returns an error for anything suspicious.
pub fn normalize_relative(rel: &str) -> Result<String, LinkError> {
    let parts = split_checked(rel)?;
    Ok(parts.join("/"))
}

/// Split and validate the segments of a relative path.
///
/// Empty segments and `.` are ignored; `..` is rejected as a traversal
/// attempt. Absolute paths, drive prefixes, UNC paths, `:` and control
/// characters are rejected as invalid.
fn split_checked(rel: &str) -> Result<Vec<String>, LinkError> {
    if rel.contains('\0') {
        return Err(LinkError::InvalidPath(
            "path contains a NUL byte".to_string(),
        ));
    }
    // Treat backslash as a separator everywhere. On Unix this is stricter
    // than necessary, on Windows it closes the `..\..\x` hole.
    let normalized = rel.replace('\\', "/");
    let bytes = normalized.as_bytes();

    // Absolute Unix path or UNC path (`//server/share`).
    if normalized.starts_with('/') {
        return Err(LinkError::InvalidPath(rel.to_string()));
    }
    // Windows drive path (`C:\x`, `C:/x`) or drive-relative path (`C:x`).
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(LinkError::InvalidPath(rel.to_string()));
    }

    let mut parts = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err(LinkError::PathTraversal(rel.to_string())),
            segment => {
                if segment.contains(':') {
                    // Alternate data streams (Windows) and drive tricks.
                    return Err(LinkError::InvalidPath(rel.to_string()));
                }
                if segment.chars().any(|c| c.is_control()) {
                    return Err(LinkError::InvalidPath(rel.to_string()));
                }
                if is_windows_reserved_name(segment) {
                    return Err(LinkError::InvalidPath(rel.to_string()));
                }
                parts.push(segment.to_string());
            }
        }
    }
    Ok(parts)
}

/// Windows device names such as `CON`, `NUL`, `COM1` or `LPT1` refer to
/// devices instead of files even when they have an extension. They are only
/// rejected when compiling for Windows.
fn is_windows_reserved_name(segment: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit())
}

/// Resolve `rel` under an already canonical `root`.
///
/// See the module documentation for the exact rules. The returned path is
/// canonical if it (or the nearest existing ancestor) exists, otherwise it is
/// the canonical ancestor joined with the validated, not-yet-existing tail.
pub fn resolve_under_canonical_root(root: &Path, rel: &str) -> Result<PathBuf, LinkError> {
    let parts = split_checked(rel)?;
    if parts.is_empty() {
        return Ok(root.to_path_buf());
    }

    let mut candidate = root.to_path_buf();
    for part in &parts {
        candidate.push(part);
    }

    // Find the nearest existing ancestor (the root itself always exists).
    let mut ancestor: &Path = candidate.as_path();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = ancestor.parent() else {
                    // Walked past the filesystem root without finding the
                    // shared root: cannot happen with a canonical root.
                    return Err(LinkError::PathTraversal(rel.to_string()));
                };
                if parent == ancestor || !parent.starts_with(root) {
                    return Err(LinkError::PathTraversal(rel.to_string()));
                }
                ancestor = parent;
            }
            Err(e) => return Err(LinkError::Io(e)),
        }
    }

    // Canonicalizing resolves symlinks and junctions. A dangling symlink makes
    // canonicalize fail, which is treated as a traversal attempt.
    let real_ancestor = std::fs::canonicalize(ancestor)
        .map_err(|_| LinkError::PathTraversal(rel.to_string()))?;
    if !real_ancestor.starts_with(root) {
        return Err(LinkError::PathTraversal(rel.to_string()));
    }

    if ancestor == candidate.as_path() {
        // The target exists (and its real location is inside the root).
        return Ok(real_ancestor);
    }

    // Append the non-existing tail after re-validating its components.
    let tail = candidate
        .strip_prefix(ancestor)
        .map_err(|_| LinkError::InvalidPath(rel.to_string()))?;
    for component in tail.components() {
        match component {
            Component::Normal(_) => {}
            _ => return Err(LinkError::PathTraversal(rel.to_string())),
        }
    }

    let result = real_ancestor.join(tail);
    if !result.starts_with(root) {
        return Err(LinkError::PathTraversal(rel.to_string()));
    }
    Ok(result)
}

/// The temporary `.part` path used while streaming an upload to `dest`.
pub fn part_path_for(dest: &Path) -> PathBuf {
    let mut os: OsString = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// Removes the `.part` file unless disarmed (on success).
struct PartCleanup {
    path: PathBuf,
    armed: bool,
}

impl Drop for PartCleanup {
    fn drop(&mut self) {
        if self.armed {
            // Synchronous removal is fine in Drop and also runs when the
            // async future is cancelled (client disconnected mid-upload).
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Stream everything from `reader` into `dest` atomically.
///
/// Data is written to `<dest>.part` in 64 KiB chunks; only after the reader
/// reaches EOF and the file is flushed/synced is it renamed onto `dest`. On
/// any error (or if the future is dropped) the partial file is deleted and
/// `dest` is left untouched. Returns the number of bytes written.
pub async fn write_stream_atomic<R>(mut reader: R, dest: &Path) -> Result<u64, LinkError>
where
    R: AsyncRead + Unpin,
{
    let part = part_path_for(dest);

    // Remove a stale part file left over by a crashed process.
    match tokio::fs::remove_file(&part).await {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(LinkError::Io(e)),
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .map_err(LinkError::Io)?;

    let mut cleanup = PartCleanup {
        path: part.clone(),
        armed: true,
    };

    let mut buffer = vec![0u8; COPY_BUFFER_SIZE];
    let mut total: u64 = 0;
    loop {
        let read = reader.read(&mut buffer).await.map_err(LinkError::Io)?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read]).await.map_err(LinkError::Io)?;
        total += read as u64;
    }

    file.flush().await.map_err(LinkError::Io)?;
    file.sync_all().await.map_err(LinkError::Io)?;
    drop(file);

    // `rename` replaces an existing file atomically on Unix, but fails on
    // Windows when the destination exists. Refuse to overwrite directories
    // on every platform.
    match tokio::fs::symlink_metadata(dest).await {
        Ok(meta) if meta.is_dir() => {
            return Err(LinkError::IsADirectory(dest.display().to_string()));
        }
        Ok(_) => {
            #[cfg(windows)]
            tokio::fs::remove_file(dest).await.map_err(LinkError::Io)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(LinkError::Io(e)),
    }

    tokio::fs::rename(&part, dest).await.map_err(LinkError::Io)?;
    cleanup.armed = false;
    Ok(total)
}

/// Resolve `rel`, then stream-write the upload into it. Returns the size and
/// the normalized relative path of the stored file.
pub async fn write_upload_stream<R>(
    root: &Path,
    rel: &str,
    reader: R,
) -> Result<(String, u64), LinkError>
where
    R: AsyncRead + Unpin,
{
    let root = canonical_root(root)?;
    let normalized = normalize_relative(rel)?;
    if normalized.is_empty() {
        return Err(LinkError::InvalidPath(
            "an upload needs a file name".to_string(),
        ));
    }
    let dest = resolve_under_canonical_root(&root, &normalized)?;
    if dest == root {
        return Err(LinkError::RootNotAllowed);
    }

    // The parent folder must already exist and be a directory.
    let parent = dest
        .parent()
        .ok_or_else(|| LinkError::InvalidPath(rel.to_string()))?;
    match tokio::fs::metadata(parent).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(LinkError::NotADirectory(parent.display().to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(LinkError::NotFound(parent.display().to_string()));
        }
        Err(e) => return Err(LinkError::Io(e)),
    }

    let size = write_stream_atomic(reader, &dest).await?;
    Ok((normalized, size))
}

fn map_entry_io(rel: &str, err: io::Error) -> LinkError {
    match err.kind() {
        io::ErrorKind::NotFound => LinkError::NotFound(rel.to_string()),
        io::ErrorKind::AlreadyExists => LinkError::AlreadyExists(rel.to_string()),
        io::ErrorKind::NotADirectory => LinkError::NotADirectory(rel.to_string()),
        io::ErrorKind::IsADirectory => LinkError::IsADirectory(rel.to_string()),
        _ => LinkError::Io(err),
    }
}

fn modified_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// List a directory inside the shared root (non-recursive).
///
/// Directories come first, then files, each group sorted case-insensitively
/// by name. Symlinks are never followed for listing; they appear as files
/// and any attempt to access an escaping symlink is rejected by the path
/// resolver.
pub async fn list_dir(root: &Path, rel: &str) -> Result<Vec<FileEntry>, LinkError> {
    let root = canonical_root(root)?;
    let normalized = normalize_relative(rel)?;
    let dir = resolve_under_canonical_root(&root, &normalized)?;

    let meta = tokio::fs::metadata(&dir)
        .await
        .map_err(|e| map_entry_io(&normalized, e))?;
    if !meta.is_dir() {
        return Err(LinkError::NotADirectory(if normalized.is_empty() {
            "/".to_string()
        } else {
            normalized
        }));
    }

    let mut reader = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| map_entry_io(&normalized, e))?;
    let mut entries = Vec::new();
    while let Some(entry) = reader.next_entry().await.map_err(LinkError::Io)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        // DirEntry::metadata does not traverse symlinks.
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let is_dir = meta.is_dir();
        let entry_path = if normalized.is_empty() {
            name.clone()
        } else {
            format!("{normalized}/{name}")
        };
        entries.push(FileEntry {
            name,
            path: entry_path,
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            modified_at: modified_secs(&meta),
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// Create a new directory inside the shared root (single level; the parent
/// must exist). Fails with [`LinkError::AlreadyExists`] if the target exists.
pub async fn create_dir(root: &Path, rel: &str) -> Result<String, LinkError> {
    let root = canonical_root(root)?;
    let normalized = normalize_relative(rel)?;
    if normalized.is_empty() {
        return Err(LinkError::RootNotAllowed);
    }
    let target = resolve_under_canonical_root(&root, &normalized)?;
    if target == root {
        return Err(LinkError::RootNotAllowed);
    }
    let parent = target
        .parent()
        .ok_or_else(|| LinkError::InvalidPath(rel.to_string()))?;
    match tokio::fs::metadata(parent).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(LinkError::NotADirectory(parent.display().to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(LinkError::NotFound(parent.display().to_string()));
        }
        Err(e) => return Err(LinkError::Io(e)),
    }
    tokio::fs::create_dir(&target)
        .await
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => LinkError::AlreadyExists(normalized.clone()),
            _ => LinkError::Io(e),
        })?;
    Ok(normalized)
}

/// Rename or move a file/folder inside the shared root. The root itself and
/// existing destinations are refused.
pub async fn rename_path(root: &Path, from: &str, to: &str) -> Result<(), LinkError> {
    let root = canonical_root(root)?;
    let from_norm = normalize_relative(from)?;
    let to_norm = normalize_relative(to)?;
    if from_norm.is_empty() || to_norm.is_empty() {
        return Err(LinkError::RootNotAllowed);
    }
    let from_path = resolve_under_canonical_root(&root, &from_norm)?;
    let to_path = resolve_under_canonical_root(&root, &to_norm)?;
    if from_path == root || to_path == root {
        return Err(LinkError::RootNotAllowed);
    }

    match tokio::fs::symlink_metadata(&from_path).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(LinkError::NotFound(from_norm));
        }
        Err(e) => return Err(LinkError::Io(e)),
    }

    // Refuse to overwrite an existing entry (and, on Windows, fail cleanly
    // instead of surfacing a confusing OS error).
    match tokio::fs::symlink_metadata(&to_path).await {
        Ok(_) => return Err(LinkError::AlreadyExists(to_norm)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(LinkError::Io(e)),
    }

    // The destination's parent must exist and be a directory.
    let parent = to_path
        .parent()
        .ok_or_else(|| LinkError::InvalidPath(to_norm.clone()))?;
    match tokio::fs::metadata(parent).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(LinkError::NotADirectory(parent.display().to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(LinkError::NotFound(parent.display().to_string()));
        }
        Err(e) => return Err(LinkError::Io(e)),
    }

    tokio::fs::rename(&from_path, &to_path).await.map_err(|e| {
        map_entry_io(&format!("{from_norm} -> {to_norm}"), e)
    })?;
    Ok(())
}

/// Delete a file, a symlink or a whole directory tree inside the shared root.
/// The shared root itself can never be deleted.
pub async fn delete_path(root: &Path, rel: &str) -> Result<(), LinkError> {
    let root = canonical_root(root)?;
    let normalized = normalize_relative(rel)?;
    if normalized.is_empty() {
        return Err(LinkError::RootNotAllowed);
    }
    let target = resolve_under_canonical_root(&root, &normalized)?;
    if target == root {
        return Err(LinkError::RootNotAllowed);
    }

    // Use symlink_metadata so that deleting a symlink removes the link and
    // never recursively deletes whatever it points to.
    let meta = match tokio::fs::symlink_metadata(&target).await {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(LinkError::NotFound(normalized));
        }
        Err(e) => return Err(LinkError::Io(e)),
    };
    if meta.is_dir() {
        tokio::fs::remove_dir_all(&target)
            .await
            .map_err(|e| map_entry_io(&normalized, e))?;
    } else {
        tokio::fs::remove_file(&target)
            .await
            .map_err(|e| map_entry_io(&normalized, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::ReadBuf;

    fn temp_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("share");
        std::fs::create_dir_all(&root).unwrap();
        (dir, std::fs::canonicalize(&root).unwrap())
    }

    #[test]
    fn resolves_normal_paths_inside_root() {
        let (_guard, root) = temp_root();
        assert_eq!(resolve_safe_path(&root, "").unwrap(), root);
        assert_eq!(resolve_safe_path(&root, ".").unwrap(), root);
        assert_eq!(resolve_safe_path(&root, "a/b/c.txt").unwrap(), root.join("a").join("b").join("c.txt"));
        assert_eq!(resolve_safe_path(&root, "a//b/./c.txt").unwrap(), root.join("a").join("b").join("c.txt"));
        // Backslashes are treated as separators too.
        assert_eq!(resolve_safe_path(&root, "a\\b\\c.txt").unwrap(), root.join("a").join("b").join("c.txt"));
        assert_eq!(normalize_relative("dir/sub//file.txt").unwrap(), "dir/sub/file.txt");
    }

    #[test]
    fn rejects_parent_directory_traversal() {
        let (_guard, root) = temp_root();
        for bad in [
            "..",
            "../",
            "../secret.txt",
            "a/../../secret.txt",
            "a/..",
            "a/../b",
            "a/b/../../../etc/passwd",
            "..\\secret.txt",
            "a\\..\\..\\secret.txt",
            "./../secret.txt",
        ] {
            let err = resolve_safe_path(&root, bad).unwrap_err();
            assert!(
                matches!(err, LinkError::PathTraversal(_)),
                "expected traversal error for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_absolute_and_drive_paths() {
        let (_guard, root) = temp_root();
        let absolute = root.join("inside.txt");
        let absolute_str = absolute.to_string_lossy().to_string();
        let mut bad_paths = vec![
            "/etc/passwd".to_string(),
            "//server/share/file".to_string(),
            "\\\\server\\share\\file".to_string(),
            "C:\\Windows\\win.ini".to_string(),
            "C:/Windows/win.ini".to_string(),
            "c:relative.txt".to_string(),
            "\\Windows\\win.ini".to_string(),
            absolute_str,
        ];
        if let Some(parent) = root.parent() {
            bad_paths.push(parent.join("outside.txt").to_string_lossy().into_owned());
        }
        for bad in bad_paths {
            let err = resolve_safe_path(&root, &bad).unwrap_err();
            assert!(
                matches!(err, LinkError::InvalidPath(_) | LinkError::PathTraversal(_)),
                "expected rejection for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_nul_colon_and_control_characters() {
        let (_guard, root) = temp_root();
        for bad in ["a\0b", "file.txt:stream", "a/\u{0007}b", "sub:dir/file"] {
            let err = resolve_safe_path(&root, bad).unwrap_err();
            assert!(matches!(err, LinkError::InvalidPath(_)), "{bad:?} -> {err:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_device_names() {
        let (_guard, root) = temp_root();
        for bad in ["CON", "nul", "COM1", "lpt9.txt", "sub/PRN.log", "aux"] {
            let err = resolve_safe_path(&root, bad).unwrap_err();
            assert!(matches!(err, LinkError::InvalidPath(_)), "{bad:?} -> {err:?}");
        }
        // Names that merely start with a device name are fine.
        assert!(resolve_safe_path(&root, "console.txt").is_ok());
        assert!(resolve_safe_path(&root, "com10.txt").is_ok());
    }

    #[test]
    fn existing_file_resolves_to_canonical_path() {
        let (_guard, root) = temp_root();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs").join("a.txt"), "hello").unwrap();
        let resolved = resolve_safe_path(&root, "docs/a.txt").unwrap();
        assert_eq!(resolved, root.join("docs").join("a.txt"));
        assert!(resolved.starts_with(&root));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escaping_root() {
        use std::os::unix::fs::symlink;
        let (guard, root) = temp_root();
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        symlink(outside.join("secret.txt"), root.join("secret-link.txt")).unwrap();
        symlink(guard.path().join("does-not-exist"), root.join("dangling")).unwrap();

        assert!(matches!(
            resolve_safe_path(&root, "escape/secret.txt").unwrap_err(),
            LinkError::PathTraversal(_)
        ));
        assert!(matches!(
            resolve_safe_path(&root, "secret-link.txt").unwrap_err(),
            LinkError::PathTraversal(_)
        ));
        assert!(matches!(
            resolve_safe_path(&root, "escape/new-file.txt").unwrap_err(),
            LinkError::PathTraversal(_)
        ));
        assert!(matches!(
            resolve_safe_path(&root, "dangling").unwrap_err(),
            LinkError::PathTraversal(_)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_junction_or_symlink_escaping_root() {
        // Creating symlinks on Windows may require Developer Mode or admin
        // rights; when it is not permitted the check is skipped.
        let (guard, root) = temp_root();
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();

        let link = root.join("escape");
        let made = std::os::windows::fs::symlink_dir(&outside, &link).is_ok()
            || std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link.to_string_lossy(),
                    &outside.to_string_lossy(),
                ])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        if !made {
            eprintln!("skipping symlink/junction escape test: not permitted on this machine");
            return;
        }

        let err = resolve_safe_path(&root, "escape/secret.txt").unwrap_err();
        assert!(matches!(err, LinkError::PathTraversal(_)), "{err:?}");
        let err = resolve_safe_path(&root, "escape/new-file.txt").unwrap_err();
        assert!(matches!(err, LinkError::PathTraversal(_)), "{err:?}");

        // Cleanup: remove the link itself (not its target) before TempDir.
        let _ = std::fs::remove_dir(&link);
    }

    #[cfg(unix)]
    #[test]
    fn allows_symlink_pointing_inside_root() {
        use std::os::unix::fs::symlink;
        let (_guard, root) = temp_root();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real").join("a.txt"), "ok").unwrap();
        symlink(root.join("real"), root.join("alias")).unwrap();

        let resolved = resolve_safe_path(&root, "alias/a.txt").unwrap();
        assert_eq!(resolved, root.join("real").join("a.txt"));
        assert!(resolved.starts_with(&root));
    }

    struct FailingReader {
        first: Vec<u8>,
        failed: bool,
    }

    impl AsyncRead for FailingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.failed {
                let n = self.first.len().min(buf.remaining());
                buf.put_slice(&self.first[..n]);
                self.failed = true;
                Poll::Ready(Ok(()))
            } else {
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "simulated client disconnect",
                )))
            }
        }
    }

    #[tokio::test]
    async fn write_stream_atomic_writes_whole_file_without_part_leftover() {
        let (_guard, root) = temp_root();
        let dest = root.join("big.bin");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();

        let written = write_stream_atomic(&data[..], &dest).await.unwrap();
        assert_eq!(written, data.len() as u64);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), data);
        assert!(!part_path_for(&dest).exists());

        // Overwriting an existing file also works.
        let written = write_stream_atomic(&b"replacement"[..], &dest).await.unwrap();
        assert_eq!(written, 11);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"replacement");
        assert!(!part_path_for(&dest).exists());
    }

    #[tokio::test]
    async fn failed_upload_removes_part_file_and_keeps_destination() {
        let (_guard, root) = temp_root();
        let dest = root.join("target.bin");
        std::fs::write(&dest, b"original").unwrap();

        let reader = FailingReader {
            first: b"partial data".to_vec(),
            failed: false,
        };
        let err = write_stream_atomic(reader, &dest).await.unwrap_err();
        assert!(matches!(err, LinkError::Io(_)));
        assert!(!part_path_for(&dest).exists(), ".part must be cleaned up");
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");

        // And for a brand new file nothing is left behind either.
        let fresh = root.join("fresh.bin");
        let reader = FailingReader {
            first: vec![1, 2, 3, 4],
            failed: false,
        };
        assert!(write_stream_atomic(reader, &fresh).await.is_err());
        assert!(!fresh.exists());
        assert!(!part_path_for(&fresh).exists());
    }

    #[tokio::test]
    async fn stale_part_file_is_replaced() {
        let (_guard, root) = temp_root();
        let dest = root.join("file.txt");
        std::fs::write(part_path_for(&dest), b"stale junk").unwrap();
        write_stream_atomic(&b"fresh"[..], &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"fresh");
        assert!(!part_path_for(&dest).exists());
    }

    #[tokio::test]
    async fn upload_into_directory_fails_and_cleans_up() {
        let (_guard, root) = temp_root();
        let dest = root.join("folder");
        std::fs::create_dir_all(&dest).unwrap();
        // resolve_safe_path resolves the existing directory; write_stream_atomic
        // must refuse to replace it and remove the .part file.
        let err = write_stream_atomic(&b"data"[..], &dest).await.unwrap_err();
        assert!(matches!(err, LinkError::IsADirectory(_)), "{err:?}");
        assert!(!part_path_for(&dest).exists());
        assert!(dest.is_dir());
    }

    #[tokio::test]
    async fn write_upload_stream_validates_paths() {
        let (guard, root) = temp_root();
        let err = write_upload_stream(&root, "../evil.txt", &b"x"[..])
            .await
            .unwrap_err();
        assert!(matches!(err, LinkError::PathTraversal(_)));
        assert!(!guard.path().join("evil.txt").exists());

        let err = write_upload_stream(&root, "", &b"x"[..]).await.unwrap_err();
        assert!(matches!(err, LinkError::InvalidPath(_)));

        let err = write_upload_stream(&root, "missing-dir/file.txt", &b"x"[..])
            .await
            .unwrap_err();
        assert!(matches!(err, LinkError::NotFound(_)));
    }

    #[tokio::test]
    async fn write_upload_stream_stores_file_and_reports_normalized_path() {
        let (_guard, root) = temp_root();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let (path, size) = write_upload_stream(&root, "sub\\name.txt", &b"hello"[..])
            .await
            .unwrap();
        assert_eq!(path, "sub/name.txt");
        assert_eq!(size, 5);
        assert_eq!(std::fs::read(root.join("sub").join("name.txt")).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn list_dir_sorts_dirs_first_and_builds_paths() {
        let (_guard, root) = temp_root();
        std::fs::create_dir_all(root.join("zeta")).unwrap();
        std::fs::create_dir_all(root.join("Alpha")).unwrap();
        std::fs::write(root.join("b.txt"), "bb").unwrap();
        std::fs::write(root.join("A.txt"), "a").unwrap();

        let entries = list_dir(&root, "").await.unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "zeta", "A.txt", "b.txt"]);
        assert!(entries[0].is_dir && entries[1].is_dir);
        assert!(!entries[2].is_dir);
        assert_eq!(entries[2].path, "A.txt");
        assert_eq!(entries[2].size, 1);
        assert!(entries[2].modified_at > 0);

        let sub_entries = list_dir(&root, "zeta").await.unwrap();
        assert!(sub_entries.is_empty());
        assert!(matches!(
            list_dir(&root, "b.txt").await.unwrap_err(),
            LinkError::NotADirectory(_)
        ));
        assert!(matches!(
            list_dir(&root, "missing").await.unwrap_err(),
            LinkError::NotFound(_)
        ));
        assert!(matches!(
            list_dir(&root, "../").await.unwrap_err(),
            LinkError::PathTraversal(_)
        ));
    }

    #[tokio::test]
    async fn mkdir_rename_delete_cycle() {
        let (guard, root) = temp_root();
        assert_eq!(create_dir(&root, "uj_mappa").await.unwrap(), "uj_mappa");
        assert!(root.join("uj_mappa").is_dir());
        assert!(matches!(
            create_dir(&root, "uj_mappa").await.unwrap_err(),
            LinkError::AlreadyExists(_)
        ));
        assert!(matches!(
            create_dir(&root, "").await.unwrap_err(),
            LinkError::RootNotAllowed
        ));
        assert!(matches!(
            create_dir(&root, "../outside").await.unwrap_err(),
            LinkError::PathTraversal(_)
        ));
        assert!(!guard.path().join("outside").exists());

        std::fs::write(root.join("regi.txt"), "tartalom").unwrap();
        rename_path(&root, "regi.txt", "uj.txt").await.unwrap();
        assert!(!root.join("regi.txt").exists());
        assert_eq!(std::fs::read(root.join("uj.txt")).unwrap(), b"tartalom");

        // Moving into a folder and renaming folders works too.
        rename_path(&root, "uj.txt", "uj_mappa/uj.txt").await.unwrap();
        assert!(root.join("uj_mappa").join("uj.txt").is_file());
        rename_path(&root, "uj_mappa", "uj_mappa_2").await.unwrap();
        assert!(root.join("uj_mappa_2").join("uj.txt").is_file());

        // Errors.
        assert!(matches!(
            rename_path(&root, "nincs.txt", "x.txt").await.unwrap_err(),
            LinkError::NotFound(_)
        ));
        assert!(matches!(
            rename_path(&root, "uj_mappa_2/uj.txt", "uj_mappa_2").await.unwrap_err(),
            LinkError::AlreadyExists(_)
        ));
        assert!(matches!(
            rename_path(&root, "", "x").await.unwrap_err(),
            LinkError::RootNotAllowed
        ));
        assert!(matches!(
            rename_path(&root, "uj_mappa_2/uj.txt", "../ki.txt").await.unwrap_err(),
            LinkError::PathTraversal(_)
        ));
        assert!(!guard.path().join("ki.txt").exists());

        delete_path(&root, "uj_mappa_2/uj.txt").await.unwrap();
        assert!(!root.join("uj_mappa_2").join("uj.txt").exists());
        delete_path(&root, "uj_mappa_2").await.unwrap();
        assert!(!root.join("uj_mappa_2").exists());

        // Root can never be deleted; missing entries give NotFound.
        assert!(matches!(
            delete_path(&root, "").await.unwrap_err(),
            LinkError::RootNotAllowed
        ));
        assert!(matches!(
            delete_path(&root, ".").await.unwrap_err(),
            LinkError::RootNotAllowed
        ));
        assert!(matches!(
            delete_path(&root, "nincs").await.unwrap_err(),
            LinkError::NotFound(_)
        ));
        assert!(root.is_dir(), "root must survive");
    }
}
