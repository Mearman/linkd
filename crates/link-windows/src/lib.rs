//! Windows backend: reads adapters, addresses and routes from PowerShell's NetTCPIP cmdlets as
//! JSON, and applies planner actions through the same cmdlets.
//!
//! Every host interaction goes through [`System`], so parsing and apply logic are tested against
//! fixtures. The fixtures are SYNTHETIC: they follow the documented shape of each cmdlet's
//! properties and were not captured from a Windows host, so field names and value spellings are
//! unverified until a real capture replaces them.

use link_core::journal::{self, command};
use link_core::reconcile::{Backend, BackendError, Capture, Revert, Spreading, Undo};
use link_core::system::System;
use link_core::{Action, Address, AddressSource, Interface, Inventory, Medium, RouteEntry};
use serde::Deserialize;
use std::net::Ipv4Addr;

/// Where applied changes are recorded, before they are made, so they can be reverted.
pub const JOURNAL_PATH: &str = r"C:\ProgramData\linkd\journal";

fn powershell(script: &str) -> Vec<String> {
    command(&[
        "powershell",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        script,
    ])
}

/// The queries the inventory runs, shared with the capture so a capture is the inventory's exact input.
///
/// `ConvertTo-Json` prints an enumeration as its number and a property an adapter lacks as null, so
/// the queries turn every such property into the text PowerShell shows for it.
const QUERY_ADAPTERS: &str = "Get-NetAdapter | Select-Object Name,InterfaceDescription,ifIndex,Status,@{n='LinkSpeed';e={[string]$_.LinkSpeed}},@{n='PhysicalMediaType';e={[string]$_.PhysicalMediaType}}";
const QUERY_ADDRESSES: &str = "Get-NetIPAddress -AddressFamily IPv4 | Select-Object InterfaceIndex,IPAddress,PrefixLength,@{n='PrefixOrigin';e={[string]$_.PrefixOrigin}}";
const QUERY_DEFAULT_ROUTES: &str = "Get-NetRoute -AddressFamily IPv4 -DestinationPrefix 0.0.0.0/0 | Select-Object DestinationPrefix,NextHop,InterfaceIndex";
/// The metric linkd gives its routes, which marks them as its own: Windows records no owner, and it
/// keeps host routes of the same shape for the host's own addresses. A host route is always the
/// longest match, so its metric decides nothing else.
const ROUTE_METRIC: u32 = 99;
const QUERY_OWNED_ROUTES: &str = "Get-NetRoute -AddressFamily IPv4 | Where-Object { $_.DestinationPrefix -like '*/32' -and $_.RouteMetric -eq 99 } | Select-Object DestinationPrefix,NextHop,InterfaceIndex";
const QUERY_IP_INTERFACES: &str = "Get-NetIPInterface -AddressFamily IPv4 | Select-Object InterfaceIndex,@{n='Forwarding';e={[string]$_.Forwarding}}";

/// Wraps a pipeline so its result is always a JSON array, even for zero or one items.
fn json_array(pipeline: &str) -> String {
    format!("ConvertTo-Json -Compress -InputObject @({pipeline})")
}

#[derive(Deserialize)]
struct Adapter {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "InterfaceDescription")]
    description: String,
    #[serde(rename = "ifIndex")]
    index: u32,
    #[serde(rename = "Status")]
    status: String,
    #[serde(rename = "LinkSpeed")]
    link_speed: String,
    #[serde(rename = "PhysicalMediaType")]
    physical_media: String,
}

#[derive(Deserialize)]
struct AddressRow {
    #[serde(rename = "InterfaceIndex")]
    index: u32,
    #[serde(rename = "IPAddress")]
    ip: String,
    #[serde(rename = "PrefixLength")]
    prefix: u8,
    #[serde(rename = "PrefixOrigin")]
    origin: String,
}

#[derive(Deserialize)]
struct RouteRow {
    #[serde(rename = "DestinationPrefix")]
    destination: String,
    #[serde(rename = "NextHop")]
    next_hop: String,
    #[serde(rename = "InterfaceIndex")]
    index: u32,
}

#[derive(Deserialize)]
struct IpInterface {
    #[serde(rename = "InterfaceIndex")]
    index: u32,
    #[serde(rename = "Forwarding")]
    forwarding: String,
}

/// The medium of an adapter from its description, or `None` for an ordinary adapter.
fn medium(description: &str) -> Option<Medium> {
    let d = description.to_lowercase();
    if d.contains("thunderbolt") {
        Some(Medium::Thunderbolt)
    } else if d.contains("usb") && (d.contains("ncm") || d.contains("remote ndis")) {
        Some(Medium::UsbNcm)
    } else {
        None
    }
}

