//! Admin authentication helpers (PLAN §12, S1.6): argon2id password hashing,
//! initial password bootstrap, session tokens, TOTP two-factor, login
//! throttling, Origin checks and session cookie construction.
//!
//! This module is deliberately free of web-framework and database concerns.
//! Sessions live in the caller's in-memory map (`AppState`); everything here
//! is a pure function or a small, explicit filesystem operation. It only uses
//! `argon2`, `hmac`, `sha1`, `sha2`, `hex`, `rand`, `data-encoding`, `subtle`
//! and `tempfile` (tests), so it compiles standalone.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::Path;

use argon2::password_hash::{
    rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
};
use argon2::Argon2;
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use subtle::ConstantTimeEq;

// ---------------------------------------------------------------------------
// Password hashing (argon2id, library default parameters)
// ---------------------------------------------------------------------------

/// Hash a password with argon2id using the argon2 crate's default parameters
/// (m=19 MiB, t=2, p=1) and a random salt. The returned PHC string is safe to
/// store. The signature returns `String` per spec; with default parameters and
/// a valid random salt the operation is infallible in practice.
pub fn hash_password(password: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("argon2id hashing with default parameters and a valid salt cannot fail")
        .to_string()
}

/// Verify a password against a stored PHC hash string. Uses the argon2
/// crate's verifier, whose comparison is constant time. Returns false for
/// malformed hashes and wrong passwords alike.
pub fn verify_password(hash: &str, password: &str) -> bool {
    let parsed = match PasswordHash::new(hash) {
        Ok(p) => p,
        Err(_) => return false,
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

// ---------------------------------------------------------------------------
// Initial password bootstrap (PLAN §12, §13.2 TSV_ADMIN_PASSWORD)
// ---------------------------------------------------------------------------

/// Name of the plaintext initial-password file inside the data directory.
pub const INITIAL_PASSWORD_FILE: &str = "admin-password";

/// Length of the generated initial password (random alphanumeric).
pub const INITIAL_PASSWORD_LEN: usize = 16;

/// Where the initial password came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialPasswordSource {
    /// `TSV_ADMIN_PASSWORD` environment variable / `--` CLI equivalent.
    Env,
    /// Existing `data/admin-password` file from a previous boot.
    File,
    /// Newly generated and written to `data/admin-password` (mode 0600).
    Generated,
}

/// Result of the initial-password bootstrap. `password` is plaintext bootstrap
/// material: the caller hashes it into settings when no password hash exists
/// yet and must never log it.
#[derive(Debug, Clone)]
pub struct InitialPasswordState {
    pub password: String,
    pub source: InitialPasswordSource,
    /// PLAN §12: the first login must change the password. This holds for
    /// every initial password regardless of source — env-provided passwords
    /// are bootstrap credentials too — so it is always true here. It becomes
    /// false on the session once the password has been changed.
    pub must_change_password: bool,
}

/// Resolve the initial admin password: `TSV_ADMIN_PASSWORD` if set and
/// non-empty, else the existing `data/admin-password` file, else generate a
/// 16-character random password, write it to that file with mode 0600 and use
/// it. All results carry `must_change_password = true` (see the struct docs).
pub fn ensure_initial_password(
    data_dir: &Path,
    env_password: Option<&str>,
) -> std::io::Result<InitialPasswordState> {
    if let Some(pw) = env_password {
        if !pw.is_empty() {
            return Ok(InitialPasswordState {
                password: pw.to_string(),
                source: InitialPasswordSource::Env,
                must_change_password: true,
            });
        }
    }

    let path = data_dir.join(INITIAL_PASSWORD_FILE);
    if path.exists() {
        let content = std::fs::read_to_string(&path)?;
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Ok(InitialPasswordState {
                password: trimmed.to_string(),
                source: InitialPasswordSource::File,
                must_change_password: true,
            });
        }
    }

    std::fs::create_dir_all(data_dir)?;
    let password = generate_initial_password();
    write_private_file(&path, password.as_bytes())?;
    Ok(InitialPasswordState {
        password,
        source: InitialPasswordSource::Generated,
        must_change_password: true,
    })
}

