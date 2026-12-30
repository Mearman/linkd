//! Linux backend: reads interfaces from `ip -j`, sysfs and `nmcli`, and applies planner actions
//! through `ip` and NetworkManager's drop-in directory.
//!
//! Every host interaction goes through [`System`], so the parsing and the apply logic are tested
//! against captured output without touching a machine.

use link_core::journal::{self, command};
use link_core::reconcile::{Backend, BackendError, Capture, Revert, Spreading, Undo};
use link_core::system::System;
use link_core::{
    Action, Address, AddressSource, Interface, Inventory, Medium, NextHop, RdmaPort, RouteEntry,
    SpreadRoute,
};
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

/// The commands the inventory runs, shared with the capture so a capture is the inventory's exact input.
const IP_ADDR: &[&str] = &["ip", "-j", "addr"];
const IP_ROUTE_DEFAULT: &[&str] = &["ip", "-j", "route", "show", "default"];
const NMCLI_DEVICES: &[&str] = &["nmcli", "-t", "-f", "DEVICE,STATE", "device"];
const SYSCTL_FORWARD: &[&str] = &["sysctl", "-n", "net.ipv4.ip_forward"];

/// The kernel routing protocol number linkd tags its routes with, so it can list and remove its
/// own routes and never touch anyone else's.
pub const ROUTE_PROTOCOL: &str = "99";

const IP_ROUTE_OWNED: &[&str] = &["ip", "-j", "route", "show", "proto", ROUTE_PROTOCOL];

/// The hash policy that makes a multipath route spread flows by their transport ports as well as
/// their addresses; with the default policy every flow between two hosts takes one next hop.
const MULTIPATH_HASH: &str = "net.ipv4.fib_multipath_hash_policy";
const MULTIPATH_HASH_L4: &str = "1";

/// A route linkd owns as `ip -j route` prints it: a single next hop carries `gateway` and `dev`, a
/// route to an address on the link carries `dev` alone, and a multipath route carries them per entry of `nexthops` instead.
#[derive(Deserialize)]
struct OwnedRoute {
    dst: String,
    gateway: Option<String>,
    dev: Option<String>,
    #[serde(default)]
    nexthops: Vec<OwnedNextHop>,
}

#[derive(Deserialize)]
struct OwnedNextHop {
    gateway: String,
    dev: String,
}

/// The `ip route replace` arguments that install a single route. A neighbour's own address is on
/// the link, so its route names the interface and no gateway.
fn route_arguments(route: &RouteEntry) -> Vec<String> {
    let destination = format!("{}/32", route.destination);
    let via = route.via.to_string();
    let hop: &[&str] = if route.is_on_link() {
        &["dev", &route.interface, "scope", "link"]
    } else {
        &["via", &via, "dev", &route.interface]
    };
    [
        &["ip", "route", "replace", &destination],
        hop,
        &["proto", ROUTE_PROTOCOL],
    ]
    .concat()
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// The `ip route replace` arguments that install a spread route with equal weights.
fn spread_arguments(route: &SpreadRoute) -> Vec<String> {
    let mut argv: Vec<String> = ["ip", "route", "replace"]
        .into_iter()
        .map(String::from)
        .collect();
    argv.push(format!("{}/32", route.destination));
    argv.push("proto".into());
    argv.push(ROUTE_PROTOCOL.into());
    for hop in &route.hops {
        for word in [
            "nexthop",
            "via",
            &hop.via.to_string(),
            "dev",
            &hop.interface,
            "weight",
            "1",
        ] {
            argv.push(word.into());
        }
    }
    argv
}

/// The drop-in that tells NetworkManager to leave an interface alone. Its presence is the record that
/// linkd took the interface, so it outlives the daemon.
fn unmanaged_drop_in(interface: &str) -> String {
    format!("/etc/NetworkManager/conf.d/90-linkd-{interface}.conf")
}

const NM_RELOAD: &[&str] = &["nmcli", "general", "reload", "conf"];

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
        } else if uevent.lines().any(|l| l == "DRIVER=mlx5_core") {
            Some(Medium::DirectEthernet)
        } else {
            None
        }
    }

    /// Whether the interface is a physical wired Ethernet NIC: Ethernet framing, a hardware
    /// device behind it, and none of the virtual or wireless kinds, which carry a `DEVTYPE`.
    fn is_wired_ethernet(&self, interface: &str) -> bool {
        let net = format!("/sys/class/net/{interface}");
        self.system
            .read(&format!("{net}/type"))
            .is_some_and(|t| t.trim() == "1")
            && self
                .system
                .read(&format!("{net}/uevent"))
                .is_some_and(|u| !u.lines().any(|l| l.starts_with("DEVTYPE=")))
            && self.system.read(&format!("{net}/device/uevent")).is_some()
    }

    /// Whether the interface is a wireless NIC, which the kernel marks `DEVTYPE=wlan`.
    fn is_wifi(&self, interface: &str) -> bool {
        self.system
            .read(&format!("/sys/class/net/{interface}/uevent"))
            .is_some_and(|u| u.lines().any(|l| l == "DEVTYPE=wlan"))
    }

    fn speed_mbps(&self, interface: &str) -> Option<u32> {
        self.system
            .read(&format!("/sys/class/net/{interface}/speed"))?
            .trim()
            .parse()
            .ok()
    }

    /// The names in a directory, or none when it does not exist. A directory that exists but
    /// cannot be listed is an error.
    fn entries(&mut self, path: &str) -> Result<Vec<String>, BackendError> {
        if self.system.run(&["test", "-d", path]).is_err() {
            return Ok(Vec::new());
        }
        let listing = self.system.run(&["ls", path]).map_err(BackendError)?;
        Ok(listing.lines().map(str::to_owned).collect())
    }

    /// Every RDMA port the kernel lists, with the RoCE v2 addresses each port's table holds.
    fn rdma_ports(&mut self) -> Result<Vec<RdmaPort>, BackendError> {
        let root = "/sys/class/infiniband";
        let mut ports = Vec::new();
        for device in self.entries(root)? {
            let netdevs = self.entries(&format!("{root}/{device}/device/net"))?;
            let Some(interface) = netdevs.first().cloned() else {
                continue;
            };
            for number in self.entries(&format!("{root}/{device}/ports"))? {
                let base = format!("{root}/{device}/ports/{number}");
                let read = |name: &str| self.system.read(&format!("{base}/{name}"));
                let state = read("state")
                    .and_then(|t| t.split_once(": ").map(|(_, s)| s.trim().to_owned()))
                    .ok_or_else(|| BackendError(format!("{base}/state is unreadable")))?;
                let ethernet = read("link_layer").is_some_and(|t| t.trim() == "Ethernet");
                let rate_gbps = read("rate")
                    .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
                    .map(|g| g.round() as u32);
                let mut roce_v2_addresses = Vec::new();
                for index in self.entries(&format!("{base}/gid_attrs/types"))? {
                    let is_v2 = self
                        .system
                        .read(&format!("{base}/gid_attrs/types/{index}"))
                        .is_some_and(|t| t.trim() == "RoCE v2");
                    let gid = self.system.read(&format!("{base}/gids/{index}"));
                    if let (true, Some(address)) = (is_v2, gid.and_then(|g| ipv4_from_gid(&g))) {
                        roce_v2_addresses.push(address);
                    }
                }
                ports.push(RdmaPort {
                    device: device.clone(),
                    port: number
                        .parse()
                        .map_err(|_| BackendError(format!("{base}: port number")))?,
                    interface: interface.clone(),
                    state,
                    ethernet,
                    rate_gbps,
                    roce_v2_addresses,
                });
            }
        }
        Ok(ports)
    }

    /// Records the change before it is made, so a crash after the change can still be reverted.
    fn journal(&mut self, undo: &Undo) -> Result<(), BackendError> {
        journal::append(&mut self.system, JOURNAL_PATH, undo).map_err(BackendError)
    }
}

