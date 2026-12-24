//! macOS backend: reads the Thunderbolt Bridge from `networksetup`, `ifconfig`, `route` and
//! `system_profiler`, and applies planner actions through `networksetup`.
//!
//! Every host interaction goes through [`System`], so parsing and apply logic are tested against
//! output captured from a real Mac without touching one.

use link_core::journal::{self, command};
use link_core::reconcile::{Backend, BackendError, Capture, Undo};
use link_core::system::System;
use link_core::{Action, Address, AddressSource, Interface, Inventory, Medium, RouteEntry};
use serde::Deserialize;
use std::net::Ipv4Addr;

/// Where applied changes are recorded, before they are made, so they can be reverted.
pub const JOURNAL_PATH: &str = "/var/db/linkd/journal";

/// The hardware port macOS gives the bridge that joins every Thunderbolt port.
const BRIDGE_PORT: &str = "Thunderbolt Bridge";

/// The commands the inventory runs, shared with the capture so a capture is the inventory's exact input.
const HARDWARE_PORTS: &[&str] = &["networksetup", "-listallhardwareports"];
const DEFAULT_ROUTE: &[&str] = &["route", "-n", "get", "default"];
const DATA_TYPES: &[&str] = &["system_profiler", "-listDataTypes"];
/// The USB bus as current macOS lists it; `system_profiler -listDataTypes` names it when it exists.
const USB_HOST_TYPE: &str = "SPUSBHostDataType";
const USB_HOST_PROFILE: &[&str] = &["system_profiler", USB_HOST_TYPE, "-json"];
/// The USB bus as earlier macOS lists it. Current macOS still answers it, with an empty list.
const USB_LEGACY_PROFILE: &[&str] = &["system_profiler", "SPUSBDataType", "-json"];
const THUNDERBOLT_PROFILE: &[&str] = &["system_profiler", "SPThunderboltDataType", "-json"];
const SYSCTL_FORWARD: &[&str] = &["sysctl", "-n", "net.inet.ip.forwarding"];
const NETSTAT_ROUTES: &[&str] = &["netstat", "-rn", "-f", "inet"];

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

/// USB product ids of the network functions a Mac presents on a USB-C cable (two NCM functions).
const MAC_NCM_PRODUCTS: [&str; 3] = ["0x1902", "0x1903", "0x1905"];
const APPLE_VENDOR: &str = "0x05ac";

