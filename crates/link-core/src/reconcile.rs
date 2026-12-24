//! The seam between the pure planner and an operating system.
//!
//! A backend implements [`Backend`]: it reads an [`Inventory`] and applies one [`Action`], returning
//! the undo entry that restores the prior state. [`reconcile`] runs one read, plan and apply
//! round; running it again on an unchanged system applies nothing.

use crate::{Action, DesiredRouting, Diagnosis, Inventory, plan, plan_routing_with_ownership};

/// What a backend can fail with; carries the backend's own message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendError(pub String);

/// A routing round that stopped at a failure, with the undo entries of the actions applied before it.
/// They changed the host, so a caller that goes on after the failure has to account for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interrupted {
    pub error: BackendError,
    pub applied: Vec<Undo>,
}

impl From<BackendError> for Interrupted {
    fn from(error: BackendError) -> Self {
        Self {
            error,
            applied: Vec::new(),
        }
    }
}

impl From<Interrupted> for BackendError {
    fn from(interrupted: Interrupted) -> Self {
        interrupted.error
    }
}

/// An operating-system backend.
pub trait Backend {
    /// Reads the current interfaces and attached accessories.
    fn inventory(&mut self) -> Result<Inventory, BackendError>;

    /// Applies one action and returns the entry that undoes it. The entry must be durable before
    /// this returns, so a crash after the change can still be reverted.
    fn apply(&mut self, action: &Action) -> Result<Undo, BackendError>;

    /// Every command and file [`Backend::inventory`] reads, so a capture stores a host's exact
    /// inputs and a fixture can be replaced by what a real host printed. Reads only; a backend
    /// that has nothing to capture lists none.
    fn captures(&mut self) -> Result<Vec<Capture>, BackendError> {
        Ok(Vec::new())
    }

    /// How this host can share traffic between parallel links to one neighbour, or `None` when it
    /// cannot. Only a host that can spread per flow is given a spread route. A backend may answer from
    /// what it last read in [`Backend::inventory`].
    fn spreading(&self) -> Option<Spreading> {
        None
    }
}

/// The other half of a [`Backend`]: undoing what its changes did, from the journal they left.
pub trait Revert {
    /// Runs one step of an [`Undo`].
    ///
    /// Succeeds when the step's work is done, whether or not the step did it: a step that takes away
    /// an address or a route that is not there, or that sets an interface that is gone, has nothing
    /// left to do. So does a step that puts back a route or an address of linkd's own, because the
    /// entry of the change that first made it comes later in the revert and only takes it away. Fails
    /// when the change is still in effect.
    fn undo(&mut self, step: &[String]) -> Result<(), BackendError>;
}

/// How a host shares traffic between parallel links to one neighbour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spreading {
    /// The kernel takes several next hops for one destination and picks one per flow, so the flows
    /// to a single address use every link.
    PerFlow,
    /// A packet filter in front of the routes sends each new flow over one of several next hops, so the
    /// flows to a single address use every link. It only redirects traffic that has a route, so each
    /// destination needs one of those as well.
    PerFlowOverRoutes,
    /// The kernel takes one next hop for a destination, so each address behind the neighbour is
    /// routed over one of the links and different addresses use different links.
    PerDestination,
}

/// One input a backend reads from its host, named for the file a capture stores it in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Capture {
    /// A command whose standard output the backend parses.
    Command { name: String, argv: Vec<String> },
    /// A file the backend reads.
    File { name: String, path: String },
}

impl Capture {
    pub fn command(name: &str, argv: &[&str]) -> Self {
        Capture::Command {
            name: name.to_owned(),
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
        }
    }

    pub fn file(name: &str, path: &str) -> Self {
        Capture::File {
            name: name.to_owned(),
            path: path.to_owned(),
        }
    }
}

/// A record of how to restore the state an [`Action`] replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Undo {
    pub action: Action,
    /// The commands, in order, that restore the state the action replaced. Empty when the action
    /// changed nothing that needs restoring.
    pub steps: Vec<Vec<String>>,
}

/// The result of one reconcile round.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub applied: Vec<Undo>,
    pub diagnoses: Vec<Diagnosis>,
}

/// Reads the system, plans link configuration, and applies each action in order. Stops at the
/// first failure and returns it, so a partial round is never reported as complete. Actions
/// applied before the failure stay applied; their undo entries are already durable in the
/// backend (see [`Backend::apply`]), so they can still be reverted.
pub fn reconcile(backend: &mut impl Backend) -> Result<Outcome, BackendError> {
    Ok(round(backend, None)?)
}

