//! One daemon step: ties a [`Node`], a backend and a probe together.
//!
//! [`Daemon::tick`] is called on a timer by the process that owns the sockets. It reads the host,
//! configures its links, measures them, floods any change in link-state, and brings the host's
//! forwarding and routes to what the node computes. It owns no sockets, so it is tested with
//! fakes.

use crate::handover::{Handover, LeavingAlone};
use crate::{Node, Send};
use link_core::bundle::{self, Decision, Measurement};
use link_core::probe::{Health, Sample};
use link_core::reconcile::{
    Backend, BackendError, Undo, reconcile, reconcile_routing_with_ownership,
};
use link_core::{Action, Diagnosis, Inventory, Medium};
use link_status::{InterfaceStatus, NeighbourStatus, Status};
use std::collections::BTreeMap;

/// A tick that stopped at a backend error, with the frames it had ready before then. They still have
/// to be sent: neighbours count missed hellos, and a flooded change is not flooded again until the
/// next refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedRound {
    pub error: BackendError,
    pub sends: Vec<Send>,
}

/// Measures one link to one peer.
pub trait Prober {
    /// Told the inventory at the start of every tick, before any probe, so a prober follows the
    /// carrier and speed of each interface as they change.
    fn observe(&mut self, _inventory: &Inventory) {}

    fn probe(&mut self, interface: &str, peer: &str) -> Sample;
}

/// Liveness only: a neighbour is reachable while the interface has a peer present, measured at the
/// interface's negotiated speed when the backend reports one. It does not run a throughput test.
#[derive(Default)]
pub struct CarrierProber {
    links: BTreeMap<String, (bool, u32)>,
}

/// The speed assumed for an interface whose backend cannot read it, in Mbit/s.
pub const UNKNOWN_SPEED_MBPS: u32 = 1_000;

impl Prober for CarrierProber {
    fn observe(&mut self, inventory: &Inventory) {
        self.links = inventory
            .interfaces
            .iter()
            .map(|i| {
                (
                    i.name.clone(),
                    (i.carrier, i.speed_mbps.unwrap_or(UNKNOWN_SPEED_MBPS)),
                )
            })
            .collect();
    }

    fn probe(&mut self, interface: &str, _peer: &str) -> Sample {
        match self.links.get(interface) {
            Some(&(true, mbps)) => Sample::Reached { mbps },
            _ => Sample::Lost,
        }
    }
}

/// Ticks between refreshes of this machine's own advert. A peer that restarted or joined late
/// holds none of the link-state it missed, and a lost frame is never retransmitted, so every
/// machine periodically floods its links again; the database converges within one period.
pub const REFRESH_TICKS: u64 = 10;

/// Consecutive ticks without a hello from a neighbour before the daemon counts its probe as lost.
/// A neighbour sends one hello per tick, so this is how many it may miss. The carrier can stay up
/// while the machine at the far end stops, so the probe alone never sees that.
pub const HELLO_MISSES_TO_DEAD: u32 = 3;

pub struct Daemon<B: Backend, P: Prober> {
    node: Node,
    backend: B,
    prober: P,
    health: BTreeMap<(String, String), Health>,
    ticks: u64,
    forwarding_owned: bool,
    diagnoses: Vec<Diagnosis>,
    round_failure: Option<String>,
    /// Which NICs go back to the network manager, and when.
    handover: Handover,
    /// What the last tick read from the host.
    inventory: Inventory,
    /// Whether an interface the backend reports as a shared LAN or Wi-Fi segment is joined.
    lan_discovery: bool,
    /// What each peer's parallel cables were measured to carry, by machine name.
    measurements: BTreeMap<String, Measurement>,
}

impl<B: Backend, P: Prober> Daemon<B, P> {
    pub fn new(node: Node, backend: B, prober: P) -> Self {
        Self {
            node,
            backend,
            prober,
            health: BTreeMap::new(),
            ticks: 0,
            forwarding_owned: false,
            diagnoses: Vec::new(),
            round_failure: None,
            handover: Handover::default(),
            inventory: Inventory::default(),
            lan_discovery: false,
            measurements: BTreeMap::new(),
        }
    }

    /// Spreads traffic relayed through a peer over every cable to it, for each peer whose
    /// measurement shows its cables carry more together than one alone. A peer with no
    /// measurement, or whose measurement shows no gain, keeps one path, and a host whose backend
    /// cannot spread never spreads.
    #[must_use]
    pub fn with_measurements(mut self, measurements: BTreeMap<String, Measurement>) -> Self {
        self.measurements = measurements;
        self
    }

    /// Joins the LAN and Wi-Fi segments the backend reports, as a fallback behind every cable. Off
    /// unless asked for, because it sends this machine's signed hellos onto networks that are not
    /// a cable between two machines that trust each other.
    #[must_use]
    pub fn with_lan_discovery(mut self, enabled: bool) -> Self {
        self.lan_discovery = enabled;
        self
    }

    /// What the last tick found wrong and could not fix.
    pub fn diagnoses(&self) -> &[Diagnosis] {
        &self.diagnoses
    }