/// The IPv4 address in a GID of the IPv4-mapped form `0000:...:ffff:aabb:ccdd`, or `None` for any
/// other GID (a link-local IPv6 one, for example).
fn ipv4_from_gid(gid: &str) -> Option<Ipv4Addr> {
    let groups: Vec<u16> = gid
        .trim()
        .split(':')
        .map(|g| u16::from_str_radix(g, 16))
        .collect::<Result<_, _>>()
        .ok()?;
    match groups.as_slice() {
        [0, 0, 0, 0, 0, 0xffff, high, low] => {
            let [a, b] = high.to_be_bytes();
            let [c, d] = low.to_be_bytes();
            Some(Ipv4Addr::new(a, b, c, d))
        }
        _ => None,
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
        let addrs: Vec<IpAddrEntry> =
            serde_json::from_str(&self.system.run(IP_ADDR).map_err(BackendError)?)
                .map_err(|e| BackendError(format!("ip -j addr: {e}")))?;
        let routes: Vec<IpRouteEntry> =
            serde_json::from_str(&self.system.run(IP_ROUTE_DEFAULT).map_err(BackendError)?)
                .map_err(|e| BackendError(format!("ip -j route: {e}")))?;
        // nmcli is absent on a headless host and fails while NetworkManager is not running; in
        // both cases nothing is managed, so there is nothing to leave alone.
        let nm = self.system.run(NMCLI_DEVICES).unwrap_or_default();
        let managed = |name: &str| {
            nm.lines()
                .filter_map(|l| l.split_once(':'))
                .any(|(device, state)| device == name && !state.starts_with("unmanaged"))
        };
        let in_use = |name: &str| {
            nm.lines()
                .filter_map(|l| l.split_once(':'))
                .any(|(device, state)| {
                    device == name
                        && (state.starts_with("connected") || state.starts_with("connecting"))
                })
        };
        let returnable = addrs
            .iter()
            .map(|entry| entry.ifname.clone())
            .filter(|name| {
                self.system.read(&unmanaged_drop_in(name)).is_some() && self.medium(name).is_none()
            })
            .collect();
        let interfaces = addrs
            .into_iter()
            .map(|entry| {
                // A link-local address wins over a lease listed beside it: it is the one the
                // direct link uses, and reporting it keeps the planner from adding a second.
                let inet = |link_local: bool| {
                    entry.addr_info.iter().find_map(|a| {
                        let ip: Ipv4Addr = a.local.parse().ok()?;
                        (a.family == "inet" && ip_is_link_local(ip) == link_local)
                            .then_some((ip, a.prefixlen))
                    })
                };
                let address = inet(true).or_else(|| inet(false)).map(|(ip, prefix)| {
                    let source = if ip_is_link_local(ip) {
                        AddressSource::Automatic
                    } else {
                        AddressSource::Manual
                    };
                    (Address { ip, prefix }, source)
                });
                let carrier = entry.operstate == "UP";
                let default_route = routes
                    .iter()
                    .any(|r| r.dev.as_deref() == Some(&entry.ifname));
                // A wired NIC with a cable that the network manager does not run is a direct-link
                // candidate while it holds nothing but link-local addressing: no address and no
                // default route (nothing has claimed it), or linkd's own link-local address, which
                // it keeps whether or not a lease has since arrived beside it. A NIC whose only
                // address is a lease, or that carries the default route without one of ours, is on
                // a LAN and is left alone.
                let link_local = address.is_some_and(|(a, _)| a.is_link_local());
                let unclaimed = address.is_none() && !default_route;
                let free = carrier
                    && (link_local || unclaimed)
                    && !in_use(&entry.ifname)
                    && self.is_wired_ethernet(&entry.ifname);
                // A physical wired or wireless interface with a routable address is a LAN or Wi-Fi
                // segment, offered only as a fallback behind every cable. A bridge, a veth, a VPN
                // or any other virtual interface carries a DEVTYPE or no device and is not one.
                let on_network = carrier && address.is_some_and(|(a, _)| !a.is_link_local());
                let lan = on_network && self.is_wired_ethernet(&entry.ifname);
                let wifi = on_network && self.is_wifi(&entry.ifname);
                Interface {
                    medium: self
                        .medium(&entry.ifname)
                        .or(free.then_some(Medium::DirectEthernet))
                        .or(lan.then_some(Medium::Lan))
                        .or(wifi.then_some(Medium::Wifi)),
                    carrier,
                    address,
                    default_route,
                    speed_mbps: self.speed_mbps(&entry.ifname),
                    manager_owned: managed(&entry.ifname),
                    name: entry.ifname,
                }
            })
            .collect();
        let forwarding = self
            .system
            .run(SYSCTL_FORWARD)
            .map_err(BackendError)?
            .trim()
            == "1";
        let owned: Vec<OwnedRoute> =
            serde_json::from_str(&self.system.run(IP_ROUTE_OWNED).map_err(BackendError)?)
                .map_err(|e| BackendError(format!("ip -j route proto: {e}")))?;
        let mut routes = Vec::new();
        let mut spread = Vec::new();
        for route in owned {
            let Ok(destination) = route.dst.trim_end_matches("/32").parse::<Ipv4Addr>() else {
                continue;
            };
            if route.nexthops.is_empty() {
                // A route with no gateway leads to an address on the link itself.
                let via = match route.gateway {
                    Some(gateway) => gateway.parse().ok(),
                    None => Some(destination),
                };
                if let (Some(via), Some(interface)) = (via, route.dev) {
                    routes.push(RouteEntry {
                        destination,
                        via,
                        interface,
                    });
                }
                continue;
            }
            let mut hops: Vec<NextHop> = route
                .nexthops
                .into_iter()
                .filter_map(|hop| {
                    Some(NextHop {
                        via: hop.gateway.parse().ok()?,
                        interface: hop.dev,
                    })
                })
                .collect();
            hops.sort();
            spread.push(SpreadRoute { destination, hops });
        }
        let rdma = self.rdma_ports()?;
        Ok(Inventory {
            interfaces,
            rdma,
            forwarding,
            routes,
            spread,
            returnable,
            ..Inventory::default()
        })
    }

    fn spreading(&self) -> Option<Spreading> {
        Some(Spreading::PerFlow)
    }

    fn captures(&mut self) -> Result<Vec<Capture>, BackendError> {
        let mut captures = vec![
            Capture::command("ip-addr.json", IP_ADDR),
            Capture::command("ip-route-default.json", IP_ROUTE_DEFAULT),
            Capture::command("ip-route-owned.json", IP_ROUTE_OWNED),
            Capture::command("ip-forward", SYSCTL_FORWARD),
            Capture::command("nmcli-device", NMCLI_DEVICES),
            Capture::command(
                "nm-active",
                &[
                    "nmcli",
                    "-t",
                    "-f",
                    "NAME,DEVICE,TYPE",
                    "connection",
                    "show",
                    "--active",
                ],
            ),
            Capture::command("kernel", &["uname", "-srm"]),
        ];
        for interface in self.entries("/sys/class/net")? {
            if interface == "lo" {
                continue;
            }
            for file in [
                "type",
                "uevent",
                "operstate",
                "carrier",
                "speed",
                "device/uevent",
            ] {
                captures.push(Capture::file(
                    &format!("net-{interface}/{file}"),
                    &format!("/sys/class/net/{interface}/{file}"),
                ));
            }
            captures.push(Capture::file(
                &format!("net-{interface}/nm-drop-in"),
                &unmanaged_drop_in(&interface),
            ));
            captures.push(Capture::command(
                &format!("ethtool-{interface}"),
                &["ethtool", &interface],
            ));
        }
        let root = "/sys/class/infiniband";
        for device in self.entries(root)? {
            for port in self.entries(&format!("{root}/{device}/ports"))? {
                let base = format!("{root}/{device}/ports/{port}");
                for file in ["state", "link_layer", "rate"] {
                    captures.push(Capture::file(
                        &format!("infiniband/{device}/{port}/{file}"),
                        &format!("{base}/{file}"),
                    ));
                }
                for table in ["gids", "gid_attrs/types"] {
                    for index in self.entries(&format!("{base}/{table}"))? {
                        captures.push(Capture::file(
                            &format!("infiniband/{device}/{port}/{table}/{index}"),
                            &format!("{base}/{table}/{index}"),
                        ));
                    }
                }
            }
        }
        Ok(captures)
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
                let argv = route_arguments(route);
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                self.system.run(&argv).map_err(BackendError)?;
                Ok(undo)
            }
            Action::RemoveRoute(route) => {
                let destination = format!("{}/32", route.destination);
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![route_arguments(route)],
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
            Action::AddSpreadRoute(route) => {
                let destination = format!("{}/32", route.destination);
                let mut steps = vec![command(&[
                    "ip",
                    "route",
                    "del",
                    &destination,
                    "proto",
                    ROUTE_PROTOCOL,
                ])];
                let prior = self
                    .system
                    .run(&["sysctl", "-n", MULTIPATH_HASH])
                    .map_err(BackendError)?;
                let prior = prior.trim().to_string();
                if prior != MULTIPATH_HASH_L4 {
                    steps.push(command(&[
                        "sysctl",
                        "-w",
                        &format!("{MULTIPATH_HASH}={prior}"),
                    ]));
                }
                let undo = Undo {
                    action: action.clone(),
                    steps,
                };
                self.journal(&undo)?;
                if prior != MULTIPATH_HASH_L4 {
                    self.system
                        .run(&[
                            "sysctl",
                            "-w",
                            &format!("{MULTIPATH_HASH}={MULTIPATH_HASH_L4}"),
                        ])
                        .map_err(BackendError)?;
                }
                let argv = spread_arguments(route);
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                self.system.run(&argv).map_err(BackendError)?;
                Ok(undo)
            }
            Action::RemoveSpreadRoute(route) => {
                let destination = format!("{}/32", route.destination);
                let restore = spread_arguments(route);
                let restore: Vec<&str> = restore.iter().map(String::as_str).collect();
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&restore)],
                };
                self.journal(&undo)?;
                self.system
                    .run(&["ip", "route", "del", &destination, "proto", ROUTE_PROTOCOL])
                    .map_err(BackendError)?;
                Ok(undo)
            }
            Action::MarkUnmanaged { interface } => {
                let path = unmanaged_drop_in(interface);
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![command(&["rm", "-f", &path]), command(NM_RELOAD)],
                };
                self.journal(&undo)?;
                self.system
                    .write(
                        &path,
                        &format!("[keyfile]\nunmanaged-devices=interface-name:{interface}\n"),
                    )
                    .map_err(BackendError)?;
                self.system.run(NM_RELOAD).map_err(BackendError)?;
                // NetworkManager sets an interface down when it lets go of it, and has done so by the
                // time the reload returns.
                self.system
                    .run(&["ip", "link", "set", "dev", interface, "up"])
                    .map_err(BackendError)?;
                Ok(undo)
            }
            Action::ReturnToManager { interface } => {
                let address = link_local_address(&self.machine, interface);
                let cidr = format!("{address}/{LINK_LOCAL_PREFIX}");
                let addrs: Vec<IpAddrEntry> =
                    serde_json::from_str(&self.system.run(IP_ADDR).map_err(BackendError)?)
                        .map_err(|e| BackendError(format!("ip -j addr: {e}")))?;
                let addressed = addrs
                    .iter()
                    .filter(|entry| entry.ifname == *interface)
                    .flat_map(|entry| &entry.addr_info)
                    .any(|a| a.local == address.to_string());
                // Reverting runs the entries of the earlier changes after this one. They delete the
                // address, which fails if it is not there, and the drop-in, which does not, so only
                // the address has to be put back for them.
                let undo = Undo {
                    action: action.clone(),
                    steps: if addressed {
                        vec![command(&["ip", "addr", "replace", &cidr, "dev", interface])]
                    } else {
                        Vec::new()
                    },
                };
                self.journal(&undo)?;
                // The address goes first: NetworkManager takes an interface that already has one as
                // configured by someone else, and does not ask for a lease on it.
                if addressed {
                    self.system
                        .run(&["ip", "addr", "del", &cidr, "dev", interface])
                        .map_err(BackendError)?;
                }
                // NetworkManager stops trying a profile that has failed often enough, as it does while
                // the cable leads to a peer, until it sees the carrier change. The cable was changed
                // while it was not looking, so it is shown the carrier coming back now.
                let link = |state| ["ip", "link", "set", "dev", interface, state];
                self.system.run(&link("down")).map_err(BackendError)?;
                self.system
                    .run(&["rm", "-f", &unmanaged_drop_in(interface)])
                    .map_err(BackendError)?;
                let reloaded = self.system.run(NM_RELOAD);
                // Also when the reload failed, or the interface would stay down.
                self.system.run(&link("up")).map_err(BackendError)?;
                reloaded.map_err(BackendError)?;
                Ok(undo)
            }
        }
    }
}