/// Whether the interface is a link linkd forwards between: a cable, not a shared LAN or Wi-Fi
/// segment, which a relay does not forward onto.
fn is_cabled(interface: &Interface) -> bool {
    interface.medium.is_some_and(|m| !m.is_shared())
}

/// Whether an adapter is a Wi-Fi one. HYPOTHESIS, not captured: `Native 802.11` is the
/// `PhysicalMediaType` Windows prints for a wireless adapter; `physical-media-type.txt` in a
/// capture is what confirms it on a real host.
fn is_wifi(adapter: &Adapter) -> bool {
    adapter.physical_media == "Native 802.11"
}

/// Whether an adapter is a physical wired Ethernet one: 802.3 media, and not a virtual, VPN, tunnel
/// or loopback adapter by name. Microsoft documents that NDIS 6 and later 802.3 miniports report
/// the 802.3 physical medium, and that an emulated adapter may report Unspecified instead; whether
/// every virtual adapter does is not settled, so the names are excluded as well.
fn is_wired_ethernet(adapter: &Adapter) -> bool {
    let d = adapter.description.to_lowercase();
    adapter.physical_media == "802.3"
        && ![
            "virtual",
            "vpn",
            "tap",
            "tunnel",
            "loopback",
            "vmware",
            "hyper-v",
            "wan miniport",
        ]
        .iter()
        .any(|w| d.contains(w))
}

/// Mbit/s from a `LinkSpeed` string such as `"40 Gbps"` or `"480 Mbps"`.
fn mbps(link_speed: &str) -> Option<u32> {
    let mut parts = link_speed.split_whitespace();
    let value: f64 = parts.next()?.parse().ok()?;
    let scale = match parts.next()? {
        "Gbps" => 1000.0,
        "Mbps" => 1.0,
        "Kbps" => 0.001,
        _ => return None,
    };
    // The product is a small non-negative speed, so the conversion cannot overflow.
    Some((value * scale).round() as u32)
}

/// Rejects names that would break out of a single-quoted PowerShell string.
fn quoted(name: &str) -> Result<String, BackendError> {
    if name.contains(['\'', '`', '\n', '\u{1e}', '\u{1f}']) {
        return Err(BackendError(format!(
            "adapter name {name:?} cannot be quoted safely"
        )));
    }
    Ok(format!("'{name}'"))
}

/// The adapters a command names, as it names them: quoted and separated by commas.
fn named_adapters(script: &str) -> Option<&str> {
    let (_, rest) = script.split_once("-InterfaceAlias ")?;
    // A quoted name holds no quote, so the first one with an option after it ends the list.
    let end = rest.find("' -").map_or(rest.len(), |quote| quote + 1);
    Some(&rest[..end])
}

/// The command that installs a route on an adapter, whose name is already quoted. A neighbour's own
/// address is on the link, which Windows writes as the unspecified next hop.
fn new_route(route: &RouteEntry, alias: &str) -> String {
    let next_hop = if route.is_on_link() {
        Ipv4Addr::UNSPECIFIED
    } else {
        route.via
    };
    format!(
        "New-NetRoute -DestinationPrefix {}/32 -NextHop {next_hop} -InterfaceAlias {alias} -RouteMetric {ROUTE_METRIC} -PolicyStore ActiveStore",
        route.destination
    )
}

/// The interface index of an adapter by name.
pub fn adapter_index(system: &mut impl System, name: &str) -> Result<u32, String> {
    let script = json_array(&format!(
        "Get-NetAdapter -Name {} | Select-Object ifIndex",
        quoted(name).map_err(|e| e.0)?
    ));
    let text = system.run(&[
        "powershell",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &script,
    ])?;
    #[derive(Deserialize)]
    struct Row {
        #[serde(rename = "ifIndex")]
        index: u32,
    }
    let rows: Vec<Row> = serde_json::from_str(&text).map_err(|e| format!("adapter index: {e}"))?;
    rows.first()
        .map(|r| r.index)
        .ok_or_else(|| format!("{name}: no such adapter"))
}

pub struct WindowsBackend<S: System> {
    system: S,
}

impl<S: System> WindowsBackend<S> {
    pub fn new(system: S) -> Self {
        Self { system }
    }

    fn query<T: for<'de> Deserialize<'de>>(
        &mut self,
        pipeline: &str,
    ) -> Result<Vec<T>, BackendError> {
        let script = json_array(pipeline);
        let text = self
            .system
            .run(&[
                "powershell",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &script,
            ])
            .map_err(BackendError)?;
        serde_json::from_str(&text).map_err(|e| BackendError(format!("{pipeline}: {e}")))
    }

