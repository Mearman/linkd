//! The `linkctl` command line: inspect, propose, apply and revert link configuration.
//!
//! The commands are generic over a [`Backend`] and a [`System`], so they are tested with fakes.
//! Nothing changes the host unless `configure` is given `--apply` or the command is `revert`.

use link_core::journal;
use link_core::reconcile::{Backend, Capture, reconcile};
use link_core::system::System;
use link_core::{Action, Diagnosis, Inventory, plan};
use std::fmt::Write as _;

const USAGE: &str =
    "usage: linkctl <status [--json]|diagnose|nccl|configure [--apply]|revert|capture <directory>>";

/// The links as JSON, for launchers and tools that read it instead of parsing text.
fn status_json(inventory: &Inventory) -> String {
    let interfaces: Vec<serde_json::Value> = inventory
        .interfaces
        .iter()
        .map(|i| {
            let rdma: Vec<serde_json::Value> = inventory
                .rdma
                .iter()
                .filter(|p| p.interface == i.name)
                .map(|p| {
                    serde_json::json!({
                        "device": p.device,
                        "port": p.port,
                        "state": p.state,
                        "ethernet": p.ethernet,
                        "rate_gbps": p.rate_gbps,
                    })
                })
                .collect();
            serde_json::json!({
                "name": i.name,
                "medium": i.medium.map(|m| format!("{m:?}")),
                "peer_present": i.carrier,
                "address": i.address.map(|(a, _)| format!("{}/{}", a.ip, a.prefix)),
                "speed_mbps": i.speed_mbps,
                "rdma": rdma,
            })
        })
        .collect();
    serde_json::json!({ "interfaces": interfaces, "blocked_accessories": inventory.blocked_accessories })
        .to_string()
}

/// NCCL settings for the active RDMA ports that have an address, in `nccl.conf` syntax. It names
/// the interfaces and devices to use and sets nothing else: choosing the rest is the launcher's.
fn nccl_config(inventory: &Inventory) -> String {
    let active: Vec<_> = inventory
        .rdma
        .iter()
        .filter(|p| p.state == "ACTIVE")
        .filter(|p| {
            inventory
                .interfaces
                .iter()
                .any(|i| i.name == p.interface && i.address.is_some())
        })
        .collect();
    if active.is_empty() {
        return String::new();
    }
    let interfaces: Vec<&str> = active.iter().map(|p| p.interface.as_str()).collect();
    let hcas: Vec<String> = active
        .iter()
        .map(|p| format!("{}:{}", p.device, p.port))
        .collect();
    format!(
        "NCCL_SOCKET_IFNAME=={}\nNCCL_IB_HCA=={}\n",
        interfaces.join(","),
        hcas.join(",")
    )
}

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
        Diagnosis::RdmaPortNotActive {
            device,
            interface,
            state,
        } => format!(
            "{interface}: RDMA device {device} is {state}, not ACTIVE; check the cable and the peer's port"
        ),
        Diagnosis::RdmaAddressMissing { device, interface } => format!(
            "{interface}: RDMA device {device} has no RoCE v2 entry for the interface address"
        ),
        Diagnosis::AccessoryBlocked { device } => format!(
            "{device}: blocked; approve it in the accessory prompt or in Privacy and Security"
        ),
    }
}

fn action_text(a: &Action) -> String {
    format!("{a:?}")
}

