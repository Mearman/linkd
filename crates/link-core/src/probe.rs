//! Turns raw link measurements into a stable up/down state and a cost.
//!
//! A [`Health`] is fed one [`Sample`] per probe. The link changes state only after several
//! consecutive samples agree, so one lost probe does not flap routes, and the cost follows the
//! measured throughput, so a faster link is preferred over a slower one.

/// The throughput, in Mbit/s, that costs 1. Faster links also cost 1; slower ones cost
/// proportionally more.
pub const REFERENCE_MBPS: u32 = 10_000;

/// The cost added to a link over a shared LAN or Wi-Fi segment, which must exceed every cabled
/// path. [`cost_for`] gives at most [`REFERENCE_MBPS`] per hop, so a cabled path stays below this
/// until it crosses roughly a hundred of the slowest hops; a LAN link is therefore used only for
/// a pair no cable reaches, and a cabled adjacency is never replaced by one.
pub const LAN_COST: u32 = 1_000_000;

/// Consecutive failed probes before an up link is declared down.
pub const FAILURES_TO_DOWN: u32 = 3;

/// Consecutive good probes before a down link is declared up.
pub const SUCCESSES_TO_UP: u32 = 2;

/// One probe result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    /// The peer answered and a short transfer measured this throughput.
    Reached { mbps: u32 },
    /// The peer did not answer within the probe's own deadline.
    Lost,
}

/// The state routing consumes for one link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Health {
    pub up: bool,
    /// Cost of crossing the link; meaningful while the link is up.
    pub cost: u32,
    streak: u32,
}

impl Health {
    /// A link that was just discovered, assumed up at the lowest cost until measured.
    pub fn discovered() -> Self {
        Self {
            up: true,
            cost: 1,
            streak: 0,
        }
    }

    /// Folds one probe result into the state.
    pub fn record(&mut self, sample: Sample) {
        match sample {
            Sample::Reached { mbps } => {
                self.cost = cost_for(mbps);
                if self.up {
                    self.streak = 0;
                } else {
                    self.streak += 1;
                    if self.streak >= SUCCESSES_TO_UP {
                        self.up = true;
                        self.streak = 0;
                    }
                }
            }
            Sample::Lost => {
                if self.up {
                    self.streak += 1;
                    if self.streak >= FAILURES_TO_DOWN {
                        self.up = false;
                        self.streak = 0;
                    }
                } else {
                    self.streak = 0;
                }
            }
        }
    }
}

/// The cost of a link that measured `mbps`: the reference throughput divided by it, rounded up,
/// and never below 1. A measurement of zero is treated as the slowest representable link.
pub fn cost_for(mbps: u32) -> u32 {
    REFERENCE_MBPS.div_ceil(mbps.max(1)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_follows_measured_throughput() {
        assert_eq!(
            cost_for(34_500),
            1,
            "faster than the reference still costs 1"
        );
        assert_eq!(cost_for(10_000), 1);
        assert_eq!(cost_for(6_000), 2);
        assert_eq!(cost_for(229), 44, "a USB 2 link costs far more");
        assert_eq!(cost_for(0), REFERENCE_MBPS);
    }

    #[test]
    fn faster_links_always_cost_no_more_than_slower_ones() {
        let mut previous = u32::MAX;
        for mbps in [1, 100, 229, 1_000, 6_000, 10_000, 34_500] {
            let cost = cost_for(mbps);
            assert!(cost <= previous);
            previous = cost;
        }
    }

    #[test]
    fn one_lost_probe_does_not_take_a_link_down() {
        let mut h = Health::discovered();
        h.record(Sample::Lost);
        h.record(Sample::Reached { mbps: 6_000 });
        h.record(Sample::Lost);
        h.record(Sample::Lost);
        assert!(h.up, "failures must be consecutive");
        assert_eq!(h.cost, 2);
    }

    #[test]
    fn consecutive_losses_take_it_down_and_consecutive_successes_bring_it_back() {
        let mut h = Health::discovered();
        for _ in 0..FAILURES_TO_DOWN {
            h.record(Sample::Lost);
        }
        assert!(!h.up);
        h.record(Sample::Reached { mbps: 10_000 });
        assert!(!h.up, "one good probe is not enough");
        h.record(Sample::Lost);
        h.record(Sample::Reached { mbps: 10_000 });
        assert!(!h.up, "a loss resets the streak");
        h.record(Sample::Reached { mbps: 10_000 });
        assert!(h.up);
    }
}
