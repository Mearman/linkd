//! macOS backend: reads the Thunderbolt Bridge from `networksetup`, `ifconfig`, `route` and
//! `system_profiler`, and applies planner actions through `networksetup`, `route` and `pfctl`.
//!
//! Every host interaction goes through [`System`], so parsing and apply logic are tested against
//! output captured from a real Mac without touching one.

use link_core::journal::{self, command};
use link_core::reconcile::{Backend, BackendError, Capture, Revert, Spreading, Undo};
use link_core::system::System;
use link_core::{
    Action, Address, AddressSource, Interface, Inventory, Medium, NextHop, RouteEntry, SpreadRoute,
};
use serde::Deserialize;
use std::net::Ipv4Addr;

/// Where applied changes are recorded, before they are made, so they can be reverted.
pub const JOURNAL_PATH: &str = "/var/db/linkd/journal";

/// The hardware port macOS gives the bridge that joins every Thunderbolt port.
const BRIDGE_PORT: &str = "Thunderbolt Bridge";

/// The commands the inventory runs, shared with the capture so a capture is the inventory's exact input.
const HARDWARE_PORTS: &[&str] = &["networksetup", "-listallhardwareports"];
const DEFAULT_ROUTE: &[&str] = &["route", "-n", "get", "default"];
/// Each physical port, with what is connected to it and whether the user has approved it.
const PORTS_REGISTRY: &[&str] = &["ioreg", "-r", "-c", "IOPort", "-d", "1", "-l", "-w0"];
/// The USB bus as current macOS lists it.
const USB_HOST_PROFILE: &[&str] = &["system_profiler", "SPUSBHostDataType", "-json"];
/// The USB bus as earlier macOS lists it. Current macOS still answers it, with an empty list.
const USB_LEGACY_PROFILE: &[&str] = &["system_profiler", "SPUSBDataType", "-json"];
const THUNDERBOLT_PROFILE: &[&str] = &["system_profiler", "SPThunderboltDataType", "-json"];
const SYSCTL_FORWARD: &[&str] = &["sysctl", "-n", "net.inet.ip.forwarding"];
const NETSTAT_ROUTES: &[&str] = &["netstat", "-rn", "-f", "inet"];
/// The packet filter's main rules, whether it is on, and the rule sets under Apple's anchor. Only root
/// may read them.
const FILTER_RULES: &[&str] = &["pfctl", "-s", "rules"];
const FILTER_INFO: &[&str] = &["pfctl", "-s", "info"];
const FILTER_ANCHORS: &[&str] = &["pfctl", "-a", "com.apple", "-s", "Anchors"];
/// Who asked for the packet filter to be on, by the token each was given.
const FILTER_REFERENCES: &[&str] = &["pfctl", "-s", "References"];

/// The main rule that evaluates every rule set directly under `com.apple`. macOS's own
/// `/etc/pf.conf` has it, so a rule set there takes effect without a change to that file.
const FILTER_ANCHOR_RULE: &str = "anchor \"com.apple/*\" all";
/// The start of the name of each rule set of linkd's, which ends with the destination it spreads.
const SPREAD_ANCHOR: &str = "com.apple/linkd.";

/// The packet filter rules that spread the flows to an address over its next hops. The filter picks a
/// next hop for a connection when it opens and keeps to it, in the order of the pool. The second
/// rule is for the connections the other end opens, whose first packet from here is the answer.
///
/// A rule without `quick` gives way to a later one, so what the user's own rules block after Apple's
/// anchor stays blocked.
fn spread_rules(route: &SpreadRoute) -> String {
    let pool: Vec<String> = route
        .hops
        .iter()
        .map(|hop| format!("({} {})", hop.interface, hop.via))
        .collect();
    let pool = pool.join(", ");
    let destination = route.destination;
    format!(
        "pass out route-to {{ {pool} }} round-robin inet proto {{ tcp, udp }} from any to {destination} keep state\n\
         pass out route-to {{ {pool} }} round-robin inet proto tcp from any to {destination} flags SA/SA keep state\n"
    )
}

