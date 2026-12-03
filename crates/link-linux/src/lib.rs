//! Linux backend: reads interfaces from `ip -j`, sysfs and `nmcli`, and applies planner actions
//! through `ip` and NetworkManager's drop-in directory.
//!
//! Every host interaction goes through [`System`], so the parsing and the apply logic are tested
//! against captured output without touching a machine.

use link_core::journal::{self, command};
use link_core::reconcile::{Backend, BackendError, Undo};
use link_core::system::System;
use link_core::{Action, Address, AddressSource, Interface, Inventory, Medium, RouteEntry};
use serde::Deserialize;
use std::net::Ipv4Addr;

/// Where applied changes are recorded, before they are made, so they can be reverted.
pub const JOURNAL_PATH: &str = "/var/lib/linkd/journal";

/// The prefix length of the link-local network (169.254.0.0/16).
const LINK_LOCAL_PREFIX: u8 = 16;

#[derive(Deserialize)]
struct IpAddrEntry {
    ifname: String,
    #[serde(default)]
    operstate: String,
    #[serde(default)]
    addr_info: Vec<IpAddrInfo>,
}

#[derive(Deserialize)]
struct IpAddrInfo {
    family: String,
    local: String,
    prefixlen: u8,
}

#[derive(Deserialize)]
struct IpRouteEntry {
    dev: Option<String>,
}

/// The kernel routing protocol number linkd tags its routes with, so it can list and remove its
/// own routes and never touch anyone else's.
pub const ROUTE_PROTOCOL: &str = "99";

#[derive(Deserialize)]
struct OwnedRoute {
    dst: String,
    gateway: String,
    dev: String,
}

/// Linux backend for one machine.
pub struct LinuxBackend<S: System> {
    system: S,
    machine: String,
}

impl<S: System> LinuxBackend<S> {
    pub fn new(system: S, machine: impl Into<String>) -> Self {
        Self {
            system,
            machine: machine.into(),
        }
    }

    fn medium(&self, interface: &str) -> Option<Medium> {
        let uevent = self
            .system
            .read(&format!("/sys/class/net/{interface}/device/uevent"))?;
        if uevent.lines().any(|l| l == "DRIVER=cdc_ncm") {
            Some(Medium::UsbNcm)
        } else if uevent.lines().any(|l| l.starts_with("DRIVER=thunderbolt")) {
            Some(Medium::Thunderbolt)
        } else {
            None
        }
    }

    fn speed_mbps(&self, interface: &str) -> Option<u32> {
        self.system
            .read(&format!("/sys/class/net/{interface}/speed"))?
            .trim()
            .parse()
            .ok()
    }

    /// Records the change before it is made, so a crash after the change can still be reverted.
    fn journal(&mut self, undo: &Undo) -> Result<(), BackendError> {
        journal::append(&mut self.system, JOURNAL_PATH, undo).map_err(BackendError)
    }
}

