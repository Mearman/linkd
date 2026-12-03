//! macOS backend: reads the Thunderbolt Bridge from `networksetup`, `ifconfig`, `route` and
//! `system_profiler`, and applies planner actions through `networksetup`.
//!
//! Every host interaction goes through [`System`], so parsing and apply logic are tested against
//! output captured from a real Mac without touching one.

use link_core::journal::{self, command};
use link_core::reconcile::{Backend, BackendError, Undo};
use link_core::system::System;
use link_core::{Action, Address, AddressSource, Interface, Inventory, Medium, RouteEntry};
use serde::Deserialize;
use std::net::Ipv4Addr;

/// Where applied changes are recorded, before they are made, so they can be reverted.
pub const JOURNAL_PATH: &str = "/var/db/linkd/journal";

/// The hardware port macOS gives the bridge that joins every Thunderbolt port.
const BRIDGE_PORT: &str = "Thunderbolt Bridge";

#[derive(Deserialize)]
struct Profile {
    #[serde(rename = "SPThunderboltDataType")]
    buses: Vec<Bus>,
}

#[derive(Deserialize)]
struct Bus {
    #[serde(rename = "receptacle_1_tag")]
    receptacle: Option<Receptacle>,
}

#[derive(Deserialize)]
struct Receptacle {
    current_speed_key: Option<String>,
    receptacle_status_key: Option<String>,
}

/// The first `inet` address and prefix length in `ifconfig` output.
fn ifconfig_address(text: &str) -> Option<Address> {
    let line = text.lines().find(|l| l.trim_start().starts_with("inet "))?;
    let mut words = line.split_whitespace().skip(1);
    let ip: Ipv4Addr = words.next()?.parse().ok()?;
    let mask = words
        .skip_while(|w| *w != "netmask")
        .nth(1)
        .and_then(|m| u32::from_str_radix(m.trim_start_matches("0x"), 16).ok())?;
    Some(Address {
        ip,
        prefix: u8::try_from(mask.count_ones()).expect("at most 32 bits"),
    })
}

/// Host routes linkd owns on macOS, read from `netstat -rn -f inet`: a route to a single IPv4
/// address through a link-local gateway. macOS routes carry no owner tag, and linkd only ever
/// installs routes of this shape, so this shape is what marks a route as its own.
fn owned_routes(netstat: &str) -> Vec<RouteEntry> {
    netstat
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let destination: Ipv4Addr = cols.next()?.trim_end_matches("/32").parse().ok()?;
            let via: Ipv4Addr = cols.next()?.parse().ok()?;
            let flags = cols.next()?;
            let interface = cols.next()?;
            (via.is_link_local() && flags.contains('H')).then(|| RouteEntry {
                destination,
                via,
                interface: interface.to_owned(),
            })
        })
        .collect()
}

/// The speed in Mbit/s of the fastest connected Thunderbolt receptacle, from `"40 Gb/s"` text.
fn connected_speed_mbps(profile: &Profile) -> Option<u32> {
    profile
        .buses
        .iter()
        .filter_map(|b| b.receptacle.as_ref())
        .filter(|r| r.receptacle_status_key.as_deref() == Some("receptacle_connected"))
        .filter_map(|r| {
            let gbps: u32 = r
                .current_speed_key
                .as_deref()?
                .trim_start_matches("Up to ")
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            Some(gbps * 1000)
        })
        .max()
}

/// macOS backend. Only the Thunderbolt Bridge is a direct link here.
pub struct MacBackend<S: System> {
    system: S,
}

impl<S: System> MacBackend<S> {
    pub fn new(system: S) -> Self {
        Self { system }
    }

    fn run(&mut self, argv: &[&str]) -> Result<String, BackendError> {
        self.system.run(argv).map_err(BackendError)
    }

    /// Records the change before it is made, so a crash after the change can still be reverted.
    fn journal(&mut self, undo: &Undo) -> Result<(), BackendError> {
        journal::append(&mut self.system, JOURNAL_PATH, undo).map_err(BackendError)
    }
}