    fn change(&mut self, script: &str) -> Result<(), BackendError> {
        self.system
            .run(&[
                "powershell",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ])
            .map(|_| ())
            .map_err(BackendError)
    }

    fn journal(&mut self, undo: &Undo) -> Result<(), BackendError> {
        journal::append(&mut self.system, JOURNAL_PATH, undo).map_err(BackendError)
    }
}

impl<S: System> Backend for WindowsBackend<S> {
    fn inventory(&mut self) -> Result<Inventory, BackendError> {
        let adapters: Vec<Adapter> = self.query(QUERY_ADAPTERS)?;
        let addresses: Vec<AddressRow> = self.query(QUERY_ADDRESSES)?;
        let defaults: Vec<RouteRow> = self.query(QUERY_DEFAULT_ROUTES)?;
        let routes: Vec<RouteRow> = self.query(QUERY_OWNED_ROUTES)?;
        let ip_interfaces: Vec<IpInterface> = self.query(QUERY_IP_INTERFACES)?;

        let interfaces: Vec<Interface> = adapters
            .iter()
            .map(|a| {
                let address = addresses.iter().find(|r| r.index == a.index).and_then(|r| {
                    let ip: Ipv4Addr = r.ip.parse().ok()?;
                    let source = if r.origin == "Manual" {
                        AddressSource::Manual
                    } else {
                        AddressSource::Automatic
                    };
                    Some((
                        Address {
                            ip,
                            prefix: r.prefix,
                        },
                        source,
                    ))
                });
                let default_route = defaults.iter().any(|d| d.index == a.index);
                let carrier = a.status == "Up";
                // A wired adapter with a cable that holds no address of its own (an automatic
                // private address is not one) and carries no default route is a direct-link
                // candidate; one with a real address or the default route is on a LAN.
                let free = carrier
                    && !default_route
                    && is_wired_ethernet(a)
                    && address.is_none_or(|(a, _)| a.is_link_local());
                // A physical wired or wireless adapter with a routable address is a LAN or Wi-Fi
                // segment, offered only as a fallback behind every cable.
                let on_network = carrier && address.is_some_and(|(a, _)| !a.is_link_local());
                let lan = on_network && is_wired_ethernet(a);
                let wifi = on_network && is_wifi(a);
                Interface {
                    medium: medium(&a.description)
                        .or(free.then_some(Medium::DirectEthernet))
                        .or(lan.then_some(Medium::Lan))
                        .or(wifi.then_some(Medium::Wifi)),
                    carrier,
                    address,
                    default_route,
                    speed_mbps: mbps(&a.link_speed),
                    manager_owned: false,
                    name: a.name.clone(),
                }
            })
            .collect();
        let name_of = |index: u32| {
            adapters
                .iter()
                .find(|a| a.index == index)
                .map(|a| a.name.clone())
        };
        let owned = routes
            .iter()
            .filter_map(|r| {
                let destination = r.destination.trim_end_matches("/32").parse().ok()?;
                let next_hop: Ipv4Addr = r.next_hop.parse().ok()?;
                Some(RouteEntry {
                    destination,
                    // Windows writes "no gateway" as the unspecified address.
                    via: if next_hop.is_unspecified() {
                        destination
                    } else {
                        next_hop
                    },
                    interface: name_of(r.index)?,
                })
            })
            .collect();
        let link_indexes: Vec<u32> = adapters
            .iter()
            .zip(&interfaces)
            .filter(|(_, interface)| is_cabled(interface))
            .map(|(a, _)| a.index)
            .collect();
        let forwarding = !link_indexes.is_empty()
            && link_indexes.iter().all(|i| {
                ip_interfaces
                    .iter()
                    .any(|f| f.index == *i && f.forwarding == "Enabled")
            });
        Ok(Inventory {
            interfaces,
            forwarding,
            routes: owned,
            ..Inventory::default()
        })
    }

    /// Each of linkd's routes has one next hop.
    fn spreading(&self) -> Option<Spreading> {
        Some(Spreading::PerDestination)
    }

