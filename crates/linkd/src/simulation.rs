//! In-process networks of nodes: cables, and hubs that relay frames without running linkd.

use super::*;
use ed25519_dalek::SigningKey;
use link_core::routing::{DirectLink, routes};
use std::collections::VecDeque;

const MAX_DELIVERIES: usize = 20_000;

struct Net {
    nodes: BTreeMap<String, Node>,
    /// Each segment lists the (machine, interface) endpoints that hear one another.
    segments: Vec<Vec<(String, String)>>,
    queue: VecDeque<(String, String, Vec<u8>)>,
    deliveries: usize,
}

/// A stable link-local address per machine and segment, so tests can name expected routes.
fn address(machine: &str, segment: usize) -> std::net::Ipv4Addr {
    let machine_index = machine.bytes().next().unwrap_or(b'A') - b'A' + 1;
    std::net::Ipv4Addr::new(169, 254, machine_index, u8::try_from(segment).unwrap() + 1)
}

/// A machine's address on a LAN segment, from the documentation range.
fn lan_address(machine: &str) -> std::net::Ipv4Addr {
    let machine_index = machine.bytes().next().unwrap_or(b'A') - b'A' + 1;
    std::net::Ipv4Addr::new(192, 0, 2, machine_index)
}

fn key(machine: &str) -> SigningKey {
    let mut seed = [0u8; 32];
    for (i, b) in machine.bytes().enumerate() {
        seed[i % 32] ^= b.wrapping_add(i as u8);
    }
    SigningKey::from_bytes(&seed)
}

impl Net {
    fn new(machines: &[&str]) -> Self {
        let pins: Vec<_> = machines
            .iter()
            .map(|m| (m.to_string(), key(m).verifying_key()))
            .collect();
        Net {
            nodes: machines
                .iter()
                .map(|m| (m.to_string(), Node::new(*m, key(m), pins.clone())))
                .collect(),
            segments: Vec::new(),
            queue: VecDeque::new(),
            deliveries: 0,
        }
    }

    /// Joins the machines on one segment: two make a cable, more make a hub that relays frames
    /// at layer 2 and runs no linkd. Returns the segment index.
    fn connect(&mut self, machines: &[&str]) -> usize {
        let index = self.segments.len();
        let mut endpoints = Vec::new();
        for machine in machines {
            let interface = format!("if{index}");
            let node = self.nodes.get_mut(*machine).unwrap();
            node.add_interface(interface.clone());
            node.set_address(interface.clone(), address(machine, index));
            endpoints.push((machine.to_string(), interface));
        }
        self.segments.push(endpoints);
        index
    }

    /// Joins the machines on a shared LAN segment: each end is a LAN interface with a LAN address.
    fn connect_lan(&mut self, machines: &[&str]) -> usize {
        let index = self.segments.len();
        let mut endpoints = Vec::new();
        for machine in machines {
            let interface = format!("if{index}");
            let node = self.nodes.get_mut(*machine).unwrap();
            node.add_interface(interface.clone());
            node.set_lan(&interface, true);
            node.set_address(interface.clone(), lan_address(machine));
            endpoints.push((machine.to_string(), interface));
        }
        self.segments.push(endpoints);
        index
    }

    fn send(&mut self, from: &str, sends: Vec<Send>) {
        for s in sends {
            // A frame sent out of an unplugged interface reaches no one.
            let Some(segment) = self
                .segments
                .iter()
                .find(|seg| seg.contains(&(from.to_owned(), s.interface.clone())))
            else {
                continue;
            };
            for (machine, interface) in segment {
                if machine != from {
                    self.queue
                        .push_back((machine.clone(), interface.clone(), s.bytes.clone()));
                }
            }
        }
    }

    /// Starts every node, then delivers frames until the network is quiet.
    fn start(&mut self) {
        let names: Vec<_> = self.nodes.keys().cloned().collect();
        for name in names {
            let hellos = self.nodes.get_mut(&name).unwrap().hellos();
            self.send(&name, hellos);
        }
        self.settle();
    }

