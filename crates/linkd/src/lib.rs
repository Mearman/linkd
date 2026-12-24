//! The linkd node: neighbour discovery, link-state flooding and route computation.
//!
//! A [`Node`] is a pure state machine. It is handed received bytes and returns the bytes to send;
//! it owns no sockets or clocks, so whole networks of nodes are simulated in-process.

use ed25519_dalek::{SigningKey, VerifyingKey};
use link_core::probe::LAN_COST;
use link_core::reconcile::Spreading;
use link_core::routing::{DirectLink, Routing, bundles, routes};
use link_core::{DesiredRouting, NextHop, RouteEntry, SpreadRoute};
use link_proto::{Advert, Hello, LinkAdvert, Message, Reject, Verifier, seal};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

/// The cost recorded for a freshly discovered link until a probe measures it.
pub const DEFAULT_COST: u32 = 1;

/// A frame a node wants sent out of one of its interfaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Send {
    pub interface: String,
    pub bytes: Vec<u8>,
}

/// A peer heard directly on an interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Neighbour {
    up: bool,
    cost: u32,
    /// The peer's own address on this link, from its hello.
    address: Option<Ipv4Addr>,
    /// Ticks since this peer's last hello, counted by [`Node::age`].
    silent: u32,
}

/// A link to a neighbour that can carry a route.
struct UsableLink {
    hop: NextHop,
    cost: u32,
    /// Whether it is a cable, not a LAN or Wi-Fi segment.
    cable: bool,
}

pub struct Node {
    machine: String,
    key: SigningKey,
    verifier: Verifier,
    seq: u64,
    interfaces: Vec<String>,
    /// The interfaces that are a shared LAN or Wi-Fi segment, not a cable.
    lan: BTreeSet<String>,
    /// How traffic is shared between the parallel cables of each neighbour whose cables measured as
    /// carrying more together than one alone.
    spread: BTreeMap<String, Spreading>,
    /// Peers heard directly, with the interface each was heard on.
    direct: BTreeMap<(String, String), Neighbour>,
    /// This machine's own address on each interface that has one.
    addresses: BTreeMap<String, Ipv4Addr>,
    /// The sealed bytes of the newest advert from each machine, own included.
    adverts: BTreeMap<String, Vec<u8>>,
    decoded: BTreeMap<String, Advert>,
    /// Everything refused so far, for diagnosis.
    pub rejected: Vec<Reject>,
}

impl Node {
    /// `peers` are the machines this node trusts, with their pinned keys; its own key is pinned
    /// too so a flooded copy of its own advert is recognised as stale.
    pub fn new(
        machine: impl Into<String>,
        key: SigningKey,
        peers: impl IntoIterator<Item = (String, VerifyingKey)>,
    ) -> Self {
        let machine = machine.into();
        let mut verifier = Verifier::default();
        verifier.pin(machine.clone(), key.verifying_key());
        for (peer, peer_key) in peers {
            verifier.pin(peer, peer_key);
        }
        Self {
            machine,
            key,
            verifier,
            seq: 0,
            interfaces: Vec::new(),
            lan: BTreeSet::new(),
            spread: BTreeMap::new(),
            direct: BTreeMap::new(),
            addresses: BTreeMap::new(),
            adverts: BTreeMap::new(),
            decoded: BTreeMap::new(),
            rejected: Vec::new(),
        }
    }

    /// Starts this node's sequence numbers above `floor`. Peers drop anything not newer than the
    /// last sequence number they accepted, so a restarted machine must resume above its previous
    /// run; a wall-clock reading in milliseconds does that for as long as the clock does not go
    /// backwards across the restart.
    #[must_use]
    pub fn with_seq_floor(mut self, floor: u64) -> Self {
        self.seq = self.seq.max(floor);
        self
    }

    /// Starts using an interface; adding one already known changes nothing.
    pub fn add_interface(&mut self, name: impl Into<String>) {
        let name = name.into();
        if !self.interfaces.contains(&name) {
            self.interfaces.push(name);
        }
    }