/// A link-local address for an interface, the same on every run and distinct per machine and
/// interface. The last two octets avoid 0 and 255 so the address is never a network or broadcast
/// address of a /24 view of the range.
pub fn link_local_address(machine: &str, interface: &str) -> Ipv4Addr {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in machine.bytes().chain([0xff]).chain(interface.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let hash = hash ^ (hash >> 32);
    let third = u8::try_from(hash % 254).expect("below 254") + 1;
    let fourth = u8::try_from((hash / 254) % 254).expect("below 254") + 1;
    Ipv4Addr::new(169, 254, third, fourth)
}

impl<S: System> Backend for LinuxBackend<S> {
    fn inventory(&mut self) -> Result<Inventory, BackendError> {
        let addrs: Vec<IpAddrEntry> = serde_json::from_str(
            &self
                .system
                .run(&["ip", "-j", "addr"])
                .map_err(BackendError)?,
        )
        .map_err(|e| BackendError(format!("ip -j addr: {e}")))?;
        let routes: Vec<IpRouteEntry> = serde_json::from_str(
            &self
                .system
                .run(&["ip", "-j", "route", "show", "default"])
                .map_err(BackendError)?,
        )
        .map_err(|e| BackendError(format!("ip -j route: {e}")))?;
        let nm = self
            .system
            .run(&["nmcli", "-t", "-f", "DEVICE,STATE", "device"])
            .map_err(BackendError)?;
        let managed = |name: &str| {
            nm.lines()
                .filter_map(|l| l.split_once(':'))
                .any(|(device, state)| device == name && !state.starts_with("unmanaged"))
        };
        let interfaces = addrs
            .into_iter()
            .map(|entry| {
                let address = entry
                    .addr_info
                    .iter()
                    .find(|a| a.family == "inet")
                    .and_then(|a| {
                        let ip = a.local.parse().ok()?;
                        let source = if ip_is_link_local(ip) {
                            AddressSource::Automatic
                        } else {
                            AddressSource::Manual
                        };
                        Some((
                            Address {
                                ip,
                                prefix: a.prefixlen,
                            },
                            source,
                        ))
                    });
                Interface {
                    medium: self.medium(&entry.ifname),
                    carrier: entry.operstate == "UP",
                    address,
                    default_route: routes
                        .iter()
                        .any(|r| r.dev.as_deref() == Some(&entry.ifname)),
                    speed_mbps: self.speed_mbps(&entry.ifname),
                    manager_owned: managed(&entry.ifname),
                    name: entry.ifname,
                }
            })
            .collect();
        let forwarding = self
            .system
            .run(&["sysctl", "-n", "net.ipv4.ip_forward"])
            .map_err(BackendError)?
            .trim()
            == "1";
        let owned: Vec<OwnedRoute> = serde_json::from_str(
            &self
                .system
                .run(&["ip", "-j", "route", "show", "proto", ROUTE_PROTOCOL])
                .map_err(BackendError)?,
        )
        .map_err(|e| BackendError(format!("ip -j route proto: {e}")))?;
        let routes = owned
            .into_iter()
            .filter_map(|r| {
                Some(RouteEntry {
                    destination: r.dst.trim_end_matches("/32").parse().ok()?,
                    via: r.gateway.parse().ok()?,
                    interface: r.dev,
                })
            })
            .collect();
        Ok(Inventory {
            interfaces,
            forwarding,
            routes,
            ..Inventory::default()
        })
    }

    fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
        match action {
            Action::AssignLinkLocal { interface } => {
                let cidr = format!(
                    "{}/{LINK_LOCAL_PREFIX}",
                    link_local_address(&self.machine, interface)
                );
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&["ip", "addr", "del", &cidr, "dev", interface])],
                };
                self.journal(&undo)?;
                self.system
                    .run(&["ip", "addr", "add", &cidr, "dev", interface])
                    .map_err(BackendError)?;
                Ok(undo)
            }
            Action::SetForwarding { enabled } => {
                let value = if *enabled { "1" } else { "0" };
                let prior = self
                    .system
                    .run(&["sysctl", "-n", "net.ipv4.ip_forward"])
                    .map_err(BackendError)?;
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&[
                        "sysctl",
                        "-w",
                        &format!("net.ipv4.ip_forward={}", prior.trim()),
                    ])],
                };
                self.journal(&undo)?;
                self.system
                    .run(&["sysctl", "-w", &format!("net.ipv4.ip_forward={value}")])
                    .map_err(BackendError)?;
                Ok(undo)
            }
            Action::AddRoute(route) => {
                let destination = format!("{}/32", route.destination);
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&[
                        "ip",
                        "route",
                        "del",
                        &destination,
                        "dev",
                        &route.interface,
                        "proto",
                        ROUTE_PROTOCOL,
                    ])],
                };
                self.journal(&undo)?;
                self.system
                    .run(&[
                        "ip",
                        "route",
                        "replace",
                        &destination,
                        "via",
                        &route.via.to_string(),
                        "dev",
                        &route.interface,
                        "proto",
                        ROUTE_PROTOCOL,
                    ])
                    .map_err(BackendError)?;
                Ok(undo)
            }
            Action::RemoveRoute(route) => {
                let destination = format!("{}/32", route.destination);
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&[
                        "ip",
                        "route",
                        "replace",
                        &destination,
                        "via",
                        &route.via.to_string(),
                        "dev",
                        &route.interface,
                        "proto",
                        ROUTE_PROTOCOL,
                    ])],
                };
                self.journal(&undo)?;
                self.system
                    .run(&[
                        "ip",
                        "route",
                        "del",
                        &destination,
                        "dev",
                        &route.interface,
                        "proto",
                        ROUTE_PROTOCOL,
                    ])
                    .map_err(BackendError)?;
                Ok(undo)
            }
            Action::MarkUnmanaged { interface } => {
                let path = format!("/etc/NetworkManager/conf.d/90-linkd-{interface}.conf");
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![
                        command(&["rm", "-f", &path]),
                        command(&["nmcli", "general", "reload", "conf"]),
                    ],
                };
                self.journal(&undo)?;
                self.system
                    .write(
                        &path,
                        &format!("[keyfile]\nunmanaged-devices=interface-name:{interface}\n"),
                    )
                    .map_err(BackendError)?;
                self.system
                    .run(&["nmcli", "general", "reload", "conf"])
                    .map_err(BackendError)?;
                Ok(undo)
            }
        }
    }
}