impl<S: System> LinuxBackend<S> {
    /// Whether an undo step has nothing left to do, by what the host holds now. The kernel takes an
    /// interface's addresses and routes away with it, and `ip` fails for each of them from then on.
    fn is_undone(&mut self, step: &[&str]) -> Result<bool, BackendError> {
        match step {
            ["ip", "addr" | "route", "replace", ..] => Ok(true),
            ["ip", "addr", "del", cidr, "dev", interface] => {
                let addrs: Vec<IpAddrEntry> =
                    serde_json::from_str(&self.system.run(IP_ADDR).map_err(BackendError)?)
                        .map_err(|e| BackendError(format!("ip -j addr: {e}")))?;
                Ok(!addrs
                    .iter()
                    .filter(|entry| entry.ifname == *interface)
                    .flat_map(|entry| &entry.addr_info)
                    .any(|a| format!("{}/{}", a.local, a.prefixlen) == *cidr))
            }
            ["ip", "route", "del", destination, rest @ ..] => {
                let routes: Vec<OwnedRoute> =
                    serde_json::from_str(&self.system.run(IP_ROUTE_OWNED).map_err(BackendError)?)
                        .map_err(|e| BackendError(format!("ip -j route proto: {e}")))?;
                let device = match rest {
                    ["dev", device, ..] => Some(*device),
                    _ => None,
                };
                Ok(!routes.iter().any(|route| {
                    route.dst.trim_end_matches("/32") == destination.trim_end_matches("/32")
                        && (device.is_none() || route.dev.as_deref() == device)
                }))
            }
            _ => Ok(false),
        }
    }
}

