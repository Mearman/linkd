//! A backend wrapper that treats configured interfaces as direct links.
//!
//! A backend recognises a direct link from the hardware under it, so an interface with no such
//! hardware (a virtual Ethernet pair in a test, an adapter behind a dock the host reports as a
//! plain NIC) is never joined. The operator declares those in the configuration, and this wrapper
//! gives each declared interface that is present the declared medium, so the planner addresses it
//! and the daemon joins it exactly as it would a recognised one.

use crate::config::LinkConfig;
use link_core::reconcile::{Backend, BackendError, Capture, Spreading, Undo};
use link_core::{Action, Inventory};

pub struct Declared<B: Backend> {
    backend: B,
    links: Vec<LinkConfig>,
}

impl<B: Backend> Declared<B> {
    pub fn new(backend: B, links: Vec<LinkConfig>) -> Self {
        Self { backend, links }
    }
}

impl<B: Backend> Backend for Declared<B> {
    fn inventory(&mut self) -> Result<Inventory, BackendError> {
        let mut inventory = self.backend.inventory()?;
        for interface in &mut inventory.interfaces {
            if let Some(link) = self.links.iter().find(|l| l.interface == interface.name) {
                interface.medium = Some(link.medium.into());
            }
        }
        // The operator said what these are, so nothing about them is left to find out.
        inventory
            .returnable
            .retain(|name| !self.links.iter().any(|l| &l.interface == name));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LinkMedium;
    use link_core::{Interface, Medium};

    struct Plain(Vec<Interface>);

    impl Backend for Plain {
        fn inventory(&mut self) -> Result<Inventory, BackendError> {
            Ok(Inventory {
                interfaces: self.0.clone(),
                returnable: self.0.iter().map(|i| i.name.clone()).collect(),
                ..Inventory::default()
            })
        }
        fn apply(&mut self, _: &Action) -> Result<Undo, BackendError> {
            Err(BackendError("nothing is applied through a fake".into()))
        }
    }

    fn nic(name: &str, medium: Option<Medium>) -> Interface {
        Interface {
            name: name.into(),
            medium,
            carrier: true,
            address: None,
            default_route: false,
            speed_mbps: None,
            manager_owned: false,
        }
    }

    fn declared(names: &[&str]) -> Declared<Plain> {
        Declared::new(
            Plain(vec![
                nic("veth0", None),
                nic("decoy0", None),
                nic("enx1", Some(Medium::UsbNcm)),
            ]),
            names
                .iter()
                .map(|n| LinkConfig {
                    interface: (*n).into(),
                    medium: LinkMedium::DirectEthernet,
                })
                .collect(),
        )
    }

    #[test]
    fn a_declared_interface_becomes_a_direct_link_and_the_others_are_untouched() {
        let inventory = declared(&["veth0"]).inventory().unwrap();
        let medium = |n: &str| {
            inventory
                .interfaces
                .iter()
                .find(|i| i.name == n)
                .unwrap()
                .medium
        };
        assert_eq!(medium("veth0"), Some(Medium::DirectEthernet));
        assert_eq!(medium("decoy0"), None, "an undeclared interface stays out");
        assert_eq!(medium("enx1"), Some(Medium::UsbNcm));
    }

    #[test]
    fn a_declared_interface_is_never_given_back_to_the_network_manager() {
        let inventory = declared(&["veth0"]).inventory().unwrap();
        assert_eq!(inventory.returnable, ["decoy0", "enx1"]);
    }

    #[test]
    fn a_declaration_overrides_what_the_backend_recognised() {
        let inventory = declared(&["enx1"]).inventory().unwrap();
        let enx1 = inventory
            .interfaces
            .iter()
            .find(|i| i.name == "enx1")
            .unwrap();
        assert_eq!(enx1.medium, Some(Medium::DirectEthernet));
    }

    #[test]
    fn a_declared_interface_that_is_not_present_is_not_invented() {
        let inventory = declared(&["absent0"]).inventory().unwrap();
        assert!(inventory.interfaces.iter().all(|i| i.name != "absent0"));
    }
}
