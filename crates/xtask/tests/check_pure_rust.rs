//! `xtask check-pure-rust` as CI runs it: the built binary, in a repository, judged by its exit
//! status. The policy has unit tests of its own; these fail if the command stops applying it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A throwaway repository, removed when dropped.
struct Repository(PathBuf);

impl Repository {
    fn tracking(name: &str, files: &[&str]) -> Self {
        let root = std::env::temp_dir().join(format!("xtask-guard-{name}-{}", std::process::id()));
        let repository = Self(root);
        fs::create_dir_all(&repository.0).unwrap();
        for file in files {
            let path = repository.0.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        repository.git(&["init", "-q"]);
        repository.git(&[&["add", "--"], files].concat());
        repository
    }

    fn git(&self, args: &[&str]) {
        let output = isolated("git", &self.0).args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn check(&self) -> Output {
        isolated(env!("CARGO_BIN_EXE_xtask"), &self.0)
            .arg("check-pure-rust")
            .output()
            .unwrap()
    }
}

impl Drop for Repository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A command run in `directory` that a caller's own git variables cannot redirect elsewhere.
fn isolated(program: &str, directory: &Path) -> Command {
    let mut command = Command::new(program);
    command.current_dir(directory);
    for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(variable);
    }
    command
}

const ADMITTED: [&str; 3] = ["Cargo.toml", "src/lib.rs", "docs/guide.md"];

#[test]
fn a_repository_of_admitted_files_passes() {
    let output = Repository::tracking("admitted", &ADMITTED).check();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn a_tracked_file_the_policy_refuses_fails_the_command_and_is_named() {
    // One file of a forbidden language and one of a kind nobody admitted.
    for (name, refused) in [("shell", "scripts/build.sh"), ("unknown", "tools/data.bin")] {
        let files = [&ADMITTED[..], &[refused]].concat();
        let output = Repository::tracking(name, &files).check();
        assert!(!output.status.success(), "{refused} was let through");
        let report = String::from_utf8_lossy(&output.stderr);
        assert!(report.contains(refused), "{report}");
    }
}

#[test]
fn a_directory_that_is_not_a_repository_fails_instead_of_reading_as_clean() {
    let directory = std::env::temp_dir().join(format!("xtask-guard-none-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let output = isolated(env!("CARGO_BIN_EXE_xtask"), &directory)
        .arg("check-pure-rust")
        // A repository above the temporary directory must not be found instead.
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .output()
        .unwrap();
    fs::remove_dir_all(&directory).unwrap();
    assert!(!output.status.success(), "{output:?}");
}
