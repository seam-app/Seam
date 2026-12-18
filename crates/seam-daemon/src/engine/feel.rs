//! Pointer speed, scroll speed and scroll direction for input from other computers, on the
//! computer that is controlled. The arithmetic and the reason why it is exact are in
//! [`seam_core::feel`]; here is when it applies.
//!
//! It applies to what another computer's devices did, and only as the last step before the
//! operating system. Everything before that (cumulative motion, its replay, the hand-off carry
//! and echo, relaying) stays in the units of the device's own computer. With the default the
//! motion path costs one atomic load and passes the same numbers on.

use seam_core::feel::{Feel, Speed};

use super::*;

pub(super) struct FeelLayer(AtomicU64);

impl FeelLayer {
    pub(super) fn new(feel: Feel, inject: &dyn Inject) -> Self {
        if feel.scales() {
            inject.keep_remainders(true);
        }
        Self(AtomicU64::new(feel.pack()))
    }

    /// Takes effect with the next event, also in the middle of a movement or a gesture: what
    /// was already applied stays, what comes is multiplied by the new value.
    pub(super) fn set(&self, feel: Feel, inject: &dyn Inject) {
        let before = Feel::unpack(self.0.swap(feel.pack(), Ordering::AcqRel));
        if before.scales() != feel.scales() {
            inject.keep_remainders(feel.scales());
        }
    }

    #[inline]
    pub(super) fn get(&self) -> Feel {
        Feel::unpack(self.0.load(Ordering::Relaxed))
    }
}

/// The speed for motion that arrived from `from`. This computer's own device keeps its own
/// speed also when its travel comes back from the computer the cursor has just left.
#[inline]
pub(super) fn pointer_speed(shared: &SharedEngine, from: HostId) -> Speed {
    let speed = shared.feel.get().pointer_speed;
    if speed.is_normal() {
        return speed;
    }
    let now_ms = shared.monotonic_ms();
    let hot = shared.hot.lock().expect("hot lock");
    if hot.session.returns_own_travel(from, now_ms) {
        Speed::NORMAL
    } else {
        speed
    }
}
