//! Repository tooling: `cargo run -p xtask -- <command>`.
//!
//! `check-pure-rust` rejects every tracked file the allowlist does not admit. `next-version`,
//! `formula` and `scoop` are what the release workflow runs.

mod pure_rust;
mod release;

use std::path::Path;
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: xtask <check-pure-rust|next-version [repo-dir]|formula <tag> <owner/repo> <sums-dir>|scoop <tag> <owner/repo> <sums-dir>>";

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
        ["next-version"] => print_next_version(Path::new(".")),
        ["next-version", repo] => print_next_version(Path::new(repo)),
        ["formula", tag, repo, dir] => {
            let sums = release::formula_checksums(Path::new(dir), tag)?;
            print!("{}", release::render_formula(tag, repo, &sums)?);
            Ok(())
        }
        ["scoop", tag, repo, dir] => {
            let hash = release::scoop_checksum(Path::new(dir), tag)?;
            print!("{}", release::render_scoop(tag, repo, &hash));
            Ok(())
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// Prints the next release version, or nothing when no commit warrants a release.
fn print_next_version(repo: &Path) -> Result<(), String> {
    if let Some(version) = release::next_version(repo)? {
        println!("{version}");
    }
    Ok(())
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
