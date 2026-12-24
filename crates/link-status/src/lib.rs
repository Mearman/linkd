//! The status snapshot the daemon publishes for tools on the same host.
//!
//! The daemon runs with the privileges to configure interfaces, so a tool that runs as the
//! logged-in user (the macOS notifier, a status bar, a test) reads what the daemon found from one
//! file instead of repeating its privileged reads. The file is replaced whole, never edited in
//! place, so a reader sees either the previous snapshot or the next one.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// Where the daemon publishes its snapshot unless the configuration names another path. Readable
/// by every user, which the daemon's umask gives it, and in a directory only root can write.
#[cfg(target_os = "macos")]
pub const DEFAULT_PATH: &str = "/var/run/linkd-status.json";
#[cfg(target_os = "linux")]
pub const DEFAULT_PATH: &str = "/run/linkd-status.json";
#[cfg(windows)]
pub const DEFAULT_PATH: &str = "C:\\ProgramData\\linkd\\status.json";

/// One interface the daemon sees as a candidate direct link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceStatus {
    pub name: String,
    /// The medium the backend classified the interface as, such as `DirectEthernet`.
    pub medium: Option<String>,
    pub carrier: bool,
    /// The interface's IPv4 address with its prefix length, such as `192.0.2.1/24`.
    pub address: Option<String>,
    pub speed_mbps: Option<u32>,
}

/// One peer heard directly on one interface, with the daemon's current view of that link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeighbourStatus {
    pub interface: String,
    pub peer: String,
    pub up: bool,
    pub cost: u32,
}

/// Everything a reader on the host needs to know about what the daemon found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub machine: String,
    pub interfaces: Vec<InterfaceStatus>,
    pub neighbours: Vec<NeighbourStatus>,
    /// Findings the daemon could not fix, each as the operator-facing line the planner words.
    pub diagnoses: Vec<String>,
    /// Devices attached to the host but blocked, by the name the host gives them.
    pub blocked_accessories: Vec<String>,
    /// Interfaces the transport could not serve on its last attempt, with the reason.
    pub transport_failures: Vec<String>,
    /// Why the daemon's last round stopped before it had configured everything. It is tried again
    /// on the next one, so a failure that stays here is one that does not pass on its own.
    pub round_failure: Option<String>,
}

impl Status {
    pub fn to_json(&self) -> String {
        // Every field is a string, number, boolean, option or list of those, so serialising
        // cannot fail.
        serde_json::to_string_pretty(self).expect("a status is plain data") + "\n"
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| format!("status: {e}"))
    }
}

/// Replaces the file at `path` with `status` through a temporary file in the same directory and a
/// rename, creating the directory when needed.
pub fn publish(path: &str, status: &Status) -> Result<(), String> {
    let path = Path::new(path);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = Path::new(&temporary);
    fs::write(temporary, status.to_json()).map_err(|e| format!("{}: {e}", temporary.display()))?;
    fs::rename(temporary, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Status {
        Status {
            machine: "example-host".into(),
            interfaces: vec![InterfaceStatus {
                name: "en9".into(),
                medium: Some("DirectEthernet".into()),
                carrier: true,
                address: Some("192.0.2.1/24".into()),
                speed_mbps: None,
            }],
            neighbours: vec![NeighbourStatus {
                interface: "en9".into(),
                peer: "other".into(),
                up: true,
                cost: 10,
            }],
            diagnoses: vec!["en9: no peer on the cable".into()],
            blocked_accessories: vec!["Mac".into()],
            transport_failures: vec!["en8: not found".into()],
            round_failure: Some("ip failed".into()),
        }
    }

    #[test]
    fn a_status_survives_json() {
        let status = sample();
        assert_eq!(Status::from_json(&status.to_json()).unwrap(), status);
    }

    #[test]
    fn text_that_is_not_a_status_is_an_error() {
        assert!(Status::from_json("{}").is_err());
        assert!(Status::from_json("not json").is_err());
    }

    #[test]
    fn publishing_replaces_the_file_and_leaves_no_temporary_one() {
        let dir = std::env::temp_dir().join(format!("link-status-test-{}", std::process::id()));
        let path = dir
            .join("nested/status.json")
            .to_string_lossy()
            .into_owned();
        publish(&path, &Status::default()).unwrap();
        publish(&path, &sample()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(Status::from_json(&text).unwrap(), sample());
        assert!(!Path::new(&format!("{path}.tmp")).exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