/// Delete `data/admin-password` after the initial password has been changed.
/// Returns true when a file was actually removed; a missing file is not an
/// error.
pub fn remove_initial_password_file(data_dir: &Path) -> std::io::Result<bool> {
    let path = data_dir.join(INITIAL_PASSWORD_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn generate_initial_password() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..INITIAL_PASSWORD_LEN)
        .map(|_| rng.sample(rand::distributions::Alphanumeric) as char)
        .collect()
}

#[cfg(unix)]
fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut opts = std::fs::OpenOptions::new();
    // mode() applies at creation time so the file never exists with looser
    // permissions; the explicit set_permissions afterwards covers the case
    // where the file already existed.
    opts.write(true).create(true).truncate(true).mode(0o600);
    let mut f = opts.open(path)?;
    f.write_all(content)?;
    f.write_all(b"\n")?;
    drop(f);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    f.write_all(content)?;
    f.write_all(b"\n")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Sessions (PLAN §12: 32 random bytes, in-memory, 7 day expiry)
// ---------------------------------------------------------------------------

/// Session lifetime: 7 days.
pub const SESSION_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// Random bytes behind a session token.
pub const SESSION_TOKEN_BYTES: usize = 32;

/// New session token: 32 random bytes, hex encoded (64 lowercase hex chars).
pub fn new_session() -> String {
    use rand::RngCore;
    let mut buf = [0u8; SESSION_TOKEN_BYTES];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Whether a session created at `created_at_secs` (unix seconds) is expired at
/// `now_secs`. Sessions from the future count as expired: their timestamps are
/// untrustworthy.
pub fn session_expired(created_at_secs: i64, now_secs: i64) -> bool {
    now_secs < created_at_secs || now_secs - created_at_secs >= SESSION_TTL_SECS
}

// ---------------------------------------------------------------------------
// TOTP two-factor authentication (RFC 6238, HMAC-SHA1, 30s step, 6 digits)
// ---------------------------------------------------------------------------

pub const TOTP_STEP_SECS: u64 = 30;
pub const TOTP_DIGITS: u32 = 6;
pub const TOTP_SECRET_BYTES: usize = 20;

type HmacSha1 = Hmac<Sha1>;

/// Generate a new random TOTP secret: 20 random bytes (160 bits), base32
/// encoded without padding — the format authenticator apps expect.
pub fn generate_totp_secret() -> String {
    use rand::RngCore;
    let mut buf = [0u8; TOTP_SECRET_BYTES];
    rand::thread_rng().fill_bytes(&mut buf);
    BASE32_NOPAD.encode(&buf)
}

/// TOTP code for `secret` at `time_secs` using the standard parameters
/// (SHA1, 30s step, 6 digits). Returns an empty string when the secret is not
/// valid base32; secrets are generated and stored internally, so this only
/// signals data corruption.
pub fn totp_now(secret: &str, time_secs: u64) -> String {
    totp_core(secret, time_secs, TOTP_DIGITS).unwrap_or_default()
}

/// Verify a user-entered TOTP code against `secret` at `time_secs`, accepting
/// codes within ±`window` 30-second steps (PLAN calls for ±1). The comparison
/// is constant time per step.
pub fn verify_totp(secret: &str, code: &str, time_secs: u64, window: u64) -> bool {
    let key = match decode_totp_secret(secret) {
        Some(k) => k,
        None => return false,
    };
    let code = code.trim();
    if code.len() != TOTP_DIGITS as usize || !code.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let counter = (time_secs / TOTP_STEP_SECS) as i128;
    let window = window as i128;
    for offset in -window..=window {
        let c = counter + offset;
        if c < 0 {
            continue;
        }
        let candidate = hotp_sha1(&key, c as u64, TOTP_DIGITS);
        if bool::from(candidate.as_bytes().ct_eq(code.as_bytes())) {
            return true;
        }
    }
    false
}

/// Build an `otpauth://` provisioning URI for QR codes and manual entry.
pub fn totp_uri(secret: &str, issuer: &str, account: &str) -> String {
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA1&digits={}&period={}",
        percent_encode(issuer),
        percent_encode(account),
        percent_encode(secret),
        percent_encode(issuer),
        TOTP_DIGITS,
        TOTP_STEP_SECS,
    )
}

/// TOTP with an explicit digit count. The public API fixes 6 digits; the
/// RFC 6238 test vectors use 8, so tests reach this with `digits = 8`.
fn totp_core(secret: &str, time_secs: u64, digits: u32) -> Option<String> {
    let key = decode_totp_secret(secret)?;
    Some(hotp_sha1(&key, time_secs / TOTP_STEP_SECS, digits))
}