    fn captures(&mut self) -> Result<Vec<Capture>, BackendError> {
        let query = |name: &str, pipeline: &str| Capture::Command {
            name: name.to_owned(),
            argv: powershell(&json_array(pipeline)),
        };
        Ok(vec![
            query("adapters.json", QUERY_ADAPTERS),
            query("addresses.json", QUERY_ADDRESSES),
            query("default-routes.json", QUERY_DEFAULT_ROUTES),
            query("owned-routes.json", QUERY_OWNED_ROUTES),
            query("ip-interfaces.json", QUERY_IP_INTERFACES),
            // How PhysicalMediaType prints for each adapter, physical and virtual, as plain text.
            Capture::Command {
                name: "physical-media-type.txt".to_owned(),
                argv: powershell(
                    "Get-NetAdapter -IncludeHidden | Format-Table Name,InterfaceDescription,PhysicalMediaType,Status -AutoSize | Out-String",
                ),
            },
        ])
    }

    fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
        match action {
            Action::AssignLinkLocal { interface } => {
                let alias = quoted(interface)?;
                // DHCP with no server falls back to a self-assigned link-local address.
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![powershell(&format!(
                        "Set-NetIPInterface -InterfaceAlias {alias} -AddressFamily IPv4 -Dhcp Disabled"
                    ))],
                };
                self.journal(&undo)?;
                self.change(&format!(
                    "Set-NetIPInterface -InterfaceAlias {alias} -AddressFamily IPv4 -Dhcp Enabled"
                ))?;
                Ok(undo)
            }
            Action::SetForwarding { enabled } => {
                let (now, before) = if *enabled {
                    ("Enabled", "Disabled")
                } else {
                    ("Disabled", "Enabled")
                };
                // The adapters the inventory calls links, so one forwards exactly when it is read
                // back as forwarding: Thunderbolt, USB and direct Ethernet alike.
                let aliases = self
                    .inventory()?
                    .interfaces
                    .iter()
                    .filter(|i| is_cabled(i))
                    .map(|i| quoted(&i.name))
                    .collect::<Result<Vec<_>, _>>()?;
                if aliases.is_empty() {
                    return Err(BackendError("no link adapter to forward between".into()));
                }
                let each = format!(
                    "Set-NetIPInterface -InterfaceAlias {} -AddressFamily IPv4 -Forwarding",
                    aliases.join(",")
                );
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![powershell(&format!("{each} {before}"))],
                };
                self.journal(&undo)?;
                self.change(&format!("{each} {now}"))?;
                Ok(undo)
            }
            Action::AddRoute(route) => {
                let alias = quoted(&route.interface)?;
                let prefix = format!("{}/32", route.destination);
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![powershell(&format!(
                        "Remove-NetRoute -DestinationPrefix {prefix} -InterfaceAlias {alias} -Confirm:$false"
                    ))],
                };
                self.journal(&undo)?;
                self.change(&new_route(route, &alias))?;
                Ok(undo)
            }
            Action::RemoveRoute(route) => {
                let alias = quoted(&route.interface)?;
                let prefix = format!("{}/32", route.destination);
                let undo = Undo {
                    action: action.clone(),
                    steps: vec![powershell(&new_route(route, &alias))],
                };
                self.journal(&undo)?;
                self.change(&format!(
                    "Remove-NetRoute -DestinationPrefix {prefix} -InterfaceAlias {alias} -Confirm:$false"
                ))?;
                Ok(undo)
            }
            Action::AddSpreadRoute(_) | Action::RemoveSpreadRoute(_) => Err(BackendError(
                "Windows is not given spread routes: it cannot be told to hash flows over equal routes"
                    .into(),
            )),
            Action::MarkUnmanaged { interface } | Action::ReturnToManager { interface } => {
                Err(BackendError(format!(
                "Windows has no network manager to leave {interface} alone"
            )))}
        }
    }
}