    /// What this daemon knows, for tools on the same host: the interfaces and neighbours, what it
    /// found wrong and could not fix, and the devices the host blocks. `transport_failures` are
    /// the interfaces the transport could not serve, which the daemon itself never sees.
    pub fn status(&self, transport_failures: &[String]) -> Status {
        Status {
            machine: self.node.machine().to_owned(),
            interfaces: self
                .inventory
                .interfaces
                .iter()
                .map(|i| InterfaceStatus {
                    name: i.name.clone(),
                    medium: i.medium.map(|m| format!("{m:?}")),
                    carrier: i.carrier,
                    address: i.address.map(|(a, _)| format!("{}/{}", a.ip, a.prefix)),
                    speed_mbps: i.speed_mbps,
                })
                .collect(),
            neighbours: self
                .node
                .links()
                .into_iter()
                .map(|(interface, peer, up, cost)| NeighbourStatus {
                    interface,
                    peer,
                    up,
                    cost,
                })
                .collect(),
            diagnoses: self.diagnoses.iter().map(ToString::to_string).collect(),
            blocked_accessories: self.inventory.blocked_accessories.clone(),
            transport_failures: transport_failures.to_vec(),
            round_failure: self.round_failure.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn node(&self) -> &Node {
        &self.node
    }

    /// Handles a received frame; the frames to send in response are returned.
    pub fn receive(&mut self, interface: &str, bytes: &[u8]) -> Vec<Send> {
        self.node.receive(interface, bytes)
    }

    /// Why the last tick stopped before its end, until a tick completes.
    pub fn round_failure(&self) -> Option<&str> {
        self.round_failure.as_deref()
    }

    /// One round: configure links, learn addresses, say hello, probe neighbours, flood changes
    /// and apply routing. Fails at the first backend error, so a partial round is never reported
    /// as complete. The host is read afresh on every tick, so the next one makes good what a
    /// failed one left undone.
    pub fn tick(&mut self) -> Result<Vec<Send>, FailedRound> {
        let mut sends = Vec::new();
        let result = self.round(&mut sends);
        self.round_failure = result.as_ref().err().map(|e| e.0.clone());
        match result {
            Ok(()) => Ok(sends),
            Err(error) => Err(FailedRound { error, sends }),
        }
    }

    fn round(&mut self, out: &mut Vec<Send>) -> Result<(), BackendError> {
        self.handover.observe(&self.backend.inventory()?);
        let left_alone = self.handover.left_alone();
        let mut backend = LeavingAlone {
            backend: &mut self.backend,
            names: &left_alone,
        };
        self.diagnoses = reconcile(&mut backend)?.diagnoses;
        self.inventory = backend.inventory()?;
        // The interface is dropped if its cable went since the first read, so what was found out about
        // that cable goes too.
        self.handover.observe(&self.inventory);
        let inventory = &self.inventory;
        self.prober.observe(inventory);
        // The interfaces follow the host: a cable plugged in later is joined, and one that went
        // away or stopped being a direct link is dropped with its neighbours.
        let links: Vec<_> = inventory
            .interfaces
            .iter()
            .filter(|i| i.carrier)
            .filter(|i| {
                i.medium
                    .is_some_and(|m| self.lan_discovery || !m.is_shared())
            })
            .collect();
        let gone: Vec<String> = self
            .node
            .interfaces()
            .iter()
            .filter(|name| !links.iter().any(|i| &i.name == *name))
            .cloned()
            .collect();
        for name in gone {
            out.extend(self.node.drop_interface(&name));
            self.health.retain(|(interface, _), _| *interface != name);
        }
        for interface in links {
            self.node.add_interface(interface.name.clone());
            self.node.set_lan(
                &interface.name,
                interface.medium.is_some_and(Medium::is_shared),
            );
            match interface.address {
                Some((address, _)) => self.node.set_address(interface.name.clone(), address.ip),
                None => self.node.clear_address(&interface.name),
            }
        }
        out.extend(self.node.hellos());
        self.node.age();
        for (interface, peer) in self.node.neighbours() {
            // A healthy neighbour's hello arrives between ticks, so it reads 1 here after one tick.
            let silent = self.node.silent_ticks(&interface, &peer).unwrap_or(0);
            let sample = if silent > HELLO_MISSES_TO_DEAD {
                Sample::Lost
            } else {
                self.prober.probe(&interface, &peer)
            };
            let health = self
                .health
                .entry((interface.clone(), peer.clone()))
                .or_insert_with(Health::discovered);
            health.record(sample);
            let (up, cost) = (health.up, health.cost);
            out.extend(self.node.set_link(&interface, &peer, up, cost));
        }
        self.ticks += 1;
        if self.ticks.is_multiple_of(REFRESH_TICKS) {
            out.extend(self.node.advertise());
        }
        for interface in self.handover.tick(&self.inventory, |interface| {
            self.node.hears_link_local_peer(interface)
        }) {
            self.backend.apply(&Action::ReturnToManager {
                interface: interface.clone(),
            })?;
            self.handover.returned(&interface);
        }
        let left_alone = self.handover.left_alone();
        let spreading = self.backend.spreading();
        for (peer, measurement) in &self.measurements {
            self.node.set_spreading(
                peer,
                spreading.filter(|_| bundle::decide(measurement) == Decision::Spread),
            );
        }
        let outcome = reconcile_routing_with_ownership(
            &mut LeavingAlone {
                backend: &mut self.backend,
                names: &left_alone,
            },
            &self.node.desired_routing(),
            self.forwarding_owned,
        );
        match outcome {
            Ok(outcome) => self.note_forwarding(&outcome.applied),
            Err(interrupted) => {
                self.note_forwarding(&interrupted.applied);
                return Err(interrupted.error);
            }
        }
        Ok(())
    }

    /// Remembers whether linkd is what turned the host's forwarding on, so that it turns off only
    /// what it turned on.
    fn note_forwarding(&mut self, applied: &[Undo]) {
        for undo in applied {
            match undo.action {
                Action::SetForwarding { enabled: true } => self.forwarding_owned = true,
                Action::SetForwarding { enabled: false } => self.forwarding_owned = false,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::handover::{HANDOVER_TICKS, NEGOTIATION_TICKS};
    use ed25519_dalek::SigningKey;
    use link_core::probe::{FAILURES_TO_DOWN, SUCCESSES_TO_UP};
    use link_core::reconcile::{Spreading, Undo};
    use link_core::{Address, AddressSource, Interface, Inventory, Medium, RouteEntry};
    use link_proto::{Hello, Message, seal};
    use std::collections::BTreeSet;
    use std::net::Ipv4Addr;

    pub(crate) fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub(crate) struct Host {
        pub(crate) inventory: Inventory,
        pub(crate) applied: Vec<Action>,
        pub(crate) spreading: Option<Spreading>,
        /// A cable that went away after the inventory was read: a route through it is refused.
        pub(crate) vanished: Option<String>,
        /// The carrier of every interface goes at this many reads of the inventory from now.
        pub(crate) unplugged_at_read: Option<u32>,
        /// The carrier of every interface comes back at this many reads from now.
        pub(crate) renegotiated_at_read: Option<u32>,
    }

    impl Backend for Host {
        fn inventory(&mut self) -> Result<Inventory, BackendError> {
            self.unplugged_at_read = match self.unplugged_at_read {
                Some(1) => {
                    for interface in &mut self.inventory.interfaces {
                        interface.carrier = false;
                    }
                    None
                }
                reads => reads.map(|n| n - 1),
            };
            self.renegotiated_at_read = match self.renegotiated_at_read {
                Some(1) => {
                    for interface in &mut self.inventory.interfaces {
                        interface.carrier = true;
                    }
                    None
                }
                reads => reads.map(|n| n - 1),
            };
            Ok(self.inventory.clone())
        }
        fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
            if let Action::AddRoute(route) = action
                && self.vanished.as_ref() == Some(&route.interface)
            {
                return Err(BackendError(format!(
                    "Cannot find device {}",
                    route.interface
                )));
            }
            match action {
                Action::SetForwarding { enabled } => self.inventory.forwarding = *enabled,
                Action::AddRoute(r) => self.inventory.routes.push(r.clone()),
                Action::RemoveRoute(r) => self.inventory.routes.retain(|x| x != r),
                Action::AddSpreadRoute(r) => self.inventory.spread.push(r.clone()),
                Action::RemoveSpreadRoute(r) => self.inventory.spread.retain(|x| x != r),
                Action::MarkUnmanaged { interface } => {
                    self.nic(interface).manager_owned = false;
                    self.renegotiate(interface);
                    self.inventory.returnable.push(interface.clone());
                }
                Action::ReturnToManager { interface } => {
                    self.nic(interface).manager_owned = true;
                    self.renegotiate(interface);
                    self.inventory.returnable.retain(|x| x != interface);
                }
                Action::AssignLinkLocal { .. } => {}
            }
            self.applied.push(action.clone());
            Ok(Undo {
                action: action.clone(),
                steps: Vec::new(),
            })
        }
        fn spreading(&self) -> Option<Spreading> {
            self.spreading
        }
    }

    impl Host {
        fn nic(&mut self, name: &str) -> &mut Interface {
            self.inventory
                .interfaces
                .iter_mut()
                .find(|i| i.name == name)
                .unwrap()
        }

        /// The link was set down and up, and a physical NIC is without a carrier until it has
        /// negotiated with the far end again: several ticks, each of a few reads.
        fn renegotiate(&mut self, interface: &str) {
            self.nic(interface).carrier = false;
            self.renegotiated_at_read = Some(15);
        }

        /// How often each interface was taken from the network manager and given back.
        fn handovers(&self) -> (usize, usize) {
            let count =
                |wanted: fn(&Action) -> bool| self.applied.iter().filter(|a| wanted(a)).count();
            (
                count(|a| matches!(a, Action::MarkUnmanaged { .. })),
                count(|a| matches!(a, Action::ReturnToManager { .. })),
            )
        }
    }

    pub(crate) struct Script(pub(crate) Vec<Sample>);

    impl Prober for Script {
        fn probe(&mut self, _: &str, _: &str) -> Sample {
            if self.0.len() > 1 {
                self.0.remove(0)
            } else {
                self.0[0]
            }
        }
    }

    pub(crate) fn host(address: Ipv4Addr) -> Host {
        Host {
            inventory: Inventory {
                interfaces: vec![Interface {
                    name: "bridge0".into(),
                    medium: Some(Medium::Thunderbolt),
                    carrier: true,
                    address: Some((
                        Address {
                            ip: address,
                            prefix: 16,
                        },
                        AddressSource::Automatic,
                    )),
                    default_route: false,
                    speed_mbps: None,
                    manager_owned: false,
                }],
                ..Inventory::default()
            },
            applied: Vec::new(),
            spreading: None,
            vanished: None,
            unplugged_at_read: None,
            renegotiated_at_read: None,
        }
    }

    fn daemon(samples: Vec<Sample>) -> Daemon<Host, Script> {
        let node = Node::new(
            "A",
            key(1),
            [
                ("B".to_owned(), key(2).verifying_key()),
                ("C".to_owned(), key(3).verifying_key()),
            ],
        );
        Daemon::new(node, host(Ipv4Addr::new(169, 254, 1, 1)), Script(samples))
    }

    fn hello_from_b(seq: u64) -> Vec<u8> {
        seal(
            &Message::Hello(Hello {
                machine: "B".into(),
                seq,
                address: Some(Ipv4Addr::new(169, 254, 1, 2)),
            }),
            &key(2),
        )
    }

    #[test]
    fn the_first_tick_learns_the_interface_and_says_hello_on_it() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        let out = d.tick().unwrap();
        assert!(out.iter().all(|s| s.interface == "bridge0"));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn the_status_reports_interfaces_neighbours_findings_and_blocked_accessories() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.backend.inventory.blocked_accessories = vec!["Mac".to_owned()];
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        let status = d.status(&["en9: not found".to_owned()]);
        assert_eq!(status.machine, "A");
        assert_eq!(status.interfaces.len(), 1);
        assert_eq!(status.interfaces[0].name, "bridge0");
        assert_eq!(status.interfaces[0].medium.as_deref(), Some("Thunderbolt"));
        assert_eq!(
            status.interfaces[0].address.as_deref(),
            Some("169.254.1.1/16")
        );
        assert_eq!(status.neighbours.len(), 1);
        assert_eq!(
            (status.neighbours[0].peer.as_str(), status.neighbours[0].up),
            ("B", true)
        );
        assert_eq!(status.blocked_accessories, ["Mac"]);
        assert_eq!(
            status.diagnoses,
            ["Mac: blocked; approve it in the accessory prompt or in Privacy and Security"]
        );
        assert_eq!(status.transport_failures, ["en9: not found"]);
    }

    #[test]
    fn a_status_before_the_first_tick_has_nothing_to_report() {
        let d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        let status = d.status(&[]);
        assert_eq!(status.machine, "A");
        assert!(status.interfaces.is_empty() && status.neighbours.is_empty());
    }

    #[test]
    fn a_neighbour_that_stops_answering_is_advertised_down_after_consecutive_losses() {
        let mut d = daemon(vec![
            Sample::Reached { mbps: 10_000 },
            Sample::Lost,
            Sample::Lost,
            Sample::Lost,
        ]);
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        assert_eq!(d.node().neighbours().len(), 1);
        d.tick().unwrap();
        for _ in 0..2 {
            assert!(d.tick().unwrap().len() <= 1, "no flood while still up");
        }
        let after_third_loss = d.tick().unwrap();
        assert!(after_third_loss.len() >= 2, "hello plus the changed advert");
        assert!(d.node().routing().routes.is_empty());
    }

    #[test]
    fn every_refresh_period_the_daemon_floods_its_own_advert_again() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        let mut adverts = 0;
        for _ in 0..REFRESH_TICKS * 2 {
            adverts += d
                .tick()
                .unwrap()
                .iter()
                .filter(|s| {
                    let mut v = link_proto::Verifier::default();
                    v.pin("A", key(1).verifying_key());
                    matches!(v.open(&s.bytes), Ok(Message::Advert(_)))
                })
                .count();
        }
        assert_eq!(adverts, 2);
    }

    fn b_is_up(d: &Daemon<Host, Script>) -> bool {
        d.node().direct[&("bridge0".to_owned(), "B".to_owned())].up
    }

    #[test]
    fn a_neighbour_that_stops_saying_hello_goes_down_though_the_carrier_stays_up() {
        // The prober only reads the carrier, which stays up when the machine at the far end
        // stops running linkd; the missing hellos are the only sign.
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        for seq in 2..6 {
            d.tick().unwrap();
            d.receive("bridge0", &hello_from_b(seq));
        }
        assert!(b_is_up(&d), "hellos keep the link up");
        for _ in 0..HELLO_MISSES_TO_DEAD + FAILURES_TO_DOWN + 1 {
            d.tick().unwrap();
        }
        assert!(!b_is_up(&d));
        d.receive("bridge0", &hello_from_b(100));
        for _ in 0..SUCCESSES_TO_UP + 1 {
            d.tick().unwrap();
            d.receive("bridge0", &hello_from_b(101));
        }
        assert!(b_is_up(&d), "hearing it again brings the link back");
    }

    fn advert(machine: &str, seed: u8, seq: u64, peers: &[&str], address: Ipv4Addr) -> Vec<u8> {
        seal(
            &Message::Advert(link_proto::Advert {
                machine: machine.into(),
                seq,
                links: peers
                    .iter()
                    .map(|p| link_proto::LinkAdvert {
                        peer: (*p).into(),
                        up: true,
                        cost: 1,
                    })
                    .collect(),
                addresses: vec![address],
            }),
            &key(seed),
        )
    }

    /// The route to a neighbour's own address on the cable it belongs to.
    fn on_link(address: Ipv4Addr, interface: &str) -> RouteEntry {
        RouteEntry {
            destination: address,
            via: address,
            interface: interface.into(),
        }
    }

    #[test]
    fn an_end_machine_routes_to_a_far_machine_through_its_neighbour_and_does_not_forward() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        d.tick().unwrap();
        // The graph is A-B-C: B and C both advertise, and A has advertised its link to B.
        d.receive(
            "bridge0",
            &advert("B", 2, 2, &["A", "C"], Ipv4Addr::new(169, 254, 1, 2)),
        );
        d.receive(
            "bridge0",
            &advert("C", 3, 1, &["B"], Ipv4Addr::new(169, 254, 2, 9)),
        );
        d.tick().unwrap();
        assert_eq!(
            d.backend.inventory.routes,
            [
                on_link(Ipv4Addr::new(169, 254, 1, 2), "bridge0"),
                RouteEntry {
                    destination: Ipv4Addr::new(169, 254, 2, 9),
                    via: Ipv4Addr::new(169, 254, 1, 2),
                    interface: "bridge0".into(),
                }
            ]
        );
        assert!(!d.backend.inventory.forwarding, "A is an end of the line");
        let before = d.backend.applied.len();
        d.tick().unwrap();
        assert_eq!(
            d.backend.applied.len(),
            before,
            "a second tick changes nothing"
        );
    }

    #[test]
    fn a_cable_lost_during_a_tick_fails_that_tick_and_the_next_one_recovers() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.backend.inventory.interfaces.push(second_link());
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        let hello_from_c = seal(
            &Message::Hello(Hello {
                machine: "C".into(),
                seq: 1,
                address: Some(Ipv4Addr::new(169, 254, 7, 2)),
            }),
            &key(3),
        );
        d.receive("enx1", &hello_from_c);
        d.receive(
            "bridge0",
            &advert("B", 2, 2, &["A"], Ipv4Addr::new(169, 254, 1, 2)),
        );
        d.receive(
            "enx1",
            &advert("C", 3, 2, &["A"], Ipv4Addr::new(169, 254, 7, 2)),
        );
        d.backend.vanished = Some("enx1".into());
        let failed = d.tick().unwrap_err();
        assert_eq!(failed.error.0, "Cannot find device enx1");
        assert_eq!(d.round_failure(), Some("Cannot find device enx1"));
        assert_eq!(
            d.status(&[]).round_failure.as_deref(),
            Some("Cannot find device enx1")
        );
        assert_eq!(hellos_on(&failed.sends, "bridge0"), 1);
        assert!(
            d.backend.inventory.forwarding,
            "A relays between B and C, and turned forwarding on before the failure"
        );

        d.backend.inventory.interfaces.retain(|i| i.name != "enx1");
        d.tick().unwrap();
        assert_eq!(d.round_failure(), None);
        assert!(
            !d.backend.inventory.forwarding,
            "linkd turned forwarding on, so it turns it off once A relays for nobody"
        );
    }