/// Decode a base32 secret, tolerating whitespace, lowercase and padding so
/// manually transcribed secrets still work.
fn decode_totp_secret(secret: &str) -> Option<Vec<u8>> {
    let cleaned: String = secret
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .filter(|&c| c != '=')
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    BASE32_NOPAD.decode(cleaned.as_bytes()).ok()
}

/// RFC 4226 HOTP with HMAC-SHA1 and dynamic truncation.
fn hotp_sha1(key: &[u8], counter: u64, digits: u32) -> String {
    let mut mac = <HmacSha1 as Mac>::new_from_slice(key)
        .expect("hmac-sha1 accepts keys of any length");
    mac.update(&counter.to_be_bytes());
    let out = mac.finalize().into_bytes();
    let offset = (out[19] & 0x0f) as usize;
    let bin = ((out[offset] as u32 & 0x7f) << 24)
        | ((out[offset + 1] as u32) << 16)
        | ((out[offset + 2] as u32) << 8)
        | (out[offset + 3] as u32);
    let modulo = 10u32.pow(digits);
    format!("{:0width$}", bin % modulo, width = digits as usize)
}

/// RFC 3986 percent-encoding: everything except unreserved characters.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Login throttle (PLAN §12)
// ---------------------------------------------------------------------------

/// Per-IP failure budget within the sliding window.
pub const PER_IP_MAX_FAILURES: usize = 5;
pub const PER_IP_WINDOW_SECS: i64 = 60;
/// Global failure budget within the sliding window.
pub const GLOBAL_MAX_FAILURES: usize = 20;
pub const GLOBAL_WINDOW_SECS: i64 = 15 * 60;
/// Lockout length once the global budget is exhausted.
pub const GLOBAL_LOCKOUT_SECS: i64 = 15 * 60;

/// In-memory login failure throttle, per PLAN §12:
/// - one IP may fail at most 5 times per minute;
/// - 20 failures within 15 minutes across all IPs lock login for 15 minutes;
/// - a successful login clears the failure history of that IP.
///
/// Typical login flow: `blocked_for` first; if `None`, attempt the login and
/// call `record_failure` or `record_success`. Purely in-memory and driven by
/// caller-supplied timestamps, so it is fully testable.
pub struct LoginThrottle {
    /// Failure timestamps per IP, ascending within the per-IP window.
    per_ip: HashMap<IpAddr, VecDeque<i64>>,
    /// Failure timestamps across all IPs within the global window.
    global_failures: VecDeque<i64>,
    /// Global lockout end (unix seconds), if any.
    locked_until: Option<i64>,
}

impl LoginThrottle {
    pub fn new() -> Self {
        LoginThrottle {
            per_ip: HashMap::new(),
            global_failures: VecDeque::new(),
            locked_until: None,
        }
    }

    /// Seconds until login attempts from `ip` become acceptable again, or
    /// `None` when an attempt may be made right now. The global lockout
    /// applies to every IP, including ones with no failures of their own.
    pub fn blocked_for(&self, ip: IpAddr, now_secs: i64) -> Option<u64> {
        let mut wait: i64 = 0;
        if let Some(until) = self.locked_until {
            if until > now_secs {
                wait = wait.max(until - now_secs);
            }
        }
        if let Some(q) = self.per_ip.get(&ip) {
            let in_window: Vec<i64> = q
                .iter()
                .copied()
                .filter(|&t| t > now_secs - PER_IP_WINDOW_SECS)
                .collect();
            if in_window.len() >= PER_IP_MAX_FAILURES {
                // Enough failures must age out to drop below the limit. The
                // (len - PER_IP_MAX_FAILURES)-th in-window failure (oldest
                // first) expiring brings the count back to the limit - 1.
                let idx = in_window.len() - PER_IP_MAX_FAILURES;
                let lift_at = in_window[idx] + PER_IP_WINDOW_SECS;
                if lift_at > now_secs {
                    wait = wait.max(lift_at - now_secs);
                }
            }
        }
        if wait > 0 {
            Some(wait as u64)
        } else {
            None
        }
    }

