//! One-time pairing code and in-memory session state machine.
//!
//! Security properties:
//!
//! * A pairing code is 6 digits, generated from a CSPRNG (`rand::rng()`),
//!   valid for [`CODE_TTL_SECS`] seconds and **single use**: a successful
//!   pairing consumes it immediately.
//! * Each wrong guess consumes one attempt. After [`MAX_PAIRING_ATTEMPTS`]
//!   wrong guesses the code is invalidated and pairing is locked for
//!   [`PAIRING_LOCKOUT_SECS`] seconds (a freshly generated code clears the
//!   lock immediately, and only the phone can generate codes).
//! * At most **one** session exists at a time. Its 256-bit token lives only
//!   in memory. Pairing a new client replaces the previous session; revoking,
//!   absolute expiry (1 hour) or idleness (15 minutes) invalidates the token.
//! * All secret comparisons use `subtle::ConstantTimeEq`.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use subtle::ConstantTimeEq;

use crate::error::AuthError;
use crate::protocol::{
    CODE_TTL_SECS, MAX_PAIRING_ATTEMPTS, PAIRING_LOCKOUT_SECS, SESSION_IDLE_TIMEOUT_SECS,
    SESSION_TTL_SECS,
};

/// Number of decimal digits in a pairing code.
pub const CODE_DIGITS: u32 = 6;

/// An active one-time pairing code.
#[derive(Debug, Clone)]
pub struct PairingCode {
    /// The 6-digit code, zero padded.
    pub code: String,
    /// Moment after which the code is no longer usable.
    pub expires_at: Instant,
    /// Number of wrong guesses so far.
    pub failed_attempts: u32,
    /// Number of wrong guesses that invalidates the code.
    pub max_attempts: u32,
}

impl PairingCode {
    /// Seconds left until the code expires (never negative).
    pub fn expires_in_secs(&self, now: Instant) -> u64 {
        self.expires_at.saturating_duration_since(now).as_secs()
    }

    /// Remaining attempts before the code is invalidated.
    pub fn remaining_attempts(&self) -> u32 {
        self.max_attempts.saturating_sub(self.failed_attempts)
    }
}

/// An active session. The token is a secret and must never be logged.
#[derive(Clone)]
pub struct Session {
    /// 256-bit random token, lowercase hex (64 chars).
    pub token: String,
    /// Human-readable name of the connected client (e.g. `MVP-PC`).
    pub client_name: String,
    /// When the session was created.
    pub created_at: Instant,
    /// When the token was last validated.
    pub last_activity: Instant,
    /// Session is revoked if unused for this long.
    pub idle_timeout: Duration,
    /// Absolute expiry, regardless of activity.
    pub expires_at: Instant,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the token.
        f.debug_struct("Session")
            .field("token", &"<redacted>")
            .field("client_name", &self.client_name)
            .field("created_at", &self.created_at)
            .field("last_activity", &self.last_activity)
            .field("idle_timeout", &self.idle_timeout)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Holds the current pairing code, the optional active session and the
/// brute-force lockout state. All methods take `&mut self`; wrap it in a
/// `Mutex` when sharing across threads.
pub struct PairingState {
    code: Option<PairingCode>,
    session: Option<Session>,
    locked_until: Option<Instant>,
    code_ttl: Duration,
    lockout: Duration,
    session_ttl: Duration,
    idle_timeout: Duration,
}

impl Default for PairingState {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingState {
    /// Create a state with the protocol defaults (no code, no session).
    pub fn new() -> Self {
        Self {
            code: None,
            session: None,
            locked_until: None,
            code_ttl: Duration::from_secs(CODE_TTL_SECS),
            lockout: Duration::from_secs(PAIRING_LOCKOUT_SECS),
            session_ttl: Duration::from_secs(SESSION_TTL_SECS),
            idle_timeout: Duration::from_secs(SESSION_IDLE_TIMEOUT_SECS),
        }
    }

    /// Absolute session lifetime configured for this state.
    pub fn session_ttl(&self) -> Duration {
        self.session_ttl
    }

    /// Pairing code lifetime configured for this state.
    pub fn code_ttl(&self) -> Duration {
        self.code_ttl
    }

    /// Generate a fresh 6-digit CSPRNG code, replacing any previous code and
    /// clearing a lockout. Returns the code so it can be shown on the phone.
    pub fn generate_code(&mut self) -> String {
        self.generate_code_at(Instant::now())
    }