/// The next hops in rules that [`spread_rules`] wrote, as `pfctl` prints them, or `None` for a rule set
/// that has been emptied: `pfctl` lists its name all the same.
fn spread_hops(rules: &str) -> Option<Vec<NextHop>> {
    let (_, rest) = rules.lines().next()?.split_once("route-to { ")?;
    let (pool, _) = rest.split_once(" }")?;
    let mut hops = pool
        .split(", ")
        .map(|hop| {
            let hop = hop.strip_prefix('(')?.strip_suffix(')')?;
            let (interface, via) = hop.split_once(' ')?;
            Some(NextHop {
                via: via.parse().ok()?,
                interface: interface.to_owned(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    hops.sort();
    Some(hops)
}

/// The commands that stop spreading the flows to an address. The filter remembers the cable of each
/// open connection beside its rules, so it is made to forget them as well: the connections go on over
/// the route, which matters most when the cable has gone.
fn stop_spreading(destination: Ipv4Addr) -> Vec<Vec<String>> {
    let anchor = format!("{SPREAD_ANCHOR}{destination}");
    vec![
        command(&["pfctl", "-a", &anchor, "-F", "rules"]),
        command(&["pfctl", "-k", "0.0.0.0/0", "-k", &destination.to_string()]),
    ]
}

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

/// The ports whose accessory macOS keeps unusable until the user approves it, in the order `ioreg`
/// lists them, each named for a person looking for the right cable.
///
/// A connected port is blocked while macOS waits for the user's answer
/// (`UserAuthorizationPending`), and after a refusal while a transport the accessory asked for is
/// still withheld (`TransportsUnauthorized`). `AuthorizationRequired` is no sign of it: it is set
/// on every port the setting covers, a working one and an empty one included. A port that needs no
/// approval, or a Mac that has none of these ports, lacks the properties and is never blocked.
///
/// SYNTHETIC for the blocked states: the properties are read from real output for usable
/// accessories, and `docs/macos-accessory-prompts.md` says where the meaning of the values comes
/// from and which capture would confirm it.
fn blocked_ports(registry: &str) -> Vec<String> {
    registry
        .split("+-o ")
        .filter_map(|port| {
            let property = |name: &str| {
                port.lines().find_map(|line| {
                    let (key, value) = line.trim().split_once(" = ")?;
                    (key.trim_matches('"') == name).then_some(value)
                })
            };
            let withheld = property("TransportsUnauthorized").is_some_and(|t| t != "()");
            let blocked = property("ConnectionActive") == Some("Yes")
                && (property("UserAuthorizationPending") == Some("Yes") || withheld);
            if !blocked {
                return None;
            }
            let kind = property("PortTypeDescription")?.trim_matches('"');
            let number = property("PortNumber")?;
            Some(format!("Accessory on {kind} port {number}"))
        })
        .collect()
}

/// Host routes linkd owns on macOS, read from `netstat -rn -f inet`. A route to an address on the
/// link carries the first protocol flag (`1`), which only linkd's installation sets. A route
/// through a gateway is recognised by its shape, a single IPv4 address with a link-local address at
/// either end.
fn owned_routes(netstat: &str) -> Vec<RouteEntry> {
    netstat
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let network = cols.next()?;
            let destination: Ipv4Addr = network.trim_end_matches("/32").parse().ok()?;
            let gateway = cols.next()?;
            let flags = cols.next()?;
            let interface = cols.next()?;
            // The kernel holds the entry for the neighbour's hardware address as a further host
            // route beside linkd's, with no prefix length; it comes and goes with the traffic.
            if network.ends_with("/32") && gateway.starts_with("link#") && flags.contains('1') {
                return Some(RouteEntry {
                    destination,
                    via: destination,
                    interface: interface.to_owned(),
                });
            }
            let via: Ipv4Addr = gateway.parse().ok()?;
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

/// The `route` arguments that install a route, always naming its interface: macOS otherwise picks
/// one interface for every link-local address, whichever cable the neighbour is on.
///
/// A neighbour's own address gets a cloning route on its cable. macOS asks for a link-local
/// address on every link and keeps whichever answer arrives, and a neighbour may answer for all of
/// its addresses on each of its cables, so without that route the address moves between them.
fn add_arguments(route: &RouteEntry) -> Vec<String> {
    let destination = route.destination.to_string();
    let network = format!("{destination}/32");
    let via = route.via.to_string();
    let words: &[&str] = if route.is_on_link() {
        &["-net", &network, "-interface", &route.interface, "-cloning"]
    } else {
        &["-host", &destination, &via, "-ifp", &route.interface]
    };
    [&["route", "-n", "add"], words, &["-proto1"]]
        .concat()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// The `route` arguments that remove a route.
fn delete_arguments(route: &RouteEntry) -> Vec<String> {
    let network = format!("{}/32", route.destination);
    let destination = route.destination.to_string();
    if route.is_on_link() {
        command(&["route", "-n", "delete", "-net", &network])
    } else {
        command(&["route", "-n", "delete", "-host", &destination])
    }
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
    /// Whether the packet filter would evaluate linkd's rules, as of the last inventory.
    filters: bool,
}

impl<S: System> MacBackend<S> {
    pub fn new(system: S) -> Self {
        Self {
            system,
            filters: false,
        }
    }

    fn run(&mut self, argv: &[&str]) -> Result<String, BackendError> {
        self.system.run(argv).map_err(BackendError)
    }

    /// Installs a route. `route` exits successfully when the kernel refuses one, and says so only
    /// after the gateway on the line that names the route.
    fn add_route(&mut self, route: &RouteEntry) -> Result<(), BackendError> {
        let argv = add_arguments(route);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let printed = self.run(&argv)?;
        let refusal = printed
            .lines()
            .filter_map(|line| line.split_once(": gateway "))
            .find_map(|(_, rest)| rest.split_once(": "));
        match refusal {
            Some((_, reason)) => Err(BackendError(format!("{}: {reason}", argv.join(" ")))),
            None => Ok(()),
        }
    }

    fn filter_is_on(&mut self) -> Result<bool, BackendError> {
        Ok(self.run(FILTER_INFO)?.starts_with("Status: Enabled"))
    }

    /// The addresses linkd has a rule set for, emptied ones included.
    fn spread_anchors(&mut self) -> Result<Vec<Ipv4Addr>, BackendError> {
        Ok(self
            .run(FILTER_ANCHORS)?
            .lines()
            .filter_map(|line| line.trim().strip_prefix(SPREAD_ANCHOR)?.parse().ok())
            .collect())
    }

    /// Reads what the packet filter spreads, which is nothing while it is off. Also notes whether it
    /// would take rules at all: it answers only root, and a `/etc/pf.conf` of the user's own may leave
    /// Apple's anchor out.
    fn spread_routes(&mut self) -> Result<Vec<SpreadRoute>, BackendError> {
        self.filters = self
            .system
            .run(FILTER_RULES)
            .is_ok_and(|rules| rules.lines().any(|rule| rule.trim() == FILTER_ANCHOR_RULE));
        if !self.filters || !self.filter_is_on()? {
            return Ok(Vec::new());
        }
        let mut spread = Vec::new();
        for destination in self.spread_anchors()? {
            let anchor = format!("{SPREAD_ANCHOR}{destination}");
            let rules = self.run(&["pfctl", "-a", &anchor, "-s", "rules"])?;
            if let Some(hops) = spread_hops(&rules) {
                spread.push(SpreadRoute { destination, hops });
            }
        }
        Ok(spread)
    }

    /// Turns the packet filter on and returns the command that gives it up again. macOS counts who
    /// asked for it, so giving it up turns it off only when nothing else wants it on.
    fn turn_filter_on(&mut self) -> Result<Vec<String>, BackendError> {
        // `pfctl` prints the token on its standard error.
        let printed = self.run(&["sh", "-c", "exec pfctl -E 2>&1"])?;
        let token = printed
            .lines()
            .find_map(|line| line.strip_prefix("Token : "))
            .ok_or_else(|| BackendError(format!("pfctl -E gave no token: {}", printed.trim())))?;
        Ok(command(&["pfctl", "-X", token.trim()]))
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
        // Read before the early return: a cable to a Mac that has neither a bridge nor an adapter
        // can still be waiting for approval.
        let blocked_accessories = blocked_ports(&self.run(PORTS_REGISTRY)?);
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
        let spread = self.spread_routes()?;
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
            } else if is_wifi_port(&port) {
                Some(Medium::Wifi)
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
            spread,
            interfaces,
            ..Inventory::default()
        })
    }

    /// Traffic that is not bound to an interface follows one route per destination, so the flows to one
    /// address are spread by the packet filter, where it takes linkd's rules.
    fn spreading(&self) -> Option<Spreading> {
        Some(if self.filters {
            Spreading::PerFlowOverRoutes
        } else {
            Spreading::PerDestination
        })
    }

    fn captures(&mut self) -> Result<Vec<Capture>, BackendError> {
        let mut captures = vec![
            Capture::command("hardware-ports", HARDWARE_PORTS),
            Capture::command("route-default", DEFAULT_ROUTE),
            Capture::command("sysctl-forwarding", SYSCTL_FORWARD),
            Capture::command("netstat-inet", NETSTAT_ROUTES),
            Capture::command("pf-rules", FILTER_RULES),
            Capture::command("pf-info", FILTER_INFO),
            Capture::command("pf-anchors", FILTER_ANCHORS),
            Capture::command("thunderbolt-profile.json", THUNDERBOLT_PROFILE),
            Capture::command("bridge-info", &["networksetup", "-getinfo", BRIDGE_PORT]),
            Capture::command("ioreg-ports", PORTS_REGISTRY),
            // No detector reads the views of the USB bus. They show whether macOS lists the device
            // behind a blocked port at all (docs/macos-accessory-prompts.md).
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
        // Without root there is no list to go by, which `pf-anchors` records.
        for destination in self.spread_anchors().unwrap_or_default() {
            captures.push(Capture::command(
                &format!("pf-spread-{destination}"),
                &[
                    "pfctl",
                    "-a",
                    &format!("{SPREAD_ANCHOR}{destination}"),
                    "-s",
                    "rules",
                ],
            ));
        }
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
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![delete_arguments(route)],
                };
                self.journal(&undo)?;
                self.add_route(route)?;
                Ok(undo)
            }
            Action::RemoveRoute(route) => {
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![add_arguments(route)],
                };
                self.journal(&undo)?;
                let argv = delete_arguments(route);
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                self.run(&argv)?;
                Ok(undo)
            }
            Action::AddSpreadRoute(route) => {
                let destination = route.destination;
                let mut steps = stop_spreading(destination);
                // The token to give the filter up with is known only once it is on, so this comes
                // before the journal. It changes nothing by itself: linkd's rules are not loaded yet.
                let give_up = if self.filter_is_on()? {
                    None
                } else {
                    Some(self.turn_filter_on()?)
                };
                steps.extend(give_up.clone());
                let undo = Undo {
                    action: action.clone(),
                    steps,
                };
                if let Err(error) = self.journal(&undo) {
                    if let Some(give_up) = give_up {
                        self.undo(&give_up)?;
                    }
                    return Err(error);
                }
                let path = format!("/var/db/linkd/spread-{destination}.conf");
                self.system
                    .write(&path, &spread_rules(route))
                    .map_err(BackendError)?;
                let anchor = format!("{SPREAD_ANCHOR}{destination}");
                self.run(&["pfctl", "-a", &anchor, "-f", &path])?;
                Ok(undo)
            }
            Action::RemoveSpreadRoute(route) => {
                // There is nothing to put back: the entry that added the rules only takes them away.
                let undo = Undo {
                    action: action.clone(),
                    steps: Vec::new(),
                };
                self.journal(&undo)?;
                for step in stop_spreading(route.destination) {
                    let step: Vec<&str> = step.iter().map(String::as_str).collect();
                    self.run(&step)?;
                }
                Ok(undo)
            }
            Action::MarkUnmanaged { interface } | Action::ReturnToManager { interface } => {
                Err(BackendError(format!(
                    "macOS has no network manager to leave {interface} alone"
                )))
            }
        }
    }
}

impl<S: System> Revert for MacBackend<S> {
    fn undo(&mut self, step: &[String]) -> Result<(), BackendError> {
        let step: Vec<&str> = step.iter().map(String::as_str).collect();
        let ran = self.run(&step);
        match step.as_slice() {
            // `route` exits successfully whatever the kernel did, so the routing table is asked.
            ["route", "-n", "delete", _, network] => {
                let destination = network.trim_end_matches("/32");
                let left = owned_routes(&self.run(NETSTAT_ROUTES)?)
                    .iter()
                    .any(|route| route.destination.to_string() == destination);
                if left {
                    let printed = ran?;
                    return Err(BackendError(format!("still there: {}", printed.trim())));
                }
                Ok(())
            }
            ["route", "-n", "add", ..] => Ok(()),
            // The filter forgets who asked for it when the machine restarts, and it is off then.
            ["pfctl", "-X", token] if ran.is_err() => {
                let held = self.run(FILTER_REFERENCES)?;
                let held = held.split_whitespace().any(|word| word == *token);
                if held { ran.map(|_| ()) } else { Ok(()) }
            }
            ["networksetup", _, port, ..] if ran.is_err() => {
                let ports = self.run(HARDWARE_PORTS)?;
                let there = hardware_ports(&ports).iter().any(|(name, _)| name == port);
                if there { ran.map(|_| ()) } else { Ok(()) }
            }
            _ => ran.map(|_| ()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::plan;
    use link_core::reconcile::reconcile;

    const PORTS: &str = "Hardware Port: Ethernet Adapter (en8)\nDevice: en8\nEthernet Address: aa:bb\n\nHardware Port: Thunderbolt Bridge\nDevice: bridge0\nEthernet Address: 02:00:00:00:00:00\n\nHardware Port: Thunderbolt 1\nDevice: en1\nEthernet Address: 36:ef\n";
    const ROUTE: &str = "   route to: default\ndestination: default\n       mask: default\n    gateway: 203.0.113.1\n  interface: en8\n      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>\n";
    const IFCONFIG_MANUAL: &str = "bridge0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tether 02:00:00:00:00:00\n\tinet6 fe80::1%bridge0 prefixlen 64 secured scopeid 0xd \n\tinet 192.0.2.4 netmask 0xffffff00 broadcast 192.0.2.255\n\tmember: en1 flags=3<LEARNING,DISCOVER>\n\tstatus: active\n";
    const GETINFO_MANUAL: &str =
        "Manual Configuration\nIP address: 192.0.2.4\nSubnet mask: 255.255.255.0\nRouter: (null)\n";
    const PROFILE: &str = r#"{"SPThunderboltDataType":[
      {"_name":"thunderboltusb4_bus_2","receptacle_1_tag":{"current_speed_key":"Up to 40 Gb/s","receptacle_status_key":"receptacle_no_devices_connected"}},
      {"_name":"thunderboltusb4_bus_1","receptacle_1_tag":{"current_speed_key":"40 Gb/s","receptacle_status_key":"receptacle_connected"}}]}"#;

    /// Rows as `netstat` prints them on a Mac, with addresses for documentation, plus one linkd-style
    /// host route through a link-local gateway.
    const NETSTAT: &str = "Routing tables\n\nInternet:\nDestination        Gateway            Flags               Netif Expire\ndefault            203.0.113.1        UGScg                 en8       \n203.0.113          link#27            UCS                   en8      !\n203.0.113.1/32     link#27            UCS                   en8      !\n169.254.9.3        169.254.1.1        UGHS              bridge0       \n";

    /// Real `ioreg -r -c IOPort -d 1 -l -w0` output from an Apple silicon laptop on macOS 27, cut to
    /// the properties that describe the port and its approval (identifiers removed): a USB-C port
    /// with a second Mac attached and usable, the MagSafe port charging, which needs no approval,
    /// and the empty SD slot.
    const IOPORTS_USABLE: &str = r#"+-o Port-USB-C@3  <class AppleTCControllerType10, id 0x0, registered, matched, active, busy 0 (70 ms), retain 32>
    {
      "PortTypeDescription" = "USB-C"
      "ConnectionCount" = 1
      "AuthorizationPending" = No
      "Description" = "Port-USB-C@3"
      "TransportsProvisioned" = ("CC","USB3","USB2")
      "AuthorizationRequired" = Yes
      "TransportsSupported" = ("CC","USB2","USB3","CIO","DisplayPort")
      "UserAuthorizationStatusDescription" = "No Action"
      "UserAuthorizationPending" = No
      "PortDescription" = "Port-USB-C@3"
      "TransportsUnauthorized" = ()
      "ConnectionActive" = Yes
      "PortNumber" = 3
      "TransportsActive" = ("CC","USB3")
      "UserAuthorizationStatus" = 1
    }
    

+-o Port-MagSafe 3@1  <class AppleTCControllerType11, id 0x0, registered, matched, active, busy 0 (58 ms), retain 23>
    {
      "PortTypeDescription" = "MagSafe 3"
      "AuthorizationRequired" = No
      "UserAuthorizationStatusDescription" = "Not Required"
      "ConnectionActive" = Yes
      "PortNumber" = 1
      "TransportsActive" = ("CC")
      "UserAuthorizationStatus" = 0
    }
    

+-o Port-SD Card@1  <class AppleSDXCSlot, id 0x0, registered, matched, active, busy 0 (1 ms), retain 17>
    {
      "AuthorizationPending" = No
      "TransportsUnauthorized" = ()
      "ConnectionActive" = No
      "AuthorizationRequired" = Yes
      "TransportsActive" = ()
      "UserAuthorizationPending" = No
      "PortNumber" = 1
      "PortTypeDescription" = "SD Card"
      "UserAuthorizationStatus" = 1
    }
"#;

    /// SYNTHETIC: [`IOPORTS_USABLE`] with the USB-C port waiting for the user. The property names
    /// and types are the real ones; the values are what Apple's accessory daemon tests for before
    /// it shows the prompt (`docs/macos-accessory-prompts.md`), not a capture of a waiting port.
    fn ioports_waiting() -> String {
        IOPORTS_USABLE.replacen(
            r#""UserAuthorizationPending" = No"#,
            r#""UserAuthorizationPending" = Yes"#,
            1,
        )
    }

    /// SYNTHETIC: the USB-C port after the prompt was dismissed: nothing is pending, and the
    /// transports of the accessory stay unauthorised.
    fn ioports_refused() -> String {
        IOPORTS_USABLE
            .replacen(
                r#""TransportsUnauthorized" = ()"#,
                r#""TransportsUnauthorized" = ("USB2","USB3")"#,
                1,
            )
            .replacen(
                r#""TransportsActive" = ("CC","USB3")"#,
                r#""TransportsActive" = ("CC")"#,
                1,
            )
    }

    struct Fake {
        adapters: std::collections::BTreeMap<String, String>,
        hardware_ports: String,
        ioports: String,
        ifconfig: String,
        getinfo: String,
        ran: Vec<String>,
        /// Every command that changes the host fails.
        refusing: bool,
        /// The main rules of the packet filter, or `None` where it does not answer.
        filter_rules: Option<String>,
        filter_on: bool,
        /// The rules loaded for each address by linkd, as `pfctl` prints them.
        spread: std::collections::BTreeMap<String, String>,
    }

    impl Fake {
        fn manual() -> Self {
            Fake {
                adapters: std::collections::BTreeMap::new(),
                hardware_ports: PORTS.into(),
                ioports: IOPORTS_USABLE.into(),
                ifconfig: IFCONFIG_MANUAL.into(),
                getinfo: GETINFO_MANUAL.into(),
                ran: Vec::new(),
                refusing: false,
                filter_rules: None,
                filter_on: false,
                spread: std::collections::BTreeMap::new(),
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
                ["networksetup", "-listallhardwareports"] => Ok(self.hardware_ports.clone()),
                ["route", "-n", "get", "default"] => Ok(ROUTE.into()),
                ["ifconfig", "bridge0"] => Ok(self.ifconfig.clone()),
                ["networksetup", "-getinfo", _] => Ok(self.getinfo.clone()),
                ["ifconfig", device] if self.adapters.contains_key(*device) => {
                    Ok(self.adapters[*device].clone())
                }
                ["system_profiler", "SPThunderboltDataType", "-json"] => Ok(PROFILE.into()),
                ["ioreg", "-r", "-c", "IOPort", ..] => Ok(self.ioports.clone()),
                ["ifconfig", _] => Ok(String::new()),
                ["sysctl", "-n", "net.inet.ip.forwarding"] => Ok("0\n".into()),
                ["netstat", "-rn", "-f", "inet"] => Ok(NETSTAT.into()),
                ["pfctl", "-s", "rules"] => self
                    .filter_rules
                    .clone()
                    .ok_or_else(|| "pfctl: /dev/pf: Permission denied".into()),
                ["pfctl", "-s", "info"] => Ok(if self.filter_on {
                    "Status: Enabled for 0 days 00:00:12           Debug: Urgent\n".into()
                } else {
                    "Status: Disabled                              Debug: Urgent\n".into()
                }),
                ["pfctl", "-s", "References"] => Ok(PF_REFERENCES.into()),
                ["pfctl", "-a", "com.apple", "-s", "Anchors"] => {
                    let mut anchors = String::from("  com.apple/250.ApplicationFirewall\n");
                    for destination in self.spread.keys() {
                        anchors += &format!("  com.apple/linkd.{destination}\n");
                    }
                    Ok(anchors)
                }
                ["pfctl", "-a", anchor, "-s", "rules"] => {
                    Ok(self.spread[anchor.strip_prefix("com.apple/linkd.").unwrap()].clone())
                }
                _ if self.refusing => Err("refused".into()),
                ["sh", "-c", "exec pfctl -E 2>&1"] => {
                    self.ran.push("pfctl -E".into());
                    Ok("pf enabled\nToken : 6261551520587914475\n".into())
                }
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
        assert_eq!((addr.ip, addr.prefix), (Ipv4Addr::new(192, 0, 2, 4), 24));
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
            "\tinet 192.0.2.4 netmask 0xffffff00 broadcast 192.0.2.255\n",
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
                    ["ioreg", ..] => Ok(String::new()),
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
        assert!(ran.contains(
            &"route -n add -host 169.254.9.4 169.254.1.1 -ifp bridge0 -proto1".to_owned()
        ));
        assert!(ran.contains(&"sysctl -w net.inet.ip.forwarding=1".to_owned()));
    }

    fn own_address() -> RouteEntry {
        RouteEntry {
            destination: Ipv4Addr::new(169, 254, 2, 9),
            via: Ipv4Addr::new(169, 254, 2, 9),
            interface: "en13".into(),
        }
    }

    /// Real `netstat -rn -f inet` rows from macOS 26 with a route linkd installed for a neighbour's
    /// address (`UCS1`), the entries macOS keeps for the host's own address and for the hardware
    /// addresses of two neighbours, one of them resolved through linkd's route, and a route through
    /// a gateway. Interface names replaced.
    const NETSTAT_ON_LINK: &str = "169.254            link#7             UCS                   en0      !\n169.254            link#14            UCSI                 en13      !\n169.254.1.9        2:0:0:0:0:1        UHLSW                 en0   1189\n169.254.2.9        link#14            UHLS1W               en13      !\n169.254.2.9/32     link#14            UCS1                 en13      !\n169.254.14.231/32  link#14            UCS                  en13      !\n169.254.50.1       169.254.2.9        UGHS1                en13       \n";

    #[test]
    fn a_route_to_a_neighbours_own_address_is_told_from_the_ones_macos_keeps() {
        assert_eq!(
            owned_routes(NETSTAT_ON_LINK),
            [
                own_address(),
                RouteEntry {
                    destination: Ipv4Addr::new(169, 254, 50, 1),
                    via: Ipv4Addr::new(169, 254, 2, 9),
                    interface: "en13".into(),
                }
            ]
        );
    }

    #[test]
    fn a_neighbours_own_address_is_pinned_to_its_cable() {
        let mut backend = MacBackend::new(Fake::manual());
        backend.apply(&Action::AddRoute(own_address())).unwrap();
        let add = "route -n add -net 169.254.2.9/32 -interface en13 -cloning -proto1";
        assert!(backend.system.ran.contains(&add.to_owned()));
        let undo = backend.apply(&Action::RemoveRoute(own_address())).unwrap();
        assert!(
            backend
                .system
                .ran
                .contains(&"route -n delete -net 169.254.2.9/32".to_owned())
        );
        assert_eq!(undo.steps[0].join(" "), add, "the undo restores it");
    }

    #[test]
    fn a_route_the_kernel_refuses_is_an_error_though_the_command_succeeds() {
        struct Refusing(Fake);
        impl System for Refusing {
            fn read(&self, p: &str) -> Option<String> {
                self.0.read(p)
            }
            fn write(&mut self, p: &str, c: &str) -> Result<(), String> {
                self.0.write(p, c)
            }
            fn run(&mut self, _: &[&str]) -> Result<String, String> {
                // What macOS prints, with exit status 0, for a route that is already there.
                Ok("add net 169.254.2.9: gateway en13: File exists\n".into())
            }
        }
        let error = MacBackend::new(Refusing(Fake::manual()))
            .apply(&Action::AddRoute(own_address()))
            .unwrap_err();
        assert!(error.0.ends_with(": File exists"), "{}", error.0);
    }

    /// What the backend reports as blocked, given the ports the registry lists and the hardware
    /// ports `networksetup` lists.
    fn blocked(ioports: &str, hardware_ports: &str) -> Vec<String> {
        let mut fake = Fake::manual();
        fake.ioports = ioports.into();
        fake.hardware_ports = hardware_ports.into();
        MacBackend::new(fake)
            .inventory()
            .unwrap()
            .blocked_accessories
    }

    #[test]
    fn a_usable_mac_is_not_blocked_though_networksetup_lists_no_usb_port_for_it() {
        // macOS hides the interface of an attached Mac from `networksetup`, so its absence there
        // says nothing about approval.
        assert!(!PORTS.contains("USB"));
        assert_eq!(blocked(IOPORTS_USABLE, PORTS), Vec::<String>::new());
    }

    #[test]
    fn an_unrelated_usb_lan_adapter_does_not_hide_an_accessory_waiting_for_approval() {
        let ports = format!("Hardware Port: USB 10/100/1000 LAN\nDevice: en9\n\n{PORTS}");
        assert_eq!(
            blocked(&ioports_waiting(), &ports),
            ["Accessory on USB-C port 3"]
        );
    }

    #[test]
    fn an_accessory_the_user_refused_stays_blocked() {
        assert_eq!(
            blocked(&ioports_refused(), PORTS),
            ["Accessory on USB-C port 3"]
        );
    }

    #[test]
    fn a_blocked_accessory_is_reported_on_a_mac_with_no_ethernet_or_bridge_port() {
        assert_eq!(
            blocked(&ioports_waiting(), "Hardware Port: Wi-Fi\nDevice: en0\n"),
            ["Accessory on USB-C port 3"]
        );
    }

    #[test]
    fn approving_or_unplugging_an_accessory_clears_it() {
        let mut fake = Fake::manual();
        fake.ioports = ioports_waiting();
        let mut backend = MacBackend::new(fake);
        assert_eq!(backend.inventory().unwrap().blocked_accessories.len(), 1);
        backend.system.ioports = IOPORTS_USABLE.into();
        assert!(backend.inventory().unwrap().blocked_accessories.is_empty());
        backend.system.ioports = ioports_waiting().replacen(
            r#""ConnectionActive" = Yes"#,
            r#""ConnectionActive" = No"#,
            1,
        );
        assert!(backend.inventory().unwrap().blocked_accessories.is_empty());
    }

    #[test]
    fn each_waiting_port_is_named_and_a_mac_without_these_ports_reports_nothing() {
        let second = ioports_waiting().replace("USB-C@3", "USB-C@1").replacen(
            r#""PortNumber" = 3"#,
            r#""PortNumber" = 1"#,
            1,
        );
        assert_eq!(
            blocked(&format!("{}\n{second}", ioports_waiting()), PORTS),
            ["Accessory on USB-C port 3", "Accessory on USB-C port 1"]
        );
        assert!(blocked("", PORTS).is_empty());
    }

    // SYNTHETIC `ifconfig` text for a wired adapter: the status and inet lines this backend reads.
    const ACTIVE_NO_ADDRESS: &str = "en9: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tether 00:11:22:33:44:55\n\tstatus: active\n";
    const ACTIVE_WITH_ADDRESS: &str = "en9: flags=8863<UP> mtu 1500\n\tether 00:11:22:33:44:55\n\tinet 203.0.113.5 netmask 0xffffff00 broadcast 203.0.113.255\n\tstatus: active\n";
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
    fn wifi_with_a_lease_is_wifi_and_without_one_is_nothing() {
        let lease = "en0: flags=8863<UP> mtu 1500\n\tinet 192.0.2.7 netmask 0xffffff00 broadcast 192.0.2.255\n\tstatus: active\n";
        let inv = MacBackend::new(WithWifi(Fake::manual(), lease))
            .inventory()
            .unwrap();
        let wifi = inv.interfaces.iter().find(|i| i.name == "en0").unwrap();
        assert_eq!(wifi.medium, Some(Medium::Wifi));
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
    fn a_capture_includes_the_ports_and_the_usb_views_of_an_accessory() {
        let mut backend = MacBackend::new(Fake::manual());
        let captures = backend.captures().unwrap();
        let has = |name: &str| {
            captures
                .iter()
                .any(|c| matches!(c, Capture::Command { name: n, .. } if n == name))
        };
        for name in [
            "ioreg-ports",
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

    /// Whether each undo step succeeds, given as its words separated by commas.
    fn undone(refusing: bool, steps: &[&str]) -> Vec<bool> {
        let mut backend = MacBackend::new(Fake {
            refusing,
            ..Fake::manual()
        });
        steps
            .iter()
            .map(|step| {
                let step: Vec<&str> = step.split(',').collect();
                backend.undo(&command(&step)).is_ok()
            })
            .collect()
    }

    #[test]
    fn an_undo_fails_while_the_change_is_there_whatever_the_command_says() {
        let route = "route,-n,delete,-host,169.254.9.3";
        assert!(NETSTAT.contains("169.254.9.3 "));
        assert_eq!(undone(false, &[route]), [false]);
        let steps = [
            route,
            "networksetup,-setv4off,Thunderbolt Bridge",
            "sysctl,-w,net.inet.ip.forwarding=0",
        ];
        assert_eq!(undone(true, &steps), [false; 3]);
    }

    #[test]
    fn an_undo_has_nothing_left_to_do_once_the_port_or_the_route_has_gone() {
        let steps = [
            "route,-n,delete,-net,169.254.2.9/32",
            "route,-n,add,-net,169.254.2.9/32,-interface,en13,-cloning,-proto1",
            "networksetup,-setv4off,USB LAN",
        ];
        assert_eq!(undone(true, &steps), [true; 3]);
    }

    /// The main rules macOS loads from its own `/etc/pf.conf`, and the list of who asked for the packet
    /// filter, as macOS 26 prints them.
    const PF_RULES: &str =
        "scrub-anchor \"com.apple/*\" all fragment reassemble\nanchor \"com.apple/*\" all\n";
    const PF_REFERENCES: &str = "TOKENS:\nPID      Process Name                 TOKEN                    TIMESTAMP\n1684     pfctl                        6261551520587914475      0 days 00:00:00\n";
    /// The rules for one address, as macOS 26 prints them.
    const PF_SPREAD: &str = "pass out route-to { (en8 169.254.1.2), (en9 169.254.7.2) } round-robin inet proto tcp from any to 169.254.1.2 flags S/SA keep state\npass out route-to { (en8 169.254.1.2), (en9 169.254.7.2) } round-robin inet proto udp from any to 169.254.1.2 keep state\npass out route-to { (en8 169.254.1.2), (en9 169.254.7.2) } round-robin inet proto tcp from any to 169.254.1.2 flags SA/SA keep state\n";

    fn spread_to(destination: Ipv4Addr) -> SpreadRoute {
        let hop = |third, interface: &str| NextHop {
            via: Ipv4Addr::new(169, 254, third, 2),
            interface: interface.into(),
        };
        SpreadRoute {
            destination,
            hops: vec![hop(1, "en8"), hop(7, "en9")],
        }
    }

    fn filtering(on: bool) -> Fake {
        Fake {
            filter_rules: Some(PF_RULES.into()),
            filter_on: on,
            ..Fake::manual()
        }
    }

    #[test]
    fn the_filters_rules_for_an_address_are_read_back_as_its_spread_route() {
        let peer = Ipv4Addr::new(169, 254, 1, 2);
        let mut fake = filtering(true);
        fake.spread.insert(peer.to_string(), PF_SPREAD.into());
        fake.spread.insert("169.254.1.3".into(), String::new());
        let mut backend = MacBackend::new(fake);
        assert_eq!(backend.inventory().unwrap().spread, [spread_to(peer)]);
        backend.system.filter_on = false;
        assert_eq!(
            backend.inventory().unwrap().spread,
            [],
            "rules in a filter that is off spread nothing"
        );
    }

    #[test]
    fn flows_are_spread_only_where_the_filter_takes_rules() {
        let without_apples_anchor = "pass out all flags S/SA keep state\n";
        for (rules, spreading) in [
            (Some(PF_RULES), Spreading::PerFlowOverRoutes),
            (Some(without_apples_anchor), Spreading::PerDestination),
            (None, Spreading::PerDestination),
        ] {
            let mut backend = MacBackend::new(Fake {
                filter_rules: rules.map(str::to_owned),
                ..Fake::manual()
            });
            backend.inventory().unwrap();
            assert_eq!(backend.spreading(), Some(spreading), "{rules:?}");
        }
    }

    #[test]
    fn spreading_turns_the_filter_on_once_and_the_undo_gives_it_up() {
        let route = spread_to(Ipv4Addr::new(169, 254, 1, 2));
        let load = "pfctl -a com.apple/linkd.169.254.1.2 -f /var/db/linkd/spread-169.254.1.2.conf";
        let stop = [
            "pfctl -a com.apple/linkd.169.254.1.2 -F rules",
            "pfctl -k 0.0.0.0/0 -k 169.254.1.2",
        ];
        let apply = |on: bool| {
            let mut backend = MacBackend::new(filtering(on));
            let undo = backend
                .apply(&Action::AddSpreadRoute(route.clone()))
                .unwrap();
            let undo: Vec<String> = undo.steps.iter().map(|step| step.join(" ")).collect();
            (backend.system.ran, undo)
        };
        let (ran, undo) = apply(false);
        assert_eq!(ran[0], "pfctl -E");
        assert!(ran[1].starts_with("journal /var/db/linkd/journal"));
        assert_eq!(ran.last().unwrap(), load);
        let rules = spread_rules(&route);
        assert_eq!(spread_hops(&rules), Some(route.hops.clone()));
        let (opened_here, opened_there) = rules.trim_end().split_once('\n').unwrap();
        assert!(!opened_here.contains("flags"), "{opened_here}");
        assert!(opened_there.contains("flags SA/SA"), "{opened_there}");
        assert_eq!(undo[..2], stop);
        assert_eq!(undo[2..], ["pfctl -X 6261551520587914475"]);
        let (ran, undo) = apply(true);
        assert!(!ran.contains(&"pfctl -E".to_owned()));
        assert_eq!(undo, stop);

        let mut backend = MacBackend::new(filtering(true));
        backend.apply(&Action::RemoveSpreadRoute(route)).unwrap();
        assert_eq!(backend.system.ran[1..], stop);
    }

    #[test]
    fn giving_the_filter_up_fails_only_while_the_request_is_held() {
        let steps = [
            "pfctl,-X,6261551520587914475",
            "pfctl,-X,13807629332567056856",
        ];
        assert_eq!(undone(true, &steps), [false, true]);
    }
}
