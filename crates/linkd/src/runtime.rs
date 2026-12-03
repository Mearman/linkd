//! The loop that moves frames between a transport and a [`Daemon`], and calls its tick on a clock.
//!
//! The transport and the clock are traits, so the loop is tested with an in-memory network and a
//! manual clock. The real UDP transport is the one platform-specific piece and lives outside.

use crate::Send;
use crate::daemon::{Daemon, Prober};
use link_core::reconcile::{Backend, BackendError};

/// Frames in and out of the host's network interfaces.
pub trait Transport {
    fn send(&mut self, interface: &str, bytes: &[u8]);
    /// The next received frame and the interface it arrived on, without blocking.
    fn recv(&mut self) -> Option<(String, Vec<u8>)>;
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
        }
    }

    pub fn daemon(&self) -> &Daemon<B, P> {
        &self.daemon
    }

    fn flush(&mut self, sends: Vec<Send>) {
        for s in sends {
            self.transport.send(&s.interface, &s.bytes);
        }
    }

    /// Handles every waiting frame, then ticks if the interval has passed. Fails at the first
    /// backend error from a tick.
    pub fn step(&mut self) -> Result<(), BackendError> {
        while let Some((interface, bytes)) = self.transport.recv() {
            let out = self.daemon.receive(&interface, &bytes);
            self.flush(out);
        }
        let now = self.clock.now_ms();
        if now >= self.next_tick_ms {
            self.next_tick_ms = now + self.interval_ms;
            let out = self.daemon.tick()?;
            self.flush(out);
        }
        Ok(())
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
            },
            Cable {
                inbox: b,
                peer_inbox: a,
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
            a.step().unwrap();
            b.step().unwrap();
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
        a.step().unwrap();
        let ticks_after_first = a.daemon().node().neighbours().len();
        clock.0.set(500);
        a.step().unwrap();
        assert_eq!(a.next_tick_ms, 1_000, "no tick was taken at 500 ms");
        assert_eq!(ticks_after_first, 0);
    }
}
