//! The daemon's configuration file: who this machine is and which peers it trusts.

use ed25519_dalek::{SigningKey, VerifyingKey};
use link_core::Medium;
use serde::Deserialize;

/// The medium a configured link is declared to be.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkMedium {
    Thunderbolt,
    UsbNcm,
    Lan,
    Wifi,
    DirectEthernet,
}

impl From<LinkMedium> for Medium {
    fn from(medium: LinkMedium) -> Self {
        match medium {
            LinkMedium::Thunderbolt => Medium::Thunderbolt,
            LinkMedium::UsbNcm => Medium::UsbNcm,
            LinkMedium::Lan => Medium::Lan,
            LinkMedium::Wifi => Medium::Wifi,
            LinkMedium::DirectEthernet => Medium::DirectEthernet,
        }
    }
}

/// An interface the operator declares to be a direct link, for one the backend cannot recognise
/// from the hardware it sits on, such as a virtual Ethernet pair or an adapter behind a dock.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct LinkConfig {
    pub interface: String,
    pub medium: LinkMedium,
}

#[derive(Deserialize)]
pub struct PeerConfig {
    pub machine: String,
    /// The peer's ed25519 public key, 64 hexadecimal digits.
    pub public_key: String,
}

#[derive(Deserialize)]
pub struct Config {
    pub machine: String,
    /// Path of a file holding this machine's ed25519 seed, 64 hexadecimal digits.
    pub signing_key_file: String,
    pub peers: Vec<PeerConfig>,
    /// Milliseconds between daemon ticks.
    pub tick_ms: u64,
    /// Where the daemon publishes its status for tools on the same host, such as the macOS
    /// notifier; the platform's standard path when the configuration names none.
    #[serde(default = "default_status_file")]
    pub status_file: String,
    /// Interfaces to treat as direct links whatever the backend makes of them.
    #[serde(default)]
    pub links: Vec<LinkConfig>,
    /// Whether to find peers on the LAN and Wi-Fi segments this host is on, as a fallback behind
    /// every cable. Off by default: it sends signed hellos onto networks that are not a cable
    /// between machines that trust each other.
    #[serde(default)]
    pub lan_discovery: bool,
    /// A file written by `linkctl measure bundle` recording what each peer's parallel cables
    /// carried alone and together. A peer is spread over its cables only when it shows a gain;
    /// without the file nothing is spread. Read once at start.
    #[serde(default)]
    pub measurements_file: Option<String>,
}

fn default_status_file() -> String {
    link_status::DEFAULT_PATH.to_owned()
}

fn hex32(text: &str) -> Result<[u8; 32], String> {
    let text = text.trim();
    if text.len() != 64 || !text.is_ascii() {
        return Err("expected 64 hexadecimal digits".into());
    }
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16)
            .map_err(|e| format!("not hexadecimal: {e}"))?;
    }
    Ok(bytes)
}

/// The public key for a seed, as 64 lower-case hexadecimal digits: what a peer pins.
pub fn public_key_hex(seed_file_contents: &str) -> Result<String, String> {
    let key = SigningKey::from_bytes(&hex32(seed_file_contents)?);
    Ok(key
        .verifying_key()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| format!("config: {e}"))
    }

    pub fn signing_key(&self, seed_file_contents: &str) -> Result<SigningKey, String> {
        Ok(SigningKey::from_bytes(&hex32(seed_file_contents)?))
    }

    pub fn peer_keys(&self) -> Result<Vec<(String, VerifyingKey)>, String> {
        self.peers
            .iter()
            .map(|p| {
                let key = VerifyingKey::from_bytes(&hex32(&p.public_key)?)
                    .map_err(|e| format!("peer {}: {e}", p.machine))?;
                Ok((p.machine.clone(), key))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "0101010101010101010101010101010101010101010101010101010101010101";

    fn public_hex() -> String {
        SigningKey::from_bytes(&[1; 32])
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn a_config_yields_the_signing_key_and_the_pinned_peers() {
        let text = format!(
            r#"{{"machine":"A","signing_key_file":"/k","peers":[{{"machine":"B","public_key":"{}"}}],"tick_ms":1000}}"#,
            public_hex()
        );
        let config = Config::parse(&text).unwrap();
        assert_eq!(
            config.signing_key(SEED).unwrap().verifying_key(),
            SigningKey::from_bytes(&[1; 32]).verifying_key()
        );
        assert_eq!(config.peer_keys().unwrap().len(), 1);
    }

    #[test]
    fn the_status_file_is_the_platform_path_unless_the_config_names_one() {
        let base = r#""machine":"A","signing_key_file":"/k","peers":[],"tick_ms":1"#;
        let default = Config::parse(&format!("{{{base}}}")).unwrap();
        assert_eq!(default.status_file, link_status::DEFAULT_PATH);
        let named = Config::parse(&format!(r#"{{{base},"status_file":"/s.json"}}"#)).unwrap();
        assert_eq!(named.status_file, "/s.json");
    }

    #[test]
    fn lan_discovery_is_off_unless_the_config_turns_it_on() {
        let base = r#""machine":"A","signing_key_file":"/k","peers":[],"tick_ms":1"#;
        assert!(!Config::parse(&format!("{{{base}}}")).unwrap().lan_discovery);
        let on = Config::parse(&format!(r#"{{{base},"lan_discovery":true}}"#)).unwrap();
        assert!(on.lan_discovery);
    }

    #[test]
    fn declared_links_default_to_none_and_name_a_medium() {
        let base = r#""machine":"A","signing_key_file":"/k","peers":[],"tick_ms":1"#;
        assert!(
            Config::parse(&format!("{{{base}}}"))
                .unwrap()
                .links
                .is_empty()
        );
        let config = Config::parse(&format!(
            r#"{{{base},"links":[{{"interface":"veth0","medium":"direct_ethernet"}}]}}"#
        ))
        .unwrap();
        assert_eq!(
            config.links,
            [LinkConfig {
                interface: "veth0".into(),
                medium: LinkMedium::DirectEthernet
            }]
        );
        assert!(
            Config::parse(&format!(
                r#"{{{base},"links":[{{"interface":"veth0","medium":"carrier_pigeon"}}]}}"#
            ))
            .is_err()
        );
    }

    #[test]
    fn each_medium_of_a_declared_link_stands_for_the_one_of_the_planner() {
        for (name, medium) in [
            ("thunderbolt", Medium::Thunderbolt),
            ("usb_ncm", Medium::UsbNcm),
            ("lan", Medium::Lan),
            ("wifi", Medium::Wifi),
            ("direct_ethernet", Medium::DirectEthernet),
        ] {
            let declared: LinkMedium = serde_json::from_value(name.into()).unwrap();
            assert_eq!(Medium::from(declared), medium, "{name}");
        }
    }

    #[test]
    fn malformed_keys_and_missing_fields_are_errors_not_defaults() {
        assert!(Config::parse(r#"{"machine":"A"}"#).is_err());
        let config = Config::parse(
            r#"{"machine":"A","signing_key_file":"/k","peers":[{"machine":"B","public_key":"zz"}],"tick_ms":1}"#,
        )
        .unwrap();
        assert!(config.peer_keys().is_err());
        assert!(config.signing_key("short").is_err());
        assert!(config.signing_key(&"g".repeat(64)).is_err());
    }

    #[test]
    fn the_public_key_for_a_seed_is_the_one_peers_pin() {
        assert_eq!(public_key_hex(SEED).unwrap(), public_hex());
        assert!(public_key_hex("short").is_err());
    }
}