impl<S: System> Revert for LinuxBackend<S> {
    fn undo(&mut self, step: &[String]) -> Result<(), BackendError> {
        let step: Vec<&str> = step.iter().map(String::as_str).collect();
        match self.system.run(&step) {
            Err(_) if self.is_undone(&step)? => Ok(()),
            ran => ran.map(|_| ()).map_err(BackendError),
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

    /// Captured from a DGX Spark with a Mac on the USB-C port (cdc_ncm) and an uplink on eth0.
    const IP_ADDR: &str = r#"[
      {"ifname":"lo","operstate":"UNKNOWN","addr_info":[{"family":"inet","local":"127.0.0.1","prefixlen":8}]},
      {"ifname":"eth0","operstate":"UP","addr_info":[{"family":"inet","local":"203.0.113.7","prefixlen":24}]},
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
        dirs: BTreeMap<String, String>,
        nmcli_missing: bool,
        /// Every command that changes the host fails.
        refusing: bool,
    }

    impl Fake {
        fn with_ncm_link(speed: &str) -> Self {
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
                ["nmcli", "-t", "-f", "DEVICE,STATE", "device"] if self.nmcli_missing => {
                    Err("nmcli: No such file or directory".into())
                }
                ["nmcli", "-t", "-f", "DEVICE,STATE", "device"] => Ok(self.nmcli.clone()),
                ["test", "-d", path] => {
                    if self.dirs.contains_key(*path) {
                        Ok(String::new())
                    } else {
                        Err("no such directory".into())
                    }
                }
                ["ls", path] => self
                    .dirs
                    .get(*path)
                    .cloned()
                    .ok_or_else(|| "no such directory".into()),
                ["sysctl", "-n", "net.ipv4.ip_forward"] => Ok(self.forwarding.clone()),
                ["sysctl", "-n", "net.ipv4.fib_multipath_hash_policy"] => Ok("0\n".into()),
                ["ip", "-j", "route", "show", "proto", "99"] => Ok(self.owned_routes.clone()),
                _ if self.refusing => Err("refused".into()),
                other => {
                    self.events.push(other.join(" "));
                    Ok(String::new())
                }
            }
        }
    }

    #[test]
    fn inventory_classifies_the_ncm_link_and_leaves_the_uplink_alone() {
        let mut backend = LinuxBackend::new(Fake::with_ncm_link("10000\n"), "host-a");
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
        let mut backend = LinuxBackend::new(Fake::with_ncm_link("10000\n"), "host-a");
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
        let mut fake = Fake::with_ncm_link("10000\n");
        fake.ip_addr = IP_ADDR.replace(
            r#""ifname":"enx0a1b2c3d4e5f","operstate":"UP","addr_info":[]"#,
            r#""ifname":"enx0a1b2c3d4e5f","operstate":"UP","addr_info":[{"family":"inet","local":"169.254.3.9","prefixlen":16}]"#,
        );
        fake.nmcli = "eth0:connected\nenx0a1b2c3d4e5f:unmanaged\n".into();
        let mut backend = LinuxBackend::new(fake, "host-a");
        assert!(reconcile(&mut backend).unwrap().applied.is_empty());
    }

    #[test]
    fn a_link_that_trained_only_usb2_is_diagnosed() {
        let mut backend = LinuxBackend::new(Fake::with_ncm_link("480\n"), "host-a");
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
        let a = link_local_address("host-a", "enx1");
        assert_eq!(a, link_local_address("host-a", "enx1"));
        assert_ne!(a, link_local_address("host-b", "enx1"));
        assert!(a.is_link_local());
        assert!(a.octets()[2] != 0 && a.octets()[3] != 0);
    }

