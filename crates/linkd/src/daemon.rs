//! One daemon step: ties a [`Node`], a backend and a probe together.
//!
//! [`Daemon::tick`] is called on a timer by the process that owns the sockets. It reads the host,
//! configures its links, measures them, floods any change in link-state, and brings the host's
//! forwarding and routes to what the node computes. It owns no sockets, so it is tested with
//! fakes.

use crate::{Node, Send};
use link_core::probe::{Health, Sample};
use link_core::reconcile::{Backend, BackendError, reconcile, reconcile_routing};
use std::collections::BTreeMap;

/// Measures one link to one peer.
pub trait Prober {
    fn probe(&mut self, interface: &str, peer: &str) -> Sample;
}

/// Ticks between refreshes of this machine's own advert. A peer that restarted or joined late
/// holds none of the link-state it missed, and a lost frame is never retransmitted, so every
/// machine periodically floods its links again; the database converges within one period.
pub const REFRESH_TICKS: u64 = 10;

pub struct Daemon<B: Backend, P: Prober> {
    node: Node,
    backend: B,
    prober: P,
    health: BTreeMap<(String, String), Health>,
    ticks: u64,
}

impl<B: Backend, P: Prober> Daemon<B, P> {
    pub fn new(node: Node, backend: B, prober: P) -> Self {
        Self {
            node,
            backend,
            prober,
            health: BTreeMap::new(),
            ticks: 0,
        }
    }

    pub fn node(&self) -> &Node {
        &self.node
    }

    /// Handles a received frame; the frames to send in response are returned.
    pub fn receive(&mut self, interface: &str, bytes: &[u8]) -> Vec<Send> {
        self.node.receive(interface, bytes)
    }

    /// One round: configure links, learn addresses, say hello, probe neighbours, flood changes
    /// and apply routing. Fails at the first backend error, so a partial round is never reported
    /// as complete.
    pub fn tick(&mut self) -> Result<Vec<Send>, BackendError> {
        reconcile(&mut self.backend)?;
        for interface in self.backend.inventory()?.interfaces {
            if interface.medium.is_none() || !interface.carrier {
                continue;
            }
            self.node.add_interface(interface.name.clone());
            if let Some((address, _)) = interface.address {
                self.node.set_address(interface.name, address.ip);
            }
        }
        let mut out = self.node.hellos();
        for (interface, peer) in self.node.neighbours() {
            let sample = self.prober.probe(&interface, &peer);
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
        reconcile_routing(&mut self.backend, &self.node.desired_routing())?;
        Ok(out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use link_core::reconcile::Undo;
    use link_core::{Action, Address, AddressSource, Interface, Inventory, Medium, RouteEntry};
    use link_proto::{Hello, Message, seal};
    use std::net::Ipv4Addr;

    pub(crate) fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub(crate) struct Host {
        pub(crate) inventory: Inventory,
        pub(crate) applied: Vec<Action>,
    }

    impl Backend for Host {
        fn inventory(&mut self) -> Result<Inventory, BackendError> {
            Ok(self.inventory.clone())
        }
        fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
            match action {
                Action::SetForwarding { enabled } => self.inventory.forwarding = *enabled,
                Action::AddRoute(r) => self.inventory.routes.push(r.clone()),
                Action::RemoveRoute(r) => self.inventory.routes.retain(|x| x != r),
                _ => {}
            }
            self.applied.push(action.clone());
            Ok(Undo {
                action: action.clone(),
                steps: Vec::new(),
            })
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
            vec![RouteEntry {
                destination: Ipv4Addr::new(169, 254, 2, 9),
                via: Ipv4Addr::new(169, 254, 1, 2),
                interface: "bridge0".into(),
            }]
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
}
