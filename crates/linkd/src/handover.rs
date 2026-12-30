//! Giving a plain wired NIC back to the network manager when there is no linkd peer on it.
//!
//! A plain NIC with nothing on it is taken for a direct link, and the network manager is told to
//! leave it alone so that it does not flush the link's address. The same NIC may later be cabled to
//! a LAN, where only the network manager would ask for a lease. Whether a cable leads to a peer
//! shows only by hearing one, so a NIC held on a live cable with no peer goes back to the network
//! manager, once for each time the cable is plugged in. If the network manager then gives up on it
//! too, linkd takes it again and keeps it until the cable is unplugged, so a cable whose far end
//! starts linkd late still becomes a link.

use link_core::reconcile::{Backend, BackendError, Capture, Spreading, Undo};
use link_core::{Action, Inventory, Medium};
use std::collections::{BTreeMap, BTreeSet};

/// How many ticks a held NIC may go without hearing a peer before it is given back, and how many it
/// is then left alone. At the default interval both outlast the 45 seconds NetworkManager waits for
/// a DHCP lease by default (`ipv4.dhcp-timeout`), so a peer whose own NIC is still in such an
/// attempt is waited for, and an attempt on this one is not interrupted.
pub const HANDOVER_TICKS: u32 = 60;

/// How many ticks after a NIC changed hands the loss of its carrier is put down to that. The link is
/// set down and up each time, and a physical NIC then has no carrier until it has negotiated with
/// the far end again. At the default interval this is longer than the 6 seconds NetworkManager
/// allows a slow one by default (`carrier-wait-timeout`).
pub const NEGOTIATION_TICKS: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Held, with no peer heard for this many ticks.
    Waiting(u32),
    /// Given back this many ticks ago, and not to be taken meanwhile.
    Returned(u32),
    /// A peer was heard, or the network manager has had its turn: held until the cable is unplugged.
    Settled,
}

/// Where each held NIC stands since its cable was last plugged in.
#[derive(Default)]
pub struct Handover {
    stages: BTreeMap<String, Stage>,
    /// The NICs linkd held when the host was last read.
    held: BTreeSet<String>,
    /// The NICs whose link may still be negotiating since they changed hands, and for how many ticks.
    negotiating: BTreeMap<String, u32>,
}

impl Handover {
    /// Forgets every NIC with no live cable, so the next cable starts afresh. A NIC that has just
    /// changed hands is without a carrier for a while because of that, and is not forgotten for it.
    pub fn observe(&mut self, inventory: &Inventory) {
        let held: BTreeSet<String> = inventory.returnable.iter().cloned().collect();
        for name in held.difference(&self.held) {
            self.negotiating.insert(name.clone(), 0);
        }
        self.held = held;
        self.stages.retain(|name, _| {
            self.negotiating.contains_key(name)
                || inventory
                    .interfaces
                    .iter()
                    .any(|i| i.carrier && i.name == *name)
        });
    }

    /// The NICs the network manager has been given and is not to be interrupted on.
    pub fn left_alone(&self) -> BTreeSet<String> {
        self.stages
            .iter()
            .filter(|(_, stage)| matches!(stage, Stage::Returned(_)))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Counts one tick and returns the NICs to give back now. `hears_peer` says whether a peer has
    /// been heard on a NIC since its cable was plugged in. A NIC is returned again on the next tick
    /// unless [`Handover::returned`] is told it was given back.
    pub fn tick(
        &mut self,
        inventory: &Inventory,
        hears_peer: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        // A NIC a peer is heard on has negotiated, so its next loss of carrier is the cable's.
        self.negotiating.retain(|name, ticks| {
            *ticks += 1;
            *ticks < NEGOTIATION_TICKS && !hears_peer(name)
        });
        for stage in self.stages.values_mut() {
            if let Stage::Returned(ticks) = stage {
                *ticks += 1;
                if *ticks >= HANDOVER_TICKS {
                    *stage = Stage::Settled;
                }
            }
        }
        let mut due = Vec::new();
        for interface in inventory.interfaces.iter().filter(|i| i.carrier) {
            if !inventory.returnable.contains(&interface.name) {
                continue;
            }
            let stage = self
                .stages
                .entry(interface.name.clone())
                .or_insert(Stage::Waiting(0));
            if let Stage::Waiting(ticks) = stage {
                *ticks += 1;
                if hears_peer(&interface.name) {
                    *stage = Stage::Settled;
                } else if *ticks >= HANDOVER_TICKS {
                    due.push(interface.name.clone());
                }
            }
        }
        due
    }

    /// Records that a NIC was given back.
    pub fn returned(&mut self, name: &str) {
        self.stages.insert(name.to_owned(), Stage::Returned(0));
        self.negotiating.insert(name.to_owned(), 0);
    }
}

/// A backend on which some interfaces are not direct links, whatever the host makes them look like.
/// A LAN or Wi-Fi segment stays one: linkd only listens there, and changes nothing.
pub struct LeavingAlone<'a, B> {
    pub backend: &'a mut B,
    pub names: &'a BTreeSet<String>,
}

impl<B: Backend> Backend for LeavingAlone<'_, B> {
    fn inventory(&mut self) -> Result<Inventory, BackendError> {
        let mut inventory = self.backend.inventory()?;
        for interface in &mut inventory.interfaces {
            if self.names.contains(&interface.name)
                && !interface.medium.is_some_and(Medium::is_shared)
            {
                interface.medium = None;
            }
        }
        Ok(inventory)
    }

    fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
        self.backend.apply(action)
    }

    fn captures(&mut self) -> Result<Vec<Capture>, BackendError> {
        self.backend.captures()
    }

    fn spreading(&self) -> Option<Spreading> {
        self.backend.spreading()
    }
}