    #[test]
    fn owned_routes_and_forwarding_are_read_and_a_relay_is_configured_through_the_journal() {
        use link_core::DesiredRouting;
        use link_core::reconcile::reconcile_routing;
        let mut fake = Fake::with_ncm_link("10000\n");
        fake.owned_routes =
            r#"[{"dst":"169.254.9.9","gateway":"169.254.1.1","dev":"enx0a1b2c3d4e5f","protocol":"99"}]"#
                .into();
        let mut backend = LinuxBackend::new(fake, "host-a");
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
            ..DesiredRouting::default()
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

    #[test]
    fn a_neighbours_own_address_is_routed_on_the_link_it_belongs_to() {
        let route = RouteEntry {
            destination: Ipv4Addr::new(169, 254, 2, 2),
            via: Ipv4Addr::new(169, 254, 2, 2),
            interface: "cab1".into(),
        };
        let mut fake = Fake::with_ncm_link("10000\n");
        fake.owned_routes =
            r#"[{"dst":"169.254.2.2","dev":"cab1","protocol":"99","scope":"link","flags":[]}]"#
                .into();
        let mut backend = LinuxBackend::new(fake, "host-a");
        assert_eq!(backend.inventory().unwrap().routes, vec![route.clone()]);
        backend.apply(&Action::AddRoute(route.clone())).unwrap();
        let install = "ip route replace 169.254.2.2/32 dev cab1 scope link proto 99";
        assert!(backend.system.events.iter().any(|e| e == install));
        let undo = backend.apply(&Action::RemoveRoute(route)).unwrap();
        assert_eq!(undo.steps[0].join(" "), install, "the undo restores it");
    }

    fn spread_route() -> SpreadRoute {
        SpreadRoute {
            destination: Ipv4Addr::new(192, 0, 2, 9),
            hops: vec![
                NextHop {
                    via: Ipv4Addr::new(169, 254, 1, 2),
                    interface: "cab0".into(),
                },
                NextHop {
                    via: Ipv4Addr::new(169, 254, 2, 2),
                    interface: "cab1".into(),
                },
            ],
        }
    }

    #[test]
    fn a_multipath_route_is_read_as_a_spread_route_and_a_single_route_is_not() {
        let mut fake = Fake::with_ncm_link("10000\n");
        // The shape `ip -j route show proto 99` prints: next hops are nested, not top-level.
        fake.owned_routes = r#"[
            {"dst":"192.0.2.9","protocol":"99","flags":[],"nexthops":[
                {"gateway":"169.254.2.2","dev":"cab1","weight":1,"flags":[]},
                {"gateway":"169.254.1.2","dev":"cab0","weight":1,"flags":[]}]},
            {"dst":"192.0.2.7","gateway":"169.254.1.2","dev":"cab0","protocol":"99","flags":[]}]"#
            .into();
        let inventory = LinuxBackend::new(fake, "host-a").inventory().unwrap();
        assert_eq!(inventory.spread, vec![spread_route()]);
        assert_eq!(inventory.routes.len(), 1);
        assert_eq!(inventory.routes[0].destination, Ipv4Addr::new(192, 0, 2, 7));
    }

    #[test]
    fn a_spread_route_is_installed_as_one_weighted_multipath_route_and_undone_through_the_journal()
    {
        let mut backend = LinuxBackend::new(Fake::with_ncm_link("10000\n"), "host-a");
        let undo = backend
            .apply(&Action::AddSpreadRoute(spread_route()))
            .unwrap();
        let events = &backend.system.events;
        for expected in [
            "sysctl -w net.ipv4.fib_multipath_hash_policy=1",
            "ip route replace 192.0.2.9/32 proto 99 nexthop via 169.254.1.2 dev cab0 weight 1 nexthop via 169.254.2.2 dev cab1 weight 1",
        ] {
            assert!(events.iter().any(|e| e == expected), "missing {expected}");
        }
        let undone: Vec<String> = undo.steps.iter().map(|s| s.join(" ")).collect();
        assert_eq!(
            undone,
            [
                "ip route del 192.0.2.9/32 proto 99",
                "sysctl -w net.ipv4.fib_multipath_hash_policy=0"
            ]
        );
        assert!(backend.system.files[JOURNAL_PATH].contains("fib_multipath_hash_policy=0"));
    }

    #[test]
    fn removing_a_spread_route_deletes_it_and_the_journal_can_put_it_back() {
        let mut backend = LinuxBackend::new(Fake::with_ncm_link("10000\n"), "host-a");
        let undo = backend
            .apply(&Action::RemoveSpreadRoute(spread_route()))
            .unwrap();
        assert!(
            backend
                .system
                .events
                .iter()
                .any(|e| e == "ip route del 192.0.2.9/32 proto 99")
        );
        assert!(
            undo.steps[0]
                .join(" ")
                .starts_with("ip route replace 192.0.2.9/32 proto 99 nexthop")
        );
    }

    // SYNTHETIC: the sysfs layout the kernel's stable ABI documents for an RDMA port, with a
    // RoCE v2 table entry holding the IPv4-mapped form of the interface address. Not captured.
    fn connectx(address_gid: &str, state: &str) -> Fake {
        let mut fake = Fake::with_ncm_link("10000\n");
        let base = "/sys/class/infiniband/rocep1s0f1";
        for (dir, listing) in [
            ("/sys/class/infiniband", "rocep1s0f1\n"),
            (
                "/sys/class/infiniband/rocep1s0f1/device/net",
                "enp1s0f1np1\n",
            ),
            ("/sys/class/infiniband/rocep1s0f1/ports", "1\n"),
            (
                "/sys/class/infiniband/rocep1s0f1/ports/1/gid_attrs/types",
                "0\n1\n",
            ),
        ] {
            fake.dirs.insert(dir.into(), listing.into());
        }
        for (file, text) in [
            ("ports/1/state", format!("{state}\n")),
            ("ports/1/link_layer", "Ethernet\n".into()),
            ("ports/1/rate", "200 Gb/sec (4X HDR)\n".into()),
            ("ports/1/gid_attrs/types/0", "IB/RoCE v1\n".into()),
            ("ports/1/gid_attrs/types/1", "RoCE v2\n".into()),
            (
                "ports/1/gids/0",
                "fe80:0000:0000:0000:0000:0000:0000:0001\n".into(),
            ),
            ("ports/1/gids/1", format!("{address_gid}\n")),
        ] {
            fake.files.insert(format!("{base}/{file}"), text);
        }
        fake.files.insert(
            "/sys/class/net/enp1s0f1np1/device/uevent".into(),
            "DRIVER=mlx5_core\n".into(),
        );
        fake.ip_addr = r#"[{"ifname":"enp1s0f1np1","operstate":"UP","addr_info":[{"family":"inet","local":"169.254.7.7","prefixlen":16}]}]"#.into();
        fake.nmcli = "enp1s0f1np1:unmanaged\n".into();
        fake
    }