impl<S: System> Backend for MacBackend<S> {
    fn inventory(&mut self) -> Result<Inventory, BackendError> {
        let ports = self.run(&["networksetup", "-listallhardwareports"])?;
        let bridge = ports
            .split("\n\n")
            .find(|block| block.contains(&format!("Hardware Port: {BRIDGE_PORT}")))
            .and_then(|block| {
                block
                    .lines()
                    .find_map(|l| l.strip_prefix("Device: "))
                    .map(str::to_owned)
            });
        let Some(bridge) = bridge else {
            return Ok(Inventory::default());
        };
        let route = self.run(&["route", "-n", "get", "default"])?;
        let default_interface = route
            .lines()
            .find_map(|l| l.trim().strip_prefix("interface: "))
            .map(str::to_owned);
        let ifconfig = self.run(&["ifconfig", &bridge])?;
        let info = self.run(&["networksetup", "-getinfo", BRIDGE_PORT])?;
        let profile: Profile = serde_json::from_str(&self.run(&[
            "system_profiler",
            "SPThunderboltDataType",
            "-json",
        ])?)
        .map_err(|e| BackendError(format!("system_profiler: {e}")))?;
        let manual = info.starts_with("Manual Configuration");
        let forwarding = self
            .run(&["sysctl", "-n", "net.inet.ip.forwarding"])?
            .trim()
            == "1";
        let routes = owned_routes(&self.run(&["netstat", "-rn", "-f", "inet"])?);
        Ok(Inventory {
            forwarding,
            routes,
            interfaces: vec![Interface {
                carrier: ifconfig.lines().any(|l| l.trim() == "status: active"),
                address: ifconfig_address(&ifconfig).map(|a| {
                    (
                        a,
                        if manual {
                            AddressSource::Manual
                        } else {
                            AddressSource::Automatic
                        },
                    )
                }),
                default_route: default_interface.as_deref() == Some(bridge.as_str()),
                speed_mbps: connected_speed_mbps(&profile),
                medium: Some(Medium::Thunderbolt),
                manager_owned: false,
                name: bridge,
            }],
            ..Inventory::default()
        })
    }

    fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
        match action {
            Action::AssignLinkLocal { interface } => {
                if interface != "bridge0" {
                    return Err(BackendError(format!(
                        "{interface} is not the Thunderbolt Bridge, the only link this backend configures"
                    )));
                }
                let info = self.run(&["networksetup", "-getinfo", BRIDGE_PORT])?;
                let steps = match info.lines().next() {
                    Some("DHCP Configuration") => Vec::new(),
                    Some("Manual Configuration") => {
                        let field = |name: &str| {
                            info.lines()
                                .find_map(|l| l.strip_prefix(name))
                                .map(str::trim)
                                .filter(|v| !v.is_empty() && *v != "(null)" && *v != "none")
                        };
                        match (field("IP address:"), field("Subnet mask:")) {
                            (Some(ip), Some(mask)) => vec![command(&[
                                "networksetup",
                                "-setmanual",
                                BRIDGE_PORT,
                                ip,
                                mask,
                                field("Router:").unwrap_or(ip),
                            ])],
                            _ => vec![command(&["networksetup", "-setv4off", BRIDGE_PORT])],
                        }
                    }
                    other => {
                        return Err(BackendError(format!(
                            "cannot record how to restore the Thunderbolt Bridge from {other:?}"
                        )));
                    }
                };
                let undo = Undo {
                    action: action.clone(),
                    steps,
                };
                self.journal(&undo)?;
                // DHCP with no server falls back to a self-assigned link-local address, so two
                // Macs need no agreed subnet.
                self.run(&["networksetup", "-setdhcp", BRIDGE_PORT])?;
                Ok(undo)
            }
            Action::SetForwarding { enabled } => {
                let prior = self.run(&["sysctl", "-n", "net.inet.ip.forwarding"])?;
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&[
                        "sysctl",
                        "-w",
                        &format!("net.inet.ip.forwarding={}", prior.trim()),
                    ])],
                };
                self.journal(&undo)?;
                let value = if *enabled { "1" } else { "0" };
                self.run(&["sysctl", "-w", &format!("net.inet.ip.forwarding={value}")])?;
                Ok(undo)
            }
            Action::AddRoute(route) => {
                let destination = route.destination.to_string();
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&["route", "-n", "delete", "-host", &destination])],
                };
                self.journal(&undo)?;
                self.run(&[
                    "route",
                    "-n",
                    "add",
                    "-host",
                    &destination,
                    &route.via.to_string(),
                ])?;
                Ok(undo)
            }
            Action::RemoveRoute(route) => {
                let destination = route.destination.to_string();
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&[
                        "route",
                        "-n",
                        "add",
                        "-host",
                        &destination,
                        &route.via.to_string(),
                    ])],
                };
                self.journal(&undo)?;
                self.run(&["route", "-n", "delete", "-host", &destination])?;
                Ok(undo)
            }
            Action::MarkUnmanaged { interface } => Err(BackendError(format!(
                "macOS has no network manager to leave {interface} alone"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::plan;
    use link_core::reconcile::reconcile;

    const PORTS: &str = "Hardware Port: Ethernet Adapter (en8)\nDevice: en8\nEthernet Address: aa:bb\n\nHardware Port: Thunderbolt Bridge\nDevice: bridge0\nEthernet Address: 02:00:00:00:00:00\n\nHardware Port: Thunderbolt 1\nDevice: en1\nEthernet Address: 36:ef\n";
    const ROUTE: &str = "   route to: default\ndestination: default\n       mask: default\n    gateway: 10.0.0.1\n  interface: en8\n      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>\n";
    const IFCONFIG_MANUAL: &str = "bridge0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tether 02:00:00:00:00:00\n\tinet6 fe80::14ad:1ae2:d5e:6c30%bridge0 prefixlen 64 secured scopeid 0xd \n\tinet 10.42.0.4 netmask 0xffffff00 broadcast 10.42.0.255\n\tmember: en1 flags=3<LEARNING,DISCOVER>\n\tstatus: active\n";
    const GETINFO_MANUAL: &str =
        "Manual Configuration\nIP address: 10.42.0.4\nSubnet mask: 255.255.255.0\nRouter: (null)\n";
    const PROFILE: &str = r#"{"SPThunderboltDataType":[
      {"_name":"thunderboltusb4_bus_2","receptacle_1_tag":{"current_speed_key":"Up to 40 Gb/s","receptacle_status_key":"receptacle_no_devices_connected"}},
      {"_name":"thunderboltusb4_bus_1","receptacle_1_tag":{"current_speed_key":"40 Gb/s","receptacle_status_key":"receptacle_connected"}}]}"#;

    /// Real `netstat` rows from a Mac, plus one linkd-style host route through a link-local gateway.
    const NETSTAT: &str = "Routing tables\n\nInternet:\nDestination        Gateway            Flags               Netif Expire\ndefault            10.0.0.1           UGScg                 en8       \n10/16              link#27            UCS                   en8      !\n10.0.0.1/32        link#27            UCS                   en8      !\n169.254.9.3        169.254.1.1        UGHS              bridge0       \n";

    struct Fake {
        ifconfig: String,
        getinfo: String,
        ran: Vec<String>,
    }

    impl Fake {
        fn manual() -> Self {
            Fake {
                ifconfig: IFCONFIG_MANUAL.into(),
                getinfo: GETINFO_MANUAL.into(),
                ran: Vec::new(),
            }
        }
    }

    impl System for Fake {
        fn read(&self, _: &str) -> Option<String> {
            None
        }
        fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
            self.ran.push(format!("journal {path} {}", contents.len()));
            Ok(())
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            match argv {
                ["networksetup", "-listallhardwareports"] => Ok(PORTS.into()),
                ["route", "-n", "get", "default"] => Ok(ROUTE.into()),
                ["ifconfig", "bridge0"] => Ok(self.ifconfig.clone()),
                ["networksetup", "-getinfo", "Thunderbolt Bridge"] => Ok(self.getinfo.clone()),
                ["system_profiler", "SPThunderboltDataType", "-json"] => Ok(PROFILE.into()),
                ["sysctl", "-n", "net.inet.ip.forwarding"] => Ok("0\n".into()),
                ["netstat", "-rn", "-f", "inet"] => Ok(NETSTAT.into()),
                other => {
                    self.ran.push(other.join(" "));
                    Ok(String::new())
                }
            }
        }
    }

    #[test]
    fn bridge_is_read_with_its_manual_address_speed_and_carrier() {
        let inv = MacBackend::new(Fake::manual()).inventory().unwrap();
        let bridge = &inv.interfaces[0];
        assert_eq!(bridge.name, "bridge0");
        assert_eq!(bridge.medium, Some(Medium::Thunderbolt));
        assert!(bridge.carrier);
        assert_eq!(bridge.speed_mbps, Some(40_000));
        assert!(!bridge.default_route, "the default route is on en8");
        let (addr, source) = bridge.address.unwrap();
        assert_eq!((addr.ip, addr.prefix), (Ipv4Addr::new(10, 42, 0, 4), 24));
        assert_eq!(source, AddressSource::Manual);
    }

    #[test]
    fn a_deliberate_manual_address_is_left_alone() {
        let mut backend = MacBackend::new(Fake::manual());
        assert!(reconcile(&mut backend).unwrap().applied.is_empty());
    }

    #[test]
    fn an_unaddressed_active_bridge_is_set_to_dhcp_for_link_local() {
        let mut fake = Fake::manual();
        fake.ifconfig = IFCONFIG_MANUAL.replace(
            "\tinet 10.42.0.4 netmask 0xffffff00 broadcast 10.42.0.255\n",
            "",
        );
        fake.getinfo = "DHCP Configuration\nIP address: none\n".into();
        let mut backend = MacBackend::new(fake);
        let outcome = reconcile(&mut backend).unwrap();
        assert_eq!(outcome.applied.len(), 1);
        let ran = &backend.system.ran;
        assert_eq!(ran.len(), 2);
        assert!(ran[0].starts_with("journal /var/db/linkd/journal"));
        assert_eq!(ran[1], "networksetup -setdhcp Thunderbolt Bridge");
    }

    #[test]
    fn a_mac_with_no_bridge_has_no_links() {
        struct NoBridge;
        impl System for NoBridge {
            fn read(&self, _: &str) -> Option<String> {
                None
            }
            fn write(&mut self, _: &str, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn run(&mut self, _: &[&str]) -> Result<String, String> {
                Ok("Hardware Port: Wi-Fi\nDevice: en0\n".into())
            }
        }
        let inv = MacBackend::new(NoBridge).inventory().unwrap();
        assert!(plan(&inv).actions.is_empty() && inv.interfaces.is_empty());
    }

    #[test]
    fn netmask_converts_to_a_prefix() {
        let a =
            ifconfig_address("\tinet 169.254.7.9 netmask 0xffff0000 broadcast 169.254.255.255\n")
                .unwrap();
        assert_eq!(a.prefix, 16);
    }

    #[test]
    fn only_host_routes_through_a_link_local_gateway_are_treated_as_owned() {
        let routes = owned_routes(NETSTAT);
        assert_eq!(
            routes,
            vec![RouteEntry {
                destination: Ipv4Addr::new(169, 254, 9, 3),
                via: Ipv4Addr::new(169, 254, 1, 1),
                interface: "bridge0".into()
            }]
        );
    }

    #[test]
    fn a_relay_gets_forwarding_and_its_route_and_a_stale_one_is_removed() {
        use link_core::DesiredRouting;
        use link_core::reconcile::reconcile_routing;
        let mut backend = MacBackend::new(Fake::manual());
        let desired = DesiredRouting {
            forwarding: true,
            routes: vec![RouteEntry {
                destination: Ipv4Addr::new(169, 254, 9, 4),
                via: Ipv4Addr::new(169, 254, 1, 1),
                interface: "bridge0".into(),
            }],
        };
        reconcile_routing(&mut backend, &desired).unwrap();
        let ran = &backend.system.ran;
        assert!(ran.contains(&"route -n delete -host 169.254.9.3".to_owned()));
        assert!(ran.contains(&"route -n add -host 169.254.9.4 169.254.1.1".to_owned()));
        assert!(ran.contains(&"sysctl -w net.inet.ip.forwarding=1".to_owned()));
    }
}
