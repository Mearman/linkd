//! The loop that moves frames between a transport and a [`Daemon`], and calls its tick on a clock.
//!
//! The transport and the clock are traits, so the loop is tested with an in-memory network and a
//! manual clock. The real UDP transport is the one platform-specific piece and lives outside.

use crate::Send;
use crate::daemon::{Daemon, Prober};
use link_core::reconcile::Backend;

/// Frames in and out of the host's network interfaces.
pub trait Transport {
    fn send(&mut self, interface: &str, bytes: &[u8]);
    /// The next received frame and the interface it arrived on, without blocking.
    fn recv(&mut self) -> Option<(String, Vec<u8>)>;

    /// Makes the transport serve exactly `interfaces`, and returns why any could not be served. An
    /// in-memory transport serves whatever it is given.
    fn sync(&mut self, _interfaces: &[String]) -> Vec<String> {
        Vec::new()
    }
}

/// A monotonic millisecond clock.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

pub struct Runtime<B: Backend, P: Prober, T: Transport, C: Clock> {
    daemon: Daemon<B, P>,
    transport: T,
    clock: C,
    interval_ms: u64,
    next_tick_ms: u64,
    transport_failures: Vec<String>,
}

impl<B: Backend, P: Prober, T: Transport, C: Clock> Runtime<B, P, T, C> {
    /// A runtime that ticks every `interval_ms` and first ticks immediately.
    pub fn new(daemon: Daemon<B, P>, transport: T, clock: C, interval_ms: u64) -> Self {
        let next_tick_ms = clock.now_ms();
        Self {
            daemon,
            transport,
            clock,
            interval_ms,
            next_tick_ms,
            transport_failures: Vec::new(),
        }
    }

    /// Why the transport could not serve an interface the daemon wants, as of the last tick.
    pub fn transport_failures(&self) -> &[String] {
        &self.transport_failures
    }

    /// The daemon's status with the transport's failures filled in.
    pub fn status(&self) -> link_status::Status {
        self.daemon.status(&self.transport_failures)
    }

    pub fn daemon(&self) -> &Daemon<B, P> {
        &self.daemon
    }

    fn flush(&mut self, sends: Vec<Send>) {
        for s in sends {
            self.transport.send(&s.interface, &s.bytes);
        }
    }

