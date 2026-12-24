//! Deciding whether to spread traffic over parallel links between one pair of machines.
//!
//! Two interfaces between the same pair do not always carry more together than one alone (two NCM
//! interfaces a Mac gives a DGX Spark carried no more together than one), so nothing is spread until
//! a measurement shows it helps. A [`Measurement`] holds what each member of a bundle carried
//! alone and what they carried at once, and [`decide`] turns it into a [`Decision`]. With no
//! measurement the decision is [`Decision::Single`].

/// The smallest gain that makes spreading worth its cost, as a percentage of the best single
/// member. The value is a choice, not derived from a measurement or a standard: spreading changes
/// the host's routing and never gives one flow more than one member, so a small gain buys little,
/// and two equal members can gain at most 100 percent.
pub const MIN_GAIN_PERCENT: u64 = 25;

/// Throughput measured over the members of one bundle, in Mbit/s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measurement {
    /// What each member carried when it was measured alone, in the order of the bundle.
    pub alone: Vec<u32>,
    /// What all the members carried together, measured at the same time.
    pub together: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// One path carries as much, or the measurement does not show a gain.
    Single,
    /// The members carry [`MIN_GAIN_PERCENT`] more together than the best one alone.
    Spread,
}

/// Spread only when the members together carried at least [`MIN_GAIN_PERCENT`] more than the best
/// member alone. A measurement of fewer than two members, or of a best member that measured
/// nothing, never spreads.
pub fn decide(measurement: &Measurement) -> Decision {
    let best = u64::from(measurement.alone.iter().copied().max().unwrap_or(0));
    if measurement.alone.len() < 2 || best == 0 {
        return Decision::Single;
    }
    let needed = best * (100 + MIN_GAIN_PERCENT);
    if u64::from(measurement.together) * 100 >= needed {
        Decision::Spread
    } else {
        Decision::Single
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(alone: &[u32], together: u32) -> Measurement {
        Measurement {
            alone: alone.to_vec(),
            together,
        }
    }

    #[test]
    fn two_members_that_add_up_are_spread() {
        assert_eq!(decide(&m(&[10_000, 10_000], 19_000)), Decision::Spread);
    }

    #[test]
    fn two_members_that_carry_no_more_together_than_one_are_not() {
        // The Mac and DGX Spark pair: two NCM interfaces carried no more together than one.
        assert_eq!(decide(&m(&[10_000, 10_000], 10_000)), Decision::Single);
        assert_eq!(decide(&m(&[10_000, 10_000], 11_000)), Decision::Single);
    }

    #[test]
    fn the_gain_is_measured_against_the_best_member_not_the_average() {
        assert_eq!(decide(&m(&[10_000, 1_000], 11_000)), Decision::Single);
    }

    #[test]
    fn the_threshold_is_exactly_the_named_gain() {
        let at = 10_000 * (100 + MIN_GAIN_PERCENT as u32) / 100;
        assert_eq!(decide(&m(&[10_000, 10_000], at)), Decision::Spread);
        assert_eq!(decide(&m(&[10_000, 10_000], at - 1)), Decision::Single);
    }

    #[test]
    fn a_degenerate_measurement_never_spreads() {
        assert_eq!(decide(&m(&[], 0)), Decision::Single);
        assert_eq!(decide(&m(&[10_000], 20_000)), Decision::Single);
        assert_eq!(decide(&m(&[0, 0], 5_000)), Decision::Single);
    }
}
