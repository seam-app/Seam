//! "Input from other computers": how the pointer and the wheel of another computer's mouse or
//! touchpad feel on this one.
//!
//! A [`Feel`] belongs to the computer that is controlled and is applied there, between what
//! arrives from another computer and the operating system. It is never sent.
//!
//! **Why that is exact.** The computer that has the cursor decides every crossing from its real
//! cursor, so nobody else keeps a position that a multiplier could pull away from it. What
//! travels between computers stays in *hand units*, the travel as the device's own computer
//! measured it. A computer turns hand units into screen units at the moment it moves its cursor
//! ([`Speed::to_screen`]) and turns back what the edge cut off a move before it hands that on
//! ([`Speed::to_hand`]). The next computer then applies its own speed to its own share.

use seam_proto::{PointerDevice, ScrollEvent};
use serde::{Deserialize, Deserializer, Serialize};

/// Speeds are whole percent in steps of this size.
pub const SPEED_STEP: u16 = 5;
pub const SPEED_MIN: u16 = 25;
pub const SPEED_MAX: u16 = 300;
pub const SPEED_NORMAL: u16 = 100;

/// A multiplied scroll amount is never larger than this (or than it arrived, if that was more).
const SCROLL_LIMIT: f64 = 1_000_000.0;

/// A multiplier in percent. `100` passes every amount on bit for bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Speed(u16);

impl Default for Speed {
    fn default() -> Self {
        Self::NORMAL
    }
}

impl Speed {
    pub const NORMAL: Self = Self(SPEED_NORMAL);

    /// The nearest allowed speed.
    pub fn new(percent: f64) -> Self {
        if percent.is_nan() {
            return Self::NORMAL;
        }
        let steps = (percent.clamp(f64::from(SPEED_MIN), f64::from(SPEED_MAX)) / f64::from(SPEED_STEP)).round();
        Self(steps as u16 * SPEED_STEP)
    }

    #[inline]
    pub fn percent(self) -> u16 {
        self.0
    }

    #[inline]
    pub fn is_normal(self) -> bool {
        self.0 == SPEED_NORMAL
    }

    /// Hand units to screen units.
    #[inline]
    pub fn to_screen(self, hand: f64) -> f64 {
        if self.is_normal() {
            return hand;
        }
        // Multiply first: whole units times whole percent is exact.
        let screen = hand * f64::from(self.0) / 100.0;
        if screen.is_finite() { screen } else { hand }
    }

    /// Screen units back to hand units, for travel that this computer did not use itself.
    #[inline]
    pub fn to_hand(self, screen: f64) -> f64 {
        if self.is_normal() {
            return screen;
        }
        let hand = screen * 100.0 / f64::from(self.0);
        if hand.is_finite() { hand } else { screen }
    }
}

/// This computer's settings for input that arrives from another computer. The default changes
/// nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Feel {
    /// Pointer speed in percent.
    pub pointer_speed: Speed,
    /// Scroll speed in percent: wheel, touchpad and the momentum after it.
    pub scroll_speed: Speed,
    /// Turn the mouse wheel's direction round, up and down as well as left and right.
    pub reverse_wheel: bool,
    /// The same for a touchpad. Apart from the wheel because the systems differ here: a Mac
    /// moves the content with the fingers for both, Windows only for a touchpad.
    pub reverse_touchpad: bool,
}

impl Feel {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether this computer makes amounts smaller than the ones that arrive. Remainders below
    /// one unit are then ordinary and must be kept.
    pub fn scales(&self) -> bool {
        !self.pointer_speed.is_normal() || !self.scroll_speed.is_normal()
    }

    /// The event to inject for `ev`. Phases and momentum are not touched, so a gesture keeps its
    /// beginning and its end.
    pub fn scroll(&self, ev: ScrollEvent) -> ScrollEvent {
        let touchpad = match ev.device {
            PointerDevice::Trackpad => true,
            PointerDevice::Mouse => false,
            PointerDevice::Unknown => ev.precise,
        };
        let reverse = if touchpad { self.reverse_touchpad } else { self.reverse_wheel };
        if !reverse && self.scroll_speed.is_normal() {
            return ev;
        }
        let amount = |v: f32| {
            if v == 0.0 || !v.is_finite() {
                return v;
            }
            let arrived = f64::from(v);
            let limit = arrived.abs().max(SCROLL_LIMIT);
            let scaled = self.scroll_speed.to_screen(arrived).clamp(-limit, limit);
            (if reverse { -scaled } else { scaled }) as f32
        };
        ScrollEvent { dx: amount(ev.dx), dy: amount(ev.dy), ..ev }
    }

