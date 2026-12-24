//! Measuring what parallel links carry, and the file that records it for the daemon.
//!
//! `linkctl measure` writes the file and `linkd` reads it, so the format lives here, once. The
//! file is a JSON object from peer machine name to what its parallel links carried alone and
//! together, in Mbit/s; [`link_core::bundle::decide`] turns each entry into a decision.

use link_core::bundle::Measurement;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

/// The TCP port `measure serve` listens on by default.
pub const PORT: u16 = 41644;

const CHUNK: usize = 64 * 1024;

/// One peer's entry in the measurements file.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Record {
    /// What each parallel link carried when measured alone, in the order the links were given.
    pub alone: Vec<u32>,
    /// What every link carried at once.
    pub together: u32,
}

impl From<&Measurement> for Record {
    fn from(measurement: &Measurement) -> Self {
        Self {
            alone: measurement.alone.clone(),
            together: measurement.together,
        }
    }
}

impl From<Record> for Measurement {
    fn from(record: Record) -> Self {
        Self {
            alone: record.alone,
            together: record.together,
        }
    }
}

/// Reads a measurements file: peer machine name to the measurement of its parallel links.
pub fn parse(text: &str) -> Result<BTreeMap<String, Measurement>, String> {
    let records: BTreeMap<String, Record> =
        serde_json::from_str(text).map_err(|e| format!("measurements: {e}"))?;
    Ok(records
        .into_iter()
        .map(|(peer, r)| (peer, r.into()))
        .collect())
}

/// The file's text with `peer` set to `measurement`, every other peer's entry kept. `existing` is
/// the current file, or `None` when there is none yet.
pub fn record(
    existing: Option<&str>,
    peer: &str,
    measurement: &Measurement,
) -> Result<String, String> {
    let mut records: BTreeMap<String, Record> = match existing {
        Some(text) => serde_json::from_str(text).map_err(|e| format!("measurements: {e}"))?,
        None => BTreeMap::new(),
    };
    records.insert(peer.to_owned(), Record::from(measurement));
    serde_json::to_string_pretty(&records)
        .map(|text| text + "\n")
        .map_err(|e| e.to_string())
}

/// Accepts connections and discards what they send, acknowledging each with one byte once the
/// sender has finished, so the sender's clock stops when the data has arrived. Runs until the
/// listener fails.
pub fn serve(listener: &TcpListener) -> io::Result<()> {
    loop {
        let (mut stream, _) = listener.accept()?;
        thread::spawn(move || {
            let mut buffer = vec![0_u8; CHUNK];
            // A failed or cut-off connection is the sender's to report: its transfer errors.
            while matches!(stream.read(&mut buffer), Ok(n) if n > 0) {}
            let _ = stream.write_all(&[1]);
        });
    }
}

/// How long sending `bytes` to a server at `target` and hearing it acknowledge took. An IPv6
/// link-local target carries its scope id, which is what pins the transfer to one cable.
pub fn transfer(target: SocketAddr, bytes: u64) -> io::Result<Duration> {
    let mut stream = TcpStream::connect(target)?;
    let chunk = vec![0_u8; CHUNK];
    let started = Instant::now();
    let mut left = bytes;
    while left > 0 {
        let n = usize::try_from(left).map_or(CHUNK, |l| l.min(CHUNK));
        stream.write_all(&chunk[..n])?;
        left -= n as u64;
    }
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut ack = [0_u8; 1];
    stream.read_exact(&mut ack)?;
    Ok(started.elapsed())
}

/// Mbit/s for `bytes` carried in `elapsed`, saturating, and never zero for a transfer that moved
/// data so a fast loopback does not read as a dead link.
pub fn mbps(bytes: u64, elapsed: Duration) -> u32 {
    let seconds = elapsed.as_secs_f64().max(1e-9);
    let rate = (bytes as f64 * 8.0 / 1e6 / seconds).round().max(1.0);
    // Saturating on purpose: a rate past `u32::MAX` Mbit/s is not a link this tool measures.
    rate.min(f64::from(u32::MAX)) as u32
}

/// Measures every member alone, one after another, then all at once, sending `bytes` over each.
/// `members` are the servers on each parallel link, in a fixed order the result keeps.
pub fn bundle(members: &[SocketAddr], bytes: u64) -> io::Result<Measurement> {
    bundle_with(members, bytes, transfer)
}

