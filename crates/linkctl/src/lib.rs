//! The `linkctl` command line: inspect, propose, apply and revert link configuration.
//!
//! The commands are generic over a [`Backend`] and a [`System`], so they are tested with fakes.
//! Nothing changes the host unless `configure` is given `--apply` or the command is `revert`.

use link_core::journal;
use link_core::reconcile::{Backend, reconcile};
use link_core::system::System;
use link_core::{Action, Diagnosis, Inventory, plan};
use std::fmt::Write as _;

const USAGE: &str = "usage: linkctl <status|diagnose|configure [--apply]|revert>";

fn describe(inventory: &Inventory) -> String {
    let mut out = String::new();
    for i in &inventory.interfaces {
        let address = i.address.map_or("no address".to_owned(), |(a, _)| {
            format!("{}/{}", a.ip, a.prefix)
        });
        let speed = i
            .speed_mbps
            .map_or("speed unknown".to_owned(), |s| format!("{s} Mbit/s"));
        let carrier = if i.carrier { "peer present" } else { "no peer" };
        let _ = writeln!(
            out,
            "{}: {:?}, {carrier}, {address}, {speed}",
            i.name, i.medium
        );
    }
    for device in &inventory.blocked_accessories {
        let _ = writeln!(out, "blocked accessory: {device}");
    }
    if out.is_empty() {
        out.push_str("no direct links found\n");
    }
    out
}

fn diagnosis_text(d: &Diagnosis) -> String {
    match d {
        Diagnosis::NoPeer { interface } => format!("{interface}: no peer on the cable"),
        Diagnosis::UsbDegraded {
            interface,
            speed_mbps,
        } => format!(
            "{interface}: trained at {speed_mbps} Mbit/s, so only the USB 2 pair is in use; turn the plug over"
        ),
        Diagnosis::AccessoryBlocked { device } => format!(
            "{device}: blocked; approve it in the accessory prompt or in Privacy and Security"
        ),
    }
}

fn action_text(a: &Action) -> String {
    format!("{a:?}")
}