    /// One daemon tick on every node: hellos, then each node's periodic refresh of its own advert.
    fn round(&mut self) {
        let names: Vec<_> = self.nodes.keys().cloned().collect();
        for name in &names {
            let hellos = self.nodes.get_mut(name).unwrap().hellos();
            self.send(name, hellos);
        }
        self.settle();
        for name in &names {
            let refresh = self.nodes.get_mut(name).unwrap().advertise();
            self.send(name, refresh);
        }
        self.settle();
    }

    fn settle(&mut self) {
        while let Some((machine, interface, bytes)) = self.queue.pop_front() {
            self.deliveries += 1;
            assert!(
                self.deliveries < MAX_DELIVERIES,
                "flooding did not terminate"
            );
            let out = self
                .nodes
                .get_mut(&machine)
                .unwrap()
                .receive(&interface, &bytes);
            self.send(&machine, out);
        }
    }

    /// Unplugs a cable (a two-endpoint segment): both ends see the link go down.
    fn unplug(&mut self, segment: usize) {
        let endpoints = std::mem::take(&mut self.segments[segment]);
        for (machine, interface) in &endpoints {
            let out = self.nodes.get_mut(machine).unwrap().link_down(interface);
            // The link is gone, so frames out of that interface reach no one.
            let others: Vec<_> = out
                .into_iter()
                .filter(|s| &s.interface != interface)
                .collect();
            self.send(machine, others);
        }
        self.settle();
    }

    /// Records a measured state for a cable (a two-endpoint segment) at both ends and floods it.
    fn measure(&mut self, segment: usize, up: bool, cost: u32) {
        let endpoints = self.segments[segment].clone();
        for (machine, interface) in &endpoints {
            for (other, _) in endpoints.iter().filter(|(m, _)| m != machine) {
                let out = self
                    .nodes
                    .get_mut(machine)
                    .unwrap()
                    .set_link(interface, other, up, cost);
                self.send(machine, out);
            }
        }
        self.settle();
    }

    fn expect_everyone_agrees_with(&self, cabled: &[(&str, &str)], hubs: &[&[&str]]) {
        let mut links: Vec<DirectLink> = cabled.iter().map(|(a, b)| link(a, b)).collect();
        for hub in hubs {
            for (i, a) in hub.iter().enumerate() {
                for b in &hub[i + 1..] {
                    links.push(link(a, b));
                }
            }
        }
        let expected = routes(&links);
        for (name, node) in &self.nodes {
            assert_eq!(
                node.routing(),
                expected,
                "{name} disagrees with the real topology"
            );
        }
    }
}

fn link(a: &str, b: &str) -> DirectLink {
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    DirectLink {
        name: format!("{a}-{b}"),
        a: a.into(),
        b: b.into(),
        up: true,
        cost: DEFAULT_COST,
    }
}

fn cabled(machines: &[&str], cables: &[(&str, &str)]) -> Net {
    let mut net = Net::new(machines);
    for (a, b) in cables {
        net.connect(&[a, b]);
    }
    net.start();
    net
}

#[test]
fn ring_converges_to_the_real_topology() {
    let cables = [("A", "B"), ("B", "C"), ("C", "D"), ("D", "A")];
    let net = cabled(&["A", "B", "C", "D"], &cables);
    net.expect_everyone_agrees_with(&cables, &[]);
    assert!(net.nodes["B"].routing().routes.iter().any(|r| r.to == "D"));
}

#[test]
fn line_star_and_mesh_converge() {
    let line = [("A", "B"), ("B", "C"), ("C", "D")];
    cabled(&["A", "B", "C", "D"], &line).expect_everyone_agrees_with(&line, &[]);
    let star = [("H", "A"), ("H", "B"), ("H", "C")];
    cabled(&["H", "A", "B", "C"], &star).expect_everyone_agrees_with(&star, &[]);
    let mesh = [
        ("A", "B"),
        ("A", "C"),
        ("A", "D"),
        ("B", "C"),
        ("B", "D"),
        ("C", "D"),
    ];
    let net = cabled(&["A", "B", "C", "D"], &mesh);
    net.expect_everyone_agrees_with(&mesh, &[]);
    assert!(net.nodes["A"].routing().routes.is_empty());
}

