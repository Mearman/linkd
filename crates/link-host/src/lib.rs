//! The real host: files and commands through the standard library.
//!
//! This is the only implementation of [`System`] that touches a machine. Backends and the tools
//! built on them are tested with fakes; this crate is exercised only against a temporary
//! directory and commands that change nothing.

use link_core::system::System;
use std::fs;
use std::path::Path;
use std::process::Command;

/// The machine the process runs on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Host;

impl System for Host {
    fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
        if let Some(parent) = Path::new(path).parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        fs::write(path, contents).map_err(|e| format!("{path}: {e}"))
    }

    fn run(&mut self, argv: &[&str]) -> Result<String, String> {
        let (program, args) = argv.split_first().ok_or("empty command")?;
        let output = Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("{program}: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(format!(
                "{} failed ({}): {}",
                argv.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_reads_as_none_and_a_written_file_reads_back() {
        let dir = std::env::temp_dir().join(format!("link-host-test-{}", std::process::id()));
        let path = dir.join("nested/file").to_string_lossy().into_owned();
        let mut host = Host;
        assert_eq!(host.read(&path), None);
        host.write(&path, "hello").unwrap();
        assert_eq!(host.read(&path), Some("hello".into()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_successful_command_returns_its_output_and_a_failing_one_an_error_naming_it() {
        let mut host = Host;
        assert_eq!(host.run(&["echo", "hi"]).unwrap(), "hi\n");
        let error = host.run(&["false"]).unwrap_err();
        assert!(error.starts_with("false failed"), "{error}");
        assert!(host.run(&["definitely-not-a-program-linkd"]).is_err());
        assert!(host.run(&[]).is_err());
    }
}