    /// Marks an interface as a shared LAN or Wi-Fi segment, or as a cable again. Links over a LAN
    /// carry [`LAN_COST`] on top of their measured cost, so a cabled path always beats them, and
    /// the LAN address is kept out of the adverts: it is reachable on the LAN already, and a peer
    /// that routed it through a cable would pull ordinary LAN traffic onto it.
    pub fn set_lan(&mut self, interface: &str, lan: bool) {
        if lan {
            self.lan.insert(interface.to_owned());
        } else {
            self.lan.remove(interface);
        }
    }

    /// How traffic to `peer`, and traffic relayed through it, is shared between its up cables of the
    /// lowest cost. `None`, the default, keeps one path: two cables between a pair do not always
    /// carry more together than one, so it is set only for a peer whose measurement showed a gain.
    pub fn set_spreading(&mut self, peer: &str, spreading: Option<Spreading>) {
        match spreading {
            Some(spreading) => self.spread.insert(peer.to_owned(), spreading),
            None => self.spread.remove(peer),
        };
    }

    fn penalty(&self, interface: &str) -> u32 {
        if self.lan.contains(interface) {
            LAN_COST
        } else {
            0
        }
    }

    /// The interfaces this node sends hellos on.
    pub fn interfaces(&self) -> &[String] {
        &self.interfaces
    }

    /// Stops using an interface that is no longer a direct link: forgets its address and its
    /// peers, and floods the changed link-state. Dropping one not in use changes nothing.
    pub fn drop_interface(&mut self, name: &str) -> Vec<Send> {
        let before = self.interfaces.len();
        self.interfaces.retain(|i| i != name);
        self.lan.remove(name);
        self.addresses.remove(name);
        let had_peers = self.direct.keys().any(|(i, _)| i == name);
        if before == self.interfaces.len() && !had_peers {
            return Vec::new();
        }
        self.direct.retain(|(i, _), _| i != name);
        self.advertise()
    }

    /// This machine's name.
    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// Every peer heard directly with the state this node holds for the link: interface, peer,
    /// whether it is up and its cost.
    pub fn links(&self) -> Vec<(String, String, bool, u32)> {
        self.direct
            .iter()
            .map(|((interface, peer), n)| (interface.clone(), peer.clone(), n.up, n.cost))
            .collect()
    }

    /// The peers heard directly, as (interface, peer) pairs.
    pub fn neighbours(&self) -> Vec<(String, String)> {
        self.direct.keys().cloned().collect()
    }

    /// Whether a peer has been heard on an interface with a link-local address of its own there, which
    /// is what the far end of a cable has. A peer on a LAN gives its address on that LAN.
    pub fn hears_link_local_peer(&self, interface: &str) -> bool {
        self.direct
            .iter()
            .any(|((i, _), n)| i == interface && n.address.is_some_and(|a| a.is_link_local()))
    }

    /// Records a measured state for a direct link and, when it changed, floods the new link-state.
    /// Returns nothing to send when the state is unchanged or the peer is not a neighbour.
    pub fn set_link(&mut self, interface: &str, peer: &str, up: bool, cost: u32) -> Vec<Send> {
        let cost = cost + self.penalty(interface);
        let Some(neighbour) = self
            .direct
            .get_mut(&(interface.to_owned(), peer.to_owned()))
        else {
            return Vec::new();
        };
        if neighbour.up == up && neighbour.cost == cost {
            return Vec::new();
        }
        neighbour.up = up;
        neighbour.cost = cost;
        self.advertise()
    }

    /// Counts one tick of silence against every neighbour; a hello from it resets its count.
    pub fn age(&mut self) {
        for neighbour in self.direct.values_mut() {
            neighbour.silent = neighbour.silent.saturating_add(1);
        }
    }

    /// Ticks since the neighbour's last hello, or `None` when it is not a neighbour.
    pub fn silent_ticks(&self, interface: &str, peer: &str) -> Option<u32> {
        self.direct
            .get(&(interface.to_owned(), peer.to_owned()))
            .map(|n| n.silent)
    }