    /// A daemon on a host with one plain NIC that the network manager runs and has given up on.
    fn on_a_plain_nic() -> Daemon<Host, Script> {
        let mut d = daemon(vec![Sample::Reached { mbps: 1_000 }]);
        let nic = d.backend.nic("bridge0");
        nic.medium = Some(Medium::DirectEthernet);
        nic.manager_owned = true;
        d
    }

    fn ticks(d: &mut Daemon<Host, Script>, count: u32) {
        for _ in 0..count {
            d.tick().unwrap();
        }
    }

    /// Ticks until the NIC has been taken and given back this often, and returns how many it took.
    fn ticks_until(d: &mut Daemon<Host, Script>, handovers: (usize, usize)) -> u32 {
        for count in 1..=3 * HANDOVER_TICKS {
            d.tick().unwrap();
            if d.backend.handovers() == handovers {
                return count;
            }
        }
        panic!("{:?}, not {handovers:?}", d.backend.handovers());
    }

    #[test]
    fn a_nic_with_no_peer_goes_back_to_the_network_manager_once_for_each_cable() {
        let mut d = on_a_plain_nic();
        assert_eq!(ticks_until(&mut d, (1, 0)), 1, "taken at once");
        assert!(ticks_until(&mut d, (1, 1)) >= HANDOVER_TICKS, "given back");

        // The network manager has it, and is not interrupted while it asks for a lease.
        ticks(&mut d, HANDOVER_TICKS - 1);
        assert_eq!(d.backend.handovers(), (1, 1));
        assert!(d.node.interfaces().is_empty(), "and no hello is sent on it");

        // It got none, so linkd takes the NIC again and this time keeps it, though the link went
        // down and up both times it changed hands.
        ticks(&mut d, 8 * HANDOVER_TICKS);
        assert_eq!(d.backend.handovers(), (2, 1));
        assert_eq!(d.node.interfaces(), ["bridge0"]);

        // Another cable is another question.
        d.backend.nic("bridge0").carrier = false;
        ticks(&mut d, 1);
        d.backend.nic("bridge0").carrier = true;
        ticks_until(&mut d, (2, 2));
    }