    /// All four settings in one word, so that they are read together.
    pub fn pack(self) -> u64 {
        u64::from(self.pointer_speed.0)
            | u64::from(self.scroll_speed.0) << 16
            | u64::from(self.reverse_wheel) << 32
            | u64::from(self.reverse_touchpad) << 33
    }

    pub fn unpack(word: u64) -> Self {
        Self {
            pointer_speed: Speed(word as u16),
            scroll_speed: Speed((word >> 16) as u16),
            reverse_wheel: word >> 32 & 1 == 1,
            reverse_touchpad: word >> 33 & 1 == 1,
        }
    }
}

/// Saved settings are never a reason not to start: a missing or unusable value is its default,
/// a number out of range the nearest allowed one.
impl<'de> Deserialize<'de> for Speed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            Percent(f64),
            Other(serde::de::IgnoredAny),
        }
        Ok(match Saved::deserialize(deserializer)? {
            Saved::Percent(percent) => Self::new(percent),
            Saved::Other(_) => Self::NORMAL,
        })
    }
}

fn flag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Flag(bool),
        Other(serde::de::IgnoredAny),
    }
    Ok(matches!(Saved::deserialize(deserializer)?, Saved::Flag(true)))
}

impl<'de> Deserialize<'de> for Feel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Fields {
            #[serde(default)]
            pointer_speed: Speed,
            #[serde(default)]
            scroll_speed: Speed,
            #[serde(default, deserialize_with = "flag")]
            reverse_wheel: bool,
            #[serde(default, deserialize_with = "flag")]
            reverse_touchpad: bool,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            // First, because a list would otherwise be read as the fields in their order.
            #[allow(dead_code)]
            List(Vec<serde::de::IgnoredAny>),
            Fields(Fields),
            Other(serde::de::IgnoredAny),
        }
        Ok(match Saved::deserialize(deserializer)? {
            Saved::Fields(f) => Self {
                pointer_speed: f.pointer_speed,
                scroll_speed: f.scroll_speed,
                reverse_wheel: f.reverse_wheel,
                reverse_touchpad: f.reverse_touchpad,
            },
            Saved::List(_) | Saved::Other(_) => Self::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{blocked_remainder, Edge};
    use seam_proto::{MomentumPhase, ScrollPhase};

    fn speeds() -> impl Iterator<Item = Speed> {
        (SPEED_MIN..=SPEED_MAX).step_by(usize::from(SPEED_STEP)).map(|p| Speed::new(f64::from(p)))
    }

    /// SplitMix64: the same numbers for the same seed, everywhere.
    struct Dice(u64);
    impl Dice {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn within(&mut self, from: i64, to: i64) -> i64 {
            from + self.below((to - from + 1) as u64) as i64
        }
    }

    fn wheel(dx: f32, dy: f32) -> ScrollEvent {
        ScrollEvent { dx, dy, device: PointerDevice::Mouse, ..ScrollEvent::default() }
    }

    #[test]
    fn the_default_passes_every_amount_on_bit_for_bit() {
        let feel = Feel::default();
        for v in [0.0, -0.0, 1.0, -0.1, 1e-300, 1e300, f64::MAX, f64::INFINITY, f64::NAN] {
            assert_eq!(feel.pointer_speed.to_screen(v).to_bits(), v.to_bits());
            assert_eq!(feel.pointer_speed.to_hand(v).to_bits(), v.to_bits());
        }
        for v in [0.0f32, -0.0, 120.0, -0.3, f32::MAX, f32::INFINITY, f32::NAN] {
            let out = feel.scroll(wheel(v, -v));
            assert_eq!((out.dx.to_bits(), out.dy.to_bits()), (v.to_bits(), (-v).to_bits()));
        }
        assert!(feel.is_default() && !feel.scales());
    }

    #[test]
    fn speeds_are_clamped_and_rounded_to_a_step() {
        for (asked, got) in [
            (100.0, 100), (0.0, 25), (-5.0, 25), (24.9, 25), (27.4, 25), (27.6, 30), (112.6, 115),
            (300.0, 300), (1e9, 300), (f64::INFINITY, 300), (f64::NEG_INFINITY, 25), (f64::NAN, 100),
        ] {
            assert_eq!(Speed::new(asked).percent(), got, "{asked}");
        }
        for speed in speeds() {
            assert_eq!(Speed::new(f64::from(speed.percent())), speed);
        }
    }

    #[test]
    fn saved_settings_that_are_missing_bad_or_out_of_range_load() {
        let load = |json: &str| serde_json::from_str::<Feel>(json).unwrap_or_else(|e| panic!("{json}: {e}"));
        for json in [
            "{}", "null", "7", "\"fast\"", "[]", "[1,2]", "true",
            r#"{"pointerSpeed":null,"scrollSpeed":"2","reverseWheel":1,"reverseTouchpad":"yes"}"#,
            r#"{"pointerSpeed":{},"scrollSpeed":[],"reverseWheel":null,"reverseTouchpad":{}}"#,
            r#"{"somethingNewer":3}"#,
        ] {
            assert_eq!(load(json), Feel::default(), "{json}");
        }
        let odd = load(r#"{"pointerSpeed":-3,"scrollSpeed":1e30,"reverseWheel":true,"reverseTouchpad":0}"#);
        assert_eq!(
            odd,
            Feel { pointer_speed: Speed::new(25.0), scroll_speed: Speed::new(300.0), reverse_wheel: true, reverse_touchpad: false }
        );
        assert_eq!(load(r#"{"pointerSpeed":18446744073709551615}"#).pointer_speed.percent(), SPEED_MAX);
        assert_eq!(load(r#"{"pointerSpeed":122.4}"#).pointer_speed.percent(), 120);
    }

    #[test]
    fn settings_survive_saving_and_packing() {
        for pointer_speed in speeds() {
            for scroll_speed in speeds() {
                for flags in 0..4 {
                    let feel = Feel { pointer_speed, scroll_speed, reverse_wheel: flags & 1 == 1, reverse_touchpad: flags & 2 == 2 };
                    assert_eq!(Feel::unpack(feel.pack()), feel);
                    assert_eq!(serde_json::from_str::<Feel>(&serde_json::to_string(&feel).unwrap()).unwrap(), feel);
                }
            }
        }
    }

    #[test]
    fn whole_units_add_up_exactly_at_every_speed() {
        for speed in speeds() {
            // One unit at a time, as a slow hand reports them, against all of them at once.
            let mut at = 0.0f64;
            for _ in 0..10_000 {
                at += speed.to_screen(1.0);
            }
            let whole = 100.0 * f64::from(speed.percent());
            assert!((at - whole).abs() < 1e-8, "{speed:?}: {at} for {whole}");
            assert_eq!(speed.to_screen(10_000.0), whole);
            // A notch is a whole number of wheel units at every speed.
            assert_eq!(speed.to_screen(120.0).fract(), 0.0);
        }
    }

    /// Random hands on a random row of screens, each with its own speed. Every move goes through
    /// the code a real crossing uses: the share of this screen is applied, what the border cut
    /// off is handed on in hand units. The end position must be the one the sum of the hand's
    /// travel gives on paper, and the hand going back by the same sum must end where it began.
    #[test]
    fn crossings_between_screens_of_different_speeds_lose_and_invent_nothing() {
        const W: f64 = 1440.0;
        for seed in 0..4_000u64 {
            let mut dice = Dice(seed);
            let speed: Vec<Speed> = (0..4).map(|_| Speed::new(dice.within(20, 310) as f64)).collect();
            // A whole pixel in the middle of the first screen, in hand units from its left edge.
            let start = 700.0;
            let (mut host, mut x) = (0usize, start);
            let mut hand = speed[0].to_hand(start);
            let ends: Vec<f64> = speed
                .iter()
                .scan(0.0, |sum, s| {
                    *sum += s.to_hand(W - 1.0);
                    Some(*sum)
                })
                .collect();
            let reports = dice.within(1, 400);
            for _ in 0..reports {
                // Slow, ordinary and flung reports, some with fractions of a unit.
                let size = match dice.below(3) { 0 => 2, 1 => 60, _ => 3_000 };
                let mut dx = dice.within(-size * 8, size * 8) as f64 / 8.0;
                // Stay off the outer walls: what a wall takes is no travel.
                if hand + dx < 1.0 || hand + dx > ends[3] - 1.0 {
                    dx = -dx;
                }
                if hand + dx < 1.0 || hand + dx > ends[3] - 1.0 {
                    continue;
                }
                hand += dx;
                let mut rest = dx;
                while rest != 0.0 {
                    let wanted = speed[host].to_screen(rest);
                    let to = (x + wanted).clamp(0.0, W - 1.0);
                    let edge = if wanted > 0.0 { Edge::Right } else { Edge::Left };
                    let (cut, _) = blocked_remainder((1, x, 0.0), (1, to, 0.0), wanted, 0.0, edge);
                    x = to;
                    rest = speed[host].to_hand(cut);
                    if rest.abs() < 1e-9 {
                        break;
                    }
                    if edge == Edge::Right { host += 1; x = 0.0; } else { host -= 1; x = W - 1.0; }
                }
            }
            let expected_host = ends.iter().position(|end| hand <= *end).unwrap();
            let before = if expected_host == 0 { 0.0 } else { ends[expected_host - 1] };
            let expected = speed[expected_host].to_screen(hand - before);
            let close = if host == expected_host {
                (x - expected).abs() < 1e-6
            } else {
                // Exactly on a border: the last point of one screen is the first of the next.
                host.abs_diff(expected_host) == 1 && (hand - ends[host.min(expected_host)]).abs() < 1e-6
            };
            assert!(close, "seed {seed}: ({host}, {x}) for ({expected_host}, {expected})");
        }
    }

    #[test]
    fn the_wheel_and_the_touchpad_are_turned_round_apart_and_on_both_axes() {
        let wheel_only = Feel { reverse_wheel: true, ..Feel::default() };
        let pad_only = Feel { reverse_touchpad: true, ..Feel::default() };
        let pad = ScrollEvent {
            dx: 3.0, dy: -7.5, precise: true, device: PointerDevice::Trackpad,
            phase: ScrollPhase::Changed, momentum: MomentumPhase::None,
        };
        let out = wheel_only.scroll(wheel(60.0, 120.0));
        assert_eq!((out.dx, out.dy), (-60.0, -120.0));
        assert_eq!(wheel_only.scroll(pad), pad);
        assert_eq!(pad_only.scroll(wheel(60.0, 120.0)), wheel(60.0, 120.0));
        assert_eq!(pad_only.scroll(pad), ScrollEvent { dx: -3.0, dy: 7.5, ..pad });
        // A mouse whose wheel scrolls smoothly is still a wheel; an unknown device that reports
        // pixels is a touchpad.
        let smooth = ScrollEvent { dy: 10.0, precise: true, device: PointerDevice::Mouse, ..ScrollEvent::default() };
        assert_eq!(wheel_only.scroll(smooth).dy, -10.0);
        let unknown = ScrollEvent { device: PointerDevice::Unknown, ..smooth };
        assert_eq!((wheel_only.scroll(unknown).dy, pad_only.scroll(unknown).dy), (10.0, -10.0));
    }

    #[test]
    fn a_gesture_keeps_its_phases_and_its_empty_events() {
        let feel = Feel { scroll_speed: Speed::new(50.0), reverse_touchpad: true, ..Feel::default() };
        for (phase, momentum) in [
            (ScrollPhase::MayBegin, MomentumPhase::None),
            (ScrollPhase::Ended, MomentumPhase::None),
            (ScrollPhase::None, MomentumPhase::Ended),
        ] {
            let ev = ScrollEvent { precise: true, device: PointerDevice::Trackpad, phase, momentum, ..ScrollEvent::default() };
            let out = feel.scroll(ev);
            assert_eq!(out, ev);
            assert_eq!(out.dy.to_bits(), 0.0f32.to_bits(), "no negative zero");
        }
    }

    #[test]
    fn extreme_scroll_amounts_stay_finite_and_bounded() {
        for speed in speeds() {
            let feel = Feel { scroll_speed: speed, reverse_wheel: true, ..Feel::default() };
            for v in [f32::MAX, -f32::MAX, 1e9, 999_999.0, f32::MIN_POSITIVE] {
                let out = feel.scroll(wheel(v, v)).dy;
                assert!(out.is_finite() && out.abs() <= v.abs().max(1_000_000.0), "{speed:?} {v} -> {out}");
                assert!(out.signum() == -v.signum());
            }
        }
    }
}