#[test]
fn a_dropped_link_moves_routes_to_the_other_side_of_the_ring() {
    let cables = [("A", "B"), ("B", "C"), ("C", "D"), ("D", "A")];
    let mut net = cabled(&["A", "B", "C", "D"], &cables);
    net.unplug(0);
    net.expect_everyone_agrees_with(&cables[1..], &[]);
    let b_to_d = net.nodes["B"].routing();
    let route = b_to_d.routes.iter().find(|r| r.to == "D").unwrap();
    assert_eq!(route.path, ["B", "C", "D"]);
}

#[test]
fn a_partition_leaves_no_route_across_it() {
    let line = [("A", "B"), ("B", "C"), ("C", "D")];
    let mut net = cabled(&["A", "B", "C", "D"], &line);
    net.unplug(1);
    for node in net.nodes.values() {
        assert!(node.routing().routes.iter().all(|r| {
            let left = |m: &str| m == "A" || m == "B";
            left(&r.from) == left(&r.to)
        }));
    }
    assert!(net.nodes["A"].routing().routes.is_empty());
}

#[test]
fn machines_on_a_relay_without_linkd_are_adjacent_and_need_no_forwarding() {
    let mut net = Net::new(&["A", "B", "C"]);
    net.connect(&["A", "B", "C"]);
    net.start();
    net.expect_everyone_agrees_with(&[], &[&["A", "B", "C"]]);
    assert!(net.nodes["A"].routing().forwarders.is_empty());
}

#[test]
fn a_hub_joins_a_routed_chain() {
    let mut net = Net::new(&["A", "B", "C", "D"]);
    net.connect(&["A", "B", "C"]);
    net.connect(&["C", "D"]);
    net.start();
    net.expect_everyone_agrees_with(&[("C", "D")], &[&["A", "B", "C"]]);
    assert!(net.nodes["A"].routing().forwarders.contains("C"));
}

#[test]
fn frames_from_an_unpinned_or_tampered_sender_change_nothing() {
    let mut net = cabled(&["A", "B"], &[("A", "B")]);
    let before = net.nodes["A"].routing();
    let outsider = SigningKey::from_bytes(&[9; 32]);
    let forged = seal(
        &Message::Advert(Advert {
            machine: "Z".into(),
            seq: 1,
            links: vec![],
            addresses: vec![],
        }),
        &outsider,
    );
    assert!(
        net.nodes
            .get_mut("A")
            .unwrap()
            .receive("if0", &forged)
            .is_empty()
    );
    let mut bytes = net.nodes["A"].adverts["B"].clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    assert!(
        net.nodes
            .get_mut("A")
            .unwrap()
            .receive("if0", &bytes)
            .is_empty()
    );
    assert_eq!(net.nodes["A"].routing(), before);
    assert!(net.nodes["A"].rejected.len() >= 2);
}

#[test]
fn a_machine_routes_to_a_far_machine_via_its_neighbour_and_only_relays_forward() {
    let line = [("A", "B"), ("B", "C")];
    let net = cabled(&["A", "B", "C"], &line);
    let a = net.nodes["A"].desired_routing();
    assert!(!a.forwarding, "A is an end of the line and relays nothing");
    let route = |destination, via, interface: &str| RouteEntry {
        destination,
        via,
        interface: interface.into(),
    };
    assert_eq!(
        a.routes,
        [
            route(address("B", 0), address("B", 0), "if0"),
            route(address("B", 1), address("B", 0), "if0"),
            route(address("C", 1), address("B", 0), "if0"),
        ],
        "B's address on the A-B cable is on the link; everything beyond it is via that address"
    );
    let b = net.nodes["B"].desired_routing();
    assert!(b.forwarding, "B sits between A and C");
    assert_eq!(
        b.routes,
        [
            route(address("A", 0), address("A", 0), "if0"),
            route(address("C", 1), address("C", 1), "if1"),
        ],
        "each end is on its own cable, though both cables use one network"
    );
}

#[test]
fn routes_follow_a_link_drop_in_a_ring() {
    let cables = [("A", "B"), ("B", "C"), ("C", "D"), ("D", "A")];
    let mut net = cabled(&["A", "B", "C", "D"], &cables);
    net.unplug(0);
    let b = net.nodes["B"].desired_routing();
    let to_d: Vec<_> = b
        .routes
        .iter()
        .filter(|r| r.destination == address("D", 2) || r.destination == address("D", 3))
        .collect();
    assert!(!to_d.is_empty());
    assert!(
        to_d.iter().all(|r| r.via == address("C", 1)),
        "B now reaches D through C only"
    );
}