    #[test]
    fn a_cable_that_stays_out_after_the_nic_changed_hands_is_noticed() {
        let mut d = on_a_plain_nic();
        ticks_until(&mut d, (1, 1));
        ticks_until(&mut d, (2, 1));
        d.backend.renegotiated_at_read = None;
        ticks(&mut d, NEGOTIATION_TICKS + 1);
        d.backend.nic("bridge0").carrier = true;
        ticks_until(&mut d, (2, 2));
    }

    #[test]
    fn a_nic_a_peer_was_heard_on_is_kept_while_its_cable_is_in() {
        let mut d = on_a_plain_nic();
        ticks(&mut d, HANDOVER_TICKS - 1);
        d.receive("bridge0", &hello_from_b(1));
        // The peer restarts or stops: the cable still leads to it.
        ticks(&mut d, 3 * HANDOVER_TICKS);
        assert_eq!(d.backend.handovers(), (1, 0));
    }

    #[test]
    fn a_hello_read_after_its_cable_went_is_not_a_peer_on_the_next_one() {
        let mut d = on_a_plain_nic();
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        d.backend.nic("bridge0").carrier = false;
        d.tick().unwrap();
        // It was waiting in the socket when the carrier went.
        d.receive("bridge0", &hello_from_b(2));
        assert!(d.node.neighbours().is_empty());
        d.backend.nic("bridge0").carrier = true;
        ticks_until(&mut d, (1, 1));
    }