    /// Generate a new code and start the TTL at `now`.
    pub fn generate_code_at(&mut self, now: Instant) -> String {
        let value: u32 = rand::random_range(0..1_000_000u32);
        let code = format!("{value:0width$}", width = CODE_DIGITS as usize);
        self.locked_until = None;
        self.code = Some(PairingCode {
            code: code.clone(),
            expires_at: now + self.code_ttl,
            failed_attempts: 0,
            max_attempts: MAX_PAIRING_ATTEMPTS,
        });
        code
    }

    /// The currently usable code, or `None` if there is none, it has expired
    /// or pairing is locked out. Expired codes are not mutated by this getter.
    pub fn current_code(&self) -> Option<&str> {
        self.current_code_at(Instant::now())
    }

    /// Like [`Self::current_code`] but relative to `now`.
    pub fn current_code_at(&self, now: Instant) -> Option<&str> {
        if self.is_locked_at(now) {
            return None;
        }
        self.code
            .as_ref()
            .filter(|c| now < c.expires_at)
            .map(|c| c.code.as_str())
    }

    /// Whether there is no usable code right now (none, expired or locked).
    pub fn is_code_expired(&self) -> bool {
        self.is_code_expired_at(Instant::now())
    }

    /// Like [`Self::is_code_expired`] but relative to `now`.
    pub fn is_code_expired_at(&self, now: Instant) -> bool {
        self.current_code_at(now).is_none()
    }

    /// Seconds until the current code expires, or `None` when no usable code
    /// exists (including when pairing is locked).
    pub fn code_expires_in_secs(&self) -> Option<u64> {
        self.code_expires_in_secs_at(Instant::now())
    }

    /// Like [`Self::code_expires_in_secs`] but relative to `now`.
    pub fn code_expires_in_secs_at(&self, now: Instant) -> Option<u64> {
        if self.is_locked_at(now) {
            return None;
        }
        self.code
            .as_ref()
            .filter(|c| now < c.expires_at)
            .map(|c| c.expires_in_secs(now))
    }

    /// Whether the brute-force lockout is currently active.
    pub fn is_locked(&self) -> bool {
        self.is_locked_at(Instant::now())
    }

    /// Like [`Self::is_locked`] but relative to `now`.
    pub fn is_locked_at(&self, now: Instant) -> bool {
        self.locked_until.is_some_and(|until| now < until)
    }

    /// Seconds left in the lockout, if any.
    pub fn lockout_remaining_secs(&self) -> Option<u64> {
        let until = self.locked_until?;
        let now = Instant::now();
        (now < until).then(|| (until - now).as_secs().max(1))
    }

    /// Number of failed attempts recorded for the current code.
    pub fn failed_attempts(&self) -> u32 {
        self.code.as_ref().map_or(0, |c| c.failed_attempts)
    }

    /// Verify `code`, consume it on success and create a new session.
    ///
    /// On success any previous session is replaced (single-session model).
    pub fn verify_and_create_session(
        &mut self,
        code: &str,
        client_name: &str,
    ) -> Result<Session, AuthError> {
        self.verify_and_create_session_at(code, client_name, Instant::now())
    }

    /// Like [`Self::verify_and_create_session`] but relative to `now`.
    pub fn verify_and_create_session_at(
        &mut self,
        code: &str,
        client_name: &str,
        now: Instant,
    ) -> Result<Session, AuthError> {
        let client_name = normalize_client_name(client_name)?;

        if let Some(until) = self.locked_until {
            if now < until {
                return Err(AuthError::CodeLocked {
                    retry_after_secs: (until - now).as_secs().max(1),
                });
            }
            self.locked_until = None;
        }

        let Some(mut active) = self.code.take() else {
            return Err(AuthError::NoActiveCode);
        };

        if now >= active.expires_at {
            // Expired codes are discarded on first use.
            return Err(AuthError::CodeExpired);
        }

        // Constant-time comparison; the length check inside `ct_eq` only
        // leaks the length, which is fixed (6) for every generated code.
        let matches = bool::from(code.trim().as_bytes().ct_eq(active.code.as_bytes()));

        if !matches {
            active.failed_attempts += 1;
            if active.failed_attempts >= active.max_attempts {
                // Brute-force protection: burn the code and lock pairing.
                let lockout = self.lockout;
                self.locked_until = Some(now + lockout);
                return Err(AuthError::CodeLocked {
                    retry_after_secs: lockout.as_secs().max(1),
                });
            }
            let remaining_attempts = active.remaining_attempts();
            self.code = Some(active);
            return Err(AuthError::InvalidCode { remaining_attempts });
        }

        // Success: `self.code` was taken above and is therefore consumed.
        let token = generate_token();
        let session = Session {
            token,
            client_name,
            created_at: now,
            last_activity: now,
            idle_timeout: self.idle_timeout,
            expires_at: now + self.session_ttl,
        };
        self.session = Some(session.clone());
        Ok(session)
    }