/// Runs one command and returns what to print, or an error message and so a failing exit status.
pub fn run(
    args: &[String],
    backend: &mut impl Backend,
    system: &mut impl System,
    journal_path: &str,
) -> Result<String, String> {
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["status"] => Ok(describe(&backend.inventory().map_err(|e| e.0)?)),
        ["diagnose"] => {
            let plan = plan(&backend.inventory().map_err(|e| e.0)?);
            let mut out = String::new();
            for d in &plan.diagnoses {
                let _ = writeln!(out, "{}", diagnosis_text(d));
            }
            for a in &plan.actions {
                let _ = writeln!(out, "would apply: {}", action_text(a));
            }
            if out.is_empty() {
                out.push_str("nothing to report\n");
            }
            Ok(out)
        }
        ["configure"] => {
            let plan = plan(&backend.inventory().map_err(|e| e.0)?);
            let mut out = String::from("proposed only; rerun with --apply to make these changes\n");
            for a in &plan.actions {
                let _ = writeln!(out, "would apply: {}", action_text(a));
            }
            Ok(out)
        }
        ["configure", "--apply"] => {
            let outcome = reconcile(backend).map_err(|e| e.0)?;
            let mut out = format!("applied {} change(s)\n", outcome.applied.len());
            for d in &outcome.diagnoses {
                let _ = writeln!(out, "{}", diagnosis_text(d));
            }
            Ok(out)
        }
        ["revert"] => {
            let reverted = journal::revert(system, journal_path)?;
            Ok(format!("reverted {reverted} change(s)\n"))
        }
        _ => Err(USAGE.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::reconcile::{BackendError, Undo};
    use link_core::{Address, AddressSource, Interface, Medium};
    use std::collections::BTreeMap;
    use std::net::Ipv4Addr;

    struct Fake {
        inventory: Inventory,
        applied: usize,
    }

    impl Backend for Fake {
        fn inventory(&mut self) -> Result<Inventory, BackendError> {
            Ok(self.inventory.clone())
        }
        fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
            self.applied += 1;
            Ok(Undo {
                action: action.clone(),
                steps: Vec::new(),
            })
        }
    }

    #[derive(Default)]
    struct Sys {
        files: BTreeMap<String, String>,
        ran: Vec<String>,
    }

    impl System for Sys {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
            self.files.insert(path.into(), contents.into());
            Ok(())
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            self.ran.push(argv.join(" "));
            Ok(String::new())
        }
    }

    fn unaddressed() -> Fake {
        Fake {
            inventory: Inventory {
                interfaces: vec![Interface {
                    name: "bridge0".into(),
                    medium: Some(Medium::Thunderbolt),
                    carrier: true,
                    address: None,
                    default_route: false,
                    speed_mbps: Some(40_000),
                    manager_owned: false,
                }],
                ..Inventory::default()
            },
            applied: 0,
        }
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn status_and_diagnose_change_nothing() {
        let mut backend = unaddressed();
        let mut sys = Sys::default();
        let status = run(&args(&["status"]), &mut backend, &mut sys, "/j").unwrap();
        assert!(status.contains("bridge0") && status.contains("40000 Mbit/s"));
        let diagnose = run(&args(&["diagnose"]), &mut backend, &mut sys, "/j").unwrap();
        assert!(diagnose.contains("would apply: AssignLinkLocal"));
        assert_eq!(backend.applied, 0);
    }

    #[test]
    fn configure_only_proposes_until_apply_is_given() {
        let mut backend = unaddressed();
        let mut sys = Sys::default();
        let proposed = run(&args(&["configure"]), &mut backend, &mut sys, "/j").unwrap();
        assert!(proposed.contains("proposed only"));
        assert_eq!(backend.applied, 0);
        let applied = run(
            &args(&["configure", "--apply"]),
            &mut backend,
            &mut sys,
            "/j",
        )
        .unwrap();
        assert!(applied.contains("applied 1 change(s)"));
        assert_eq!(backend.applied, 1);
    }

    #[test]
    fn revert_runs_the_journal_and_an_empty_journal_reverts_nothing() {
        let mut backend = unaddressed();
        let mut sys = Sys::default();
        let undo = Undo {
            action: Action::AssignLinkLocal {
                interface: "bridge0".into(),
            },
            steps: vec![journal::command(&["ip", "addr", "del", "x"])],
        };
        journal::append(&mut sys, "/j", &undo).unwrap();
        assert_eq!(
            run(&args(&["revert"]), &mut backend, &mut sys, "/j").unwrap(),
            "reverted 1 change(s)\n"
        );
        assert_eq!(sys.ran, ["ip addr del x"]);
        assert_eq!(
            run(&args(&["revert"]), &mut backend, &mut sys, "/j").unwrap(),
            "reverted 0 change(s)\n"
        );
    }

    #[test]
    fn unknown_commands_are_a_usage_error() {
        let mut backend = unaddressed();
        let mut sys = Sys::default();
        assert!(run(&args(&["frobnicate"]), &mut backend, &mut sys, "/j").is_err());
        assert!(run(&[], &mut backend, &mut sys, "/j").is_err());
    }

    #[test]
    fn a_blocked_accessory_and_a_degraded_usb_link_are_explained() {
        let mut backend = unaddressed();
        backend.inventory.blocked_accessories = vec!["Mac".into()];
        backend.inventory.interfaces[0].medium = Some(Medium::UsbNcm);
        backend.inventory.interfaces[0].speed_mbps = Some(480);
        backend.inventory.interfaces[0].address = Some((
            Address {
                ip: Ipv4Addr::new(169, 254, 1, 1),
                prefix: 16,
            },
            AddressSource::Automatic,
        ));
        let mut sys = Sys::default();
        let out = run(&args(&["diagnose"]), &mut backend, &mut sys, "/j").unwrap();
        assert!(out.contains("turn the plug over") && out.contains("approve it"));
    }
}
