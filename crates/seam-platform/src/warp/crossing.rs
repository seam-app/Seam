//! Observations only. Never queried for a cursor, capture or release decision.
use super::ParkWarpFilter;
use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    Mutex,
};

const COUNT: u64 = 1023;
const LATCHED: u64 = 1 << 10;
const INVALID: u64 = 1 << 11;
const CLOSED: u64 = 1 << 12;
// Three 3-bit fields. Only the first five untagged reports on each side
// of the entry callback contribute. The full pre-placement count stays separate.
const LARGE_PRE: u64 = 1 << 13;
const LARGE_POST: u64 = 1 << 16;
const POST_COUNT: u64 = 1 << 19;
const OVERLAP: u64 = 1 << 22;
const GENERATION: u64 = 1 << 23;
const ENTRY: u64 = 1 << 34;
const OUTSTANDING: u64 = 1 << 42;

// All movement posts (including ordinary relative motion) share the same tag.
// A new grab ends the old stay. Never carry an unobserved post across that
// boundary. This assumes old callbacks do not overtake the next entry post.
pub struct Placement(AtomicU64);
impl Default for Placement {
    fn default() -> Self {
        Self(AtomicU64::new(CLOSED))
    }
}
impl Placement {
    pub fn begin_grab(&self) {
        self.0.fetch_and((ENTRY - GENERATION) | CLOSED, Relaxed);
    }

    pub fn arm(&self) {
        let old = self.0.load(Relaxed);
        let generation = old.wrapping_add(GENERATION) & (ENTRY - GENERATION);
        let stale = old >= OUTSTANDING || old & CLOSED == 0;
        let new = (old & !(OUTSTANDING - 1))
            | generation
            | if stale || generation == 0 { INVALID } else { 0 };
        self.change(old, new);
    }

    fn change(&self, old: u64, new: u64) {
        if self.0.compare_exchange(old, new, Relaxed, Relaxed).is_err() {
            self.invalidate();
        }
    }

    pub fn invalidate(&self) {
        self.0.fetch_or(INVALID, Relaxed);
    }

    /// One operation immediately before the post. A second entry makes the count ambiguous.
    pub fn posting(&self, entry: bool) {
        let old = self
            .0
            .fetch_add(OUTSTANDING + if entry { ENTRY } else { 0 }, Relaxed);
        // Tagged motion shares one ordered injector. If another post wins
        // the race to be first, its callback would look just like the entry.
        if !entry && old & (CLOSED | INVALID) == 0 && (old % OUTSTANDING) / ENTRY == 0 {
            self.invalidate();
        }
    }