/// Names of Mac network functions that `system_profiler` lists on the USB bus, however deeply
/// nested under hubs, in either schema: `vendor_id` and `product_id` on earlier macOS,
/// `USBDeviceKeyVendorID` and `USBDeviceKeyProductID` on current macOS.
///
/// HYPOTHESIS, not verified against a blocked accessory: both schemas were read from real
/// output for an attached, usable device, and the product ids are the Mac NCM ids the Spark-side
/// driver work found. Whether a device waiting for approval appears here at all is not
/// documented; `docs/macos-accessory-prompts.md` says what capture would settle it.
fn mac_usb_functions(profile: &serde_json::Value) -> Vec<String> {
    fn walk(value: &serde_json::Value, found: &mut Vec<String>) {
        if let Some(object) = value.as_object() {
            let id = |key: &str| {
                object
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(str::to_lowercase)
            };
            let vendor = id("vendor_id")
                .or_else(|| id("USBDeviceKeyVendorID"))
                .unwrap_or_default();
            let product = id("product_id")
                .or_else(|| id("USBDeviceKeyProductID"))
                .unwrap_or_default();
            if vendor.contains(APPLE_VENDOR) && MAC_NCM_PRODUCTS.contains(&product.as_str()) {
                found.push(
                    object
                        .get("_name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("Mac USB network function")
                        .to_owned(),
                );
            }
            object.values().for_each(|v| walk(v, found));
        } else if let Some(array) = value.as_array() {
            array.iter().for_each(|v| walk(v, found));
        }
    }
    let mut found = Vec::new();
    walk(profile, &mut found);
    found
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
            // linkd's host routes lead to a peer's link-local cable address, or go through a
            // neighbour's link-local address; a route over a LAN has a routable gateway and still a
            // link-local destination.
            ((via.is_link_local() || destination.is_link_local()) && flags.contains('H')).then(
                || RouteEntry {
                    destination,
                    via,
                    interface: interface.to_owned(),
                },
            )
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

/// The (hardware port, device) pairs in `networksetup -listallhardwareports` output.
fn hardware_ports(text: &str) -> Vec<(String, String)> {
    text.split("\n\n")
        .filter_map(|block| {
            let port = block
                .lines()
                .find_map(|l| l.strip_prefix("Hardware Port: "))?;
            let device = block.lines().find_map(|l| l.strip_prefix("Device: "))?;
            Some((port.to_owned(), device.to_owned()))
        })
        .collect()
}

/// Whether a hardware port is the Mac's Wi-Fi interface.
fn is_wifi_port(port: &str) -> bool {
    port.to_lowercase().contains("wi-fi")
}

/// Whether a hardware port names a wired Ethernet adapter: Ethernet or LAN in its name, and not
/// the Thunderbolt Bridge, one of the machine's own Thunderbolt ports, or a wireless or phone port.
fn is_wired_ethernet_port(port: &str) -> bool {
    let lower = port.to_lowercase();
    let own_thunderbolt_port = port
        .strip_prefix("Thunderbolt ")
        .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()));
    (lower.contains("ethernet") || lower.contains("lan"))
        && port != BRIDGE_PORT
        && !own_thunderbolt_port
        && !lower.contains("wi-fi")
        && !lower.contains("bluetooth")
        && !lower.contains("iphone")
        && !lower.contains("bridge")
}

/// macOS backend: the Thunderbolt Bridge, and any wired Ethernet adapter with a cable, no address,
/// no default route, which nothing is using.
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

    /// The Mac network functions on the USB bus when no USB hardware port exists for them. The bus
    /// is read only then, since a USB port means a function that can be used is not blocked.
    fn blocked_accessories(&mut self, ports: &str) -> Result<Vec<String>, BackendError> {
        let usb_ports = ports
            .lines()
            .filter(|l| l.starts_with("Hardware Port: ") && l.contains("USB"))
            .count();
        if usb_ports > 0 {
            return Ok(Vec::new());
        }
        let profile = if self
            .run(DATA_TYPES)?
            .lines()
            .any(|l| l.trim() == USB_HOST_TYPE)
        {
            USB_HOST_PROFILE
        } else {
            USB_LEGACY_PROFILE
        };
        let usb = serde_json::from_str(&self.run(profile)?)
            .map_err(|e| BackendError(format!("system_profiler usb: {e}")))?;
        Ok(mac_usb_functions(&usb))
    }

    /// Records the change before it is made, so a crash after the change can still be reverted.
    fn journal(&mut self, undo: &Undo) -> Result<(), BackendError> {
        journal::append(&mut self.system, JOURNAL_PATH, undo).map_err(BackendError)
    }
}