    /// Validate a bearer token and refresh the session's `last_activity`.
    ///
    /// An expired or idle session is revoked as a side effect.
    pub fn validate_token(&mut self, token: &str) -> Result<Session, AuthError> {
        self.validate_token_at(token, Instant::now())
    }

    /// Like [`Self::validate_token`] but relative to `now`.
    pub fn validate_token_at(&mut self, token: &str, now: Instant) -> Result<Session, AuthError> {
        let Some(session) = self.session.as_mut() else {
            return Err(AuthError::InvalidToken);
        };

        let matches = bool::from(token.as_bytes().ct_eq(session.token.as_bytes()));
        if !matches {
            return Err(AuthError::InvalidToken);
        }

        let idle = now.saturating_duration_since(session.last_activity) >= session.idle_timeout;
        if now >= session.expires_at || idle {
            self.session = None;
            return Err(AuthError::InvalidToken);
        }

        session.last_activity = now;
        Ok(session.clone())
    }

    /// Revoke the active session (if any) and return it.
    pub fn revoke_session(&mut self) -> Option<Session> {
        self.session.take()
    }

    /// Discard the current pairing code and any active lockout. Used when
    /// availability is switched off, so no code survives a stopped server.
    pub fn clear_code(&mut self) {
        self.code = None;
        self.locked_until = None;
    }

    /// Name of the connected client, if a session exists (regardless of
    /// whether it has technically expired; callers validate tokens).
    pub fn connected_client(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.client_name.as_str())
    }

    /// Whether a session is currently stored (may still be expired).
    pub fn has_session(&self) -> bool {
        self.session.is_some()
    }

    /// Read-only access to the stored session, if any.
    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    /// The stored session if it is still within both its absolute lifetime
    /// and its idle timeout. Unlike [`Self::validate_token`] this does not
    /// refresh `last_activity` and does not revoke anything.
    pub fn live_session(&self) -> Option<&Session> {
        self.live_session_at(Instant::now())
    }

    /// Like [`Self::live_session`] but relative to `now`.
    pub fn live_session_at(&self, now: Instant) -> Option<&Session> {
        self.session.as_ref().filter(|session| {
            now < session.expires_at
                && now.saturating_duration_since(session.last_activity) < session.idle_timeout
        })
    }
}

fn normalize_client_name(client_name: &str) -> Result<String, AuthError> {
    let trimmed = client_name.trim();
    if trimmed.is_empty() {
        return Err(AuthError::InvalidClientName);
    }
    // Strip control characters and cap the length at 64 characters.
    let cleaned: String = trimmed
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if cleaned.is_empty() {
        return Err(AuthError::InvalidClientName);
    }
    Ok(cleaned)
}

/// Generate a 256-bit token encoded as 64 lowercase hex characters.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    let mut out = String::with_capacity(64);
    for b in bytes {
        // Writing into a String cannot fail.
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_code_is_six_digits() {
        let mut state = PairingState::new();
        for _ in 0..200 {
            let code = state.generate_code();
            assert_eq!(code.len(), 6, "code {code:?} must have 6 digits");
            assert!(code.bytes().all(|b| b.is_ascii_digit()), "code {code:?}");
            assert_eq!(state.current_code(), Some(code.as_str()));
            assert!(!state.is_code_expired());
            assert!(!state.is_locked());
        }
    }

    #[test]
    fn token_is_256_bit_hex() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(a, b);
    }

    #[test]
    fn correct_code_creates_session_and_is_single_use() {
        let mut state = PairingState::new();
        let code = state.generate_code();
        let session = state.verify_and_create_session(&code, "MVP-PC").unwrap();
        assert_eq!(session.client_name, "MVP-PC");
        assert_eq!(session.token.len(), 64);
        assert_eq!(state.session_ttl(), Duration::from_secs(SESSION_TTL_SECS));

        // The code is gone immediately after a successful pairing.
        assert!(state.current_code().is_none());
        assert!(state.is_code_expired());
        assert_eq!(
            state.verify_and_create_session(&code, "MVP-PC").unwrap_err(),
            AuthError::NoActiveCode
        );
        // Even a freshly generated code with the same digits would be a
        // different code object; here the old one is definitely dead.
        assert!(state.session().is_some());
    }

