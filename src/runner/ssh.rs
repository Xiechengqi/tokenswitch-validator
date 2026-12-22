//! Small SSH command construction helpers shared by scanning, version
//! detection and remote scenario execution.
//!
//! Every SSH round trip made here is bounded: helpers carry an overall Tokio
//! timeout (the `ConnectTimeout` option only covers the TCP/handshake phase)
//! and keep-alives detect a peer that vanished mid-session. Transport-level
//! failures (spawn failure, timeout, ssh exit status 255) surface as
//! [`RemoteUnavailable`] so callers can classify them as an infrastructure
//! problem rather than an agent incompatibility.

use crate::models::Machine;
use anyhow::Context;
use std::process::Stdio;
use std::time::Duration;
use tokio::sync::watch;

/// Overall bound for short helper round trips (sandbox preparation, cleanup).
pub const SSH_HELPER_TIMEOUT: Duration = Duration::from_secs(60);

/// Bound for the remote process-group kill round trip. The remote side waits
/// up to [`REMOTE_KILL_GRACE_SECS`] between TERM and KILL by itself.
pub const SSH_KILL_TIMEOUT: Duration = Duration::from_secs(9);

/// Seconds between SIGTERM and SIGKILL, both for `timeout -k` and for the
/// explicit remote kill.
pub const REMOTE_KILL_GRACE_SECS: u64 = 5;

/// Exit status ssh itself uses for connection/transport errors.
pub const SSH_TRANSPORT_EXIT: i32 = 255;

/// Exit status of GNU `timeout` when the time limit fired.
pub const REMOTE_TIMEOUT_EXIT: i32 = 124;

/// Name of the file inside a remote sandbox root holding the process-group id
/// of the running agent CLI.
pub const REMOTE_PGID_FILE: &str = ".tsv-pgid";

/// The remote machine could not be reached or the SSH transport failed.
#[derive(Debug, Clone)]
pub struct RemoteUnavailable {
    pub machine: String,
    pub detail: String,
}

impl RemoteUnavailable {
    pub fn new(machine: &Machine, detail: impl Into<String>) -> Self {
        Self {
            machine: machine.ip.clone(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for RemoteUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote machine {} unavailable: {}",
            self.machine, self.detail
        )
    }
}

impl std::error::Error for RemoteUnavailable {}

/// A helper round trip was abandoned because cancellation was requested.
#[derive(Debug, Clone, Copy)]
pub struct SshCancelled;

impl std::fmt::Display for SshCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote command cancelled")
    }
}

impl std::error::Error for SshCancelled {}

/// Whether any error in the chain is a [`RemoteUnavailable`].
pub fn is_remote_unavailable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<RemoteUnavailable>())
}

/// POSIX shell single-quote one word. Inputs are never concatenated unquoted.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
static SSH_PROGRAM_OVERRIDE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Tests replace the ssh binary with a local fake (see `test_support`).
fn ssh_program() -> std::ffi::OsString {
    #[cfg(test)]
    if let Some(path) = SSH_PROGRAM_OVERRIDE.get() {
        return path.clone().into_os_string();
    }
    "ssh".into()
}

/// Keep the forwarding connection alive only for this attempt. Refuse servers
/// which override the loopback bind (GatewayPorts=yes).
pub(crate) async fn reverse_tap(
    machine: &Machine,
    local: u16,
) -> anyhow::Result<(u16, tokio::process::Child)> {
    use tokio::io::AsyncReadExt;
    let port = rand::Rng::gen_range(&mut rand::thread_rng(), 30000..60000u16);
    let probe=format!("test \"$(ss -Hlnpt 'sport = :{port}' | awk '{{print $4}}')\" = 127.0.0.1:{port} && printf ready && cat >/dev/null");
    let mut child = tokio::process::Command::new(ssh_program())
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ControlMaster=no",
            "-S",
            "none",
            "-R",
        ])
        .arg(format!("127.0.0.1:{port}:127.0.0.1:{local}"))
        .arg("-p")
        .arg(machine.ssh_port.to_string())
        .arg(machine.ssh_destination())
        .arg(probe)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut buf = [0; 5];
    tokio::time::timeout(
        Duration::from_secs(8),
        child.stdout.as_mut().context("ssh")?.read_exact(&mut buf),
    )
    .await??;
    anyhow::ensure!(&buf == b"ready", "tap forward unavailable");
    Ok((port, child))
}