fn advert_of(net: &Net, machine: &str) -> Advert {
    net.nodes[machine].decoded[machine].clone()
}

/// A machine that lost its state and starts again with the same key, address and interfaces.
fn reborn(net: &Net, machine: &str) -> Node {
    let pins: Vec<_> = net
        .nodes
        .keys()
        .map(|m| (m.clone(), key(m).verifying_key()))
        .collect();
    let mut node = Node::new(machine, key(machine), pins);
    for (index, segment) in net.segments.iter().enumerate() {
        for (m, interface) in segment {
            if m == machine {
                node.add_interface(interface.clone());
                node.set_address(interface.clone(), address(machine, index));
            }
        }
    }
    node
}

#[test]
fn a_flooded_copy_of_a_restarted_machines_old_advert_does_not_become_its_own_view() {
    let mut net = cabled(&["A", "B", "C"], &[("A", "B"), ("B", "C")]);
    let old = net.nodes["A"].adverts["B"].clone();
    let old_seq = advert_of(&net, "B").seq;
    net.nodes.insert("B".into(), reborn(&net, "B"));
    let out = net.nodes.get_mut("B").unwrap().receive("if0", &old);
    let b = &net.nodes["B"];
    assert!(
        b.decoded.get("B").is_none_or(|own| own.links.is_empty()),
        "B has no neighbours yet, so the old advert's links must not be adopted"
    );
    assert!(b.routing().routes.is_empty());
    assert!(
        b.seq >= old_seq,
        "B's sequence moves past the advert it did not originate"
    );
    assert!(!out.is_empty(), "B re-originates the truth at once");
}

#[test]
fn a_restarted_machine_resumes_above_its_old_sequence_and_the_network_hears_it() {
    let mut net = cabled(&["A", "B", "C"], &[("A", "B"), ("B", "C")]);
    let old_seq = advert_of(&net, "B").seq;
    net.nodes.insert(
        "B".into(),
        reborn(&net, "B").with_seq_floor(old_seq + 1_000),
    );
    net.round();
    net.expect_everyone_agrees_with(&[("A", "B"), ("B", "C")], &[]);
}

/// Two cables between A and B, the first cheap and the second slow, with a detour through D that
/// costs more than the cheap cable and less than the slow one.
fn parallel_cables() -> Net {
    let mut net = Net::new(&["A", "B", "C", "D"]);
    let cheap = net.connect(&["A", "B"]);
    let slow = net.connect(&["A", "B"]);
    let onward = net.connect(&["B", "C"]);
    let detour_a = net.connect(&["A", "D"]);
    let detour_c = net.connect(&["D", "C"]);
    net.start();
    net.measure(cheap, true, 1);
    net.measure(slow, true, 100);
    net.measure(onward, true, 1);
    net.measure(detour_a, true, 1);
    net.measure(detour_c, true, 20);
    net
}

#[test]
fn parallel_cables_count_at_their_cheapest_when_routes_are_computed() {
    let net = parallel_cables();
    let route = net.nodes["A"]
        .routing()
        .routes
        .into_iter()
        .find(|r| r.from == "A" && r.to == "C")
        .unwrap();
    assert_eq!(
        route.path,
        ["A", "B", "C"],
        "the slow cable must not hide the cheap one from the route computation"
    );
}

#[test]
fn a_route_through_a_neighbour_uses_its_cheapest_up_cable() {
    let net = parallel_cables();
    let routes = net.nodes["A"].desired_routing().routes;
    let to_c: Vec<_> = routes
        .iter()
        .filter(|r| r.destination == address("C", 2))
        .collect();
    assert_eq!(to_c.len(), 1);
    assert_eq!(
        to_c[0].interface, "if0",
        "the cheap cable, not the slow one"
    );
    assert_eq!(to_c[0].via, address("B", 0));
}

#[test]
fn a_route_through_a_neighbour_never_uses_a_cable_that_is_down() {
    let mut net = parallel_cables();
    // The detour must stay dearer than the slow cable, so only the cable choice is under test.
    net.measure(4, true, 500);
    net.measure(0, false, 1);
    let routes = net.nodes["A"].desired_routing().routes;
    let to_c: Vec<_> = routes
        .iter()
        .filter(|r| r.destination == address("C", 2))
        .collect();
    assert_eq!(to_c.len(), 1);
    assert_eq!(
        to_c[0].interface, "if1",
        "the remaining up cable carries the route"
    );
    assert_eq!(to_c[0].via, address("B", 1));
}