    #[test]
    fn wrong_code_decrements_remaining_attempts() {
        let mut state = PairingState::new();
        let code = state.generate_code();
        let wrong = if code == "000000" { "111111" } else { "000000" };

        for expected_remaining in (1..MAX_PAIRING_ATTEMPTS).rev() {
            let err = state
                .verify_and_create_session(wrong, "MVP-PC")
                .unwrap_err();
            assert_eq!(
                err,
                AuthError::InvalidCode {
                    remaining_attempts: expected_remaining
                }
            );
        }
        // After the fourth failure the real code still works.
        assert!(state.verify_and_create_session(&code, "MVP-PC").is_ok());
    }

    #[test]
    fn fifth_wrong_attempt_locks_and_burns_code() {
        let mut state = PairingState::new();
        let code = state.generate_code();
        let wrong = if code == "000000" { "111111" } else { "000000" };

        for _ in 0..(MAX_PAIRING_ATTEMPTS - 1) {
            assert!(matches!(
                state.verify_and_create_session(wrong, "MVP-PC"),
                Err(AuthError::InvalidCode { .. })
            ));
        }
        let err = state.verify_and_create_session(wrong, "MVP-PC").unwrap_err();
        assert_eq!(
            err,
            AuthError::CodeLocked {
                retry_after_secs: PAIRING_LOCKOUT_SECS
            }
        );
        assert!(state.is_locked());
        assert!(state.current_code().is_none());
        assert!(state.is_code_expired());

        // The correct code is rejected while locked out (a fraction of a second
        // has passed, so the countdown may already show 29 seconds).
        match state
            .verify_and_create_session(&code, "MVP-PC")
            .unwrap_err()
        {
            AuthError::CodeLocked { retry_after_secs } => {
                assert!(
                    (PAIRING_LOCKOUT_SECS - 1..=PAIRING_LOCKOUT_SECS).contains(&retry_after_secs),
                    "unexpected retry_after_secs: {retry_after_secs}"
                );
            }
            other => panic!("expected CodeLocked, got {other:?}"),
        }

        // A new code clears the lockout and works.
        let fresh = state.generate_code();
        assert!(!state.is_locked());
        assert!(state.verify_and_create_session(&fresh, "MVP-PC").is_ok());
    }

    #[test]
    fn lockout_expires_but_burned_code_stays_dead() {
        let mut state = PairingState::new();
        let t0 = Instant::now();
        let code = state.generate_code_at(t0);
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..MAX_PAIRING_ATTEMPTS {
            let _ = state.verify_and_create_session_at(wrong, "MVP-PC", t0);
        }
        let after_lock = t0 + Duration::from_secs(PAIRING_LOCKOUT_SECS) + Duration::from_millis(1);
        assert_eq!(
            state
                .verify_and_create_session_at(&code, "MVP-PC", after_lock)
                .unwrap_err(),
            AuthError::NoActiveCode
        );
    }

    #[test]
    fn expired_code_is_rejected_and_discarded() {
        let mut state = PairingState::new();
        let t0 = Instant::now();
        let code = state.generate_code_at(t0);
        let later = t0 + state.code_ttl() + Duration::from_secs(1);
        assert!(state.is_code_expired_at(later));
        assert_eq!(state.code_expires_in_secs_at(later), None);
        assert_eq!(
            state
                .verify_and_create_session_at(&code, "MVP-PC", later)
                .unwrap_err(),
            AuthError::CodeExpired
        );
        // Consumed by the expired attempt: even before TTL it is now gone.
        assert_eq!(
            state
                .verify_and_create_session_at(&code, "MVP-PC", t0)
                .unwrap_err(),
            AuthError::NoActiveCode
        );
    }

    #[test]
    fn code_expiry_boundary_and_countdown() {
        let mut state = PairingState::new();
        let t0 = Instant::now();
        state.generate_code_at(t0);
        assert_eq!(state.code_expires_in_secs_at(t0), Some(CODE_TTL_SECS));
        assert_eq!(
            state.code_expires_in_secs_at(t0 + Duration::from_secs(30)),
            Some(CODE_TTL_SECS - 30)
        );
        let just_before = t0 + Duration::from_secs(CODE_TTL_SECS) - Duration::from_millis(1);
        assert!(!state.is_code_expired_at(just_before));
        assert_eq!(
            state.code_expires_in_secs_at(just_before),
            Some(0),
            "less than a second left floors to 0"
        );
        let at_expiry = t0 + Duration::from_secs(CODE_TTL_SECS);
        assert!(state.is_code_expired_at(at_expiry));
    }