/// Like [`reconcile`], and also brings forwarding and linkd-owned routes to `desired`.
pub fn reconcile_routing(
    backend: &mut impl Backend,
    desired: &DesiredRouting,
) -> Result<Outcome, BackendError> {
    Ok(reconcile_routing_with_ownership(backend, desired, true)?)
}

/// Like [`reconcile_routing`], but only turns IP forwarding off when `forwarding_owned_by_linkd`
/// is true, and a failure carries what was applied before it.
pub fn reconcile_routing_with_ownership(
    backend: &mut impl Backend,
    desired: &DesiredRouting,
    forwarding_owned_by_linkd: bool,
) -> Result<Outcome, Interrupted> {
    round(backend, Some((desired, forwarding_owned_by_linkd)))
}

fn round(
    backend: &mut impl Backend,
    desired: Option<(&DesiredRouting, bool)>,
) -> Result<Outcome, Interrupted> {
    let inventory = backend.inventory()?;
    let plan = plan(&inventory);
    let mut actions = plan.actions;
    if let Some((desired, owned)) = desired {
        actions.extend(plan_routing_with_ownership(&inventory, desired, owned));
    }
    let mut outcome = Outcome {
        diagnoses: plan.diagnoses,
        ..Outcome::default()
    };
    for action in &actions {
        match backend.apply(action) {
            Ok(undo) => outcome.applied.push(undo),
            Err(error) => {
                return Err(Interrupted {
                    error,
                    applied: outcome.applied,
                });
            }
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, AddressSource, Interface, Medium};
    use std::net::Ipv4Addr;

    /// Applies actions to an in-memory inventory the same way a real backend would change a host.
    struct Fake {
        inventory: Inventory,
        fail_apply: bool,
    }

    impl Backend for Fake {
        fn inventory(&mut self) -> Result<Inventory, BackendError> {
            Ok(self.inventory.clone())
        }

        fn apply(&mut self, action: &Action) -> Result<Undo, BackendError> {
            if self.fail_apply {
                return Err(BackendError("refused".into()));
            }
            match action {
                Action::AssignLinkLocal { interface } => {
                    let iface = self
                        .inventory
                        .interfaces
                        .iter_mut()
                        .find(|i| &i.name == interface)
                        .ok_or_else(|| BackendError("unknown interface".into()))?;
                    iface.address = Some((
                        Address {
                            ip: Ipv4Addr::new(169, 254, 1, 1),
                            prefix: 16,
                        },
                        AddressSource::Automatic,
                    ));
                }
                Action::MarkUnmanaged { interface } => {
                    if let Some(i) = self
                        .inventory
                        .interfaces
                        .iter_mut()
                        .find(|i| &i.name == interface)
                    {
                        i.manager_owned = false;
                    }
                }
                Action::ReturnToManager { interface } => {
                    return Err(BackendError(format!("{interface}: never planned")));
                }
                Action::SetForwarding { enabled } => self.inventory.forwarding = *enabled,
                Action::AddRoute(route) => self.inventory.routes.push(route.clone()),
                Action::RemoveRoute(route) => self.inventory.routes.retain(|r| r != route),
                Action::AddSpreadRoute(route) => self.inventory.spread.push(route.clone()),
                Action::RemoveSpreadRoute(route) => self.inventory.spread.retain(|r| r != route),
            }
            Ok(Undo {
                action: action.clone(),
                steps: Vec::new(),
            })
        }
    }

    fn bare_link() -> Interface {
        Interface {
            name: "bridge0".into(),
            medium: Some(Medium::Thunderbolt),
            carrier: true,
            address: None,
            default_route: false,
            speed_mbps: None,
            manager_owned: true,
        }
    }

    #[test]
    fn second_round_on_an_unchanged_system_applies_nothing() {
        let mut fake = Fake {
            inventory: Inventory {
                interfaces: vec![bare_link()],
                ..Inventory::default()
            },
            fail_apply: false,
        };
        let first = reconcile(&mut fake).unwrap();
        assert_eq!(first.applied.len(), 2);
        let second = reconcile(&mut fake).unwrap();
        assert!(second.applied.is_empty());
    }

    #[test]
    fn a_failed_apply_is_an_error_not_a_partial_success() {
        let mut fake = Fake {
            inventory: Inventory {
                interfaces: vec![bare_link()],
                ..Inventory::default()
            },
            fail_apply: true,
        };
        assert_eq!(reconcile(&mut fake), Err(BackendError("refused".into())));
    }

    fn route(dest: u8) -> crate::RouteEntry {
        crate::RouteEntry {
            destination: Ipv4Addr::new(169, 254, 9, dest),
            via: Ipv4Addr::new(169, 254, 1, 1),
            interface: "bridge0".into(),
        }
    }

    #[test]
    fn routes_and_forwarding_converge_then_stay_put() {
        let mut fake = Fake {
            inventory: Inventory::default(),
            fail_apply: false,
        };
        let desired = DesiredRouting {
            forwarding: true,
            routes: vec![route(1), route(2)],
            ..DesiredRouting::default()
        };
        assert_eq!(
            reconcile_routing(&mut fake, &desired)
                .unwrap()
                .applied
                .len(),
            3
        );
        assert!(fake.inventory.forwarding);
        assert!(
            reconcile_routing(&mut fake, &desired)
                .unwrap()
                .applied
                .is_empty()
        );
    }

    fn spread(last: u8) -> crate::SpreadRoute {
        crate::SpreadRoute {
            destination: Ipv4Addr::new(192, 0, 2, last),
            hops: ["cab0", "cab1"]
                .iter()
                .enumerate()
                .map(|(n, interface)| crate::NextHop {
                    via: Ipv4Addr::new(169, 254, u8::try_from(n).unwrap() + 1, 2),
                    interface: (*interface).into(),
                })
                .collect(),
        }
    }

    #[test]
    fn spread_routes_converge_are_replaced_and_removed_then_stay_put() {
        let mut fake = Fake {
            inventory: Inventory::default(),
            fail_apply: false,
        };
        let desired = DesiredRouting {
            spread: vec![spread(1), spread(2)],
            ..DesiredRouting::default()
        };
        assert_eq!(
            reconcile_routing(&mut fake, &desired)
                .unwrap()
                .applied
                .len(),
            2
        );
        assert_eq!(fake.inventory.spread, desired.spread);
        assert!(
            reconcile_routing(&mut fake, &desired)
                .unwrap()
                .applied
                .is_empty()
        );
        let fewer = DesiredRouting {
            spread: vec![spread(2)],
            ..DesiredRouting::default()
        };
        let outcome = reconcile_routing(&mut fake, &fewer).unwrap();
        assert_eq!(outcome.applied.len(), 1);
        assert_eq!(fake.inventory.spread, vec![spread(2)]);
        assert!(
            reconcile_routing(&mut fake, &DesiredRouting::default())
                .unwrap()
                .applied
                .len()
                == 1
        );
        assert!(fake.inventory.spread.is_empty());
    }

    #[test]
    fn a_stale_route_is_removed_and_forwarding_is_switched_off_when_no_longer_a_relay() {
        let mut fake = Fake {
            inventory: Inventory {
                forwarding: true,
                routes: vec![route(1), route(2)],
                ..Inventory::default()
            },
            fail_apply: false,
        };
        let desired = DesiredRouting {
            forwarding: false,
            routes: vec![route(2)],
            ..DesiredRouting::default()
        };
        let outcome = reconcile_routing(&mut fake, &desired).unwrap();
        assert_eq!(outcome.applied.len(), 2);
        assert_eq!(fake.inventory.routes, vec![route(2)]);
        assert!(!fake.inventory.forwarding);
    }

    #[test]
    fn plain_reconcile_leaves_routing_alone() {
        let mut fake = Fake {
            inventory: Inventory {
                forwarding: true,
                routes: vec![route(1)],
                ..Inventory::default()
            },
            fail_apply: false,
        };
        assert!(reconcile(&mut fake).unwrap().applied.is_empty());
    }

    #[test]
    fn pre_existing_forwarding_is_preserved_when_not_owned_by_linkd() {
        let mut fake = Fake {
            inventory: Inventory {
                forwarding: true,
                routes: vec![route(1)],
                ..Inventory::default()
            },
            fail_apply: false,
        };
        let desired = DesiredRouting {
            forwarding: false,
            ..DesiredRouting::default()
        };
        let outcome = reconcile_routing_with_ownership(&mut fake, &desired, false).unwrap();
        assert_eq!(outcome.applied.len(), 1);
        assert!(fake.inventory.routes.is_empty());
        assert!(
            fake.inventory.forwarding,
            "must preserve pre-existing forwarding"
        );
    }
}