#[test]
fn traffic_to_a_peer_and_through_it_is_spread_over_equal_cables_only_when_marked() {
    let mut net = parallel_cables();
    net.measure(1, true, 1);
    assert!(
        net.nodes["A"].desired_routing().spread.is_empty(),
        "nothing is spread until a measurement says so"
    );
    net.nodes
        .get_mut("A")
        .unwrap()
        .set_spreading("B", Some(Spreading::PerFlow));
    let desired = net.nodes["A"].desired_routing();
    // B has an address on each of its three cables, and C one on each of its two.
    assert_eq!(
        desired
            .spread
            .iter()
            .map(|r| r.destination)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            address("B", 0),
            address("B", 1),
            address("B", 2),
            address("C", 2),
            address("C", 4)
        ])
    );
    assert!(desired.spread.iter().all(|r| r.hops.len() == 2));
    let route = desired
        .spread
        .iter()
        .find(|r| r.destination == address("C", 2))
        .unwrap();
    assert_eq!(
        route
            .hops
            .iter()
            .map(|h| h.interface.as_str())
            .collect::<Vec<_>>(),
        ["if0", "if1"]
    );
    assert_eq!(route.hops[0].via, address("B", 0));
    assert_eq!(route.hops[1].via, address("B", 1));
    assert!(
        desired.routes.iter().all(|r| desired
            .spread
            .iter()
            .all(|s| s.destination != r.destination)),
        "a destination is either spread or single, never both"
    );
}

#[test]
fn a_slower_cable_is_no_part_of_a_spread() {
    let mut net = parallel_cables();
    net.nodes
        .get_mut("A")
        .unwrap()
        .set_spreading("B", Some(Spreading::PerFlow));
    let desired = net.nodes["A"].desired_routing();
    assert!(
        desired.spread.is_empty(),
        "one cable is faster, so there is nothing to spread over"
    );
    assert!(desired.routes.contains(&RouteEntry {
        destination: address("B", 1),
        via: address("B", 1),
        interface: "if1".into(),
    }));
}

#[test]
fn a_lan_between_the_same_machines_is_no_part_of_a_spread() {
    let mut net = Net::new(&["A", "B"]);
    net.connect(&["A", "B"]);
    net.connect_lan(&["A", "B"]);
    net.start();
    net.nodes
        .get_mut("A")
        .unwrap()
        .set_spreading("B", Some(Spreading::PerFlow));
    let one_cable = net.nodes["A"].desired_routing();
    assert!(
        one_cable.spread.is_empty(),
        "a cable and a LAN are not two cables: {:?}",
        one_cable.spread
    );
    let second = net.connect(&["A", "B"]);
    net.start();
    let two_cables = net.nodes["A"].desired_routing();
    assert!(!two_cables.spread.is_empty());
    for route in &two_cables.spread {
        assert_eq!(
            route
                .hops
                .iter()
                .map(|h| h.interface.clone())
                .collect::<Vec<_>>(),
            ["if0".to_owned(), format!("if{second}")]
        );
    }
    assert!(
        two_cables
            .spread
            .iter()
            .all(|r| r.destination != lan_address("B")),
        "the peer's LAN address stays on the LAN"
    );
}

#[test]
fn a_spread_peer_with_one_cable_left_falls_back_to_a_single_route() {
    let mut net = parallel_cables();
    net.nodes
        .get_mut("A")
        .unwrap()
        .set_spreading("B", Some(Spreading::PerFlow));
    net.measure(4, true, 500);
    net.measure(0, false, 1);
    let desired = net.nodes["A"].desired_routing();
    assert!(desired.spread.is_empty());
    let to_c: Vec<_> = desired
        .routes
        .iter()
        .filter(|r| r.destination == address("C", 2))
        .collect();
    assert_eq!(to_c.len(), 1);
    assert_eq!(to_c[0].interface, "if1");
}

