//! Amounts below one unit, for a computer that multiplies the input it gets from others (see
//! [`crate::Inject::keep_remainders`]). With `keep` off every function here is the plain
//! rounding the backends always did.

/// The whole steps in `total`. With `keep`, a sum that misses a whole step only by the error of
/// adding fractions (ten times 0.3) counts as that step, so it is not one event late.
pub(crate) fn whole_steps(total: f64, keep: bool) -> f64 {
    let nearest = total.round();
    if keep && (total - nearest).abs() < 1e-3 { nearest } else { total.trunc() }
}

/// Whole deltas for the movement fields of a mouse event, which take no fractions.
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct MoveDeltas {
    keep: bool,
    rest: (f64, f64),
}

#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
impl MoveDeltas {
    pub(crate) fn set_keep(&mut self, keep: bool) {
        *self = Self { keep, rest: (0.0, 0.0) };
    }

    pub(crate) fn step(&mut self, dx: f64, dy: f64) -> (i64, i64) {
        let axis = |delta: f64, rest: &mut f64| {
            if !delta.is_finite() {
                return 0;
            }
            if !self.keep {
                return delta.round() as i64;
            }
            let total = delta + *rest;
            let whole = total.round();
            *rest = total - whole;
            whole as i64
        };
        let mut rest = self.rest;
        let out = (axis(dx, &mut rest.0), axis(dy, &mut rest.1));
        self.rest = rest;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_rounding_unless_remainders_are_kept() {
        for total in [0.0, 0.4, 0.9999, 1.0, 2.9999999999999996, -0.9999, -1.5, 7.2] {
            assert_eq!(whole_steps(total, false), f64::trunc(total));
        }
        assert_eq!(whole_steps(2.9999999999999996, true), 3.0);
        assert_eq!(whole_steps(-2.9999999999999996, true), -3.0);
        assert_eq!(whole_steps(2.9, true), 2.0);

        let mut plain = MoveDeltas::default();
        for d in [0.25, 0.5, 1.4, -0.6, 300.0, f64::NAN, f64::INFINITY] {
            let expected = if d.is_finite() { d.round() as i64 } else { 0 };
            assert_eq!(plain.step(d, -d), (expected, if d.is_finite() { (-d).round() as i64 } else { 0 }));
        }
    }

    #[test]
    fn a_slow_hand_adds_up_in_the_movement_fields() {
        let mut kept = MoveDeltas::default();
        kept.set_keep(true);
        let sum = (0..1000).map(|_| kept.step(0.25, -0.35)).fold((0, 0), |a, d| (a.0 + d.0, a.1 + d.1));
        assert_eq!(sum, (250, -350));
    }
}