    /// Convenience wrapper around `blocked_for`.
    pub fn is_blocked(&self, ip: IpAddr, now_secs: i64) -> bool {
        self.blocked_for(ip, now_secs).is_some()
    }

    /// Record a failed login attempt. When the global budget (20 failures in
    /// 15 minutes) is exhausted this locks all logins for 15 minutes; further
    /// failures during the lockout re-extend it.
    pub fn record_failure(&mut self, ip: IpAddr, now_secs: i64) {
        let q = self.per_ip.entry(ip).or_default();
        q.push_back(now_secs);
        while let Some(&t) = q.front() {
            if t <= now_secs - PER_IP_WINDOW_SECS {
                q.pop_front();
            } else {
                break;
            }
        }
        self.global_failures.push_back(now_secs);
        while let Some(&t) = self.global_failures.front() {
            if t <= now_secs - GLOBAL_WINDOW_SECS {
                self.global_failures.pop_front();
            } else {
                break;
            }
        }
        if self.global_failures.len() >= GLOBAL_MAX_FAILURES {
            self.locked_until = Some(now_secs + GLOBAL_LOCKOUT_SECS);
        }
    }

    /// Record a successful login: clears the failure history of that IP. The
    /// global lockout and other IPs are unaffected (a success cannot happen
    /// while the global lockout is active, since attempts are refused first).
    pub fn record_success(&mut self, ip: IpAddr) {
        self.per_ip.remove(&ip);
    }

    /// Drop expired state. Optional housekeeping — entries are also pruned
    /// lazily as they are touched.
    pub fn prune(&mut self, now_secs: i64) {
        self.per_ip.retain(|_, q| {
            while let Some(&t) = q.front() {
                if t <= now_secs - PER_IP_WINDOW_SECS {
                    q.pop_front();
                } else {
                    break;
                }
            }
            !q.is_empty()
        });
        while let Some(&t) = self.global_failures.front() {
            if t <= now_secs - GLOBAL_WINDOW_SECS {
                self.global_failures.pop_front();
            } else {
                break;
            }
        }
        if let Some(until) = self.locked_until {
            if until <= now_secs {
                self.locked_until = None;
            }
        }
    }
}

impl Default for LoginThrottle {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Origin check (PLAN §12 CSRF: Origin must equal TSV_PUBLIC_BASE_URL)
// ---------------------------------------------------------------------------

/// Whether `origin` matches `public_base_url` strictly: same scheme, same
/// host (case-insensitive, IPv6 literals in brackets) and same effective
/// port, where a missing port means the scheme default (80/443). Malformed
/// inputs never match.
pub fn origin_allowed(origin: &str, public_base_url: &str) -> bool {
    let o = match parse_authority_url(origin) {
        Some(p) => p,
        None => return false,
    };
    let b = match parse_authority_url(public_base_url) {
        Some(p) => p,
        None => return false,
    };
    o.scheme == b.scheme && o.host == b.host && effective_port(&o) == effective_port(&b)
}

struct UrlParts {
    scheme: String,
    host: String,
    port: Option<u16>,
}

fn effective_port(p: &UrlParts) -> Option<u16> {
    p.port.or(match p.scheme.as_str() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    })
}

/// Minimal scheme://authority parser sufficient for Origin headers and the
/// configured base URL. Returns lowercased scheme and host. Any trailing
/// path/query/fragment is ignored.
fn parse_authority_url(url: &str) -> Option<UrlParts> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    // Strip userinfo the way URL semantics define it: everything up to the
    // last '@'. Origin headers never carry it, but parsing it correctly keeps
    // confusion attacks (`evil.com@real.host`) from mismatching.
    let hostport = match authority.rfind('@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    if hostport.is_empty() {
        return None;
    }
    let (host, port) = if hostport.starts_with('[') {
        let end = hostport.find(']')?;
        let host = &hostport[1..end];
        let after = &hostport[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            if p.is_empty() {
                return None;
            }
            Some(p.parse::<u16>().ok()?)
        } else {
            return None;
        };
        (host, port)
    } else {
        match hostport.matches(':').count() {
            0 => (hostport, None),
            1 => {
                let (h, p) = hostport.split_once(':')?;
                if p.is_empty() {
                    return None;
                }
                (h, Some(p.parse::<u16>().ok()?))
            }
            // Bare IPv6 literals without brackets are invalid in URLs.
            _ => return None,
        }
    };
    if host.is_empty() {
        return None;
    }
    Some(UrlParts {
        scheme: scheme.to_ascii_lowercase(),
        host: host.to_ascii_lowercase(),
        port,
    })
}