    /// Handles every waiting frame, then ticks if the interval has passed. A cable can be
    /// unplugged between a tick's read of the host and a change to it, so a tick that fails does
    /// not end the loop: what it had to send is sent, [`Daemon::round_failure`] says why it
    /// failed, and the next one starts from a fresh read.
    pub fn step(&mut self) {
        while let Some((interface, bytes)) = self.transport.recv() {
            let out = self.daemon.receive(&interface, &bytes);
            self.flush(out);
        }
        let now = self.clock.now_ms();
        if now >= self.next_tick_ms {
            self.next_tick_ms = now + self.interval_ms;
            let out = match self.daemon.tick() {
                Ok(sends) => sends,
                Err(failed) => failed.sends,
            };
            self.transport_failures = self.transport.sync(self.daemon.node().interfaces());
            self.flush(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Node;
    use crate::daemon::tests::{Host, Script, host, key};
    use link_core::probe::Sample;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::net::Ipv4Addr;
    use std::rc::Rc;

    type Queue = Rc<RefCell<VecDeque<(String, Vec<u8>)>>>;

    /// One end of a point-to-point cable: what this end sends arrives at the other end.
    struct Cable {
        inbox: Queue,
        peer_inbox: Queue,
        synced: Rc<RefCell<Vec<Vec<String>>>>,
        refuses: Vec<String>,
    }

    impl Transport for Cable {
        fn send(&mut self, _: &str, bytes: &[u8]) {
            self.peer_inbox
                .borrow_mut()
                .push_back(("bridge0".into(), bytes.to_vec()));
        }
        fn recv(&mut self) -> Option<(String, Vec<u8>)> {
            self.inbox.borrow_mut().pop_front()
        }
        fn sync(&mut self, interfaces: &[String]) -> Vec<String> {
            self.synced.borrow_mut().push(interfaces.to_vec());
            self.refuses.clone()
        }
    }

    #[derive(Clone)]
    struct Manual(Rc<Cell<u64>>);

    impl Clock for Manual {
        fn now_ms(&self) -> u64 {
            self.0.get()
        }
    }

    fn pair() -> (Cable, Cable) {
        let (a, b): (Queue, Queue) = Default::default();
        (
            Cable {
                inbox: a.clone(),
                peer_inbox: b.clone(),
                synced: Rc::default(),
                refuses: Vec::new(),
            },
            Cable {
                inbox: b,
                peer_inbox: a,
                synced: Rc::default(),
                refuses: Vec::new(),
            },
        )
    }

    fn runtime(
        machine: &str,
        seed: u8,
        peer: (&str, u8),
        address: Ipv4Addr,
        cable: Cable,
        clock: Manual,
    ) -> Runtime<Host, Script, Cable, Manual> {
        let node = Node::new(
            machine,
            key(seed),
            [(peer.0.to_owned(), key(peer.1).verifying_key())],
        );
        let daemon = Daemon::new(
            node,
            host(address),
            Script(vec![Sample::Reached { mbps: 10_000 }]),
        );
        Runtime::new(daemon, cable, clock, 1_000)
    }

    #[test]
    fn two_daemons_on_a_cable_find_each_other_and_agree_on_the_link() {
        let clock = Manual(Rc::new(Cell::new(0)));
        let (ca, cb) = pair();
        let mut a = runtime(
            "A",
            1,
            ("B", 2),
            Ipv4Addr::new(169, 254, 1, 1),
            ca,
            clock.clone(),
        );
        let mut b = runtime(
            "B",
            2,
            ("A", 1),
            Ipv4Addr::new(169, 254, 1, 2),
            cb,
            clock.clone(),
        );
        for _ in 0..3 {
            a.step();
            b.step();
            clock.0.set(clock.0.get() + 1_000);
        }
        assert_eq!(
            a.daemon().node().neighbours(),
            vec![("bridge0".into(), "B".into())]
        );
        assert_eq!(
            b.daemon().node().neighbours(),
            vec![("bridge0".into(), "A".into())]
        );
    }

    #[test]
    fn a_failed_tick_still_sends_what_it_had_and_the_loop_goes_on() {
        let clock = Manual(Rc::new(Cell::new(0)));
        let (ca, mut cb) = pair();
        let mut a = runtime(
            "A",
            1,
            ("B", 2),
            Ipv4Addr::new(169, 254, 1, 1),
            ca,
            clock.clone(),
        );
        a.daemon.backend_mut().vanished = Some("bridge0".into());
        let hello = link_proto::seal(
            &link_proto::Message::Hello(link_proto::Hello {
                machine: "B".into(),
                seq: 1,
                address: Some(Ipv4Addr::new(169, 254, 1, 2)),
            }),
            &key(2),
        );
        a.step();
        // Taken in between ticks, so that every frame after this one comes from the failed tick.
        cb.send("bridge0", &hello);
        clock.0.set(500);
        a.step();
        while cb.recv().is_some() {}
        clock.0.set(1_000);
        a.step();
        assert_eq!(
            a.daemon().round_failure(),
            Some("Cannot find device bridge0")
        );
        assert!(cb.recv().is_some(), "the hello of the failed tick was sent");
        a.daemon.backend_mut().vanished = None;
        clock.0.set(2_000);
        a.step();
        assert_eq!(a.daemon().round_failure(), None);
    }

    #[test]
    fn a_step_before_the_interval_handles_frames_but_does_not_tick() {
        let clock = Manual(Rc::new(Cell::new(0)));
        let (ca, _cb) = pair();
        let mut a = runtime(
            "A",
            1,
            ("B", 2),
            Ipv4Addr::new(169, 254, 1, 1),
            ca,
            clock.clone(),
        );
        a.step();
        let ticks_after_first = a.daemon().node().neighbours().len();
        clock.0.set(500);
        a.step();
        assert_eq!(a.next_tick_ms, 1_000, "no tick was taken at 500 ms");
        assert_eq!(ticks_after_first, 0);
    }

    #[test]
    fn every_tick_makes_the_transport_serve_the_interfaces_the_daemon_wants() {
        let clock = Manual(Rc::new(Cell::new(0)));
        let (mut ca, _cb) = pair();
        ca.refuses = vec!["bridge0: no interface index".into()];
        let synced = ca.synced.clone();
        let mut a = runtime(
            "A",
            1,
            ("B", 2),
            Ipv4Addr::new(169, 254, 1, 1),
            ca,
            clock.clone(),
        );
        assert!(a.transport_failures().is_empty());
        a.step();
        assert_eq!(*synced.borrow(), vec![vec!["bridge0".to_owned()]]);
        assert_eq!(a.transport_failures(), ["bridge0: no interface index"]);
        clock.0.set(500);
        a.step();
        assert_eq!(synced.borrow().len(), 1, "no tick, no sync");
    }
}
