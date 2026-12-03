//! Signed, versioned link-state adverts exchanged between linkd peers.
//!
//! An [`Advert`] lists one machine's direct links. It is encoded with postcard, signed with the
//! machine's ed25519 key and wrapped in an envelope carrying the protocol version. A [`Verifier`]
//! accepts an envelope only from a machine whose key is pinned and only with a higher sequence
//! number than the last one accepted from it; everything else is rejected with a [`Reject`].

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier as _, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The protocol version this build speaks. A peer on a higher version is rejected, never guessed at.
pub const VERSION: u16 = 1;

/// One direct link a machine reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkAdvert {
    /// Machine id of the peer at the other end.
    pub peer: String,
    pub up: bool,
    pub cost: u32,
}

/// A machine's direct links at one moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advert {
    pub machine: String,
    /// Strictly increases with every advert the machine sends; receivers drop anything not newer.
    pub seq: u64,
    pub links: Vec<LinkAdvert>,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    version: u16,
    payload: Vec<u8>,
    signature: Vec<u8>,
}

/// Why an envelope was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    /// Not a decodable envelope or advert.
    Malformed,
    /// Sent by a newer protocol than this build understands.
    FutureVersion(u16),
    /// The sending machine has no pinned key.
    UnknownMachine(String),
    /// The signature does not match the payload and the pinned key.
    BadSignature,
    /// Not newer than the last advert accepted from this machine (a replay or reordering).
    Stale { machine: String, seq: u64 },
}

/// Encodes and signs an advert for sending.
///
/// # Panics
///
/// Never in practice: encoding a plain struct into a growable buffer cannot fail.
pub fn seal(advert: &Advert, key: &SigningKey) -> Vec<u8> {
    let payload = postcard::to_stdvec(advert).expect("an advert always encodes");
    let signature = key.sign(&payload).to_bytes().to_vec();
    postcard::to_stdvec(&Envelope {
        version: VERSION,
        payload,
        signature,
    })
    .expect("an envelope always encodes")
}

/// Checks envelopes against pinned keys and tracks the newest sequence number per machine.
#[derive(Default)]
pub struct Verifier {
    keys: BTreeMap<String, VerifyingKey>,
    newest: BTreeMap<String, u64>,
}

impl Verifier {
    /// Pins the key a machine must sign with.
    pub fn pin(&mut self, machine: impl Into<String>, key: VerifyingKey) {
        self.keys.insert(machine.into(), key);
    }

    /// Accepts an envelope, returning its advert, or says why it was refused. A refused envelope
    /// changes no state, so a forged high sequence number cannot block the real machine.
    pub fn open(&mut self, bytes: &[u8]) -> Result<Advert, Reject> {
        let envelope: Envelope = postcard::from_bytes(bytes).map_err(|_| Reject::Malformed)?;
        if envelope.version > VERSION {
            return Err(Reject::FutureVersion(envelope.version));
        }
        let advert: Advert =
            postcard::from_bytes(&envelope.payload).map_err(|_| Reject::Malformed)?;
        let key = self
            .keys
            .get(&advert.machine)
            .ok_or_else(|| Reject::UnknownMachine(advert.machine.clone()))?;
        let signature =
            Signature::from_slice(&envelope.signature).map_err(|_| Reject::BadSignature)?;
        key.verify(&envelope.payload, &signature)
            .map_err(|_| Reject::BadSignature)?;
        if let Some(&seen) = self.newest.get(&advert.machine)
            && advert.seq <= seen
        {
            return Err(Reject::Stale {
                machine: advert.machine,
                seq: advert.seq,
            });
        }
        self.newest.insert(advert.machine.clone(), advert.seq);
        Ok(advert)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn advert(machine: &str, seq: u64) -> Advert {
        Advert {
            machine: machine.into(),
            seq,
            links: vec![LinkAdvert {
                peer: "B".into(),
                up: true,
                cost: 3,
            }],
        }
    }

    fn verifier() -> Verifier {
        let mut v = Verifier::default();
        v.pin("A", key(1).verifying_key());
        v
    }

    #[test]
    fn a_signed_advert_round_trips() {
        let bytes = seal(&advert("A", 1), &key(1));
        assert_eq!(verifier().open(&bytes), Ok(advert("A", 1)));
    }

    #[test]
    fn a_tampered_payload_is_rejected() {
        let mut bytes = seal(&advert("A", 1), &key(1));
        let last_payload_byte = bytes.len() - 70;
        bytes[last_payload_byte] ^= 1;
        assert_eq!(verifier().open(&bytes), Err(Reject::BadSignature));
    }

    #[test]
    fn a_signature_from_another_key_is_rejected() {
        let bytes = seal(&advert("A", 1), &key(2));
        assert_eq!(verifier().open(&bytes), Err(Reject::BadSignature));
    }

    #[test]
    fn an_unpinned_machine_is_rejected() {
        let bytes = seal(&advert("Z", 1), &key(9));
        assert_eq!(
            verifier().open(&bytes),
            Err(Reject::UnknownMachine("Z".into()))
        );
    }

    #[test]
    fn replays_and_reordering_are_stale() {
        let mut v = verifier();
        let first = seal(&advert("A", 5), &key(1));
        assert!(v.open(&first).is_ok());
        assert_eq!(
            v.open(&first),
            Err(Reject::Stale {
                machine: "A".into(),
                seq: 5
            })
        );
        assert!(matches!(
            v.open(&seal(&advert("A", 4), &key(1))),
            Err(Reject::Stale { .. })
        ));
        assert!(v.open(&seal(&advert("A", 6), &key(1))).is_ok());
    }

    #[test]
    fn a_forged_high_sequence_does_not_block_the_real_machine() {
        let mut v = verifier();
        assert!(v.open(&seal(&advert("A", u64::MAX), &key(2))).is_err());
        assert!(v.open(&seal(&advert("A", 1), &key(1))).is_ok());
    }

    #[test]
    fn a_future_version_is_rejected_not_guessed() {
        let payload = postcard::to_stdvec(&advert("A", 1)).unwrap();
        let signature = key(1).sign(&payload).to_bytes().to_vec();
        let bytes = postcard::to_stdvec(&Envelope {
            version: VERSION + 1,
            payload,
            signature,
        })
        .unwrap();
        assert_eq!(
            verifier().open(&bytes),
            Err(Reject::FutureVersion(VERSION + 1))
        );
    }

    #[test]
    fn garbage_is_malformed() {
        assert_eq!(verifier().open(&[0xff; 7]), Err(Reject::Malformed));
    }

    #[test]
    fn version_one_wire_bytes_are_stable() {
        let payload = postcard::to_stdvec(&advert("A", 1)).unwrap();
        assert_eq!(payload, [1, b'A', 1, 1, 1, b'B', 1, 3]);
    }
}