    /// Records this machine's address on an interface, so hellos and adverts carry it.
    pub fn set_address(&mut self, interface: impl Into<String>, address: Ipv4Addr) {
        self.addresses.insert(interface.into(), address);
    }

    /// Forgets this machine's address on an interface that no longer has one.
    pub fn clear_address(&mut self, interface: &str) {
        self.addresses.remove(interface);
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// A signed hello on every interface, so each peer on a link learns this machine is there.
    pub fn hellos(&mut self) -> Vec<Send> {
        let interfaces = self.interfaces.clone();
        interfaces
            .into_iter()
            .map(|interface| {
                let hello = Message::Hello(Hello {
                    machine: self.machine.clone(),
                    seq: self.next_seq(),
                    address: self.addresses.get(&interface).copied(),
                });
                Send {
                    interface,
                    bytes: seal(&hello, &self.key),
                }
            })
            .collect()
    }

    /// Signs this machine's current direct links and floods them on every interface.
    pub fn advertise(&mut self) -> Vec<Send> {
        let links = self
            .direct
            .iter()
            .map(|((_, peer), neighbour)| LinkAdvert {
                peer: peer.clone(),
                up: neighbour.up,
                cost: neighbour.cost,
            })
            .collect();
        let advert = Advert {
            machine: self.machine.clone(),
            seq: self.next_seq(),
            links,
            addresses: self
                .addresses
                .iter()
                .filter(|(interface, _)| !self.lan.contains(*interface))
                .map(|(_, address)| *address)
                .collect(),
        };
        let bytes = seal(&Message::Advert(advert.clone()), &self.key);
        self.adverts.insert(self.machine.clone(), bytes.clone());
        self.decoded.insert(self.machine.clone(), advert);
        self.interfaces
            .iter()
            .map(|interface| Send {
                interface: interface.clone(),
                bytes: bytes.clone(),
            })
            .collect()
    }

    /// The link on an interface went away: forget its peers and tell everyone.
    pub fn link_down(&mut self, interface: &str) -> Vec<Send> {
        self.direct.retain(|(i, _), _| i != interface);
        self.advertise()
    }

    /// Handles one received frame and returns what to send in response. A frame from an interface this
    /// node no longer has, which was still waiting when the interface went, is dropped: it says
    /// nothing about what is on the next cable.
    pub fn receive(&mut self, interface: &str, bytes: &[u8]) -> Vec<Send> {
        if !self.interfaces.iter().any(|i| i == interface) {
            return Vec::new();
        }
        let message = match self.verifier.open(bytes) {
            Ok(message) => message,
            Err(reject) => {
                self.rejected.push(reject);
                return Vec::new();
            }
        };
        match message {
            Message::Hello(hello) => self.on_hello(interface, hello),
            Message::Advert(advert) => self.on_advert(interface, advert, bytes),
        }
    }

    fn on_hello(&mut self, interface: &str, hello: Hello) -> Vec<Send> {
        // The kernel delivers a multicast frame back to the host that sent it, so a machine hears
        // its own hellos on every interface it joined; it is not its own neighbour.
        if hello.machine == self.machine {
            return Vec::new();
        }
        let key = (interface.to_owned(), hello.machine);
        match self.direct.get_mut(&key) {
            Some(known) if known.address == hello.address => {
                known.silent = 0;
                return Vec::new();
            }
            Some(known) => {
                known.silent = 0;
                // The peer's address changed: only routes through it change, so no reply is needed.
                known.address = hello.address;
                return Vec::new();
            }
            None => {
                let cost = DEFAULT_COST + self.penalty(interface);
                self.direct.insert(
                    key,
                    Neighbour {
                        up: true,
                        cost,
                        address: hello.address,
                        silent: 0,
                    },
                );
            }
        }
        // Answer so a peer that started later learns of this machine, give it the whole link-state
        // database, and flood the new link.
        let mut out = self
            .hellos()
            .into_iter()
            .filter(|s| s.interface == interface)
            .collect::<Vec<_>>();
        out.extend(self.advertise());
        for bytes in self.adverts.values() {
            out.push(Send {
                interface: interface.to_owned(),
                bytes: bytes.clone(),
            });
        }
        out
    }

    fn on_advert(&mut self, interface: &str, advert: Advert, bytes: &[u8]) -> Vec<Send> {
        if advert.machine == self.machine {
            // Parallel links and loops hand a machine's newest advert straight back to it. That
            // copy is this run's own truth, and answering it with a newer advert would make the
            // next echo do the same, for ever.
            if self
                .adverts
                .get(&self.machine)
                .is_some_and(|own| own == bytes)
            {
                return Vec::new();
            }
            // Only this machine signs its own adverts, so one it did not just make is a copy from
            // before a restart that peers still hold. Its links are not this run's truth: move
            // past its sequence number, so peers accept the replacement, and originate that.
            if advert.seq >= self.seq {
                self.seq = advert.seq;
                return self.advertise();
            }
            return Vec::new();
        }
        self.adverts.insert(advert.machine.clone(), bytes.to_vec());
        self.decoded.insert(advert.machine.clone(), advert);
        self.interfaces
            .iter()
            .filter(|i| i.as_str() != interface)
            .map(|i| Send {
                interface: i.clone(),
                bytes: bytes.to_vec(),
            })
            .collect()
    }

    /// The links every machine reports, kept only where both ends list each other as up.
    fn graph(&self) -> Vec<DirectLink> {
        // A machine lists one link per interface, so two cables to one peer are two entries; the
        // pair counts at its cheapest up cable.
        let mut claims: BTreeMap<(&str, &str), u32> = BTreeMap::new();
        for advert in self.decoded.values() {
            for link in advert.links.iter().filter(|l| l.up) {
                claims
                    .entry((advert.machine.as_str(), link.peer.as_str()))
                    .and_modify(|cost| *cost = (*cost).min(link.cost))
                    .or_insert(link.cost);
            }
        }
        let mut seen = BTreeSet::new();
        let mut links = Vec::new();
        for (&(a, b), &cost) in &claims {
            let Some(&back) = claims.get(&(b, a)) else {
                continue;
            };
            let pair = if a <= b { (a, b) } else { (b, a) };
            if seen.insert(pair) {
                links.push(DirectLink {
                    name: format!("{}-{}", pair.0, pair.1),
                    a: pair.0.to_owned(),
                    b: pair.1.to_owned(),
                    up: true,
                    cost: cost.max(back),
                });
            }
        }
        links
    }

    /// The links to a peer that can carry a route: up, and with the peer's address known. Ordered
    /// by interface name.
    fn usable_links(&self, peer: &str) -> Vec<UsableLink> {
        self.direct
            .iter()
            .filter(|((_, p), neighbour)| p == peer && neighbour.up)
            .filter_map(|((interface, _), neighbour)| {
                Some(UsableLink {
                    hop: NextHop {
                        via: neighbour.address?,
                        interface: interface.clone(),
                    },
                    cost: neighbour.cost,
                    cable: !self.lan.contains(interface),
                })
            })
            .collect()
    }

    /// The next hops traffic to a peer is spread over: its cables of the lowest cost, when it is
    /// marked for spreading and has at least two of them. A LAN or Wi-Fi segment is never one, and
    /// a slower cable carries traffic only when the faster ones are down.
    fn spread_hops(&self, peer: &str, links: &[UsableLink]) -> Vec<NextHop> {
        if !self.spread.contains_key(peer) {
            return Vec::new();
        }
        let cables: Vec<DirectLink> = links
            .iter()
            .filter(|link| link.cable)
            .map(|link| DirectLink {
                name: link.hop.interface.clone(),
                a: self.machine.clone(),
                b: peer.to_owned(),
                up: true,
                cost: link.cost,
            })
            .collect();
        let members: BTreeSet<String> = bundles(&cables)
            .into_iter()
            .flat_map(|bundle| bundle.members)
            .collect();
        let mut hops: Vec<NextHop> = links
            .iter()
            .filter(|link| members.contains(&link.hop.interface))
            .map(|link| link.hop.clone())
            .collect();
        hops.sort();
        hops
    }

    /// Every address of a machine that a route may lead to: those it advertises, and those heard
    /// from it on a cable. An address on a LAN is not one, since the LAN already reaches it.
    fn addresses_of(&self, machine: &str) -> BTreeSet<Ipv4Addr> {
        let advertised = self
            .decoded
            .get(machine)
            .into_iter()
            .flat_map(|advert| advert.addresses.iter().copied());
        let heard = self
            .usable_links(machine)
            .into_iter()
            .filter(|link| link.cable)
            .map(|link| link.hop.via);
        advertised.chain(heard).collect()
    }

    /// What this machine's host should hold: forwarding only if it relays for others, and a host
    /// route to every address of each machine it can reach. A machine reached through a neighbour
    /// is routed via that neighbour's address on the link. A neighbour's own address is routed on
    /// the cable it belongs to: every cable uses the same link-local network, so the host's own
    /// route to that network reaches the neighbours on one cable only.
    ///
    /// Over cables that share traffic per flow each of those addresses has a spread route with every
    /// cable as a next hop. Where that is not a route of the kernel's, or traffic is shared per
    /// destination, there is an ordinary route too: the neighbour's own addresses stay on their cables
    /// and the addresses behind it take the cables in turn.
    pub fn desired_routing(&self) -> DesiredRouting {
        let routing = self.routing();
        let mut next_hops: BTreeMap<&str, &str> = self
            .direct
            .iter()
            .filter(|(_, neighbour)| neighbour.up)
            .map(|((_, peer), _)| (peer.as_str(), peer.as_str()))
            .collect();
        next_hops.extend(
            routing
                .routes
                .iter()
                .filter(|r| r.from == self.machine)
                .map(|r| (r.to.as_str(), r.next_hop.as_str())),
        );
        let mut routes = Vec::new();
        let mut spread = Vec::new();
        // How many addresses have been shared out over the cables to each neighbour.
        let mut shared: BTreeMap<&str, usize> = BTreeMap::new();
        for (machine, next_hop) in next_hops {
            let links = self.usable_links(next_hop);
            let hops = self.spread_hops(next_hop, &links);
            let spreading = self.spread.get(next_hop).filter(|_| !hops.is_empty());
            // The cheapest link; the first of equals, so a tie goes to the lowest interface name.
            let Some(best) = links.iter().min_by_key(|link| link.cost) else {
                continue;
            };
            for destination in self.addresses_of(machine) {
                if let Some(Spreading::PerFlow | Spreading::PerFlowOverRoutes) = spreading {
                    spread.push(SpreadRoute {
                        destination,
                        hops: hops.clone(),
                    });
                }
                if spreading == Some(&Spreading::PerFlow) {
                    continue;
                }
                let own_cable = links
                    .iter()
                    .find(|link| link.cable && link.hop.via == destination);
                let hop = if let Some(link) = own_cable {
                    &link.hop
                } else if hops.is_empty() {
                    &best.hop
                } else {
                    let turn = shared.entry(next_hop).or_default();
                    *turn += 1;
                    &hops[(*turn - 1) % hops.len()]
                };
                routes.push(RouteEntry {
                    destination,
                    via: hop.via,
                    interface: hop.interface.clone(),
                });
            }
        }
        // A gateway is itself reached through the route to its address, so those come first.
        routes.sort_by_key(|route| !route.is_on_link());
        DesiredRouting {
            forwarding: routing.forwarders.contains(&self.machine),
            routes,
            spread,
        }
    }

    /// The routes this node computes from the link-state it has heard.
    pub fn routing(&self) -> Routing {
        routes(&self.graph())
    }
}

pub mod config;
pub mod daemon;
pub mod declared;
pub mod handover;
pub mod runtime;
pub mod udp;

#[cfg(test)]
mod simulation;
