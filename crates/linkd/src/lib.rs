//! The linkd node: neighbour discovery, link-state flooding and route computation.
//!
//! A [`Node`] is a pure state machine. It is handed received bytes and returns the bytes to send;
//! it owns no sockets or clocks, so whole networks of nodes are simulated in-process.

use ed25519_dalek::{SigningKey, VerifyingKey};
use link_core::routing::{DirectLink, Routing, routes};
use link_proto::{Advert, Hello, LinkAdvert, Message, Reject, Verifier, seal};
use std::collections::{BTreeMap, BTreeSet};

/// The cost recorded for a freshly discovered link until a probe measures it.
pub const DEFAULT_COST: u32 = 1;

/// A frame a node wants sent out of one of its interfaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Send {
    pub interface: String,
    pub bytes: Vec<u8>,
}

pub struct Node {
    machine: String,
    key: SigningKey,
    verifier: Verifier,
    seq: u64,
    interfaces: Vec<String>,
    /// Peers heard directly, with the interface each was heard on.
    direct: BTreeMap<(String, String), u32>,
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
            direct: BTreeMap::new(),
            adverts: BTreeMap::new(),
            decoded: BTreeMap::new(),
            rejected: Vec::new(),
        }
    }

    pub fn add_interface(&mut self, name: impl Into<String>) {
        self.interfaces.push(name.into());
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
            .map(|((_, peer), &cost)| LinkAdvert {
                peer: peer.clone(),
                up: true,
                cost,
            })
            .collect();
        let advert = Advert {
            machine: self.machine.clone(),
            seq: self.next_seq(),
            links,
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

    /// Handles one received frame and returns what to send in response.
    pub fn receive(&mut self, interface: &str, bytes: &[u8]) -> Vec<Send> {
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
        let key = (interface.to_owned(), hello.machine);
        if self.direct.contains_key(&key) {
            return Vec::new();
        }
        self.direct.insert(key, DEFAULT_COST);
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
        let claims: BTreeMap<(&str, &str), u32> = self
            .decoded
            .values()
            .flat_map(|a| {
                a.links
                    .iter()
                    .filter(|l| l.up)
                    .map(move |l| ((a.machine.as_str(), l.peer.as_str()), l.cost))
            })
            .collect();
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

    /// The routes this node computes from the link-state it has heard.
    pub fn routing(&self) -> Routing {
        routes(&self.graph())
    }
}

#[cfg(test)]
mod simulation;