#[test]
fn two_cables_between_a_pair_do_not_echo_adverts_forever() {
    let mut net = Net::new(&["A", "B"]);
    let first = net.connect(&["A", "B"]);
    net.connect(&["A", "B"]);
    net.start();
    net.measure(first, true, 7);
    assert!(
        net.deliveries < 200,
        "one change to a two-cable pair took {} frames to settle",
        net.deliveries
    );
}

#[test]
fn a_machine_does_not_become_its_own_neighbour_when_multicast_loops_its_hello_back() {
    let mut node = Node::new("A", key("A"), []);
    node.add_interface("if0");
    for hello in node.hellos() {
        assert!(node.receive(&hello.interface, &hello.bytes).is_empty());
    }
    assert!(node.neighbours().is_empty());
    assert!(node.links().is_empty());
}

/// A and B cabled, B and C cabled, and all three on one LAN.
fn cabled_line_on_a_lan() -> Net {
    let mut net = Net::new(&["A", "B", "C"]);
    net.connect(&["A", "B"]);
    net.connect(&["B", "C"]);
    net.connect_lan(&["A", "B", "C"]);
    net.start();
    net
}

#[test]
fn a_cable_path_is_preferred_to_a_lan_between_the_same_machines() {
    let net = cabled_line_on_a_lan();
    let a = net.nodes["A"].desired_routing();
    let to_c: Vec<_> = a
        .routes
        .iter()
        .filter(|r| r.destination == address("C", 1))
        .collect();
    assert_eq!(to_c.len(), 1);
    assert_eq!(
        to_c[0].via,
        address("B", 0),
        "through B's cable, not over the LAN"
    );
    assert_eq!(to_c[0].interface, "if0");
    assert!(
        net.nodes["B"].desired_routing().forwarding,
        "B relays for A and C"
    );
}

#[test]
fn a_lan_carries_the_pair_once_the_cable_between_them_is_gone() {
    let mut net = cabled_line_on_a_lan();
    net.unplug(0);
    let a = net.nodes["A"].desired_routing();
    let to_c: Vec<_> = a
        .routes
        .iter()
        .filter(|r| r.destination == address("C", 1))
        .collect();
    assert_eq!(to_c.len(), 1, "C's cable address is still reachable from A");
    assert_eq!(
        to_c[0].via,
        lan_address("C"),
        "over the LAN, through C's own address"
    );
    assert_eq!(to_c[0].interface, "if2");
    assert!(
        !a.forwarding,
        "a direct hop over the LAN makes no one a relay"
    );
}

#[test]
fn a_lan_address_is_never_a_route_destination() {
    let net = cabled_line_on_a_lan();
    for (name, node) in &net.nodes {
        for route in node.desired_routing().routes {
            assert_ne!(
                route.destination.octets()[..3],
                [192, 0, 2],
                "{name} would route LAN traffic over a cable"
            );
        }
    }
    assert!(
        advert_of(&net, "A")
            .addresses
            .iter()
            .all(|a| *a != lan_address("A")),
        "the LAN address stays out of the advert"
    );
}

#[test]
fn a_new_lan_peer_is_advertised_at_the_lan_cost_from_its_first_advert() {
    let mut a = Node::new("A", key("A"), [("B".to_owned(), key("B").verifying_key())]);
    a.add_interface("if0");
    a.set_lan("if0", true);
    let mut b = Node::new("B", key("B"), []);
    b.add_interface("if0");
    for send in b.hellos() {
        a.receive("if0", &send.bytes);
    }
    let links = a.links();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].3, DEFAULT_COST + link_core::probe::LAN_COST);
    let first = a.decoded["A"].clone();
    assert_eq!(
        first.links[0].cost,
        DEFAULT_COST + link_core::probe::LAN_COST
    );
}

#[test]
fn a_measured_cost_over_a_lan_keeps_the_lan_penalty() {
    let mut a = Node::new("A", key("A"), [("B".to_owned(), key("B").verifying_key())]);
    a.add_interface("if0");
    a.set_lan("if0", true);
    let mut b = Node::new("B", key("B"), []);
    b.add_interface("if0");
    for send in b.hellos() {
        a.receive("if0", &send.bytes);
    }
    a.set_link("if0", "B", true, 4);
    assert_eq!(a.links()[0].3, 4 + link_core::probe::LAN_COST);
}
