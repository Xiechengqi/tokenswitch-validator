//! Agent CLI version and binary fingerprint detection.
//!
//! Parsing is pure and separated from process/filesystem I/O. The async I/O
//! helpers use Tokio because version detection runs in the validator's async
//! runner.

use anyhow::{Context, Result};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Maximum runtime of the version command, per PLAN.md §6.10.
pub const VERSION_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

/// Version and content fingerprint detected for one agent binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedVersion {
    /// First `x.y.z` version found in the version command's stdout, including
    /// a pre-release or build suffix when present.
    pub version: String,
    /// Lowercase hex SHA-256 of the symlink-resolved binary or launch script.
    pub binary_sha256: String,
}

/// Parse the first `x.y.z` version from arbitrary version output.
///
/// This is a pure function. It recognizes plain versions and versions with
/// SemVer-style pre-release and/or build suffixes, for example `1.2.3-rc.1`,
/// `1.2.3+build.7`, or `1.2.3-rc.1+build.7`.
pub fn parse_version(output: &str) -> Option<String> {
    version_regex()
        .find(output)
        .map(|matched| matched.as_str().to_owned())
}

/// Run a binary's version command and hash the binary.
///
/// `version_args` is configurable (normally `&["--version"]`). The process is
/// spawned directly without a shell, receives an empty environment, cannot use
/// stdin, and is killed when it does not finish within [`VERSION_COMMAND_TIMEOUT`].
/// Only stdout is parsed, per PLAN.md §6.10. stderr is captured so the child cannot
/// block on a full pipe, but stderr/stdout text is not embedded in error messages.
pub async fn detect_version<S>(binary_path: &Path, version_args: &[S]) -> Result<DetectedVersion>
where
    S: AsRef<str>,
{
    let stdout = run_version_command(binary_path, version_args).await?;
    let version = parse_version(&stdout).with_context(|| {
        format!(
            "no x.y.z version found in stdout of {}",
            binary_path.display()
        )
    })?;
    let binary_sha256 = binary_sha256(binary_path).await?;
    Ok(DetectedVersion {
        version,
        binary_sha256,
    })
}

/// Run `<binary> --version` and hash the binary.
pub async fn detect_version_default(binary_path: &Path) -> Result<DetectedVersion> {
    detect_version(binary_path, &["--version"]).await
}

/// Asynchronously compute the SHA-256 of a binary, first resolving symlinks.
///
/// The file is streamed in 64 KiB chunks with `tokio::fs`; it is not loaded
/// into memory at once. When the resolved file is a launch script, the script
/// itself is hashed (not its interpreter), matching PLAN.md §6.10.
pub async fn binary_sha256(path: &Path) -> Result<String> {
    let resolved = tokio::fs::canonicalize(path)
        .await
        .with_context(|| format!("resolve binary path {}", path.display()))?;
    let mut file = tokio::fs::File::open(&resolved)
        .await
        .with_context(|| format!("open binary {}", resolved.display()))?;

    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .with_context(|| format!("read binary {}", resolved.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

async fn run_version_command<S>(binary_path: &Path, version_args: &[S]) -> Result<String>
where
    S: AsRef<str>,
{
    let mut command = tokio::process::Command::new(binary_path);
    command
        .args(version_args.iter().map(AsRef::as_ref))
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = command
        .spawn()
        .with_context(|| format!("spawn version command for {}", binary_path.display()))?;
    let output = match tokio::time::timeout(VERSION_COMMAND_TIMEOUT, child.wait_with_output()).await
    {
        Ok(output) => output
            .with_context(|| format!("wait for version command of {}", binary_path.display()))?,
        Err(_) => anyhow::bail!(
            "version command for {} timed out after {} seconds",
            binary_path.display(),
            VERSION_COMMAND_TIMEOUT.as_secs()
        ),
    };

    if !output.status.success() {
        anyhow::bail!(
            "version command for {} exited with {}",
            binary_path.display(),
            output.status
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn version_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"\d+\.\d+\.\d+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?",
        )
        .expect("version regex must compile")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_code_version() {
        assert_eq!(
            parse_version("2.1.347 (Claude Code)"),
            Some("2.1.347".to_string())
        );
    }

    #[test]
    fn parses_codex_version() {
        assert_eq!(
            parse_version("codex-cli 0.177.4"),
            Some("0.177.4".to_string())
        );
    }

    #[test]
    fn parses_grok_version() {
        assert_eq!(
            parse_version("grok 1.0.92 (hash)"),
            Some("1.0.92".to_string())
        );
    }

    #[test]
    fn parses_plain_numeric_version() {
        assert_eq!(parse_version("1.2.3"), Some("1.2.3".to_string()));
        assert_eq!(parse_version("v1.2.3\n"), Some("1.2.3".to_string()));
    }

    #[test]
    fn parses_prerelease_and_build_suffixes() {
        assert_eq!(
            parse_version("tool 1.2.3-rc.1"),
            Some("1.2.3-rc.1".to_string())
        );
        assert_eq!(
            parse_version("tool 1.2.3+build.7"),
            Some("1.2.3+build.7".to_string())
        );
        assert_eq!(
            parse_version("tool 1.2.3-rc.1+build.7"),
            Some("1.2.3-rc.1+build.7".to_string())
        );
    }

    #[test]
    fn takes_first_version_shaped_string() {
        assert_eq!(
            parse_version("built with 0.1.2, running 3.4.5"),
            Some("0.1.2".to_string())
        );
    }

    #[test]
    fn returns_none_without_three_part_version() {
        assert_eq!(parse_version("tool 1.2"), None);
        assert_eq!(parse_version("no version here"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detects_script_version_and_hashes_symlink_resolved_script() {
        use sha2::Digest as _;
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_test_dir("detect");
        let script = dir.join("agent");
        std::fs::write(
            &script,
            "#!/bin/sh\n[ \"$1\" = '--print-version' ] || exit 42\n[ -z \"$HOME\" ] || exit 43\nprintf '%s\\n' 'codex-cli 0.177.4'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let link = dir.join("agent-link");
        std::os::unix::fs::symlink(&script, &link).unwrap();

        let detected = detect_version(&link, &["--print-version"]).await.unwrap();
        assert_eq!(detected.version, "0.177.4");

        let script_bytes = std::fs::read(&script).unwrap();
        let expected_sha256 = hex::encode(Sha256::digest(script_bytes));
        assert_eq!(detected.binary_sha256, expected_sha256);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    fn temp_test_dir(name: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tokenswitch-validator-version-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }
}