fn ip_is_link_local(ip: Ipv4Addr) -> bool {
    ip.is_link_local()
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::reconcile::reconcile;
    use link_core::{Diagnosis, plan};
    use std::collections::BTreeMap;

    /// Captured from a Spark with a Mac on the USB-C port (cdc_ncm) and an uplink on eth0.
    const IP_ADDR: &str = r#"[
      {"ifname":"lo","operstate":"UNKNOWN","addr_info":[{"family":"inet","local":"127.0.0.1","prefixlen":8}]},
      {"ifname":"eth0","operstate":"UP","addr_info":[{"family":"inet","local":"10.0.0.7","prefixlen":24}]},
      {"ifname":"enx0a1b2c3d4e5f","operstate":"UP","addr_info":[]}
    ]"#;
    const ROUTE: &str = r#"[{"dst":"default","dev":"eth0"}]"#;
    const NMCLI: &str = "eth0:connected\nenx0a1b2c3d4e5f:connected\nlo:unmanaged\n";

    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, String>,
        events: Vec<String>,
        ip_addr: String,
        nmcli: String,
        forwarding: String,
        owned_routes: String,
    }

    impl Fake {
        fn spark(speed: &str) -> Self {
            let mut f = Fake {
                ip_addr: IP_ADDR.into(),
                nmcli: NMCLI.into(),
                forwarding: "0\n".into(),
                owned_routes: "[]".into(),
                ..Fake::default()
            };
            f.files.insert(
                "/sys/class/net/enx0a1b2c3d4e5f/device/uevent".into(),
                "DRIVER=cdc_ncm\nPRODUCT=5ac/1905/100\n".into(),
            );
            f.files
                .insert("/sys/class/net/enx0a1b2c3d4e5f/speed".into(), speed.into());
            f
        }
    }

    impl System for Fake {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
            self.events.push(format!("write {path}"));
            self.files.insert(path.into(), contents.into());
            Ok(())
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            match argv {
                ["ip", "-j", "addr"] => Ok(self.ip_addr.clone()),
                ["ip", "-j", "route", "show", "default"] => Ok(ROUTE.into()),
                ["nmcli", "-t", "-f", "DEVICE,STATE", "device"] => Ok(self.nmcli.clone()),
                ["sysctl", "-n", "net.ipv4.ip_forward"] => Ok(self.forwarding.clone()),
                ["ip", "-j", "route", "show", "proto", "99"] => Ok(self.owned_routes.clone()),
                other => {
                    self.events.push(other.join(" "));
                    Ok(String::new())
                }
            }
        }
    }

    #[test]
    fn inventory_classifies_the_ncm_link_and_leaves_the_uplink_alone() {
        let mut backend = LinuxBackend::new(Fake::spark("10000\n"), "spark");
        let inventory = backend.inventory().unwrap();
        let by = |n: &str| inventory.interfaces.iter().find(|i| i.name == n).unwrap();
        assert_eq!(by("enx0a1b2c3d4e5f").medium, Some(Medium::UsbNcm));
        assert_eq!(by("enx0a1b2c3d4e5f").speed_mbps, Some(10_000));
        assert!(by("enx0a1b2c3d4e5f").manager_owned);
        assert_eq!(by("eth0").medium, None);
        assert!(by("eth0").default_route);
        assert!(!by("lo").manager_owned);
    }

    #[test]
    fn reconcile_journals_each_change_before_making_it() {
        let mut backend = LinuxBackend::new(Fake::spark("10000\n"), "spark");
        let outcome = reconcile(&mut backend).unwrap();
        assert_eq!(outcome.applied.len(), 2);
        let events = &backend.system.events;
        let journal = events.iter().position(|e| e.contains("journal")).unwrap();
        let add = events
            .iter()
            .position(|e| e.starts_with("ip addr add"))
            .unwrap();
        assert!(journal < add);
        assert!(backend.system.files[JOURNAL_PATH].contains("ip\u{1f}addr\u{1f}del\u{1f}169.254."));
        assert!(
            backend.system.files["/etc/NetworkManager/conf.d/90-linkd-enx0a1b2c3d4e5f.conf"]
                .contains("unmanaged-devices=interface-name:enx0a1b2c3d4e5f")
        );
    }

    #[test]
    fn a_configured_link_needs_nothing() {
        let mut fake = Fake::spark("10000\n");
        fake.ip_addr = IP_ADDR.replace(
            r#""ifname":"enx0a1b2c3d4e5f","operstate":"UP","addr_info":[]"#,
            r#""ifname":"enx0a1b2c3d4e5f","operstate":"UP","addr_info":[{"family":"inet","local":"169.254.3.9","prefixlen":16}]"#,
        );
        fake.nmcli = "eth0:connected\nenx0a1b2c3d4e5f:unmanaged\n".into();
        let mut backend = LinuxBackend::new(fake, "spark");
        assert!(reconcile(&mut backend).unwrap().applied.is_empty());
    }

    #[test]
    fn a_link_that_trained_only_usb2_is_diagnosed() {
        let mut backend = LinuxBackend::new(Fake::spark("480\n"), "spark");
        let inventory = backend.inventory().unwrap();
        assert!(
            plan(&inventory)
                .diagnoses
                .contains(&Diagnosis::UsbDegraded {
                    interface: "enx0a1b2c3d4e5f".into(),
                    speed_mbps: 480
                })
        );
    }

    #[test]
    fn link_local_address_is_stable_and_in_range() {
        let a = link_local_address("spark", "enx1");
        assert_eq!(a, link_local_address("spark", "enx1"));
        assert_ne!(a, link_local_address("m3", "enx1"));
        assert!(a.is_link_local());
        assert!(a.octets()[2] != 0 && a.octets()[3] != 0);
    }

    #[test]
    fn owned_routes_and_forwarding_are_read_and_a_relay_is_configured_through_the_journal() {
        use link_core::DesiredRouting;
        use link_core::reconcile::reconcile_routing;
        let mut fake = Fake::spark("10000\n");
        fake.owned_routes =
            r#"[{"dst":"169.254.9.9","gateway":"169.254.1.1","dev":"enx0a1b2c3d4e5f","protocol":"99"}]"#
                .into();
        let mut backend = LinuxBackend::new(fake, "spark");
        let inventory = backend.inventory().unwrap();
        assert_eq!(inventory.routes.len(), 1);
        assert!(!inventory.forwarding);
        let desired = DesiredRouting {
            forwarding: true,
            routes: vec![RouteEntry {
                destination: Ipv4Addr::new(169, 254, 9, 3),
                via: Ipv4Addr::new(169, 254, 1, 1),
                interface: "enx0a1b2c3d4e5f".into(),
            }],
        };
        let outcome = reconcile_routing(&mut backend, &desired).unwrap();
        let events = &backend.system.events;
        for expected in [
            "sysctl -w net.ipv4.ip_forward=1",
            "ip route replace 169.254.9.3/32 via 169.254.1.1 dev enx0a1b2c3d4e5f proto 99",
            "ip route del 169.254.9.9/32 dev enx0a1b2c3d4e5f proto 99",
        ] {
            assert!(events.iter().any(|e| e == expected), "missing {expected}");
        }
        assert!(outcome.applied.len() >= 3);
        assert!(backend.system.files[JOURNAL_PATH].contains("net.ipv4.ip_forward=0"));
    }
}
