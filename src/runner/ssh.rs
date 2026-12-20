//! Small SSH command construction helpers shared by scanning, version
//! detection and remote scenario execution.

use crate::models::Machine;
use std::process::Stdio;

/// POSIX shell single-quote one word. Inputs are never concatenated unquoted.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Build a remote shell script executing `binary` in `workdir` under a clean,
/// explicitly supplied environment.
pub fn remote_exec_script(
    binary_path: &str,
    argv: &[String],
    environment: &std::collections::BTreeMap<String, String>,
    workdir: &str,
    timeout_secs: u64,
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
    script.push_str(" && exec timeout ");
    script.push_str(&timeout_secs.max(1).to_string());
    script.push_str("s ");
    script.push_str(&shell_quote(binary_path));
    for arg in argv {
        script.push(' ');
        script.push_str(&shell_quote(arg));
    }
    script.push('\n');
    script
}

/// SSH command which reads the remote shell script from stdin. Keeping the
/// script out of argv is important because rendered scripts can contain API
/// tokens; process command lines are not secret storage.
pub fn ssh_script_command(machine: &Machine) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("ssh");
    command
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ConnectTimeout=5")
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-p")
        .arg(machine.ssh_port.to_string())
        .arg(machine.ssh_destination())
        .arg("/usr/bin/env -i /bin/bash -s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

pub async fn run_ssh_script(
    machine: &Machine,
    script: &str,
) -> anyhow::Result<std::process::Output> {
    use anyhow::Context;
    use tokio::io::AsyncWriteExt;
    let mut child = ssh_script_command(machine).spawn().context("spawn ssh")?;
    let script = format!("export PATH=/usr/local/bin:/usr/bin:/bin\n{script}");
    child
        .stdin
        .as_mut()
        .context("ssh stdin")?
        .write_all(script.as_bytes())
        .await
        .context("write ssh script")?;
    drop(child.stdin.take());
    child.wait_with_output().await.context("wait for ssh")
}

/// Run a remote binary's version command and hash it. Two short SSH round
/// trips are intentional: each has an independent timeout and neither prompts.
pub async fn detect_remote_version(
    machine: &crate::models::Machine,
    binary_path: &str,
    version_args: &[String],
) -> anyhow::Result<crate::runner::version::DetectedVersion> {
    use anyhow::Context;

    let mut version_script = shell_quote(binary_path);
    for arg in version_args {
        version_script.push(' ');
        version_script.push_str(&shell_quote(arg));
    }
    let output = match tokio::time::timeout(
        crate::runner::version::VERSION_COMMAND_TIMEOUT,
        run_ssh_script(machine, &version_script),
    )
    .await
    {
        Ok(output) => {
            output.with_context(|| format!("run remote version command on {}", machine.ip))?
        }
        Err(_) => anyhow::bail!(
            "remote version command on {} timed out after {} seconds",
            machine.ip,
            crate::runner::version::VERSION_COMMAND_TIMEOUT.as_secs()
        ),
    };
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
    let output = match tokio::time::timeout(
        crate::runner::version::VERSION_COMMAND_TIMEOUT,
        run_ssh_script(machine, &hash_script),
    )
    .await
    {
        Ok(output) => {
            output.with_context(|| format!("run remote sha256 command on {}", machine.ip))?
        }
        Err(_) => anyhow::bail!(
            "remote sha256 command on {} timed out after {} seconds",
            machine.ip,
            crate::runner::version::VERSION_COMMAND_TIMEOUT.as_secs()
        ),
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_shell_words() {
        assert_eq!(shell_quote("a'b c"), "'a'\\''b c'");
    }

    #[test]
    fn builds_remote_exec_script() {
        let env = std::collections::BTreeMap::from([("HOME".to_string(), "/tmp/h".to_string())]);
        let script =
            remote_exec_script("/bin/echo", &["hello world".to_string()], &env, "/tmp/w", 9);
        assert!(script.contains("cd '/tmp/w'"));
        assert!(script.contains("export HOME='/tmp/h'"));
        assert!(script.contains("timeout 9s '/bin/echo' 'hello world'"));
    }
}
