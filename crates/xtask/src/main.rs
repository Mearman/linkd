//! Repository tooling: `cargo run -p xtask -- <command>`.
//!
//! `check-pure-rust` rejects every tracked file the allowlist does not admit.

mod pure_rust;

use std::path::Path;
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: xtask check-pure-rust";

/// Every tracked file of the repository at `root`, `/`-separated.
fn tracked_files(root: &Path) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["ls-files", "-z"])
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .collect())
}

fn check_pure_rust() -> Result<(), String> {
    let files = tracked_files(Path::new("."))?;
    let violations = pure_rust::violations(files.iter().map(String::as_str));
    if violations.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{}\n\nadmitted:\n{}",
        violations.join("\n"),
        pure_rust::describe_allowlist().join("\n")
    ))
}

fn run(args: &[String]) -> Result<(), String> {
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["check-pure-rust"] => check_pure_rust(),
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}
