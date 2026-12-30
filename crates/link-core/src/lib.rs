//! Pure planning for direct machine-to-machine links.
//!
//! The planner maps an [`Inventory`] (what a backend observed) to a [`Plan`] (actions to apply and
//! diagnoses to report). It performs no I/O, so every rule is testable from captured states.

pub mod bundle;
pub mod journal;
pub mod probe;
pub mod reconcile;
pub mod routing;
pub mod system;

use std::net::Ipv4Addr;

/// Physical medium of a direct link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Medium {
    Thunderbolt,
    /// A Mac's USB-C network function (NCM) seen from the other end.
    UsbNcm,
    /// An existing LAN shared with the peer, which this host is on by a cable. Addresses belong to
    /// the network, so the planner never configures it; it only offers it as a high-cost route.
    Lan,
    /// An existing LAN shared with the peer, which this host is on by Wi-Fi. Treated as a [`Medium::Lan`].
    Wifi,
    /// A cable straight between two Ethernet NICs, such as the QSFP link between two DGX Sparks.
    DirectEthernet,
}

impl Medium {
    /// Whether the segment belongs to a network that the peer is on as well, so it is not a cable
    /// between the two hosts.
    pub fn is_shared(self) -> bool {
        match self {
            Medium::Lan | Medium::Wifi => true,
            Medium::Thunderbolt | Medium::UsbNcm | Medium::DirectEthernet => false,
        }
    }
}

/// The state of one RDMA port, as the kernel reports it for an RDMA-capable NIC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdmaPort {
    pub device: String,
    pub port: u32,
    /// The network interface the port sits on.
    pub interface: String,
    /// The kernel's logical port state, such as `ACTIVE` or `DOWN`.
    pub state: String,
    /// Whether the port carries Ethernet (RoCE) rather than InfiniBand.
    pub ethernet: bool,
    pub rate_gbps: Option<u32>,
    /// IPv4 addresses that have a RoCE v2 entry in the port's address table.
    pub roce_v2_addresses: Vec<Ipv4Addr>,
}

/// An IPv4 address with its prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub ip: Ipv4Addr,
    pub prefix: u8,
}

impl Address {
    /// Whether the address lies in 169.254.0.0/16.
    pub fn is_link_local(&self) -> bool {
        self.ip.is_link_local()
    }
}

/// How an interface got its address, which decides whether the planner may replace it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressSource {
    Automatic,
    /// A deliberate operator choice, kept unless replacement is requested.
    Manual,
}

/// One interface as observed by a backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    /// `None` for an interface that is not a direct link (Wi-Fi, Ethernet, Tailscale and so on).
    pub medium: Option<Medium>,
    /// A cable with a live peer is attached.
    pub carrier: bool,
    pub address: Option<(Address, AddressSource)>,
    /// Carries the default route, so it is never touched.
    pub default_route: bool,
    /// Negotiated link speed in Mbit/s, when the backend can read it.
    pub speed_mbps: Option<u32>,
    /// Whether the network manager would reconfigure this interface behind the daemon's back.
    pub manager_owned: bool,
}

/// A host route linkd installs: to reach a machine through the neighbour on `interface` whose
/// address is `via`, or, where `via` is the destination itself, to reach a neighbour's own address
/// on the cable it belongs to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RouteEntry {
    pub destination: Ipv4Addr,
    pub via: Ipv4Addr,
    pub interface: String,
}

impl RouteEntry {
    /// Whether the destination is on the link itself, with no gateway in between. Every direct link
    /// uses the same link-local network, so without such a route the kernel picks one link for all
    /// of that network's addresses, whichever cable the neighbour is on.
    pub fn is_on_link(&self) -> bool {
        self.destination == self.via
    }
}

/// One next hop of a route: the neighbour's address on a link and the interface it is reached by.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NextHop {
    pub via: Ipv4Addr,
    pub interface: String,
}

/// A host route that spreads flows over several next hops, one per parallel link to the same
/// neighbour. It exists only where a measurement showed the links carry more together than one
/// alone (see [`bundle`]); every other route has a single next hop and is a [`RouteEntry`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SpreadRoute {
    pub destination: Ipv4Addr,
    /// At least two next hops, sorted, so equal routes compare equal.
    pub hops: Vec<NextHop>,
}