    pub fn hand(&self, dx: f64, dy: f64) {
        let old = self.0.load(Relaxed);
        if old & (CLOSED | INVALID) != 0 {
            return;
        }
        let (seen, limit, increment, large) = if old & LATCHED == 0 {
            (old & COUNT, 1000, 1, LARGE_PRE)
        } else {
            ((old / POST_COUNT) & 7, 5, POST_COUNT, LARGE_POST)
        };
        if seen >= limit {
            return;
        }
        let mut new = old + increment;
        if seen < 5 {
            if !dx.is_finite() || !dy.is_finite() {
                self.invalidate();
                return;
            }
            if dx * dx + dy * dy >= 600. * 600. {
                new += large;
            }
        }
        self.change(old, new);
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn own_from_tap(&self, tagged: bool) {
        // The PID check prevents feedback but cannot match a tagged post.
        // Leave its balance intact for the callback still in flight.
        if tagged {
            self.own();
        } else {
            self.invalidate();
        }
    }

    pub fn own(&self) {
        let old = self.0.fetch_sub(OUTSTANDING, Relaxed);
        if old < OUTSTANDING {
            self.0.fetch_add(OUTSTANDING, Relaxed);
            self.invalidate();
            return;
        }
        let new = old - OUTSTANDING;
        if old & (CLOSED | INVALID | LATCHED) == 0 {
            // The tag is shared. When several posts could account for this
            // callback, keep the ordered observation provisional until close.
            let result = if (old % OUTSTANDING) / ENTRY == 1 {
                LATCHED | if new >= OUTSTANDING { OVERLAP } else { 0 }
            } else {
                INVALID
            };
            self.change(new, new | result);
        }
    }

    /// [pre_place, large_pre, large_post] from one snapshot, or all unknown.
    pub fn close(&self) -> Option<[u16; 3]> {
        let old = self.0.fetch_or(CLOSED, Relaxed);
        if old & (CLOSED | INVALID | LATCHED) != LATCHED
            || (old % OUTSTANDING) / ENTRY != 1
            || (old & OVERLAP != 0 && old >= OUTSTANDING)
        {
            return None;
        }
        Some([
            (old & COUNT) as u16,
            ((old / LARGE_PRE) & 7) as u16,
            ((old / LARGE_POST) & 7) as u16,
        ])
    }
}

pub static PLACEMENT: Placement = Placement(AtomicU64::new(CLOSED));

// The release may race another return. A stale result cannot fill a new window.
static RELEASE: AtomicU64 = AtomicU64::new(0);
pub fn begin_release() -> u64 {
    let token = (RELEASE.load(Relaxed) & !3).wrapping_add(4);
    RELEASE.store(token, Relaxed);
    token
}
pub fn owed(token: u64) -> u8 {
    let value = RELEASE.load(Relaxed);
    if value & !3 == token {
        (value & 3) as u8
    } else {
        0
    }
}
pub fn note_release(filter: &Mutex<ParkWarpFilter>) {
    let token = RELEASE.load(Relaxed);
    if token & 3 != 0 {
        return;
    }
    let value = filter
        .try_lock()
        .map_or(0, |f| 1 + u64::from(f.pending_jump().is_some()));
    let _ = RELEASE.compare_exchange(token, token | value, Relaxed, Relaxed);
}

static PARK: AtomicU64 = AtomicU64::new(0);
static X: AtomicU64 = AtomicU64::new(0);
static Y: AtomicU64 = AtomicU64::new(0);
pub fn parked(point: (f64, f64), repeat: bool, attempt_ms: u64) {
    X.store(point.0.to_bits(), Relaxed);
    Y.store(point.1.to_bits(), Relaxed);
    PARK.store(
        (attempt_ms << 2) | (1 + u64::from(repeat)),
        std::sync::atomic::Ordering::Release,
    );
}
pub fn park() -> Option<(u64, u8, (f64, f64))> {
    let v = PARK.load(std::sync::atomic::Ordering::Acquire);
    (v != 0).then(|| {
        (
            crate::uptime_ms().saturating_sub(v >> 2).min(60000),
            (v & 3) as u8,
            (
                f64::from_bits(X.load(Relaxed)),
                f64::from_bits(Y.load(Relaxed)),
            ),
        )
    })
}

thread_local! {
    pub static CORRECTED: std::cell::Cell<Option<(f64,f64)>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossing_record_large_reports_are_bounded_on_each_side_of_the_callback() {
        let word = Placement::default();
        word.hand(900., 0.); // Before acceptance.
        word.arm();
        word.hand(599.99, 0.);
        word.hand(0., -600.);
        word.posting(true);
        word.hand(360., -480.); // Exactly 600, after posting but before callback.
        word.hand(-359.99, 480.);
        word.hand(1279., 0.);
        word.hand(607., 0.); // Sixth report, still counts towards pre_place.
        word.own_from_tap(true);
        word.posting(false);
        word.own_from_tap(true); // Later own movement cannot restart the window.
        for _ in 0..4 {
            word.hand(300., 0.);
        }
        word.hand(0., 607.);
        word.hand(0., 1279.);
        assert_eq!(word.close(), Some([6, 3, 1]));

        word.arm();
        for _ in 0..1200 {
            word.hand(-720., 0.);
        }
        word.posting(true);
        word.own_from_tap(true);
        for _ in 0..1200 {
            word.hand(0., 1280.);
        }
        assert_eq!(word.close(), Some([1000, 5, 5]));
        word.arm();
        word.posting(true);
        word.own_from_tap(true);
        assert_eq!(word.close(), Some([0, 0, 0]));
    }

    #[test]
    fn crossing_record_missing_entry_cannot_be_confirmed_by_an_ordinary_move() {
        let word = Placement::default();
        word.arm();
        word.hand(607., 0.);
        word.posting(true);
        word.posting(false);
        word.own_from_tap(true); // Only one callback for two posts with the same tag.
        word.hand(0., 1279.);
        assert_eq!(word.close(), None);

        word.begin_grab();
        word.arm();
        word.posting(true);
        word.own_from_tap(true);
        word.posting(false); // Posted after the latch, cannot be the observed callback.
        assert_eq!(word.close(), Some([0, 0, 0]));
    }

    #[test]
    fn crossing_record_pid_alone_cannot_confirm_a_pending_entry() {
        let word = Placement::default();
        word.arm();
        word.hand(1., 0.);
        word.posting(true);
        word.own_from_tap(false);
        // Departure closes the row before the real tagged callback.
        assert_eq!(word.close(), None);
        word.own_from_tap(true);

        word.arm();
        word.hand(1., 0.);
        word.posting(true);
        word.own_from_tap(true);
        assert_eq!(word.close(), Some([1, 0, 0]));
    }

    #[test]
    fn crossing_record_a_lost_callback_only_spoils_one_stay() {
        let word = Placement::default();
        for late in [false, true] {
            word.arm();
            word.posting(true);
            assert_eq!(word.close(), None);
            word.begin_grab();
            if late {
                word.own();
            }
            word.arm();
            word.hand(1., 0.);
            word.posting(true);
            word.own();
            assert_eq!(word.close(), Some([1, 0, 0]));
        }

        word.arm();
        word.posting(true);
        word.invalidate();
        assert_eq!(word.close(), None);
        word.begin_grab();
        word.arm();
        word.posting(true);
        word.own(); // Delayed callback overtook the new entry.
        word.hand(1., 0.);
        word.own(); // Real callback finds no balance. Withhold the count.
        assert_eq!(word.close(), None);
        word.begin_grab();
        word.posting(false);
        word.arm();
        word.posting(true);
        word.own();
        word.own();
        assert_eq!(word.close(), None);
        word.begin_grab();
        word.arm();
        word.posting(true);
        word.own();
        assert_eq!(word.close(), Some([0, 0, 0]));
    }

    #[test]
    fn crossing_record_first_entry_callback_precedes_following_motion() {
        for extra in 1..=2 {
            let word = Placement::default();
            word.arm();
            word.hand(1., 0.);
            word.posting(true);
            for _ in 0..extra {
                word.posting(false);
            }
            word.hand(1., 0.);
            word.own();
            for _ in 0..extra {
                word.hand(1., 0.);
                word.own();
            }
            assert_eq!(word.close(), Some([2, 0, 0]));
        }
        for earlier in [true, false] {
            let word = Placement::default();
            if earlier {
                word.posting(false);
            }
            word.arm();
            if !earlier {
                word.posting(false);
            }
            word.posting(true);
            word.own();
            word.own();
            assert_eq!(word.close(), None);
        }
    }

    #[test]
    fn crossing_record_never_attributes_an_uncertain_own_move() {
        for n in [0, 1, 3, 1200] {
            let word = Placement::default();
            word.hand(1., 0.);
            word.arm();
            for _ in 0..n {
                word.hand(1., 0.);
            }
            word.posting(true);
            word.own();
            word.hand(1., 0.);
            assert_eq!(word.close(), Some([n.min(1000), 0, 0]));
            assert_eq!(word.close(), None);
        }
        let word = Placement::default();
        word.posting(false);
        word.arm();
        word.own();
        word.posting(true);
        word.own();
        assert_eq!(word.close(), None);
        word.arm();
        word.posting(true);
        assert_eq!(word.close(), None);
        word.arm();
        word.posting(true);
        word.own();
        word.own();
        assert_eq!(word.close(), None);
        word.arm();
        word.posting(true);
        word.own();
        word.posting(true);
        word.own();
        assert_eq!(word.close(), None);
        word.arm();
        word.invalidate();
        word.posting(true);
        word.own();
        assert_eq!(word.close(), None);
        word.arm();
        assert_eq!(word.close(), None);
        word.arm();
        word.arm();
        word.posting(true);
        word.own();
        assert_eq!(word.close(), None);
    }
}
