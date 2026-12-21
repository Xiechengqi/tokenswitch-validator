//! Embed build provenance into the binary: git commit (when built inside a
//! checkout) and the build timestamp. Both surface in the admin version
//! panel so an operator can tell exactly what is running — essential when
//! the service can upgrade itself.
//!
use std::process::Command;

fn main() {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    println!("cargo:rerun-if-env-changed=TSV_BUILD_COMMIT");
    let commit = std::env::var("TSV_BUILD_COMMIT")
        .ok()
        .filter(|s| s.len() >= 12 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .or_else(|| git(&["rev-parse", "HEAD"]))
        .map(|s| s.chars().take(12).collect::<String>())
        .unwrap_or_else(|| "unknown".into());
    for name in ["HEAD", "packed-refs"]
        .into_iter()
        .chain(git(&["symbolic-ref", "-q", "HEAD"]).as_deref())
    {
        if let Some(path) = git(&["rev-parse", "--git-path", name]) {
            let path = std::path::Path::new(&path);
            if let Some(watch) = path.ancestors().find(|p| p.exists()) {
                println!("cargo:rerun-if-changed={}", watch.display());
            }
        }
    }
    println!("cargo:rustc-env=TSV_GIT_COMMIT={commit}");

    // Seconds-precision UTC is enough for provenance; reproducible-builder
    // friendly because it only ever goes into the version panel.
    let build_time = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=TSV_BUILD_TIME={build_time}");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=templates");
}