/// The routing state a node wants on its host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesiredRouting {
    /// Whether this machine relays traffic for others, so only computed relays forward.
    pub forwarding: bool,
    pub routes: Vec<RouteEntry>,
    /// Routes that spread flows over parallel links; empty on a host that cannot.
    pub spread: Vec<SpreadRoute>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    pub interfaces: Vec<Interface>,
    /// RDMA ports the host reports, empty on a host with no RDMA-capable NIC.
    pub rdma: Vec<RdmaPort>,
    /// Whether the host currently forwards IP traffic between interfaces.
    pub forwarding: bool,
    /// The routes linkd owns on the host; routes it did not install are never listed.
    pub routes: Vec<RouteEntry>,
    /// The spread routes linkd owns on the host.
    pub spread: Vec<SpreadRoute>,
    /// Peer devices the backend can see on a port but that expose no network function, typically
    /// because macOS is waiting for the user to approve the accessory.
    pub blocked_accessories: Vec<String>,
    /// Interfaces linkd told the network manager to leave alone and that could equally be on a LAN,
    /// so they are given back when no peer is on them. An interface that is only ever a cable, by
    /// its kind or by the operator's configuration, is not listed.
    pub returnable: Vec<String>,
}

/// A change a backend must apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Give the interface automatic link-local addressing, so peers need no agreed subnet.
    AssignLinkLocal {
        interface: String,
    },
    /// Stop the network manager reconfiguring the interface.
    MarkUnmanaged {
        interface: String,
    },
    /// Undo [`Action::MarkUnmanaged`] and [`Action::AssignLinkLocal`] on an interface no peer is on,
    /// so the network manager runs it again.
    ReturnToManager {
        interface: String,
    },
    /// Turn IP forwarding on or off for the whole host.
    SetForwarding {
        enabled: bool,
    },
    AddRoute(RouteEntry),
    RemoveRoute(RouteEntry),
    AddSpreadRoute(SpreadRoute),
    RemoveSpreadRoute(SpreadRoute),
}

/// Actions that bring the host's forwarding flag and linkd-owned routes to the desired state.
/// Routes linkd does not own never appear in the inventory, so they are never removed.
pub fn plan_routing(inventory: &Inventory, desired: &DesiredRouting) -> Vec<Action> {
    plan_routing_with_ownership(inventory, desired, true)
}

/// Like [`plan_routing`], but only turns IP forwarding off when `forwarding_owned_by_linkd` is
/// true, so pre-existing host forwarding (containers, Kubernetes, VM NAT) is preserved.
pub fn plan_routing_with_ownership(
    inventory: &Inventory,
    desired: &DesiredRouting,
    forwarding_owned_by_linkd: bool,
) -> Vec<Action> {
    let mut actions = Vec::new();
    if desired.forwarding && !inventory.forwarding {
        actions.push(Action::SetForwarding { enabled: true });
    } else if !desired.forwarding && inventory.forwarding && forwarding_owned_by_linkd {
        actions.push(Action::SetForwarding { enabled: false });
    }
    for route in &inventory.routes {
        if !desired.routes.contains(route) {
            actions.push(Action::RemoveRoute(route.clone()));
        }
    }
    for route in &inventory.spread {
        if !desired.spread.contains(route) {
            actions.push(Action::RemoveSpreadRoute(route.clone()));
        }
    }
    for route in &desired.routes {
        if !inventory.routes.contains(route) {
            actions.push(Action::AddRoute(route.clone()));
        }
    }
    for route in &desired.spread {
        if !inventory.spread.contains(route) {
            actions.push(Action::AddSpreadRoute(route.clone()));
        }
    }
    actions
}

/// A finding for the operator, with no automatic fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Diagnosis {
    NoPeer {
        interface: String,
    },
    /// A device is attached but blocked. macOS shows "Allow accessory to connect" on the desktop
    /// and it cannot be answered from a daemon; the fix is the user's approval or the Privacy and
    /// Security setting "Allow accessories to connect".
    AccessoryBlocked {
        device: String,
    },
    /// A USB link below the minimum useful speed, typically a plug that needs turning over.
    UsbDegraded {
        interface: String,
        speed_mbps: u32,
    },
    /// An RDMA port whose link is present but whose logical state is not `ACTIVE`.
    RdmaPortNotActive {
        device: String,
        interface: String,
        state: String,
    },
    /// An active RoCE port with no RoCE v2 entry for the interface's address, so RDMA traffic
    /// has no address to use.
    RdmaAddressMissing {
        device: String,
        interface: String,
    },
}