/// Non-interactive ssh invocation of `remote_command` with keep-alives.
pub fn ssh_command(machine: &Machine, remote_command: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(ssh_program());
    for option in [
        "BatchMode=yes",
        "ConnectTimeout=5",
        if std::env::var_os("TSV_STRICT_SSH").is_some() {
            "StrictHostKeyChecking=yes"
        } else {
            "StrictHostKeyChecking=accept-new"
        },
        "ServerAliveInterval=5",
        "ServerAliveCountMax=3",
    ] {
        command.arg("-o").arg(option);
    }
    command
        .arg("-p")
        .arg(machine.ssh_port.to_string())
        .arg(machine.ssh_destination())
        .arg(remote_command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// SSH command which reads the remote shell script from stdin. Keeping the
/// script out of argv is important because rendered scripts can contain API
/// tokens; process command lines are not secret storage.
pub fn ssh_script_command(machine: &Machine) -> tokio::process::Command {
    ssh_command(machine, "/usr/bin/env -i /bin/bash -s")
}

/// Build a remote shell script executing `binary` in `workdir` under a clean,
/// explicitly supplied environment.
///
/// The CLI runs in its own session (`setsid -w`, which still reports the exit
/// status) under `timeout -k`, and the intermediate shell records its pid —
/// which is the process-group id of everything the CLI spawns — in
/// `pgid_file`, so a second connection can kill the whole group on
/// cancellation even after the first ssh connection is gone.
pub fn remote_exec_script(
    binary_path: &str,
    argv: &[String],
    environment: &std::collections::BTreeMap<String, String>,
    workdir: &str,
    timeout_secs: u64,
    pgid_file: &str,
) -> String {
    let mut script = String::new();
    // `export` is a shell builtin, unlike `env KEY=value`, so secrets do not
    // become visible as argv of an intermediate process on the remote machine.
    for (key, value) in environment {
        script.push_str("export ");
        script.push_str(key);
        script.push('=');
        script.push_str(&shell_quote(value));
        script.push('\n');
    }
    script.push_str("cd ");
    script.push_str(&shell_quote(workdir));
    script.push_str(" || exit 125\n");
    script.push_str("exec setsid -w /bin/sh -c ");
    script.push_str(&shell_quote(r#"printf '%s\n' "$$" > "$0" && exec "$@""#));
    script.push(' ');
    script.push_str(&shell_quote(pgid_file));
    script.push_str(&format!(
        " timeout -k {REMOTE_KILL_GRACE_SECS} {}s ",
        timeout_secs.max(1)
    ));
    script.push_str(&shell_quote(binary_path));
    for arg in argv {
        script.push(' ');
        script.push_str(&shell_quote(arg));
    }
    script.push('\n');
    script
}

/// Remote script terminating the process group recorded in `pgid_file`:
/// SIGTERM, a bounded grace period, then SIGKILL. Missing or malformed pid
/// files cannot confirm termination and are reported to the caller.
pub fn remote_kill_script(pgid_file: &str) -> String {
    format!(
        r#"pid=$(cat {file} 2>/dev/null) || exit 2
case "$pid" in ''|*[!0-9]*) exit 2;; esac
[ "$pid" -gt 1 ] || exit 2
kill -TERM -- "-$pid" 2>/dev/null || exit 0
i=0
while [ "$i" -lt {grace} ]; do
  kill -0 -- "-$pid" 2>/dev/null || exit 0
  sleep 1
  i=$((i + 1))
done
kill -KILL -- "-$pid" 2>/dev/null
sleep 1
kill -0 -- "-$pid" 2>/dev/null && exit 3
exit 0
"#,
        file = shell_quote(pgid_file),
        grace = REMOTE_KILL_GRACE_SECS,
    )
}

/// Run a helper script with the default [`SSH_HELPER_TIMEOUT`] and no
/// cancellation.
pub async fn run_ssh_script(
    machine: &Machine,
    script: &str,
) -> anyhow::Result<std::process::Output> {
    run_ssh_script_with(machine, script, SSH_HELPER_TIMEOUT, None).await
}

/// Run a script over ssh with an overall timeout and optional cancellation.
/// The ssh child is killed when the timeout or cancellation fires.
pub async fn run_ssh_script_with(
    machine: &Machine,
    script: &str,
    timeout: Duration,
    cancel: Option<watch::Receiver<bool>>,
) -> anyhow::Result<std::process::Output> {
    use tokio::io::AsyncWriteExt;
    let mut child = ssh_script_command(machine)
        .spawn()
        .map_err(|error| RemoteUnavailable::new(machine, format!("spawn ssh: {error}")))?;
    let mut stdin = child.stdin.take().context("ssh stdin")?;
    let script = format!("export PATH=/usr/local/bin:/usr/bin:/bin\n{script}");
    let work = async move {
        stdin.write_all(script.as_bytes()).await?;
        drop(stdin);
        child.wait_with_output().await
    };
    let cancelled = async move {
        match cancel {
            Some(mut receiver) => {
                crate::runner::executor::cancellation_signalled(&mut receiver).await
            }
            None => std::future::pending().await,
        }
    };
    let output = tokio::select! {
        result = tokio::time::timeout(timeout, work) => match result {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return Err(RemoteUnavailable::new(machine, format!("ssh i/o: {error}")).into())
            }
            Err(_) => {
                return Err(RemoteUnavailable::new(
                    machine,
                    format!("ssh command timed out after {} seconds", timeout.as_secs()),
                )
                .into())
            }
        },
        _ = cancelled => return Err(SshCancelled.into()),
    };
    if output.status.code() == Some(SSH_TRANSPORT_EXIT) {
        return Err(RemoteUnavailable::new(
            machine,
            format!(
                "ssh exited with status 255: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        )
        .into());
    }
    Ok(output)
}

/// Run a helper script and require a zero exit status.
pub async fn run_remote_checked(
    machine: &Machine,
    script: &str,
    cancel: Option<watch::Receiver<bool>>,
) -> anyhow::Result<()> {
    let output = run_ssh_script_with(machine, script, SSH_HELPER_TIMEOUT, cancel).await?;
    anyhow::ensure!(
        output.status.success(),
        "remote command on {} failed ({}): {}",
        machine.ip,
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Best-effort kill of the remote process group recorded in `pgid_file`.
pub async fn kill_remote_process_group(machine: &Machine, pgid_file: &str) -> anyhow::Result<()> {
    let output = run_ssh_script_with(
        machine,
        &remote_kill_script(pgid_file),
        SSH_KILL_TIMEOUT,
        None,
    )
    .await?;
    anyhow::ensure!(
        output.status.success(),
        "remote kill on {} exited with {}",
        machine.ip,
        output.status
    );
    Ok(())
}

/// Best-effort removal of a remote directory tree.
pub async fn remove_remote_dir(machine: &Machine, path: &str) -> anyhow::Result<()> {
    run_remote_checked(machine, &format!("rm -rf -- {}\n", shell_quote(path)), None).await
}

/// Run a remote binary's version command and hash it. Two short SSH round
/// trips are intentional: each has an independent timeout and neither prompts.
pub async fn detect_remote_version(
    machine: &Machine,
    binary_path: &str,
    version_args: &[String],
) -> anyhow::Result<crate::runner::version::DetectedVersion> {
    use crate::runner::version::VERSION_COMMAND_TIMEOUT;

    let mut version_script = shell_quote(binary_path);
    for arg in version_args {
        version_script.push(' ');
        version_script.push_str(&shell_quote(arg));
    }
    let output = run_ssh_script_with(machine, &version_script, VERSION_COMMAND_TIMEOUT, None)
        .await
        .with_context(|| format!("run remote version command on {}", machine.ip))?;
    if !output.status.success() {
        anyhow::bail!(
            "remote version command on {} exited with {}: {}",
            machine.ip,
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = crate::runner::version::parse_version(&stdout)
        .with_context(|| format!("no x.y.z version found for {binary_path} on {}", machine.ip))?;

    let hash_script = format!(
        "sha256sum {} | awk '{{print $1}}'",
        shell_quote(binary_path)
    );
    let output = run_ssh_script_with(machine, &hash_script, VERSION_COMMAND_TIMEOUT, None)
        .await
        .with_context(|| format!("run remote sha256 command on {}", machine.ip))?;
    if !output.status.success() {
        anyhow::bail!(
            "remote sha256 command on {} exited with {}",
            machine.ip,
            output.status
        );
    }
    let binary_sha256 = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if binary_sha256.len() != 64 {
        anyhow::bail!(
            "remote sha256 for {binary_path} on {} was invalid",
            machine.ip
        );
    }
    Ok(crate::runner::version::DetectedVersion {
        version,
        binary_sha256,
    })
}

/// Test-only fake `ssh`: it ignores the options, runs the remote command
/// locally (stdin passes through), and simulates an unreachable host (exit
/// 255) when the destination contains `unreachable`.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    pub fn install_fake_ssh() -> PathBuf {
        super::SSH_PROGRAM_OVERRIDE
            .get_or_init(|| {
                use std::os::unix::fs::PermissionsExt;
                let dir = std::env::temp_dir()
                    .join(format!("tsv-fake-ssh-{}", std::process::id()));
                std::fs::create_dir_all(&dir).unwrap();
                let path = dir.join("ssh");
                let script = r#"#!/bin/sh
prev=""
cur=""
for arg in "$@"; do
  prev="$cur"
  cur="$arg"
done
case "$prev" in
  *forward.invalid*) case "$*" in
    *ExitOnForwardFailure=yes*"127.0.0.1:"*":127.0.0.1:12345"*) printf ready; exec cat >/dev/null ;;
    *) exit 1 ;;
  esac ;;
  *unreachable*) echo "ssh: connect to host unreachable port 22: Connection refused" >&2; exit 255 ;;
esac
exec /bin/sh -c "$cur"
"#;
                let tmp = dir.join("ssh.tmp");
                std::fs::write(&tmp, script).unwrap();
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
                std::fs::rename(&tmp, &path).unwrap();
                path
            })
            .clone()
    }

    pub fn machine(ip: &str) -> crate::models::Machine {
        crate::models::Machine {
            id: 1,
            ip: ip.to_string(),
            ssh_user: "root".to_string(),
            ssh_port: 22,
            status: String::new(),
            scan_json: String::new(),
            last_scan_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reverse_forward_requires_confirmed_loopback_binding() {
        test_support::install_fake_ssh();
        let (port, mut ssh) = reverse_tap(&test_support::machine("forward.invalid"), 12345)
            .await
            .unwrap();
        assert!((30000..60000).contains(&port));
        ssh.kill().await.unwrap();
        assert!(
            reverse_tap(&test_support::machine("unreachable.invalid"), 12345)
                .await
                .is_err()
        );
    }

    #[test]
    fn quotes_shell_words() {
        assert_eq!(shell_quote("a'b c"), "'a'\\''b c'");
    }

    #[test]
    fn builds_remote_exec_script() {
        let env = std::collections::BTreeMap::from([("HOME".to_string(), "/tmp/h".to_string())]);
        let script = remote_exec_script(
            "/bin/echo",
            &["hello world".to_string()],
            &env,
            "/tmp/w",
            9,
            "/tmp/root/.tsv-pgid",
        );
        assert!(script.contains("cd '/tmp/w' || exit 125"));
        assert!(script.contains("export HOME='/tmp/h'"));
        assert!(script.contains("exec setsid -w /bin/sh -c"));
        assert!(script.contains("'/tmp/root/.tsv-pgid' timeout -k 5 9s '/bin/echo' 'hello world'"));
    }

    #[tokio::test]
    async fn ssh_options_include_keepalives_and_exit_255_is_remote_unavailable() {
        let command = ssh_script_command(&test_support::machine("10.0.0.1"));
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|arg| arg == "ServerAliveInterval=5"));
        assert!(args.iter().any(|arg| arg == "ServerAliveCountMax=3"));

        test_support::install_fake_ssh();
        let error = run_ssh_script(&test_support::machine("unreachable.invalid"), "true\n")
            .await
            .unwrap_err();
        assert!(is_remote_unavailable(&error), "{error:#}");
        let output = run_ssh_script(&test_support::machine("127.0.0.1"), "echo hi\n")
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi");
    }

    #[tokio::test]
    async fn helper_timeout_and_cancellation_are_bounded() {
        test_support::install_fake_ssh();
        let machine = test_support::machine("127.0.0.1");
        let started = std::time::Instant::now();
        let error = run_ssh_script_with(&machine, "sleep 30\n", Duration::from_millis(300), None)
            .await
            .unwrap_err();
        assert!(is_remote_unavailable(&error));
        assert!(started.elapsed() < Duration::from_secs(5));

        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            run_ssh_script_with(&machine, "sleep 30\n", Duration::from_secs(60), Some(rx)).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        tx.send(true).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.is::<SshCancelled>());
    }
}