/// Stores every input the backend reads, one file each, in `directory`, so a synthetic fixture can
/// be replaced by what a real host printed. A command that fails or a file that is absent is stored
/// as that fact, because a capture records what the host did. Nothing on the host changes.
fn capture(
    backend: &mut impl Backend,
    system: &mut impl System,
    directory: &str,
) -> Result<String, String> {
    let captures = backend.captures().map_err(|e| e.0)?;
    let count = captures.len();
    for item in captures {
        let (name, text) = match item {
            Capture::Command { name, argv } => {
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                let text = system
                    .run(&argv)
                    .unwrap_or_else(|e| format!("error: {e}\n"));
                (name, text)
            }
            Capture::File { name, path } => {
                let text = system.read(&path).unwrap_or_else(|| "absent\n".to_owned());
                (name, text)
            }
        };
        system.write(&format!("{directory}/{name}"), &text)?;
    }
    let inventory = backend.inventory().map_err(|e| e.0)?;
    system.write(
        &format!("{directory}/linkctl-status.json"),
        &(status_json(&inventory) + "\n"),
    )?;
    let plan = plan(&inventory);
    let mut diagnosis = String::new();
    for d in &plan.diagnoses {
        let _ = writeln!(diagnosis, "{}", diagnosis_text(d));
    }
    system.write(&format!("{directory}/linkctl-diagnose"), &diagnosis)?;
    Ok(format!(
        "captured {count} inputs into {directory}; they hold addresses, so keep them private\n"
    ))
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
        ["status", "--json"] => Ok(status_json(&backend.inventory().map_err(|e| e.0)?) + "\n"),
        ["nccl"] => {
            let config = nccl_config(&backend.inventory().map_err(|e| e.0)?);
            if config.is_empty() {
                Err("no active RDMA port with an address".to_owned())
            } else {
                Ok(config)
            }
        }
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
        ["capture", directory] => capture(backend, system, directory),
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

    #[test]
    fn capture_stores_each_input_and_records_a_failing_command_as_a_fact() {
        struct Capturing(Fake);
        impl Backend for Capturing {
            fn inventory(&mut self) -> Result<Inventory, BackendError> {
                self.0.inventory()
            }
            fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
                self.0.apply(action)
            }
            fn captures(&mut self) -> Result<Vec<Capture>, BackendError> {
                Ok(vec![
                    Capture::command("worked", &["echo", "hi"]),
                    Capture::command("broke", &["fails"]),
                    Capture::file("present", "/etc/present"),
                    Capture::file("missing", "/etc/missing"),
                ])
            }
        }
        struct Reading(Sys);
        impl System for Reading {
            fn read(&self, path: &str) -> Option<String> {
                self.0.read(path)
            }
            fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
                self.0.write(path, contents)
            }
            fn run(&mut self, argv: &[&str]) -> Result<String, String> {
                match argv {
                    ["echo", text] => Ok(format!("{text}\n")),
                    _ => Err("no such command".into()),
                }
            }
        }
        let mut backend = Capturing(unaddressed());
        let mut sys = Reading(Sys::default());
        sys.0.files.insert("/etc/present".into(), "contents".into());
        let out = run(&args(&["capture", "out"]), &mut backend, &mut sys, "/j").unwrap();
        assert!(out.contains("captured 4 inputs into out"), "{out}");
        let files = &sys.0.files;
        assert_eq!(files["out/worked"], "hi\n");
        assert_eq!(files["out/broke"], "error: no such command\n");
        assert_eq!(files["out/present"], "contents");
        assert_eq!(files["out/missing"], "absent\n");
        assert!(files["out/linkctl-status.json"].contains("bridge0"));
        assert!(files["out/linkctl-diagnose"].is_empty());
        assert_eq!(backend.0.applied, 0, "a capture changes nothing");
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

    fn with_rdma(state: &str) -> Fake {
        let mut backend = unaddressed();
        backend.inventory.interfaces[0].name = "enp1s0f1np1".into();
        backend.inventory.interfaces[0].address = Some((
            Address {
                ip: Ipv4Addr::new(169, 254, 7, 7),
                prefix: 16,
            },
            AddressSource::Automatic,
        ));
        backend.inventory.rdma = vec![link_core::RdmaPort {
            device: "rocep1s0f1".into(),
            port: 1,
            interface: "enp1s0f1np1".into(),
            state: state.into(),
            ethernet: true,
            rate_gbps: Some(200),
            roce_v2_addresses: vec![Ipv4Addr::new(169, 254, 7, 7)],
        }];
        backend
    }

    #[test]
    fn json_status_lists_each_link_with_its_rdma_port() {
        let mut backend = with_rdma("ACTIVE");
        let out = run(
            &args(&["status", "--json"]),
            &mut backend,
            &mut Sys::default(),
            "/j",
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        let link = &value["interfaces"][0];
        assert_eq!(link["name"], "enp1s0f1np1");
        assert_eq!(link["address"], "169.254.7.7/16");
        assert_eq!(link["rdma"][0]["device"], "rocep1s0f1");
        assert_eq!(link["rdma"][0]["rate_gbps"], 200);
    }

    #[test]
    fn nccl_output_names_only_active_addressed_rdma_ports() {
        let out = run(
            &args(&["nccl"]),
            &mut with_rdma("ACTIVE"),
            &mut Sys::default(),
            "/j",
        )
        .unwrap();
        assert_eq!(
            out,
            "NCCL_SOCKET_IFNAME==enp1s0f1np1\nNCCL_IB_HCA==rocep1s0f1:1\n"
        );
        assert!(
            run(
                &args(&["nccl"]),
                &mut with_rdma("INIT"),
                &mut Sys::default(),
                "/j"
            )
            .is_err()
        );
        assert!(
            run(
                &args(&["nccl"]),
                &mut unaddressed(),
                &mut Sys::default(),
                "/j"
            )
            .is_err()
        );
    }
}