/// The finding as one line for an operator, naming the step that fixes it.
impl std::fmt::Display for Diagnosis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Diagnosis::NoPeer { interface } => write!(f, "{interface}: no peer on the cable"),
            Diagnosis::UsbDegraded {
                interface,
                speed_mbps,
            } => write!(
                f,
                "{interface}: trained at {speed_mbps} Mbit/s, so only the USB 2 pair is in use; turn the plug over"
            ),
            Diagnosis::RdmaPortNotActive {
                device,
                interface,
                state,
            } => write!(
                f,
                "{interface}: RDMA device {device} is {state}, not ACTIVE; check the cable and the peer's port"
            ),
            Diagnosis::RdmaAddressMissing { device, interface } => write!(
                f,
                "{interface}: RDMA device {device} has no RoCE v2 entry for the interface address"
            ),
            Diagnosis::AccessoryBlocked { device } => write!(
                f,
                "{device}: blocked; approve it in the accessory prompt or in Privacy and Security"
            ),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub actions: Vec<Action>,
    pub diagnoses: Vec<Diagnosis>,
}

/// A USB link below this speed trained only the USB 2 pair.
pub const USB_MIN_SPEED_MBPS: u32 = 5_000;

/// Plans changes for every direct-link interface in the inventory.
pub fn plan(inventory: &Inventory) -> Plan {
    let mut plan = Plan::default();
    for port in &inventory.rdma {
        let Some(iface) = inventory
            .interfaces
            .iter()
            .find(|i| i.name == port.interface)
        else {
            continue;
        };
        if !iface.carrier {
            continue;
        }
        if port.state != "ACTIVE" {
            plan.diagnoses.push(Diagnosis::RdmaPortNotActive {
                device: port.device.clone(),
                interface: port.interface.clone(),
                state: port.state.clone(),
            });
        } else if port.ethernet
            && let Some((address, _)) = iface.address
            && !port.roce_v2_addresses.contains(&address.ip)
        {
            plan.diagnoses.push(Diagnosis::RdmaAddressMissing {
                device: port.device.clone(),
                interface: port.interface.clone(),
            });
        }
    }
    for device in &inventory.blocked_accessories {
        plan.diagnoses.push(Diagnosis::AccessoryBlocked {
            device: device.clone(),
        });
    }
    for iface in &inventory.interfaces {
        let Some(medium) = iface.medium else { continue };
        if iface.default_route || medium.is_shared() {
            continue;
        }
        if iface.manager_owned {
            plan.actions.push(Action::MarkUnmanaged {
                interface: iface.name.clone(),
            });
        }
        if !iface.carrier {
            plan.diagnoses.push(Diagnosis::NoPeer {
                interface: iface.name.clone(),
            });
            continue;
        }
        if medium == Medium::UsbNcm
            && let Some(speed_mbps) = iface.speed_mbps
            && speed_mbps < USB_MIN_SPEED_MBPS
        {
            plan.diagnoses.push(Diagnosis::UsbDegraded {
                interface: iface.name.clone(),
                speed_mbps,
            });
        }
        let usable = matches!(iface.address, Some((_, AddressSource::Manual)))
            || matches!(iface.address, Some((a, _)) if a.is_link_local());
        if !usable {
            plan.actions.push(Action::AssignLinkLocal {
                interface: iface.name.clone(),
            });
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(name: &str, medium: Medium) -> Interface {
        Interface {
            name: name.into(),
            medium: Some(medium),
            carrier: true,
            address: None,
            default_route: false,
            speed_mbps: None,
            manager_owned: false,
        }
    }

    fn plan_one(iface: Interface) -> Plan {
        plan(&Inventory {
            interfaces: vec![iface],
            ..Inventory::default()
        })
    }

    #[test]
    fn unaddressed_link_gets_link_local() {
        let p = plan_one(link("bridge0", Medium::Thunderbolt));
        assert_eq!(
            p.actions,
            vec![Action::AssignLinkLocal {
                interface: "bridge0".into()
            }]
        );
    }

    #[test]
    fn existing_link_local_is_left_alone() {
        let mut i = link("bridge0", Medium::Thunderbolt);
        i.address = Some((
            Address {
                ip: Ipv4Addr::new(169, 254, 170, 61),
                prefix: 16,
            },
            AddressSource::Automatic,
        ));
        assert!(plan_one(i).actions.is_empty());
    }

    #[test]
    fn manual_address_is_kept() {
        let mut i = link("bridge0", Medium::Thunderbolt);
        i.address = Some((
            Address {
                ip: Ipv4Addr::new(192, 0, 2, 2),
                prefix: 24,
            },
            AddressSource::Manual,
        ));
        assert!(plan_one(i).actions.is_empty());
    }

    #[test]
    fn automatic_non_link_local_address_is_replaced() {
        let mut i = link("bridge0", Medium::Thunderbolt);
        i.address = Some((
            Address {
                ip: Ipv4Addr::new(192, 0, 2, 2),
                prefix: 24,
            },
            AddressSource::Automatic,
        ));
        assert_eq!(plan_one(i).actions.len(), 1);
    }

    #[test]
    fn default_route_and_non_link_interfaces_are_never_touched() {
        let mut routed = link("en0", Medium::Thunderbolt);
        routed.default_route = true;
        let mut other = link("utun3", Medium::Thunderbolt);
        other.medium = None;
        let p = plan(&Inventory {
            interfaces: vec![routed, other],
            ..Inventory::default()
        });
        assert_eq!(p, Plan::default());
    }

    #[test]
    fn missing_peer_is_diagnosed_not_configured() {
        let mut i = link("bridge0", Medium::Thunderbolt);
        i.carrier = false;
        let p = plan_one(i);
        assert!(p.actions.is_empty());
        assert_eq!(
            p.diagnoses,
            vec![Diagnosis::NoPeer {
                interface: "bridge0".into()
            }]
        );
    }

    #[test]
    fn slow_usb_link_is_diagnosed() {
        let mut i = link("enx1", Medium::UsbNcm);
        i.speed_mbps = Some(480);
        let p = plan_one(i);
        assert_eq!(
            p.diagnoses,
            vec![Diagnosis::UsbDegraded {
                interface: "enx1".into(),
                speed_mbps: 480
            }]
        );
    }

    #[test]
    fn fast_usb_link_is_not_flagged_and_manager_owned_is_unmanaged() {
        let mut i = link("enx1", Medium::UsbNcm);
        i.speed_mbps = Some(10_000);
        i.manager_owned = true;
        let p = plan_one(i);
        assert!(p.diagnoses.is_empty());
        assert!(p.actions.contains(&Action::MarkUnmanaged {
            interface: "enx1".into()
        }));
    }

    #[test]
    fn lan_segment_is_never_configured() {
        for medium in [Medium::Lan, Medium::Wifi] {
            let mut i = link("en0", medium);
            i.manager_owned = true;
            assert_eq!(plan_one(i), Plan::default(), "{medium:?}");
        }
    }

    #[test]
    fn blocked_accessory_is_diagnosed() {
        let p = plan(&Inventory {
            blocked_accessories: vec!["Mac".into()],
            ..Inventory::default()
        });
        assert_eq!(
            p.diagnoses,
            vec![Diagnosis::AccessoryBlocked {
                device: "Mac".into()
            }]
        );
    }

    fn rdma_inventory(state: &str, carrier: bool, addresses: Vec<Ipv4Addr>) -> Inventory {
        let mut iface = link("enp1s0f1np1", Medium::DirectEthernet);
        iface.carrier = carrier;
        iface.address = Some((
            Address {
                ip: Ipv4Addr::new(169, 254, 7, 7),
                prefix: 16,
            },
            AddressSource::Automatic,
        ));
        Inventory {
            interfaces: vec![iface],
            rdma: vec![RdmaPort {
                device: "rocep1s0f1".into(),
                port: 1,
                interface: "enp1s0f1np1".into(),
                state: state.into(),
                ethernet: true,
                rate_gbps: Some(200),
                roce_v2_addresses: addresses,
            }],
            ..Inventory::default()
        }
    }

    #[test]
    fn an_active_rdma_port_with_the_interface_address_has_nothing_to_report() {
        let inv = rdma_inventory("ACTIVE", true, vec![Ipv4Addr::new(169, 254, 7, 7)]);
        assert!(plan(&inv).diagnoses.is_empty());
    }

    #[test]
    fn an_rdma_port_that_is_not_active_while_the_cable_is_present_is_diagnosed() {
        let inv = rdma_inventory("INIT", true, vec![]);
        assert_eq!(
            plan(&inv).diagnoses,
            vec![Diagnosis::RdmaPortNotActive {
                device: "rocep1s0f1".into(),
                interface: "enp1s0f1np1".into(),
                state: "INIT".into()
            }]
        );
    }

    #[test]
    fn an_active_roce_port_without_a_v2_entry_for_the_address_is_diagnosed() {
        let inv = rdma_inventory("ACTIVE", true, vec![Ipv4Addr::new(192, 0, 2, 1)]);
        assert_eq!(
            plan(&inv).diagnoses,
            vec![Diagnosis::RdmaAddressMissing {
                device: "rocep1s0f1".into(),
                interface: "enp1s0f1np1".into()
            }]
        );
    }

    #[test]
    fn no_cable_means_no_rdma_diagnosis_only_the_no_peer_one() {
        let inv = rdma_inventory("DOWN", false, vec![]);
        let diagnoses = plan(&inv).diagnoses;
        assert_eq!(diagnoses.len(), 1);
        assert!(matches!(diagnoses[0], Diagnosis::NoPeer { .. }));
    }
}