impl<S: System> Revert for WindowsBackend<S> {
    fn undo(&mut self, step: &[String]) -> Result<(), BackendError> {
        let argv: Vec<&str> = step.iter().map(String::as_str).collect();
        let Err(refused) = self.system.run(&argv) else {
            return Ok(());
        };
        let refused = BackendError(refused);
        let script = argv.last().copied().unwrap_or_default();
        let Some(named) = named_adapters(script) else {
            return Err(refused);
        };
        let adapters: Vec<Adapter> = self.query(QUERY_ADAPTERS)?;
        let names: Vec<&str> = named.trim_matches('\'').split("','").collect();
        let left: Vec<&Adapter> = adapters
            .iter()
            .filter(|adapter| names.contains(&adapter.name.as_str()))
            .collect();
        if left.is_empty() || script.starts_with("New-NetRoute ") {
            return Ok(());
        }
        if left.len() < names.len() {
            // Forwarding is set on several adapters by one command, which fails when any has gone.
            let left: Vec<String> = left
                .iter()
                .map(|adapter| quoted(&adapter.name))
                .collect::<Result<_, _>>()?;
            return self.change(&script.replacen(named, &left.join(","), 1));
        }
        if let Some(options) = script.strip_prefix("Remove-NetRoute -DestinationPrefix ") {
            let routes: Vec<RouteRow> = self.query(QUERY_OWNED_ROUTES)?;
            let there = routes.iter().any(|route| {
                options.split(' ').next() == Some(route.destination.as_str())
                    && left.iter().any(|adapter| adapter.index == route.index)
            });
            if !there {
                return Ok(());
            }
        }
        Err(refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::DesiredRouting;
    use link_core::reconcile::{reconcile, reconcile_routing};
    use std::collections::BTreeMap;

    // SYNTHETIC fixtures: the documented cmdlet properties, not a capture from a Windows host.
    const ADAPTERS: &str = r#"[
      {"Name":"Ethernet","InterfaceDescription":"Intel(R) Ethernet Connection","ifIndex":5,"Status":"Up","LinkSpeed":"1 Gbps","PhysicalMediaType":"802.3"},
      {"Name":"Ethernet 3","InterfaceDescription":"Thunderbolt(TM) Networking","ifIndex":9,"Status":"Up","LinkSpeed":"40 Gbps","PhysicalMediaType":"802.3"},
      {"Name":"Ethernet 4","InterfaceDescription":"Microsoft USB NCM Adapter","ifIndex":12,"Status":"Up","LinkSpeed":"480 Mbps","PhysicalMediaType":"802.3"}]"#;
    const ADDRESSES: &str = r#"[{"InterfaceIndex":5,"IPAddress":"203.0.113.7","PrefixLength":24,"PrefixOrigin":"Dhcp"}]"#;
    const DEFAULTS: &str =
        r#"[{"DestinationPrefix":"0.0.0.0/0","NextHop":"203.0.113.1","InterfaceIndex":5}]"#;
    const OWNED: &str =
        r#"[{"DestinationPrefix":"169.254.9.9/32","NextHop":"169.254.1.1","InterfaceIndex":9}]"#;
    const IPIF: &str = r#"[{"InterfaceIndex":9,"Forwarding":"Disabled"},{"InterfaceIndex":12,"Forwarding":"Disabled"}]"#;

    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, String>,
        ran: Vec<String>,
        owned: String,
        ipif: String,
        addresses: String,
        adapters_extra: String,
        /// A command that changes the host fails when it contains this.
        refuses: Option<String>,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                owned: OWNED.into(),
                ipif: IPIF.into(),
                addresses: ADDRESSES.into(),
                ..Fake::default()
            }
        }
    }

    impl System for Fake {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
            self.ran.push(format!("journal {path}"));
            self.files.insert(path.into(), contents.into());
            Ok(())
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            let script = argv.last().copied().unwrap_or_default();
            let adapters;
            let reply = if script.contains("Get-NetAdapter | Select-Object Name") {
                adapters = format!(
                    "{}{}]",
                    &ADAPTERS[..ADAPTERS.rfind(']').unwrap()],
                    self.adapters_extra
                );
                &adapters
            } else if script.contains("Get-NetIPAddress") {
                &self.addresses
            } else if script.contains("-DestinationPrefix 0.0.0.0/0") {
                DEFAULTS
            } else if script.contains("-like '*/32'") {
                &self.owned
            } else if script.contains("Get-NetIPInterface") {
                &self.ipif
            } else if script.contains("Get-NetAdapter -Name") {
                r#"[{"ifIndex":9}]"#
            } else if self.refuses.as_ref().is_some_and(|r| script.contains(r)) {
                return Err("refused".into());
            } else {
                self.ran.push(script.to_owned());
                return Ok(String::new());
            };
            Ok(reply.to_owned())
        }
    }

    #[test]
    fn adapters_are_classified_and_the_uplink_is_left_alone() {
        let inv = WindowsBackend::new(Fake::new()).inventory().unwrap();
        let by = |n: &str| inv.interfaces.iter().find(|i| i.name == n).unwrap();
        assert_eq!(by("Ethernet 3").medium, Some(Medium::Thunderbolt));
        assert_eq!(by("Ethernet 3").speed_mbps, Some(40_000));
        assert_eq!(by("Ethernet 4").medium, Some(Medium::UsbNcm));
        assert_eq!(by("Ethernet 4").speed_mbps, Some(480));
        assert_eq!(
            by("Ethernet").medium,
            Some(Medium::Lan),
            "a physical adapter with a lease and the default route is a LAN"
        );
        assert!(by("Ethernet").default_route);
        assert_eq!(inv.routes.len(), 1);
        assert!(!inv.forwarding);
    }

    #[test]
    fn unaddressed_link_adapters_are_set_to_dhcp_through_the_journal() {
        let mut backend = WindowsBackend::new(Fake::new());
        let outcome = reconcile(&mut backend).unwrap();
        assert_eq!(outcome.applied.len(), 2, "one per link adapter");
        let ran = &backend.system.ran;
        let journal = ran.iter().position(|e| e.starts_with("journal")).unwrap();
        let change = ran
            .iter()
            .position(|e| e.contains("-Dhcp Enabled"))
            .unwrap();
        assert!(journal < change);
        assert!(
            ran.iter()
                .any(|e| e.contains("-InterfaceAlias 'Ethernet 3'"))
        );
    }

    #[test]
    fn a_relay_gets_forwarding_and_its_route_and_the_stale_route_is_removed() {
        let mut backend = WindowsBackend::new(Fake::new());
        let desired = DesiredRouting {
            forwarding: true,
            routes: vec![RouteEntry {
                destination: Ipv4Addr::new(169, 254, 9, 3),
                via: Ipv4Addr::new(169, 254, 1, 1),
                interface: "Ethernet 3".into(),
            }],
            ..DesiredRouting::default()
        };
        reconcile_routing(&mut backend, &desired).unwrap();
        let ran = backend.system.ran.join("\n");
        assert!(ran.contains("New-NetRoute -DestinationPrefix 169.254.9.3/32 -NextHop 169.254.1.1 -InterfaceAlias 'Ethernet 3'"));
        assert!(ran.contains("Remove-NetRoute -DestinationPrefix 169.254.9.9/32"));
        assert!(ran.contains("-Forwarding Enabled"));
    }

    #[test]
    fn forwarding_is_on_only_when_every_link_adapter_forwards() {
        let mut fake = Fake::new();
        fake.ipif = r#"[{"InterfaceIndex":9,"Forwarding":"Enabled"},{"InterfaceIndex":12,"Forwarding":"Enabled"}]"#.into();
        assert!(WindowsBackend::new(fake).inventory().unwrap().forwarding);
        let mut half = Fake::new();
        half.ipif = r#"[{"InterfaceIndex":9,"Forwarding":"Enabled"},{"InterfaceIndex":12,"Forwarding":"Disabled"}]"#.into();
        assert!(!WindowsBackend::new(half).inventory().unwrap().forwarding);
    }

    #[test]
    fn link_speeds_parse_and_names_that_break_quoting_are_refused() {
        assert_eq!(mbps("40 Gbps"), Some(40_000));
        assert_eq!(mbps("480 Mbps"), Some(480));
        assert_eq!(mbps("unknown"), None);
        assert!(quoted("it's").is_err());
        assert_eq!(quoted("Ethernet 3").unwrap(), "'Ethernet 3'");
    }

    #[test]
    fn an_adapter_index_is_read_by_name() {
        assert_eq!(adapter_index(&mut Fake::new(), "Ethernet 3"), Ok(9));
        assert!(adapter_index(&mut Fake::new(), "it's").is_err());
    }

    // SYNTHETIC: an extra adapter beside the fixtures' three, Up, with the given description.
    fn with_extra_adapter(description: &str, address_row: &str) -> Fake {
        let mut fake = Fake::new();
        fake.adapters_extra = format!(
            r#",{{"Name":"Ethernet 5","InterfaceDescription":"{description}","ifIndex":20,"Status":"Up","LinkSpeed":"1 Gbps","PhysicalMediaType":"802.3"}}"#
        );
        if !address_row.is_empty() {
            fake.addresses = format!("[{},{address_row}]", &ADDRESSES[1..ADDRESSES.len() - 1]);
        }
        fake
    }

    fn medium_of_extra(fake: Fake) -> Option<Medium> {
        let inv = WindowsBackend::new(fake).inventory().unwrap();
        inv.interfaces
            .iter()
            .find(|i| i.name == "Ethernet 5")
            .unwrap()
            .medium
    }

    const REAL_ADDRESS: &str = r#"{"InterfaceIndex":20,"IPAddress":"203.0.113.9","PrefixLength":24,"PrefixOrigin":"Dhcp"}"#;
    const APIPA: &str = r#"{"InterfaceIndex":20,"IPAddress":"169.254.4.4","PrefixLength":16,"PrefixOrigin":"WellKnown"}"#;

    #[test]
    fn a_cabled_wired_adapter_with_no_real_address_is_a_direct_ethernet_link() {
        let nic = "Realtek PCIe GbE Family Controller";
        assert_eq!(
            medium_of_extra(with_extra_adapter(nic, "")),
            Some(Medium::DirectEthernet)
        );
        assert_eq!(
            medium_of_extra(with_extra_adapter(nic, APIPA)),
            Some(Medium::DirectEthernet),
            "an automatic private address is not a real one"
        );
    }

    #[test]
    fn an_addressed_wired_adapter_is_a_lan_and_a_virtual_one_is_left_alone() {
        let nic = "Realtek PCIe GbE Family Controller";
        assert_eq!(
            medium_of_extra(with_extra_adapter(nic, REAL_ADDRESS)),
            Some(Medium::Lan),
            "a real address means a LAN, never a link linkd addresses"
        );
        for virtual_nic in [
            "Hyper-V Virtual Ethernet Adapter",
            "TAP-Windows Adapter V9",
            "WAN Miniport (IP)",
        ] {
            assert_eq!(
                medium_of_extra(with_extra_adapter(virtual_nic, "")),
                None,
                "{virtual_nic}"
            );
            assert_eq!(
                medium_of_extra(with_extra_adapter(virtual_nic, REAL_ADDRESS)),
                None,
                "{virtual_nic} with an address"
            );
        }
    }

    #[test]
    fn a_wifi_adapter_with_a_real_address_is_wifi_and_without_one_is_nothing() {
        let wifi = |address: &str| {
            let mut fake = with_extra_adapter("Intel Wi-Fi 6 AX201", address);
            fake.adapters_extra = fake.adapters_extra.replace("802.3", "Native 802.11");
            fake
        };
        assert_eq!(medium_of_extra(wifi(REAL_ADDRESS)), Some(Medium::Wifi));
        assert_eq!(medium_of_extra(wifi("")), None);
    }

    #[test]
    fn a_lan_adapter_does_not_count_towards_forwarding_and_needs_no_actions() {
        for media_type in ["802.3", "Native 802.11"] {
            let mut fake = with_extra_adapter("Example Network Adapter", REAL_ADDRESS);
            fake.adapters_extra = fake.adapters_extra.replace("802.3", media_type);
            fake.ipif = r#"[{"InterfaceIndex":9,"Forwarding":"Enabled"},{"InterfaceIndex":12,"Forwarding":"Enabled"},{"InterfaceIndex":20,"Forwarding":"Disabled"}]"#.into();
            let inv = WindowsBackend::new(fake).inventory().unwrap();
            assert!(
                inv.forwarding,
                "{media_type}: only the cabled adapters decide it"
            );
        }
    }

    #[test]
    fn a_route_is_installed_with_the_metric_that_the_owned_route_query_selects() {
        let through = RouteEntry {
            destination: Ipv4Addr::new(169, 254, 9, 3),
            via: Ipv4Addr::new(192, 0, 2, 8),
            interface: "Ethernet 3".into(),
        };
        assert_eq!(
            new_route(&through, "'Ethernet 3'"),
            format!(
                "New-NetRoute -DestinationPrefix 169.254.9.3/32 -NextHop 192.0.2.8 -InterfaceAlias 'Ethernet 3' -RouteMetric {ROUTE_METRIC} -PolicyStore ActiveStore"
            )
        );
        assert!(QUERY_OWNED_ROUTES.contains(&format!("$_.RouteMetric -eq {ROUTE_METRIC} ")));
    }

    #[test]
    fn a_neighbours_own_address_is_routed_on_the_link_with_no_gateway() {
        let own = RouteEntry {
            destination: Ipv4Addr::new(169, 254, 1, 1),
            via: Ipv4Addr::new(169, 254, 1, 1),
            interface: "Ethernet 3".into(),
        };
        let mut fake = Fake::new();
        fake.owned =
            r#"[{"DestinationPrefix":"169.254.1.1/32","NextHop":"0.0.0.0","InterfaceIndex":9}]"#
                .into();
        let mut backend = WindowsBackend::new(fake);
        assert_eq!(backend.inventory().unwrap().routes, vec![own.clone()]);
        backend.apply(&Action::AddRoute(own)).unwrap();
        assert!(
            backend
                .system
                .ran
                .join("\n")
                .contains("-DestinationPrefix 169.254.1.1/32 -NextHop 0.0.0.0 ")
        );
    }

    #[test]
    fn forwarding_covers_a_direct_ethernet_adapter_as_well_as_thunderbolt_and_usb() {
        let nic = "Realtek PCIe GbE Family Controller";
        let mut fake = with_extra_adapter(nic, "");
        fake.ipif = r#"[{"InterfaceIndex":9,"Forwarding":"Enabled"},{"InterfaceIndex":12,"Forwarding":"Enabled"},{"InterfaceIndex":20,"Forwarding":"Disabled"}]"#.into();
        let mut backend = WindowsBackend::new(fake);
        assert!(
            !backend.inventory().unwrap().forwarding,
            "a link adapter that does not forward means the machine does not"
        );
        backend
            .apply(&Action::SetForwarding { enabled: true })
            .unwrap();
        let ran = backend.system.ran.join("\n");
        let set = ran
            .lines()
            .find(|l| l.contains("-Forwarding Enabled"))
            .expect("forwarding was enabled");
        assert!(set.contains("'Ethernet 5'"), "{set}");
        assert!(set.contains("'Ethernet 3'"), "{set}");
        assert!(
            !set.contains("'Ethernet',") && !set.contains("'Ethernet' "),
            "the LAN adapter is not touched: {set}"
        );
    }

    #[test]
    fn a_capture_stores_the_exact_queries_the_inventory_runs() {
        struct Quiet;
        impl System for Quiet {
            fn read(&self, _: &str) -> Option<String> {
                None
            }
            fn write(&mut self, _: &str, _: &str) -> Result<(), String> {
                Err("a capture only reads".into())
            }
            fn run(&mut self, _: &[&str]) -> Result<String, String> {
                Err("a capture lists commands without running them".into())
            }
        }
        let captures = WindowsBackend::new(Quiet).captures().unwrap();
        for query in [
            QUERY_ADAPTERS,
            QUERY_ADDRESSES,
            QUERY_DEFAULT_ROUTES,
            QUERY_OWNED_ROUTES,
            QUERY_IP_INTERFACES,
        ] {
            let expected = powershell(&json_array(query));
            assert!(
                captures
                    .iter()
                    .any(|c| matches!(c, Capture::Command { argv, .. } if *argv == expected)),
                "{query}"
            );
        }
        assert!(captures.iter().any(
            |c| matches!(c, Capture::Command { name, .. } if name == "physical-media-type.txt")
        ));
    }

    /// Undoes each step on a host that refuses the commands containing `refuses`: whether it
    /// succeeded, and what ran.
    fn undone(refuses: &str, scripts: &[&str]) -> (Vec<bool>, Vec<String>) {
        let mut backend = WindowsBackend::new(Fake {
            refuses: Some(refuses.into()),
            ..Fake::new()
        });
        let undone = scripts
            .iter()
            .map(|script| backend.undo(&powershell(script)).is_ok())
            .collect();
        (undone, backend.system.ran)
    }

    #[test]
    fn an_undo_that_is_refused_fails_while_the_change_is_there() {
        let scripts = [
            "Remove-NetRoute -DestinationPrefix 169.254.9.9/32 -InterfaceAlias 'Ethernet 3' -Confirm:$false",
            "Set-NetIPInterface -InterfaceAlias 'Ethernet 3' -AddressFamily IPv4 -Dhcp Disabled",
            "Set-NetIPInterface -InterfaceAlias 'Ethernet 3','Ethernet 4' -AddressFamily IPv4 -Forwarding Disabled",
        ];
        assert_eq!(undone("Ethernet", &scripts).0, [false; 3]);
    }

    #[test]
    fn an_undo_has_nothing_left_to_do_once_the_adapter_or_the_route_has_gone() {
        let scripts = [
            "Remove-NetRoute -DestinationPrefix 169.254.9.9/32 -InterfaceAlias 'Ethernet 9' -Confirm:$false",
            "Remove-NetRoute -DestinationPrefix 169.254.9.8/32 -InterfaceAlias 'Ethernet 3' -Confirm:$false",
            "New-NetRoute -DestinationPrefix 169.254.9.9/32 -NextHop 0.0.0.0 -InterfaceAlias 'Ethernet 3' -RouteMetric 99 -PolicyStore ActiveStore",
            "Set-NetIPInterface -InterfaceAlias 'Ethernet 9' -AddressFamily IPv4 -Dhcp Disabled",
        ];
        assert_eq!(undone("Ethernet", &scripts), (vec![true; 4], vec![]));
    }

    #[test]
    fn forwarding_is_undone_on_the_adapters_that_are_left() {
        let step = |adapters: &str| {
            format!(
                "Set-NetIPInterface -InterfaceAlias {adapters} -AddressFamily IPv4 -Forwarding Disabled"
            )
        };
        let (undone, ran) = undone(
            "'Ethernet 9'",
            &[&step("'Ethernet 3','Ethernet 9','Ethernet 4'")],
        );
        assert_eq!(undone, [true]);
        assert_eq!(ran, [step("'Ethernet 3','Ethernet 4'")]);
    }
}