/// [`bundle`] over any `transfer`, which sends a number of bytes to a member and says how long it
/// took.
fn bundle_with(
    members: &[SocketAddr],
    bytes: u64,
    transfer: impl Fn(SocketAddr, u64) -> io::Result<Duration> + Sync,
) -> io::Result<Measurement> {
    let mut alone = Vec::new();
    for &member in members {
        alone.push(mbps(bytes, transfer(member, bytes)?));
    }
    let barrier = Barrier::new(members.len());
    let slowest = thread::scope(|scope| {
        let handles: Vec<_> = members
            .iter()
            .map(|&member| {
                let (barrier, transfer) = (&barrier, &transfer);
                scope.spawn(move || {
                    barrier.wait();
                    transfer(member, bytes)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| io::Error::other("a measurement thread panicked"))?
            })
            .try_fold(Duration::ZERO, |slowest, result| {
                Ok::<_, io::Error>(slowest.max(result?))
            })
    })?;
    let total = bytes * members.len() as u64;
    Ok(Measurement {
        alone,
        together: mbps(total, slowest),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::bundle::{Decision, decide};
    use std::sync::{Condvar, Mutex};

    fn server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || serve(&listener));
        address
    }

    #[test]
    fn a_bundle_measures_each_member_alone_and_all_together() {
        let members = [server(), server()];
        let measurement = bundle(&members, 256 * 1024).unwrap();
        assert_eq!(
            measurement.alone.len(),
            2,
            "one figure per member, in order"
        );
        assert!(measurement.alone.iter().all(|&m| m > 0));
        assert!(measurement.together > 0);
    }

    /// Transfers that take scripted times: each member's first is the one alone, its second the one
    /// beside the others.
    struct Scripted {
        times: BTreeMap<SocketAddr, [Duration; 2]>,
        state: Mutex<Calls>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct Calls {
        made: BTreeMap<SocketAddr, usize>,
        together: usize,
    }

    impl Scripted {
        /// Fails when a member that should run beside the others never sees them all under way.
        fn transfer(&self, member: SocketAddr, bytes: u64) -> io::Result<Duration> {
            assert_eq!(bytes, 125_000_000, "every transfer sends the same amount");
            let mut state = self.state.lock().unwrap();
            let made = state.made.entry(member).or_default();
            let call = *made;
            *made += 1;
            if call == 0 {
                assert_eq!(state.together, 0, "a member alone shares nothing");
            } else {
                state.together += 1;
                self.changed.notify_all();
                let everyone = self.times.len();
                let (_state, waited) = self
                    .changed
                    .wait_timeout_while(state, Duration::from_secs(10), |s| s.together < everyone)
                    .unwrap();
                if waited.timed_out() {
                    return Err(io::Error::other("the members ran one after another"));
                }
            }
            Ok(self.times[&member][call])
        }
    }

    #[test]
    fn the_total_is_what_every_member_carried_over_the_time_the_slowest_took() {
        let fast = SocketAddr::from(([192, 0, 2, 1], 1));
        let slow = SocketAddr::from(([192, 0, 2, 2], 2));
        let millis = Duration::from_millis;
        let script = Scripted {
            times: BTreeMap::from([
                (fast, [millis(1000), millis(1250)]),
                (slow, [millis(2000), millis(2500)]),
            ]),
            state: Mutex::default(),
            changed: Condvar::new(),
        };
        // 125 MB is 1000 Mbit, so the pair carried 2000 Mbit in the slower member's 2.5 seconds.
        let measured = bundle_with(&[fast, slow], 125_000_000, |member, bytes| {
            script.transfer(member, bytes)
        })
        .unwrap();
        assert_eq!(
            measured,
            Measurement {
                alone: vec![1000, 500],
                together: 800,
            }
        );
    }

    #[test]
    fn a_member_nobody_serves_fails_the_measurement_instead_of_reading_as_zero() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = dead.local_addr().unwrap();
        drop(dead);
        assert!(bundle(&[address], 1024).is_err());
    }

    #[test]
    fn the_rate_is_bits_over_seconds() {
        assert_eq!(mbps(125_000, Duration::from_secs(1)), 1);
        assert_eq!(mbps(125_000_000, Duration::from_secs(1)), 1000);
        assert_eq!(mbps(1_000_000_000_000, Duration::from_nanos(1)), u32::MAX);
        assert_eq!(
            mbps(1, Duration::from_secs(3600)),
            1,
            "a slow transfer is not a dead link"
        );
    }

    #[test]
    fn a_recorded_measurement_is_read_back_and_other_peers_are_kept() {
        let first = Measurement {
            alone: vec![9_400, 9_400],
            together: 18_000,
        };
        let second = Measurement {
            alone: vec![9_400, 9_400],
            together: 9_500,
        };
        let text = record(None, "B", &first).unwrap();
        let text = record(Some(&text), "C", &second).unwrap();
        let read = parse(&text).unwrap();
        assert_eq!(read["B"], first);
        assert_eq!(read["C"], second);
        assert_eq!(decide(&read["B"]), Decision::Spread);
        assert_eq!(decide(&read["C"]), Decision::Single);
    }

    #[test]
    fn a_malformed_file_is_refused_not_read_as_no_measurements() {
        assert!(parse("{\"B\": {\"alone\": [1]}}").is_err());
        assert!(
            record(
                Some("[]"),
                "B",
                &Measurement {
                    alone: vec![],
                    together: 0
                }
            )
            .is_err()
        );
    }
}