    #[test]
    fn a_connectx_port_is_classified_and_its_rdma_state_read() {
        let mut backend = LinuxBackend::new(
            connectx("0000:0000:0000:0000:0000:ffff:a9fe:0707", "4: ACTIVE"),
            "host-a",
        );
        let inventory = backend.inventory().unwrap();
        assert_eq!(inventory.interfaces[0].medium, Some(Medium::DirectEthernet));
        let port = &inventory.rdma[0];
        assert_eq!((port.device.as_str(), port.port), ("rocep1s0f1", 1));
        assert_eq!(port.interface, "enp1s0f1np1");
        assert_eq!(port.state, "ACTIVE");
        assert!(port.ethernet);
        assert_eq!(port.rate_gbps, Some(200));
        assert_eq!(port.roce_v2_addresses, vec![Ipv4Addr::new(169, 254, 7, 7)]);
        assert!(link_core::plan(&inventory).diagnoses.is_empty());
    }

    #[test]
    fn an_active_port_whose_v2_entry_has_another_address_is_diagnosed() {
        let mut backend = LinuxBackend::new(
            connectx("0000:0000:0000:0000:0000:ffff:c000:0201", "4: ACTIVE"),
            "host-a",
        );
        let inventory = backend.inventory().unwrap();
        assert!(matches!(
            link_core::plan(&inventory).diagnoses[0],
            link_core::Diagnosis::RdmaAddressMissing { .. }
        ));
    }

    #[test]
    fn a_port_still_initialising_is_diagnosed_and_a_host_without_rdma_reports_none() {
        let mut backend = LinuxBackend::new(
            connectx("0000:0000:0000:0000:0000:ffff:a9fe:0707", "2: INIT"),
            "host-a",
        );
        let inventory = backend.inventory().unwrap();
        assert!(matches!(
            link_core::plan(&inventory).diagnoses[0],
            link_core::Diagnosis::RdmaPortNotActive { .. }
        ));
        assert!(
            LinuxBackend::new(Fake::with_ncm_link("10000\n"), "host-a")
                .inventory()
                .unwrap()
                .rdma
                .is_empty()
        );
    }

    #[test]
    fn gids_convert_only_when_ipv4_mapped() {
        assert_eq!(
            ipv4_from_gid("0000:0000:0000:0000:0000:ffff:c633:640b"),
            Some(Ipv4Addr::new(198, 51, 100, 11))
        );
        assert_eq!(
            ipv4_from_gid("fe80:0000:0000:0000:0000:0000:0000:0001"),
            None
        );
        assert_eq!(ipv4_from_gid("not a gid"), None);
    }