// ---------------------------------------------------------------------------
// Session cookie (PLAN §12)
// ---------------------------------------------------------------------------

/// Session cookie name. The `__Host-` prefix pins it to this host over HTTPS.
pub const SESSION_COOKIE_NAME: &str = "__Host-tsv_session";

/// Build the `Set-Cookie` value for a session token, in the fixed format
/// `__Host-tsv_session=...; Secure; HttpOnly; SameSite=Strict; Path=/`.
/// Tokens are hex, so no encoding is needed. Deployments that need a
/// non-Secure variant (plain HTTP development) build their own string.
pub fn session_cookie(token: &str) -> String {
    format!(
        "{}={}; Secure; HttpOnly; SameSite=Strict; Path=/",
        SESSION_COOKIE_NAME, token
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- password hashing --

    #[test]
    fn password_hash_roundtrip() {
        let hash = hash_password("correct horse battery staple");
        assert!(hash.starts_with("$argon2id$"), "phc string: {}", hash);
        assert!(verify_password(&hash, "correct horse battery staple"));
        assert!(!verify_password(&hash, "wrong password"));
        assert!(!verify_password(&hash, ""));
    }

    #[test]
    fn password_hashes_have_random_salts() {
        let a = hash_password("same password");
        let b = hash_password("same password");
        assert_ne!(a, b);
        assert!(verify_password(&a, "same password"));
        assert!(verify_password(&b, "same password"));
    }

    #[test]
    fn verify_password_rejects_malformed_hash() {
        assert!(!verify_password("not a hash", "pw"));
        assert!(!verify_password("", "pw"));
        assert!(!verify_password("$argon2id$incomplete", "pw"));
    }

    // -- initial password bootstrap --

    #[test]
    fn initial_password_prefers_env() {
        let dir = tempfile::tempdir().unwrap();
        let state = ensure_initial_password(dir.path(), Some("env-password")).unwrap();
        assert_eq!(state.password, "env-password");
        assert_eq!(state.source, InitialPasswordSource::Env);
        assert!(state.must_change_password);
        // Env wins even when a file exists.
        std::fs::write(dir.path().join(INITIAL_PASSWORD_FILE), "file-password").unwrap();
        let state = ensure_initial_password(dir.path(), Some("env-password")).unwrap();
        assert_eq!(state.password, "env-password");
        assert_eq!(state.source, InitialPasswordSource::Env);
    }

    #[test]
    fn initial_password_generates_then_reads_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = ensure_initial_password(dir.path(), None).unwrap();
        assert_eq!(state.source, InitialPasswordSource::Generated);
        assert!(state.must_change_password);
        assert_eq!(state.password.len(), INITIAL_PASSWORD_LEN);
        assert!(state.password.bytes().all(|b| b.is_ascii_alphanumeric()));

        let path = dir.path().join(INITIAL_PASSWORD_FILE);
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // A second boot reads the same password back instead of regenerating.
        let again = ensure_initial_password(dir.path(), None).unwrap();
        assert_eq!(again.source, InitialPasswordSource::File);
        assert_eq!(again.password, state.password);
        assert!(again.must_change_password);
    }

    #[test]
    fn initial_password_file_removed_after_change() {
        let dir = tempfile::tempdir().unwrap();
        let _ = ensure_initial_password(dir.path(), None).unwrap();
        assert!(dir.path().join(INITIAL_PASSWORD_FILE).exists());
        assert!(remove_initial_password_file(dir.path()).unwrap());
        assert!(!dir.path().join(INITIAL_PASSWORD_FILE).exists());
        // Removing again is fine and reports nothing was there.
        assert!(!remove_initial_password_file(dir.path()).unwrap());
    }

    // -- sessions --

    #[test]
    fn session_token_is_32_random_bytes_hex() {
        let token = new_session();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(new_session(), new_session());
    }

    #[test]
    fn session_expiry() {
        let created = 1_700_000_000;
        assert!(!session_expired(created, created));
        assert!(!session_expired(created, created + SESSION_TTL_SECS - 1));
        assert!(session_expired(created, created + SESSION_TTL_SECS));
        assert!(session_expired(created, created + SESSION_TTL_SECS * 2));
        // Backwards clock / future-created sessions are expired.
        assert!(session_expired(created, created - 1));
    }

    // -- TOTP --

    /// RFC 6238 Appendix B test secret (ASCII "12345678901234567890"),
    /// base32-encoded the way this module stores secrets.
    const RFC6238_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn rfc6238_secret_encoding_matches_raw_bytes() {
        let raw = b"12345678901234567890";
        assert_eq!(BASE32_NOPAD.encode(raw), RFC6238_SECRET);
    }

    #[test]
    fn totp_rfc6238_sha1_test_vectors() {
        // RFC 6238 Appendix B, SHA1, 8 digits, 30s step.
        let vectors: [(u64, &str); 6] = [
            (59, "94287082"),
            (1111111109, "07081804"),
            (1111111111, "14050471"),
            (1234567890, "89005924"),
            (2000000000, "69279037"),
            (20000000000, "65353130"),
        ];
        for (time, expected) in vectors {
            assert_eq!(
                totp_core(RFC6238_SECRET, time, 8).unwrap(),
                expected,
                "time {}",
                time
            );
        }
    }

    #[test]
    fn totp_now_is_six_digits() {
        let secret = generate_totp_secret();
        // 1_699_999_980 is exactly 30 * 56666666, i.e. the start of a step,
        // so +29 seconds stays inside the same step.
        let aligned = 1_699_999_980u64;
        let code = totp_now(&secret, aligned);
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(code, totp_now(&secret, aligned + 29));
        assert_eq!(code, totp_now(&secret, aligned));
    }

    #[test]
    fn verify_totp_window() {
        let secret = generate_totp_secret();
        let t = 1_700_000_000u64;
        let now = totp_now(&secret, t);
        assert!(verify_totp(&secret, &now, t, 1));
        // ±1 step accepted with window 1.
        assert!(verify_totp(&secret, &totp_now(&secret, t - 30), t, 1));
        assert!(verify_totp(&secret, &totp_now(&secret, t + 30), t, 1));
        // ±2 steps rejected with window 1, accepted with window 2.
        let two_back = totp_now(&secret, t - 60);
        if two_back != now && two_back != totp_now(&secret, t - 30) {
            assert!(!verify_totp(&secret, &two_back, t, 1));
        }
        assert!(verify_totp(&secret, &two_back, t, 2));
        // Window 0 is exact only.
        assert!(verify_totp(&secret, &now, t, 0));
        let ahead = totp_now(&secret, t + 30);
        if ahead != now {
            assert!(!verify_totp(&secret, &ahead, t, 0));
        }
    }

    #[test]
    fn verify_totp_rejects_bad_input() {
        let secret = generate_totp_secret();
        let t = 1_700_000_000u64;
        assert!(!verify_totp(&secret, "000000", t, 1) || totp_in_window(&secret, t, "000000"));
        assert!(!verify_totp(&secret, "12345", t, 1)); // too short
        assert!(!verify_totp(&secret, "1234567", t, 1)); // too long
        assert!(!verify_totp(&secret, "abcdef", t, 1)); // not digits
        assert!(!verify_totp("not valid base32!!!", "123456", t, 1));
        assert!(!verify_totp("", "123456", t, 1));
    }

    /// Helper: is `code` genuinely one of the codes in the window?
    fn totp_in_window(secret: &str, t: u64, code: &str) -> bool {
        [-1i64, 0, 1].iter().any(|off| {
            let at = (t as i64 + off * 30) as u64;
            totp_now(secret, at) == code
        })
    }

    #[test]
    fn totp_secret_format() {
        let secret = generate_totp_secret();
        assert_eq!(secret.len(), 32); // 20 bytes -> 32 base32 chars, no padding
        assert!(secret
            .bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b)));
        assert!(decode_totp_secret(&secret).is_some());
        // Lenient decoding: lowercase and spaces still decode.
        let lower = secret.to_lowercase();
        assert_eq!(
            decode_totp_secret(&lower).unwrap(),
            decode_totp_secret(&secret).unwrap()
        );
    }

    #[test]
    fn totp_uri_format() {
        let uri = totp_uri("GEZDGNBVGY3TQOJQ", "TokenSwitch Validator", "admin@example.com");
        assert!(uri.starts_with("otpauth://totp/"));
        assert!(uri.contains("secret=GEZDGNBVGY3TQOJQ"));
        assert!(uri.contains("issuer=TokenSwitch%20Validator"));
        assert!(uri.contains("admin%40example.com"));
        assert!(uri.contains("digits=6"));
        assert!(uri.contains("period=30"));
        assert!(uri.contains("algorithm=SHA1"));
        // Label: issuer and account joined by a literal colon.
        assert!(uri.contains("/totp/TokenSwitch%20Validator:admin%40example.com"));
    }

    // -- login throttle --

    fn ip(a: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, a])
    }

    #[test]
    fn throttle_allows_below_per_ip_limit() {
        let mut t = LoginThrottle::new();
        let now = 1_000i64;
        for _ in 0..PER_IP_MAX_FAILURES - 1 {
            t.record_failure(ip(1), now);
        }
        assert!(!t.is_blocked(ip(1), now));
    }

    #[test]
    fn throttle_blocks_ip_at_five_failures() {
        let mut t = LoginThrottle::new();
        let now = 1_000i64;
        for _ in 0..PER_IP_MAX_FAILURES {
            t.record_failure(ip(1), now);
        }
        assert!(t.is_blocked(ip(1), now));
        // All five failures happened just now; the oldest ages out 60s later.
        assert_eq!(t.blocked_for(ip(1), now), Some(PER_IP_WINDOW_SECS as u64));
        // A different IP is unaffected by the per-IP limit.
        assert!(!t.is_blocked(ip(2), now));
    }

    #[test]
    fn throttle_per_ip_window_slides() {
        let mut t = LoginThrottle::new();
        // Failures spread inside the minute.
        for i in 0..5 {
            t.record_failure(ip(1), 1_000 + i * 10);
        }
        assert!(t.is_blocked(ip(1), 1_040));
        // A failure at time T stops counting at T+60, so at t=1059 the oldest
        // failure (t=1000) still counts and at t=1060 the count drops to 4.
        assert!(t.is_blocked(ip(1), 1_059));
        assert!(!t.is_blocked(ip(1), 1_060));
    }

    #[test]
    fn throttle_six_failures_block_longer() {
        let mut t = LoginThrottle::new();
        for i in 0..6 {
            t.record_failure(ip(1), 1_000 + i);
        }
        // The failure at t=1000 expires at t=1060 leaving 5 in the window
        // (still blocked); the one at t=1001 expires at t=1061 dropping the
        // count to 4 (allowed again).
        assert!(t.is_blocked(ip(1), 1_060));
        assert!(!t.is_blocked(ip(1), 1_061));
    }

    #[test]
    fn throttle_success_clears_ip() {
        let mut t = LoginThrottle::new();
        let now = 1_000i64;
        for _ in 0..PER_IP_MAX_FAILURES {
            t.record_failure(ip(1), now);
        }
        assert!(t.is_blocked(ip(1), now));
        t.record_success(ip(1));
        assert!(!t.is_blocked(ip(1), now));
        // And the IP gets a fresh budget.
        for _ in 0..PER_IP_MAX_FAILURES - 1 {
            t.record_failure(ip(1), now);
        }
        assert!(!t.is_blocked(ip(1), now));
    }

    #[test]
    fn throttle_global_lockout() {
        let mut t = LoginThrottle::new();
        let now = 1_000i64;
        // 19 failures across distinct IPs: no lockout.
        for i in 0..19u8 {
            t.record_failure(ip(i), now);
        }
        assert!(!t.is_blocked(ip(250), now));
        // The 20th failure locks everything for 15 minutes, even for IPs
        // that never failed themselves.
        t.record_failure(ip(19), now);
        assert!(t.is_blocked(ip(250), now));
        assert_eq!(
            t.blocked_for(ip(250), now),
            Some(GLOBAL_LOCKOUT_SECS as u64)
        );
        assert!(t.is_blocked(ip(250), now + GLOBAL_LOCKOUT_SECS - 1));
        assert!(!t.is_blocked(ip(250), now + GLOBAL_LOCKOUT_SECS));
    }

    #[test]
    fn throttle_global_window_slides() {
        let mut t = LoginThrottle::new();
        // 20 failures long ago: window has passed, no lockout.
        let old = 1_000i64;
        for i in 0..20u8 {
            t.record_failure(ip(i), old);
        }
        let now = old + GLOBAL_WINDOW_SECS + 1;
        assert!(!t.is_blocked(ip(250), now));
        // New failures after the window start counting fresh.
        t.record_failure(ip(100), now);
        assert!(!t.is_blocked(ip(250), now));
    }

    #[test]
    fn throttle_prune_drops_state() {
        let mut t = LoginThrottle::new();
        for _ in 0..3 {
            t.record_failure(ip(1), 1_000);
        }
        // Per-IP entries age out after 60s; the global window is 15 minutes,
        // so global records are still retained at this point.
        t.prune(1_000 + 61);
        assert!(t.per_ip.is_empty());
        assert_eq!(t.global_failures.len(), 3);
        t.prune(1_000 + GLOBAL_WINDOW_SECS + 1);
        assert!(t.global_failures.is_empty());
    }

    // -- origin check --

    #[test]
    fn origin_exact_match() {
        assert!(origin_allowed(
            "https://validator.tokenswitch.org",
            "https://validator.tokenswitch.org"
        ));
    }

    #[test]
    fn origin_default_ports_match() {
        // Explicit default port equals the omitted one.
        assert!(origin_allowed(
            "https://v.example.com:443",
            "https://v.example.com"
        ));
        assert!(origin_allowed(
            "https://v.example.com",
            "https://v.example.com:443"
        ));
        assert!(origin_allowed("http://v.example.com:80", "http://v.example.com"));
    }

    #[test]
    fn origin_rejects_mismatches() {
        let base = "https://validator.tokenswitch.org";
        // Different host.
        assert!(!origin_allowed("https://evil.com", base));
        // Host suffix attack.
        assert!(!origin_allowed("https://validator.tokenswitch.org.evil.com", base));
        // Scheme mismatch.
        assert!(!origin_allowed("http://validator.tokenswitch.org", base));
        // Non-default port mismatch.
        assert!(!origin_allowed("https://validator.tokenswitch.org:8443", base));
        assert!(!origin_allowed("https://validator.tokenswitch.org:444", base));
        // Userinfo does not smuggle a different host in as a match...
        assert!(!origin_allowed("https://validator.tokenswitch.org@evil.com", base));
        // ...and userinfo noise is stripped before comparing.
        assert!(origin_allowed(
            "https://ignored@validator.tokenswitch.org",
            base
        ));
        // Garbage.
        assert!(!origin_allowed("", base));
        assert!(!origin_allowed("validator.tokenswitch.org", base));
        assert!(!origin_allowed("https://", base));
        assert!(!origin_allowed(base, ""));
    }

    #[test]
    fn origin_host_is_case_insensitive() {
        assert!(origin_allowed(
            "https://Validator.TokenSwitch.ORG",
            "https://validator.tokenswitch.org"
        ));
    }

    #[test]
    fn origin_nonstandard_port_must_match() {
        assert!(origin_allowed(
            "https://v.example.com:8443",
            "https://v.example.com:8443"
        ));
        assert!(!origin_allowed(
            "https://v.example.com:8443",
            "https://v.example.com:8444"
        ));
    }

    #[test]
    fn origin_ipv6_literals() {
        assert!(origin_allowed("http://[::1]:8080", "http://[::1]:8080"));
        assert!(origin_allowed("http://[::1]", "http://[::1]:80"));
        assert!(!origin_allowed("http://[::1]:8081", "http://[::1]:8080"));
        assert!(!origin_allowed("http://[::2]", "http://[::1]"));
        // Bare IPv6 without brackets is malformed and never matches.
        assert!(!origin_allowed("http://::1:8080", "http://[::1]:8080"));
    }

    #[test]
    fn origin_ignores_path_on_base_url() {
        // The configured base URL should not have a path, but a stray one is
        // not a mismatch — only scheme/host/port count.
        assert!(origin_allowed(
            "https://v.example.com",
            "https://v.example.com/some/path"
        ));
    }

    // -- cookie --

    #[test]
    fn session_cookie_format() {
        let cookie = session_cookie("abc123");
        assert_eq!(
            cookie,
            "__Host-tsv_session=abc123; Secure; HttpOnly; SameSite=Strict; Path=/"
        );
        assert!(cookie.starts_with(&format!("{}=", SESSION_COOKIE_NAME)));
    }
}