    #[test]
    fn a_cable_changed_between_two_ticks_is_a_new_cable_whichever_read_saw_it_go() {
        // The reads a tick makes before it decides which interfaces it has.
        for read in 1..=3 {
            let mut d = on_a_plain_nic();
            d.tick().unwrap();
            d.receive("bridge0", &hello_from_b(1));
            d.tick().unwrap();
            d.backend.unplugged_at_read = Some(read);
            d.tick().unwrap();
            assert!(d.node.neighbours().is_empty(), "read {read}");
            d.backend.nic("bridge0").carrier = true;
            ticks_until(&mut d, (1, 1));
        }
    }

    #[test]
    fn a_peer_with_an_address_on_a_lan_does_not_make_the_nic_a_cable() {
        let mut d = on_a_plain_nic();
        d.tick().unwrap();
        d.receive(
            "bridge0",
            &seal(
                &Message::Hello(Hello {
                    machine: "B".into(),
                    seq: 1,
                    address: Some(Ipv4Addr::new(192, 0, 2, 2)),
                }),
                &key(2),
            ),
        );
        ticks_until(&mut d, (1, 1));
    }

    #[test]
    fn non_relay_endpoint_preserves_pre_existing_host_forwarding() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.backend.inventory.forwarding = true;
        d.tick().unwrap();
        assert!(
            d.backend.inventory.forwarding,
            "linkd must not disable pre-existing host forwarding"
        );
        assert!(
            !d.backend
                .applied
                .iter()
                .any(|a| matches!(a, Action::SetForwarding { enabled: false }))
        );
    }

    fn second_link() -> Interface {
        Interface {
            name: "enx1".into(),
            medium: Some(Medium::UsbNcm),
            carrier: true,
            address: Some((
                Address {
                    ip: Ipv4Addr::new(169, 254, 7, 1),
                    prefix: 16,
                },
                AddressSource::Automatic,
            )),
            default_route: false,
            speed_mbps: Some(10_000),
            manager_owned: false,
        }
    }

    fn wifi() -> Interface {
        Interface {
            name: "wlan0".into(),
            medium: Some(Medium::Wifi),
            carrier: true,
            address: Some((
                Address {
                    ip: Ipv4Addr::new(192, 0, 2, 7),
                    prefix: 24,
                },
                AddressSource::Automatic,
            )),
            default_route: true,
            speed_mbps: None,
            manager_owned: false,
        }
    }

    #[test]
    fn a_lan_is_left_alone_unless_discovery_is_turned_on() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.backend.inventory.interfaces.push(wifi());
        assert_eq!(hellos_on(&d.tick().unwrap(), "wlan0"), 0);
        assert_eq!(d.node().interfaces(), ["bridge0"]);
    }

    #[test]
    fn a_lan_is_joined_with_its_own_address_and_the_lan_cost_when_discovery_is_on() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]).with_lan_discovery(true);
        d.backend.inventory.interfaces.push(wifi());
        assert_eq!(hellos_on(&d.tick().unwrap(), "wlan0"), 1);
        let hello = Hello {
            machine: "B".into(),
            seq: 1,
            address: Some(Ipv4Addr::new(192, 0, 2, 8)),
        };
        d.receive("wlan0", &seal(&Message::Hello(hello), &key(2)));
        d.tick().unwrap();
        let link = d
            .node()
            .links()
            .into_iter()
            .find(|(interface, ..)| interface == "wlan0")
            .unwrap();
        assert!(link.3 >= link_core::probe::LAN_COST, "cost {}", link.3);
        assert!(
            !d.status(&[]).neighbours.is_empty(),
            "the LAN neighbour is in the published status"
        );
    }

    #[test]
    fn a_shared_segment_that_is_left_alone_keeps_its_medium_and_a_cable_does_not() {
        let names = BTreeSet::from([wifi().name]);
        for (medium, left) in [
            (Medium::Lan, Some(Medium::Lan)),
            (Medium::Wifi, Some(Medium::Wifi)),
            (Medium::DirectEthernet, None),
        ] {
            let mut d = daemon(vec![]);
            d.backend.inventory.interfaces = vec![Interface {
                medium: Some(medium),
                ..wifi()
            }];
            let mut backend = LeavingAlone {
                backend: &mut d.backend,
                names: &names,
            };
            assert_eq!(backend.inventory().unwrap().interfaces[0].medium, left);
        }
    }

    fn hellos_on(sends: &[Send], interface: &str) -> usize {
        sends.iter().filter(|s| s.interface == interface).count()
    }

    /// A reaches C only through B, over two cables to B: the second cable is `enx1`.
    fn spread_daemon(
        spreading: Option<Spreading>,
        measurement: Option<Measurement>,
    ) -> Daemon<Host, Script> {
        let mut daemon = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        daemon.backend.spreading = spreading;
        daemon.backend.inventory.interfaces.push(second_link());
        if let Some(measurement) = measurement {
            daemon = daemon.with_measurements(BTreeMap::from([("B".to_owned(), measurement)]));
        }
        daemon.tick().unwrap();
        daemon.receive("bridge0", &hello_from_b(1));
        let second = seal(
            &Message::Hello(Hello {
                machine: "B".into(),
                seq: 2,
                address: Some(Ipv4Addr::new(169, 254, 7, 2)),
            }),
            &key(2),
        );
        daemon.receive("enx1", &second);
        daemon.tick().unwrap();
        daemon.receive(
            "bridge0",
            &advert("B", 2, 3, &["A", "C"], Ipv4Addr::new(169, 254, 1, 2)),
        );
        daemon.receive(
            "bridge0",
            &advert("C", 3, 1, &["B"], Ipv4Addr::new(169, 254, 2, 9)),
        );
        daemon.tick().unwrap();
        daemon
    }

    fn gain() -> Measurement {
        Measurement {
            alone: vec![10_000, 10_000],
            together: 19_000,
        }
    }

    #[test]
    fn cables_that_measured_a_gain_carry_the_traffic_to_the_peer_and_through_it() {
        let mut d = spread_daemon(Some(Spreading::PerFlow), Some(gain()));
        let spread = &d.backend.inventory.spread;
        assert_eq!(
            spread.iter().map(|r| r.destination).collect::<Vec<_>>(),
            [
                Ipv4Addr::new(169, 254, 1, 2),
                Ipv4Addr::new(169, 254, 7, 2),
                Ipv4Addr::new(169, 254, 2, 9)
            ],
            "both of B's own addresses, then C's behind it"
        );
        for route in spread {
            assert_eq!(
                route
                    .hops
                    .iter()
                    .map(|h| h.interface.as_str())
                    .collect::<Vec<_>>(),
                ["bridge0", "enx1"]
            );
        }
        assert!(d.backend.inventory.routes.is_empty());
        let before = d.backend.applied.len();
        d.tick().unwrap();
        assert_eq!(
            d.backend.applied.len(),
            before,
            "the next tick changes nothing"
        );
    }

    #[test]
    fn cables_that_measured_no_gain_keep_one_path() {
        let flat = Measurement {
            alone: vec![10_000, 10_000],
            together: 10_500,
        };
        let d = spread_daemon(Some(Spreading::PerFlow), Some(flat));
        assert!(d.backend.inventory.spread.is_empty());
        assert_eq!(d.backend.inventory.routes, one_path_each());
    }

    /// B's addresses each on their own cable, and C through the first cable.
    fn one_path_each() -> [RouteEntry; 3] {
        [
            on_link(Ipv4Addr::new(169, 254, 1, 2), "bridge0"),
            on_link(Ipv4Addr::new(169, 254, 7, 2), "enx1"),
            RouteEntry {
                destination: Ipv4Addr::new(169, 254, 2, 9),
                via: Ipv4Addr::new(169, 254, 1, 2),
                interface: "bridge0".into(),
            },
        ]
    }

    #[test]
    fn nothing_is_spread_without_a_measurement_or_on_a_host_that_cannot() {
        assert!(
            spread_daemon(Some(Spreading::PerFlow), None)
                .backend
                .inventory
                .spread
                .is_empty()
        );
        let d = spread_daemon(None, Some(gain()));
        assert!(d.backend.inventory.spread.is_empty());
        assert_eq!(d.backend.inventory.routes, one_path_each());
    }

    #[test]
    fn a_host_with_one_gateway_per_route_shares_the_addresses_behind_the_peer_between_the_cables() {
        let mut d = spread_daemon(Some(Spreading::PerDestination), Some(gain()));
        let behind = |last| Ipv4Addr::new(169, 254, 2, last);
        d.receive(
            "bridge0",
            &seal(
                &Message::Advert(link_proto::Advert {
                    machine: "C".into(),
                    seq: 2,
                    links: vec![link_proto::LinkAdvert {
                        peer: "B".into(),
                        up: true,
                        cost: 1,
                    }],
                    addresses: vec![behind(9), behind(10), behind(11)],
                }),
                &key(3),
            ),
        );
        d.tick().unwrap();
        let through = |destination, via, interface: &str| RouteEntry {
            destination,
            via,
            interface: interface.into(),
        };
        let (first, second) = (Ipv4Addr::new(169, 254, 1, 2), Ipv4Addr::new(169, 254, 7, 2));
        let mut routes = d.backend.inventory.routes.clone();
        routes.sort();
        assert_eq!(
            routes,
            [
                on_link(first, "bridge0"),
                through(behind(9), first, "bridge0"),
                through(behind(10), second, "enx1"),
                through(behind(11), first, "bridge0"),
                on_link(second, "enx1"),
            ],
            "B's own addresses stay on their cables, and C's alternate"
        );
        assert!(d.backend.inventory.spread.is_empty());
        let before = d.backend.applied.len();
        d.tick().unwrap();
        assert_eq!(
            d.backend.applied.len(),
            before,
            "the next tick changes nothing"
        );

        d.backend.inventory.interfaces.retain(|i| i.name != "enx1");
        d.tick().unwrap();
        assert!(
            d.backend
                .inventory
                .routes
                .iter()
                .all(|r| r.interface == "bridge0"),
            "with one cable left everything uses it"
        );
    }

    #[test]
    fn a_host_that_filters_in_front_of_its_routes_has_both_and_loses_the_spread_with_a_cable() {
        let mut d = spread_daemon(Some(Spreading::PerFlowOverRoutes), Some(gain()));
        let per_flow = spread_daemon(Some(Spreading::PerFlow), Some(gain()));
        let per_destination = spread_daemon(Some(Spreading::PerDestination), Some(gain()));
        assert_eq!(
            d.backend.inventory.spread,
            per_flow.backend.inventory.spread
        );
        assert_eq!(
            d.backend.inventory.routes,
            per_destination.backend.inventory.routes
        );
        let before = d.backend.applied.len();
        d.tick().unwrap();
        assert_eq!(
            d.backend.applied.len(),
            before,
            "the next tick changes nothing"
        );

        d.backend.inventory.interfaces.retain(|i| i.name != "enx1");
        d.tick().unwrap();
        assert_eq!(d.backend.inventory.spread, []);
        assert!(!d.backend.inventory.routes.is_empty());
        assert!(
            d.backend
                .inventory
                .routes
                .iter()
                .all(|r| r.interface == "bridge0")
        );
    }

    #[test]
    fn a_host_with_one_gateway_per_route_shares_nothing_without_a_measured_gain() {
        let d = spread_daemon(Some(Spreading::PerDestination), None);
        assert_eq!(d.backend.inventory.routes, one_path_each());
    }

    #[test]
    fn a_spread_route_gives_way_to_a_single_route_when_a_cable_is_lost() {
        let mut d = spread_daemon(Some(Spreading::PerFlow), Some(gain()));
        d.backend.inventory.interfaces.retain(|i| i.name != "enx1");
        d.tick().unwrap();
        assert!(d.backend.inventory.spread.is_empty());
        let [b, _, c] = one_path_each();
        assert_eq!(d.backend.inventory.routes, [b, c]);
    }

    #[test]
    fn a_cable_plugged_in_after_start_is_joined_on_the_next_tick() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        assert_eq!(hellos_on(&d.tick().unwrap(), "enx1"), 0);
        d.backend.inventory.interfaces.push(second_link());
        assert_eq!(hellos_on(&d.tick().unwrap(), "enx1"), 1);
        assert_eq!(d.node().interfaces(), ["bridge0", "enx1"]);
    }

    #[test]
    fn an_interface_that_loses_its_carrier_is_dropped_with_its_neighbours() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        assert_eq!(d.node().neighbours().len(), 1);
        d.backend.inventory.interfaces[0].carrier = false;
        let out = d.tick().unwrap();
        assert!(d.node().neighbours().is_empty());
        assert!(d.node().interfaces().is_empty());
        assert_eq!(hellos_on(&out, "bridge0"), 0, "no hello on a dead cable");
        // It comes back with the cable, and the neighbour is heard again.
        d.backend.inventory.interfaces[0].carrier = true;
        assert_eq!(hellos_on(&d.tick().unwrap(), "bridge0"), 1);
        d.receive("bridge0", &hello_from_b(2));
        assert_eq!(d.node().neighbours().len(), 1);
    }

    #[test]
    fn an_interface_that_stops_being_a_direct_link_is_dropped_though_its_carrier_stays() {
        // A lease or the network manager took the NIC: the backend now reports no medium.
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        d.backend.inventory.interfaces[0].medium = None;
        d.tick().unwrap();
        assert!(d.node().interfaces().is_empty());
        assert!(d.node().neighbours().is_empty());
    }

    #[test]
    fn the_cost_follows_the_speed_the_backend_reports_now() {
        let mut d = daemon_with_carrier_prober();
        d.tick().unwrap();
        d.receive("bridge0", &hello_from_b(1));
        d.backend.inventory.interfaces[0].speed_mbps = Some(1_000);
        for seq in 2..4 {
            d.tick().unwrap();
            d.receive("bridge0", &hello_from_b(seq));
        }
        assert_eq!(
            d.node().direct[&("bridge0".to_owned(), "B".to_owned())].cost,
            link_core::probe::cost_for(1_000)
        );
    }

    fn daemon_with_carrier_prober() -> Daemon<Host, CarrierProber> {
        let node = Node::new("A", key(1), [("B".to_owned(), key(2).verifying_key())]);
        let mut host = host(Ipv4Addr::new(169, 254, 1, 1));
        host.inventory.interfaces[0].speed_mbps = Some(40_000);
        Daemon::new(node, host, CarrierProber::default())
    }

    #[test]
    fn an_interface_whose_address_is_gone_is_advertised_without_one() {
        let mut d = daemon(vec![Sample::Reached { mbps: 10_000 }]);
        d.tick().unwrap();
        d.backend.inventory.interfaces[0].address = None;
        let out = d.tick().unwrap();
        let mut verifier = link_proto::Verifier::default();
        verifier.pin("A", key(1).verifying_key());
        let hello = out
            .iter()
            .find_map(|s| match verifier.open(&s.bytes) {
                Ok(Message::Hello(h)) => Some(h),
                _ => None,
            })
            .unwrap();
        assert_eq!(hello.address, None);
    }
}