    // SYNTHETIC: a plain wired NIC as sysfs describes one (type 1, no DEVTYPE, a device behind it).
    fn plain_nic(address: &str, nm_state: &str, devtype: &str) -> Fake {
        let mut fake = Fake::with_ncm_link("10000\n");
        fake.files
            .insert("/sys/class/net/enp3s0/type".into(), "1\n".into());
        fake.files.insert(
            "/sys/class/net/enp3s0/uevent".into(),
            format!("INTERFACE=enp3s0\n{devtype}"),
        );
        fake.files.insert(
            "/sys/class/net/enp3s0/device/uevent".into(),
            "DRIVER=r8169\n".into(),
        );
        fake.ip_addr =
            format!(r#"[{{"ifname":"enp3s0","operstate":"UP","addr_info":[{address}]}}]"#);
        fake.nmcli = format!("enp3s0:{nm_state}\n");
        fake
    }

    fn medium_of(fake: Fake) -> Option<Medium> {
        LinuxBackend::new(fake, "host")
            .inventory()
            .unwrap()
            .interfaces[0]
            .medium
    }

    #[test]
    fn a_cabled_wired_nic_that_nothing_uses_is_a_direct_ethernet_link() {
        assert_eq!(
            medium_of(plain_nic("", "disconnected", "")),
            Some(Medium::DirectEthernet)
        );
        assert_eq!(
            medium_of(plain_nic("", "unmanaged", "")),
            Some(Medium::DirectEthernet)
        );
    }

    const LAN_LEASE: &str = r#"{"family":"inet","local":"192.0.2.5","prefixlen":24}"#;

    #[test]
    fn a_physical_nic_with_a_lease_is_a_lan_and_a_wireless_one_is_wifi() {
        assert_eq!(
            medium_of(plain_nic(LAN_LEASE, "connected", "")),
            Some(Medium::Lan)
        );
        let mut wifi = plain_nic(LAN_LEASE, "connected", "DEVTYPE=wlan\n");
        wifi.files
            .insert("/sys/class/net/enp3s0/type".into(), "1\n".into());
        assert_eq!(medium_of(wifi), Some(Medium::Wifi));
    }

    #[test]
    fn a_virtual_interface_with_a_lease_is_never_a_lan() {
        for devtype in ["DEVTYPE=bridge\n", "DEVTYPE=veth\n", "DEVTYPE=vlan\n"] {
            assert_eq!(
                medium_of(plain_nic(LAN_LEASE, "connected", devtype)),
                None,
                "{devtype}"
            );
        }
        let mut no_device = plain_nic(LAN_LEASE, "connected", "");
        no_device
            .files
            .remove("/sys/class/net/enp3s0/device/uevent");
        assert_eq!(medium_of(no_device), None, "no hardware behind it");
    }

    #[test]
    fn a_nic_with_a_lease_and_no_carrier_is_not_a_lan() {
        let mut fake = plain_nic(LAN_LEASE, "connected", "");
        fake.ip_addr = fake.ip_addr.replace("\"UP\"", "\"DOWN\"");
        assert_eq!(medium_of(fake), None);
    }

    #[test]
    fn a_nic_holding_linkds_address_and_a_lease_stays_a_direct_link_not_a_lan() {
        let both =
            format!(r#"{{"family":"inet","local":"169.254.7.9","prefixlen":16}},{LAN_LEASE}"#);
        assert_eq!(
            medium_of(plain_nic(&both, "unmanaged", "")),
            Some(Medium::DirectEthernet)
        );
    }

    #[test]
    fn a_lan_interface_gets_no_actions_and_no_findings() {
        let mut backend = LinuxBackend::new(plain_nic(LAN_LEASE, "connected", ""), "host");
        let inventory = backend.inventory().unwrap();
        let plan = link_core::plan(&inventory);
        assert!(plan.actions.is_empty() && plan.diagnoses.is_empty());
    }

    #[test]
    fn a_wired_nic_that_the_network_manager_uses_or_that_is_not_ethernet_is_left_alone() {
        assert_eq!(
            medium_of(plain_nic("", "connected", "")),
            None,
            "the network manager uses it"
        );
        assert_eq!(
            medium_of(plain_nic("", "connecting (getting IP configuration)", "")),
            None
        );
        assert_eq!(
            medium_of(plain_nic("", "disconnected", "DEVTYPE=wlan\n")),
            None,
            "wireless with no address is not a segment yet"
        );
        assert_eq!(
            medium_of(plain_nic("", "disconnected", "DEVTYPE=bridge\n")),
            None,
            "a bridge"
        );
    }

    #[test]
    fn a_free_wired_nic_is_given_link_local_addressing_by_the_planner() {
        let mut backend = LinuxBackend::new(plain_nic("", "disconnected", ""), "host");
        let inventory = backend.inventory().unwrap();
        assert!(
            link_core::plan(&inventory)
                .actions
                .contains(&Action::AssignLinkLocal {
                    interface: "enp3s0".into()
                })
        );
    }

    #[test]
    fn a_capture_lists_every_input_the_inventory_reads_and_nothing_else_is_run() {
        let mut fake = connectx("0000:0000:0000:0000:0000:ffff:a9fe:0707", "4: ACTIVE");
        fake.dirs
            .insert("/sys/class/net".into(), "lo\nenp1s0f1np1\n".into());
        fake.dirs.insert(
            "/sys/class/infiniband/rocep1s0f1/ports/1/gids".into(),
            "0\n1\n".into(),
        );
        let mut backend = LinuxBackend::new(fake, "host");
        let captures = backend.captures().unwrap();
        let names: Vec<&str> = captures
            .iter()
            .map(|c| match c {
                Capture::Command { name, .. } | Capture::File { name, .. } => name.as_str(),
            })
            .collect();
        for expected in [
            "ip-addr.json",
            "ip-route-default.json",
            "ip-route-owned.json",
            "ip-forward",
            "nmcli-device",
            "net-enp1s0f1np1/operstate",
            "net-enp1s0f1np1/device/uevent",
            "ethtool-enp1s0f1np1",
            "infiniband/rocep1s0f1/1/rate",
            "infiniband/rocep1s0f1/1/gids/1",
            "infiniband/rocep1s0f1/1/gid_attrs/types/0",
        ] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
        assert!(
            !names.iter().any(|n| n.starts_with("net-lo")),
            "the loopback is never captured"
        );
        // Every command the inventory runs is one a capture stores.
        for argv in [
            super::IP_ADDR,
            IP_ROUTE_DEFAULT,
            NMCLI_DEVICES,
            SYSCTL_FORWARD,
            IP_ROUTE_OWNED,
        ] {
            assert!(
                captures
                    .iter()
                    .any(|c| matches!(c, Capture::Command { argv: a, .. } if a == argv)),
                "{argv:?}"
            );
        }
        assert!(
            backend.system.events.is_empty(),
            "a capture reads: {:?}",
            backend.system.events
        );
    }

    const LEASE: &str = r#"{"family":"inet","local":"198.51.100.20","prefixlen":24}"#;
    const OWN: &str = r#"{"family":"inet","local":"169.254.3.9","prefixlen":16}"#;

    fn inventory_of(fake: Fake) -> Inventory {
        LinuxBackend::new(fake, "host").inventory().unwrap()
    }

    #[test]
    fn a_free_nic_stays_a_direct_link_after_linkd_has_addressed_it() {
        // The state after AssignLinkLocal and MarkUnmanaged: linkd's own address, no manager.
        let inventory = inventory_of(plain_nic(OWN, "unmanaged", ""));
        let nic = &inventory.interfaces[0];
        assert_eq!(nic.medium, Some(Medium::DirectEthernet));
        assert!(nic.address.is_some_and(|(a, _)| a.is_link_local()));
        assert!(
            link_core::plan(&inventory).actions.is_empty(),
            "an addressed link needs nothing"
        );
    }

    #[test]
    fn a_nic_holding_linkds_address_and_a_lease_keeps_the_link_local_address_and_loses_nothing() {
        // A lease arrived beside linkd's address. The backend reports the link-local address, so
        // the planner neither adds a second one nor removes the first, and the cable keeps working.
        let both = format!("{OWN},{LEASE}");
        let inventory = inventory_of(plain_nic(&both, "unmanaged", ""));
        let nic = &inventory.interfaces[0];
        assert_eq!(nic.medium, Some(Medium::DirectEthernet));
        assert_eq!(
            nic.address.map(|(a, _)| a.ip),
            Some(Ipv4Addr::new(169, 254, 3, 9))
        );
        assert!(link_core::plan(&inventory).actions.is_empty());
        // The order the kernel lists them in does not matter.
        let reversed = format!("{LEASE},{OWN}");
        let inventory = inventory_of(plain_nic(&reversed, "unmanaged", ""));
        assert_eq!(
            inventory.interfaces[0].address.map(|(a, _)| a.ip),
            Some(Ipv4Addr::new(169, 254, 3, 9))
        );
    }

    #[test]
    fn a_nic_that_a_lease_or_the_network_manager_owns_is_never_claimed() {
        for (address, nm_state, why) in [
            (LEASE, "unmanaged", "a lease and no link-local address"),
            (
                OWN,
                "connected",
                "the network manager runs it, whatever address it holds",
            ),
            (
                OWN,
                "connecting (getting IP configuration)",
                "a connection is starting",
            ),
        ] {
            let inventory = inventory_of(plain_nic(address, nm_state, ""));
            // A lease makes the NIC a LAN, which linkd only offers as a fallback; it is never a
            // direct link, so nothing is addressed or marked unmanaged.
            assert_ne!(
                inventory.interfaces[0].medium,
                Some(Medium::DirectEthernet),
                "{why}"
            );
            assert!(link_core::plan(&inventory).actions.is_empty(), "{why}");
        }
    }

    #[test]
    fn the_network_manager_is_told_to_leave_the_nic_before_linkd_addresses_it() {
        // NetworkManager removes addresses it did not configure when it activates a connection, so
        // an address added first can be taken away mid-transfer.
        let mut backend = LinuxBackend::new(plain_nic("", "disconnected", ""), "host");
        reconcile(&mut backend).unwrap();
        let events = &backend.system.events;
        let unmanage = events
            .iter()
            .position(|e| e == "write /etc/NetworkManager/conf.d/90-linkd-enp3s0.conf")
            .unwrap();
        let address = events
            .iter()
            .position(|e| e.starts_with("ip addr add"))
            .unwrap();
        assert!(unmanage < address, "{events:?}");
        assert_eq!(
            events[unmanage + 1..unmanage + 3],
            ["nmcli general reload conf", "ip link set dev enp3s0 up"],
            "the network manager sets the NIC down when it lets go of it"
        );
    }

    const DROP_IN: &str = "/etc/NetworkManager/conf.d/90-linkd-enp3s0.conf";

    /// A plain NIC as linkd leaves it once it has taken it, holding the address linkd gives it.
    fn taken_nic() -> LinuxBackend<Fake> {
        let mut backend = LinuxBackend::new(plain_nic("", "disconnected", ""), "host");
        reconcile(&mut backend).unwrap();
        let address = link_local_address("host", "enp3s0");
        backend.system.ip_addr = format!(
            r#"[{{"ifname":"enp3s0","operstate":"UP","addr_info":[{{"family":"inet","local":"{address}","prefixlen":16}}]}}]"#
        );
        backend.system.nmcli = "enp3s0:unmanaged\n".into();
        backend.system.events.clear();
        backend
    }

    #[test]
    fn a_plain_nic_linkd_took_from_the_network_manager_can_be_returned() {
        let mut backend = taken_nic();
        assert_eq!(backend.inventory().unwrap().returnable, ["enp3s0"]);
        let untouched = inventory_of(plain_nic(OWN, "unmanaged", ""));
        assert!(
            untouched.returnable.is_empty(),
            "someone else told the network manager to leave this one"
        );
        // A link that its driver says is a cable has no LAN to go back to.
        let mut ncm = LinuxBackend::new(Fake::with_ncm_link("10000\n"), "host-a");
        reconcile(&mut ncm).unwrap();
        assert!(ncm.inventory().unwrap().returnable.is_empty());
    }

    #[test]
    fn returning_a_nic_takes_linkds_address_off_before_the_network_manager_sees_it() {
        let mut backend = taken_nic();
        let cidr = format!("{}/16", link_local_address("host", "enp3s0"));
        backend
            .apply(&Action::ReturnToManager {
                interface: "enp3s0".into(),
            })
            .unwrap();
        assert_eq!(
            backend.system.events,
            [
                format!("write {JOURNAL_PATH}"),
                format!("ip addr del {cidr} dev enp3s0"),
                "ip link set dev enp3s0 down".to_owned(),
                format!("rm -f {DROP_IN}"),
                "nmcli general reload conf".to_owned(),
                "ip link set dev enp3s0 up".to_owned(),
            ]
        );
    }

    #[test]
    fn reverting_after_a_return_never_deletes_an_address_that_is_not_there() {
        let mut backend = taken_nic();
        let cidr = format!("{}/16", link_local_address("host", "enp3s0"));
        backend
            .apply(&Action::ReturnToManager {
                interface: "enp3s0".into(),
            })
            .unwrap();
        backend.system.events.clear();
        let mut disk = Fake {
            files: backend.system.files.clone(),
            ..Fake::default()
        };
        assert_eq!(
            journal::revert(&mut disk, &mut backend, JOURNAL_PATH).unwrap(),
            3
        );
        assert_eq!(
            backend.system.events[..4],
            [
                format!("ip addr replace {cidr} dev enp3s0"),
                format!("ip addr del {cidr} dev enp3s0"),
                format!("rm -f {DROP_IN}"),
                "nmcli general reload conf".to_owned(),
            ]
        );
    }

    #[test]
    fn a_host_without_a_running_network_manager_has_nothing_it_manages() {
        let mut fake = plain_nic("", "disconnected", "");
        fake.nmcli_missing = true;
        let inventory = inventory_of(fake);
        let nic = &inventory.interfaces[0];
        assert_eq!(nic.medium, Some(Medium::DirectEthernet));
        assert!(!nic.manager_owned);
        assert!(
            link_core::plan(&inventory)
                .actions
                .iter()
                .all(|a| !matches!(a, Action::MarkUnmanaged { .. }))
        );
    }

    /// Whether each undo step succeeds on a host that refuses every change and holds `ip_addr` and
    /// `owned_routes`.
    fn undone(ip_addr: &str, owned_routes: &str, steps: &[&str]) -> Vec<bool> {
        let mut fake = Fake::with_ncm_link("10000\n");
        fake.ip_addr = ip_addr.into();
        fake.owned_routes = owned_routes.into();
        fake.refusing = true;
        let mut backend = LinuxBackend::new(fake, "host-a");
        steps
            .iter()
            .map(|step| {
                let step: Vec<&str> = step.split(' ').collect();
                backend.undo(&command(&step)).is_ok()
            })
            .collect()
    }

    const DELETIONS: [&str; 3] = [
        "ip addr del 169.254.7.7/16 dev usb0",
        "ip route del 169.254.9.9/32 dev usb0 proto 99",
        "ip route del 169.254.9.8/32 proto 99",
    ];

    #[test]
    fn an_undo_that_is_refused_fails_while_the_change_is_there() {
        let ip_addr = r#"[{"ifname":"usb0","operstate":"UP","addr_info":[{"family":"inet","local":"169.254.7.7","prefixlen":16}]}]"#;
        let routes = r#"[{"dst":"169.254.9.9","dev":"usb0"},{"dst":"169.254.9.8","nexthops":[{"gateway":"169.254.7.8","dev":"usb0"},{"gateway":"169.254.7.9","dev":"usb1"}]}]"#;
        assert_eq!(undone(ip_addr, routes, &DELETIONS), [false; 3]);
        assert_eq!(
            undone(
                ip_addr,
                routes,
                &[
                    "sysctl -w net.ipv4.ip_forward=0",
                    "nmcli general reload conf"
                ]
            ),
            [false; 2]
        );
    }

    #[test]
    fn an_undo_has_nothing_left_to_do_once_the_interface_has_gone_or_come_back_bare() {
        let bare = r#"[{"ifname":"usb0","operstate":"UP","addr_info":[]}]"#;
        // The same address and destination on another interface are a different change.
        let elsewhere = r#"[{"ifname":"usb1","operstate":"UP","addr_info":[{"family":"inet","local":"169.254.7.7","prefixlen":16}]}]"#;
        let route = r#"[{"dst":"169.254.9.9","dev":"usb1"}]"#;
        for (ip_addr, routes) in [("[]", "[]"), (bare, "[]"), (elsewhere, route)] {
            assert_eq!(undone(ip_addr, routes, &DELETIONS), [true; 3], "{ip_addr}");
        }
        let restores = [
            "ip addr replace 169.254.7.7/16 dev usb0",
            "ip route replace 169.254.9.9/32 dev usb0 scope link proto 99",
        ];
        assert_eq!(undone("[]", "[]", &restores), [true; 2]);
    }
}