impl<S: System> Backend for MacBackend<S> {
    fn inventory(&mut self) -> Result<Inventory, BackendError> {
        let ports = self.run(HARDWARE_PORTS)?;
        let bridge = ports
            .split("\n\n")
            .find(|block| block.contains(&format!("Hardware Port: {BRIDGE_PORT}")))
            .and_then(|block| {
                block
                    .lines()
                    .find_map(|l| l.strip_prefix("Device: "))
                    .map(str::to_owned)
            });
        // Wired adapters can be a direct link or a LAN; a Wi-Fi interface can only be a LAN.
        let candidates: Vec<(String, String)> = hardware_ports(&ports)
            .into_iter()
            .filter(|(port, _)| is_wired_ethernet_port(port) || is_wifi_port(port))
            .collect();
        // A Mac network function that the USB bus lists but that has produced no hardware port is
        // attached yet unusable, which is what an accessory waiting for approval looks like. That
        // is exactly when there is no bridge and no adapter, so it is read before the early return.
        let blocked_accessories = self.blocked_accessories(&ports)?;
        if bridge.is_none() && candidates.is_empty() {
            return Ok(Inventory {
                blocked_accessories,
                ..Inventory::default()
            });
        }
        let route = self.run(DEFAULT_ROUTE)?;
        let default_interface = route
            .lines()
            .find_map(|l| l.trim().strip_prefix("interface: "))
            .map(str::to_owned);
        let forwarding = self.run(SYSCTL_FORWARD)?.trim() == "1";
        let routes = owned_routes(&self.run(NETSTAT_ROUTES)?);
        let mut interfaces = Vec::new();
        if let Some(bridge) = bridge {
            let ifconfig = self.run(&["ifconfig", &bridge])?;
            let info = self.run(&["networksetup", "-getinfo", BRIDGE_PORT])?;
            let profile: Profile = serde_json::from_str(&self.run(THUNDERBOLT_PROFILE)?)
                .map_err(|e| BackendError(format!("system_profiler: {e}")))?;
            let manual = info.starts_with("Manual Configuration");
            interfaces.push(Interface {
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
            });
        }
        for (port, device) in candidates {
            let ifconfig = self.run(&["ifconfig", &device])?;
            let carrier = ifconfig.lines().any(|l| l.trim() == "status: active");
            let address = ifconfig_address(&ifconfig);
            let default_route = default_interface.as_deref() == Some(device.as_str());
            // Direct-link candidates hold no address, or the link-local one DHCP self-assigns when
            // no server answers; an adapter with a lease is on a LAN, which is offered only as a
            // fallback behind every cable.
            let medium = if !carrier {
                None
            } else if address.is_none_or(|a| a.is_link_local()) {
                (!default_route && !is_wifi_port(&port)).then_some(Medium::DirectEthernet)
            } else {
                Some(Medium::Lan)
            };
            if let Some(medium) = medium {
                interfaces.push(Interface {
                    carrier,
                    address: address.map(|a| (a, AddressSource::Automatic)),
                    default_route,
                    speed_mbps: None,
                    medium: Some(medium),
                    manager_owned: false,
                    name: device,
                });
            }
        }
        Ok(Inventory {
            blocked_accessories,
            forwarding,
            routes,
            interfaces,
            ..Inventory::default()
        })
    }

    fn captures(&mut self) -> Result<Vec<Capture>, BackendError> {
        let mut captures = vec![
            Capture::command("hardware-ports", HARDWARE_PORTS),
            Capture::command("route-default", DEFAULT_ROUTE),
            Capture::command("sysctl-forwarding", SYSCTL_FORWARD),
            Capture::command("netstat-inet", NETSTAT_ROUTES),
            Capture::command("thunderbolt-profile.json", THUNDERBOLT_PROFILE),
            Capture::command("bridge-info", &["networksetup", "-getinfo", BRIDGE_PORT]),
            // What a blocked accessory looks like is not documented (docs/macos-accessory-prompts.md),
            // so the capture takes every view of the USB bus that could show it.
            Capture::command("data-types", DATA_TYPES),
            Capture::command("usb-profile.json", USB_LEGACY_PROFILE),
            Capture::command("usb-host-profile.json", USB_HOST_PROFILE),
            Capture::command("ioreg-usb", &["ioreg", "-p", "IOUSB", "-l", "-w0"]),
            Capture::command(
                "usb-log",
                &[
                    "log",
                    "show",
                    "--last",
                    "10m",
                    "--style",
                    "compact",
                    "--predicate",
                    "subsystem CONTAINS \"USB\"",
                ],
            ),
        ];
        let ports = self.run(HARDWARE_PORTS)?;
        for (_, device) in hardware_ports(&ports) {
            captures.push(Capture::command(
                &format!("ifconfig-{device}"),
                &["ifconfig", &device],
            ));
        }
        Ok(captures)
    }

    fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
        match action {
            Action::AssignLinkLocal { interface } => {
                let port = if interface == "bridge0" {
                    BRIDGE_PORT.to_owned()
                } else {
                    let ports = self.run(HARDWARE_PORTS)?;
                    hardware_ports(&ports)
                        .into_iter()
                        .find(|(name, device)| device == interface && is_wired_ethernet_port(name))
                        .map(|(name, _)| name)
                        .ok_or_else(|| {
                            BackendError(format!(
                                "{interface} is neither the Thunderbolt Bridge nor a wired Ethernet port"
                            ))
                        })?
                };
                let info = self.run(&["networksetup", "-getinfo", &port])?;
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
                                &port,
                                ip,
                                mask,
                                field("Router:").unwrap_or(ip),
                            ])],
                            _ => vec![command(&["networksetup", "-setv4off", &port])],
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
                self.run(&["networksetup", "-setdhcp", &port])?;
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
            Action::AddSpreadRoute(_) | Action::RemoveSpreadRoute(_) => Err(BackendError(
                "macOS routes a destination through one gateway, so it cannot spread flows".into(),
            )),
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
    const IFCONFIG_MANUAL: &str = "bridge0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tether 02:00:00:00:00:00\n\tinet6 fe80::1%bridge0 prefixlen 64 secured scopeid 0xd \n\tinet 10.42.0.4 netmask 0xffffff00 broadcast 10.42.0.255\n\tmember: en1 flags=3<LEARNING,DISCOVER>\n\tstatus: active\n";
    const GETINFO_MANUAL: &str =
        "Manual Configuration\nIP address: 10.42.0.4\nSubnet mask: 255.255.255.0\nRouter: (null)\n";
    const PROFILE: &str = r#"{"SPThunderboltDataType":[
      {"_name":"thunderboltusb4_bus_2","receptacle_1_tag":{"current_speed_key":"Up to 40 Gb/s","receptacle_status_key":"receptacle_no_devices_connected"}},
      {"_name":"thunderboltusb4_bus_1","receptacle_1_tag":{"current_speed_key":"40 Gb/s","receptacle_status_key":"receptacle_connected"}}]}"#;

    /// Real `netstat` rows from a Mac, plus one linkd-style host route through a link-local gateway.
    const NETSTAT: &str = "Routing tables\n\nInternet:\nDestination        Gateway            Flags               Netif Expire\ndefault            10.0.0.1           UGScg                 en8       \n10/16              link#27            UCS                   en8      !\n10.0.0.1/32        link#27            UCS                   en8      !\n169.254.9.3        169.254.1.1        UGHS              bridge0       \n";

    /// SYNTHETIC: shaped like `system_profiler SPUSBDataType -json` output, with a Mac network
    /// function under a hub. Not captured from a real blocked accessory.
    const USB_WITH_MAC: &str = r#"{"SPUSBDataType":[{"_name":"USB31Bus","_items":[{"_name":"USB3.1 Hub","vendor_id":"0x05e3","product_id":"0x0626","_items":[{"_name":"Mac","vendor_id":"apple_vendor_id 0x05ac","product_id":"0x1905"}]}]}]}"#;
    const USB_EMPTY: &str = r#"{"SPUSBDataType":[]}"#;
    /// The shape current macOS prints for the USB bus, read from a real Mac with a second Mac
    /// attached over USB-C (serial numbers and locations removed). The device was usable, not
    /// waiting for approval, so this shows the schema and not what a blocked accessory looks like.
    const USB_HOST_WITH_MAC: &str = r#"{"SPUSBHostDataType":[{"_items":[{"_name":"Mac","USBDeviceKeyLinkSpeed":"480 Mb/s","USBDeviceKeyProductID":"0x1905","USBDeviceKeyProductVersion":"0x1509","USBDeviceKeyVendorID":"0x05ac","USBDeviceKeyVendorName":"Apple Inc.","USBKeyHardwareType":"Removable"}],"_name":"USB Host Controller"}]}"#;
    /// `system_profiler -listDataTypes` on a Mac that lists the host-controller view.
    const DATA_TYPES_WITH_HOST: &str =
        "Available Datatypes:\nSPParallelATADataType\nSPUSBHostDataType\nSPWWANDataType\n";

    struct Fake {
        adapters: std::collections::BTreeMap<String, String>,
        usb: String,
        /// The host-controller view of the USB bus, on a Mac that lists one.
        host_usb: Option<String>,
        ifconfig: String,
        getinfo: String,
        ran: Vec<String>,
    }

    impl Fake {
        fn manual() -> Self {
            Fake {
                adapters: std::collections::BTreeMap::new(),
                usb: USB_EMPTY.into(),
                host_usb: None,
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
                ["networksetup", "-getinfo", _] => Ok(self.getinfo.clone()),
                ["ifconfig", device] if self.adapters.contains_key(*device) => {
                    Ok(self.adapters[*device].clone())
                }
                ["system_profiler", "SPThunderboltDataType", "-json"] => Ok(PROFILE.into()),
                ["system_profiler", "SPUSBDataType", "-json"] => Ok(self.usb.clone()),
                ["system_profiler", "-listDataTypes"] if self.host_usb.is_some() => {
                    Ok(DATA_TYPES_WITH_HOST.into())
                }
                ["system_profiler", "-listDataTypes"] => {
                    Ok("Available Datatypes:\nSPUSBDataType\n".into())
                }
                ["system_profiler", "SPUSBHostDataType", "-json"] => {
                    self.host_usb.clone().ok_or("no such data type".to_owned())
                }
                ["ifconfig", _] => Ok(String::new()),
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
            fn run(&mut self, argv: &[&str]) -> Result<String, String> {
                match argv {
                    ["system_profiler", "SPUSBDataType", "-json"] => Ok(USB_EMPTY.into()),
                    _ => Ok("Hardware Port: Wi-Fi\nDevice: en0\n".into()),
                }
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
            ..DesiredRouting::default()
        };
        reconcile_routing(&mut backend, &desired).unwrap();
        let ran = &backend.system.ran;
        assert!(ran.contains(&"route -n delete -host 169.254.9.3".to_owned()));
        assert!(ran.contains(&"route -n add -host 169.254.9.4 169.254.1.1".to_owned()));
        assert!(ran.contains(&"sysctl -w net.inet.ip.forwarding=1".to_owned()));
    }

    #[test]
    fn a_mac_function_on_the_usb_bus_with_no_usb_port_is_reported_blocked() {
        let mut fake = Fake::manual();
        fake.usb = USB_WITH_MAC.into();
        let inv = MacBackend::new(fake).inventory().unwrap();
        assert_eq!(inv.blocked_accessories, vec!["Mac".to_owned()]);
    }

    #[test]
    fn no_usb_device_or_an_unrelated_one_reports_nothing() {
        assert!(
            MacBackend::new(Fake::manual())
                .inventory()
                .unwrap()
                .blocked_accessories
                .is_empty()
        );
        let mut fake = Fake::manual();
        fake.usb = r#"{"SPUSBDataType":[{"_name":"Keyboard","vendor_id":"0x05ac","product_id":"0x024f"}]}"#.into();
        assert!(
            MacBackend::new(fake)
                .inventory()
                .unwrap()
                .blocked_accessories
                .is_empty()
        );
    }

    /// A host whose hardware ports include a USB LAN adapter.
    struct WithUsbPortOnly(Fake);
    impl System for WithUsbPortOnly {
        fn read(&self, p: &str) -> Option<String> {
            self.0.read(p)
        }
        fn write(&mut self, p: &str, c: &str) -> Result<(), String> {
            self.0.write(p, c)
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            if argv == ["networksetup", "-listallhardwareports"] {
                return Ok(format!(
                    "Hardware Port: USB 10/100/1000 LAN\nDevice: en9\n\n{PORTS}"
                ));
            }
            self.0.run(argv)
        }
    }

    #[test]
    fn a_blocked_accessory_is_reported_on_a_mac_with_no_ethernet_or_bridge_port() {
        struct WifiOnly(Fake);
        impl System for WifiOnly {
            fn read(&self, p: &str) -> Option<String> {
                self.0.read(p)
            }
            fn write(&mut self, p: &str, c: &str) -> Result<(), String> {
                self.0.write(p, c)
            }
            fn run(&mut self, argv: &[&str]) -> Result<String, String> {
                if argv == ["networksetup", "-listallhardwareports"] {
                    return Ok("Hardware Port: Wi-Fi\nDevice: en0\n".to_owned());
                }
                self.0.run(argv)
            }
        }
        let mut fake = Fake::manual();
        fake.usb = USB_WITH_MAC.into();
        let inv = MacBackend::new(WifiOnly(fake)).inventory().unwrap();
        assert!(inv.interfaces.is_empty());
        assert_eq!(
            inv.blocked_accessories,
            vec!["Mac".to_owned()],
            "a blocked accessory is exactly the case where no port was created for it"
        );
    }

    #[test]
    fn the_usb_bus_is_read_only_when_no_usb_port_could_explain_the_function() {
        let mut fake = Fake::manual();
        fake.usb = "not json".into();
        let mut backend = MacBackend::new(WithUsbPortOnly(fake));
        assert!(backend.inventory().unwrap().blocked_accessories.is_empty());
    }

    #[test]
    fn a_mac_function_is_found_in_the_schema_current_macos_prints() {
        let mut fake = Fake::manual();
        fake.host_usb = Some(USB_HOST_WITH_MAC.into());
        // The earlier view is empty on that macOS, as it is on a real current Mac.
        fake.usb = USB_EMPTY.into();
        let mut backend = MacBackend::new(fake);
        assert_eq!(
            backend.inventory().unwrap().blocked_accessories,
            vec!["Mac".to_owned()]
        );
    }

    #[test]
    fn the_earlier_view_is_read_when_the_host_controller_view_is_not_listed() {
        let mut fake = Fake::manual();
        fake.usb = USB_WITH_MAC.into();
        let mut backend = MacBackend::new(fake);
        assert_eq!(
            backend.inventory().unwrap().blocked_accessories,
            vec!["Mac".to_owned()]
        );
    }

    #[test]
    fn a_usb_hardware_port_means_the_function_is_usable_not_blocked() {
        struct WithUsbPort(Fake);
        impl System for WithUsbPort {
            fn read(&self, p: &str) -> Option<String> {
                self.0.read(p)
            }
            fn write(&mut self, p: &str, c: &str) -> Result<(), String> {
                self.0.write(p, c)
            }
            fn run(&mut self, argv: &[&str]) -> Result<String, String> {
                if argv == ["networksetup", "-listallhardwareports"] {
                    return Ok(format!(
                        "Hardware Port: USB 10/100/1000 LAN\nDevice: en9\n\n{PORTS}"
                    ));
                }
                self.0.run(argv)
            }
        }
        let mut fake = Fake::manual();
        fake.usb = USB_WITH_MAC.into();
        let inv = MacBackend::new(WithUsbPort(fake)).inventory().unwrap();
        assert!(inv.blocked_accessories.is_empty());
    }

    // SYNTHETIC `ifconfig` text for a wired adapter: the status and inet lines this backend reads.
    const ACTIVE_NO_ADDRESS: &str = "en9: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tether 00:11:22:33:44:55\n\tstatus: active\n";
    const ACTIVE_WITH_ADDRESS: &str = "en9: flags=8863<UP> mtu 1500\n\tether 00:11:22:33:44:55\n\tinet 192.168.1.5 netmask 0xffffff00 broadcast 192.168.1.255\n\tstatus: active\n";
    const INACTIVE: &str =
        "en9: flags=8823<UP> mtu 1500\n\tether 00:11:22:33:44:55\n\tstatus: inactive\n";

    fn with_usb_lan(ifconfig: &str) -> MacBackend<PortsPlus> {
        let mut fake = Fake::manual();
        fake.adapters.insert("en9".into(), ifconfig.into());
        MacBackend::new(PortsPlus(fake))
    }

    /// A fake whose hardware ports include a USB LAN adapter on en9 beside the usual ones.
    struct PortsPlus(Fake);

    impl System for PortsPlus {
        fn read(&self, p: &str) -> Option<String> {
            self.0.read(p)
        }
        fn write(&mut self, p: &str, c: &str) -> Result<(), String> {
            self.0.write(p, c)
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            if argv == ["networksetup", "-listallhardwareports"] {
                return Ok(format!(
                    "{PORTS}\n\nHardware Port: USB 10/100/1000 LAN\nDevice: en9\nEthernet Address: 00:11:22:33:44:55\n"
                ));
            }
            self.0.run(argv)
        }
    }

    fn ethernet_names(inv: &Inventory) -> Vec<(String, Option<Medium>)> {
        inv.interfaces
            .iter()
            .map(|i| (i.name.clone(), i.medium))
            .collect()
    }

    #[test]
    fn a_cabled_usb_lan_adapter_with_no_address_is_a_direct_ethernet_link() {
        let inv = with_usb_lan(ACTIVE_NO_ADDRESS).inventory().unwrap();
        assert!(ethernet_names(&inv).contains(&("en9".to_owned(), Some(Medium::DirectEthernet))));
        let en9 = inv.interfaces.iter().find(|i| i.name == "en9").unwrap();
        assert!(en9.carrier && en9.address.is_none() && !en9.default_route);
    }

    #[test]
    fn an_adapter_that_has_taken_a_link_local_address_stays_a_direct_link_and_needs_nothing() {
        // The state after AssignLinkLocal: DHCP found no server and macOS self-assigned.
        let text = ACTIVE_NO_ADDRESS.replace(
            "\tstatus: active\n",
            "\tinet 169.254.7.7 netmask 0xffff0000 broadcast 169.254.255.255\n\tstatus: active\n",
        );
        let mut backend = with_usb_lan(&text);
        let inv = backend.inventory().unwrap();
        let en9 = inv.interfaces.iter().find(|i| i.name == "en9").unwrap();
        assert_eq!(en9.medium, Some(Medium::DirectEthernet));
        assert!(en9.address.is_some_and(|(a, _)| a.is_link_local()));
        assert!(
            link_core::reconcile::reconcile(&mut backend)
                .unwrap()
                .applied
                .is_empty()
        );
    }

    #[test]
    fn an_uncabled_adapter_and_the_machines_own_uplink_are_not_direct_links() {
        let inv = with_usb_lan(INACTIVE).inventory().unwrap();
        assert!(inv.interfaces.iter().all(|i| i.name != "en9"));
        let inv = with_usb_lan(ACTIVE_WITH_ADDRESS).inventory().unwrap();
        let en9 = inv.interfaces.iter().find(|i| i.name == "en9").unwrap();
        assert_eq!(
            en9.medium,
            Some(Medium::Lan),
            "an adapter with a lease is a LAN, never a link linkd addresses"
        );
        assert!(plan(&inv).actions.is_empty());
        let inv = with_usb_lan(ACTIVE_NO_ADDRESS).inventory().unwrap();
        assert!(
            inv.interfaces.iter().all(|i| i.name != "en8"),
            "en8 carries the default route"
        );
    }

    struct WithWifi(Fake, &'static str);

    impl System for WithWifi {
        fn read(&self, p: &str) -> Option<String> {
            self.0.read(p)
        }
        fn write(&mut self, p: &str, c: &str) -> Result<(), String> {
            self.0.write(p, c)
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            match argv {
                ["networksetup", "-listallhardwareports"] => Ok(format!(
                    "{PORTS}\n\nHardware Port: Wi-Fi\nDevice: en0\nEthernet Address: 00:11:22:33:44:66\n"
                )),
                ["ifconfig", "en0"] => Ok(self.1.to_owned()),
                _ => self.0.run(argv),
            }
        }
    }

    #[test]
    fn wifi_with_a_lease_is_a_lan_and_wifi_without_one_is_nothing() {
        let lease = "en0: flags=8863<UP> mtu 1500\n\tinet 192.0.2.7 netmask 0xffffff00 broadcast 192.0.2.255\n\tstatus: active\n";
        let inv = MacBackend::new(WithWifi(Fake::manual(), lease))
            .inventory()
            .unwrap();
        let wifi = inv.interfaces.iter().find(|i| i.name == "en0").unwrap();
        assert_eq!(wifi.medium, Some(Medium::Lan));
        let bare = "en0: flags=8863<UP> mtu 1500\n\tstatus: active\n";
        let inv = MacBackend::new(WithWifi(Fake::manual(), bare))
            .inventory()
            .unwrap();
        assert!(
            inv.interfaces.iter().all(|i| i.name != "en0"),
            "Wi-Fi is never a cable, so with no address it is not offered"
        );
    }

    #[test]
    fn a_route_over_a_lan_gateway_to_a_link_local_peer_address_is_recognised_as_linkds() {
        let netstat = "Internet:\nDestination Gateway Flags Netif Expire\n169.254.9.3 192.0.2.8 UGHS en0\n198.51.100.9 192.0.2.8 UGHS en0\n";
        let owned = owned_routes(netstat);
        assert_eq!(
            owned.len(),
            1,
            "a host route of the user's own is left alone"
        );
        assert_eq!(owned[0].destination, Ipv4Addr::new(169, 254, 9, 3));
        assert_eq!(owned[0].via, Ipv4Addr::new(192, 0, 2, 8));
    }

    #[test]
    fn only_wired_ethernet_ports_are_candidates() {
        for name in [
            "USB 10/100/1000 LAN",
            "Ethernet Adapter (en8)",
            "Thunderbolt Ethernet Slot 1",
        ] {
            assert!(is_wired_ethernet_port(name), "{name}");
        }
        for name in [
            "Wi-Fi",
            "Thunderbolt Bridge",
            "Thunderbolt 1",
            "Bluetooth PAN",
            "iPhone USB",
        ] {
            assert!(!is_wired_ethernet_port(name), "{name}");
        }
    }

    #[test]
    fn a_free_adapter_is_set_to_dhcp_by_its_port_name_through_the_journal() {
        let mut backend = with_usb_lan(ACTIVE_NO_ADDRESS);
        let outcome = link_core::reconcile::reconcile(&mut backend).unwrap();
        assert!(outcome.applied.iter().any(
            |u| matches!(&u.action, Action::AssignLinkLocal { interface } if interface == "en9")
        ));
        let ran = &backend.system.0.ran;
        let journal = ran.iter().position(|e| e.starts_with("journal")).unwrap();
        let change = ran
            .iter()
            .position(|e| e == "networksetup -setdhcp USB 10/100/1000 LAN")
            .unwrap();
        assert!(journal < change);
    }

    #[test]
    fn a_capture_includes_the_usb_views_that_could_show_a_blocked_accessory() {
        let mut backend = MacBackend::new(Fake::manual());
        let captures = backend.captures().unwrap();
        let has = |name: &str| {
            captures
                .iter()
                .any(|c| matches!(c, Capture::Command { name: n, .. } if n == name))
        };
        for name in [
            "data-types",
            "usb-profile.json",
            "usb-host-profile.json",
            "ioreg-usb",
            "usb-log",
            "hardware-ports",
            "ifconfig-bridge0",
            "ifconfig-en8",
        ] {
            assert!(has(name), "missing {name}");
        }
    }
}