    #[test]
    fn no_code_means_no_active_code_error() {
        let mut state = PairingState::new();
        assert!(state.is_code_expired());
        assert_eq!(state.current_code(), None);
        assert_eq!(
            state.verify_and_create_session("123456", "MVP-PC").unwrap_err(),
            AuthError::NoActiveCode
        );
    }

    #[test]
    fn invalid_client_names_are_rejected() {
        let mut state = PairingState::new();
        let code = state.generate_code();
        assert_eq!(
            state.verify_and_create_session(&code, "   ").unwrap_err(),
            AuthError::InvalidClientName
        );
        // The code was not consumed by the rejected request.
        assert!(state.current_code().is_some());
        let session = state.verify_and_create_session(&code, "  MVP-PC  ").unwrap();
        assert_eq!(session.client_name, "MVP-PC");
    }

    #[test]
    fn token_validation_refreshes_last_activity() {
        let mut state = PairingState::new();
        let t0 = Instant::now();
        let code = state.generate_code_at(t0);
        let session = state.verify_and_create_session_at(&code, "MVP-PC", t0).unwrap();

        let t1 = t0 + Duration::from_secs(60);
        let validated = state.validate_token_at(&session.token, t1).unwrap();
        assert_eq!(validated.last_activity, t1);
        assert_eq!(validated.created_at, t0);

        // Wrong token is rejected without touching the session.
        assert_eq!(
            state.validate_token_at("deadbeef", t1).unwrap_err(),
            AuthError::InvalidToken
        );
        assert!(state.session().is_some());

        // Idle timeout (15 min) revokes the session.
        let idle_dead = t1 + Duration::from_secs(SESSION_IDLE_TIMEOUT_SECS);
        assert_eq!(
            state.validate_token_at(&session.token, idle_dead).unwrap_err(),
            AuthError::InvalidToken
        );
        assert!(state.session().is_none());
        assert_eq!(state.connected_client(), None);
    }

    #[test]
    fn absolute_expiry_revokes_even_with_activity() {
        let mut state = PairingState::new();
        let t0 = Instant::now();
        let code = state.generate_code_at(t0);
        let session = state.verify_and_create_session_at(&code, "MVP-PC", t0).unwrap();

        // Keep it active every 10 minutes; still dies after 1 hour.
        let mut t = t0;
        while t + Duration::from_secs(600) < t0 + Duration::from_secs(SESSION_TTL_SECS) {
            t += Duration::from_secs(600);
            assert!(state.validate_token_at(&session.token, t).is_ok());
        }
        let at_expiry = t0 + Duration::from_secs(SESSION_TTL_SECS);
        assert_eq!(
            state.validate_token_at(&session.token, at_expiry).unwrap_err(),
            AuthError::InvalidToken
        );
    }

    #[test]
    fn revoke_session_invalidates_token_immediately() {
        let mut state = PairingState::new();
        let code = state.generate_code();
        let session = state.verify_and_create_session(&code, "MVP-PC").unwrap();
        assert!(state.validate_token(&session.token).is_ok());

        let revoked = state.revoke_session().expect("session existed");
        assert_eq!(revoked.client_name, "MVP-PC");
        assert!(state.revoke_session().is_none());
        assert_eq!(
            state.validate_token(&session.token).unwrap_err(),
            AuthError::InvalidToken
        );
    }

    #[test]
    fn only_one_session_can_be_active() {
        let mut state = PairingState::new();
        let code1 = state.generate_code();
        let first = state.verify_and_create_session(&code1, "PC-1").unwrap();

        let code2 = state.generate_code();
        let second = state.verify_and_create_session(&code2, "PC-2").unwrap();

        assert_ne!(first.token, second.token);
        assert_eq!(state.connected_client(), Some("PC-2"));
        assert_eq!(
            state.validate_token(&first.token).unwrap_err(),
            AuthError::InvalidToken
        );
        assert!(state.validate_token(&second.token).is_ok());
    }

    #[test]
    fn regenerating_code_does_not_kill_session_but_clears_attempts() {
        let mut state = PairingState::new();
        let code = state.generate_code();
        let session = state.verify_and_create_session(&code, "MVP-PC").unwrap();

        let fresh = state.generate_code();
        assert!(state.validate_token(&session.token).is_ok());
        assert_eq!(state.current_code(), Some(fresh.as_str()));
        assert_eq!(state.failed_attempts(), 0);
    }

    #[test]
    fn debug_output_never_leaks_token() {
        let mut state = PairingState::new();
        let code = state.generate_code();
        let session = state.verify_and_create_session(&code, "MVP-PC").unwrap();
        let text = format!("{session:?}");
        assert!(!text.contains(&session.token));
        assert!(text.contains("<redacted>"));
    }
}
