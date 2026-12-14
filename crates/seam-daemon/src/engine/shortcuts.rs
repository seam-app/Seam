//! Shortcut translation on the computer that is being controlled.
//!
//! Keys that arrive from another computer pass through one [`Translator`] per computer before
//! they reach the operating system, when `Options::shortcut_translation` is on here and the
//! other computer is of the other kind (a Mac's keyboard on a PC or a PC's on a Mac). Nothing
//! leaves this computer because of it: no message and no shared option.
//!
//! Everything here runs on the `seam-inject` thread. With the option off and no translator
//! alive, [`ShortcutLayer::in_use`] is two atomic loads and the key path is the old one.
//!
//! A translator holds other keys down than the ones that arrived, so every release of a remote
//! key must pass through [`translate_releases`], also the ones Seam makes up when the cursor
//! leaves or a link ends. Turning the option off does not drop a translator that still holds
//! keys: it lives until they are up.

use seam_core::shortcuts::{Action, Convention, Emit, Translator};
use seam_proto::keymap::is_modifier;
use seam_proto::ModifierLayout;

use super::*;

#[derive(Default)]
pub(super) struct ShortcutLayer {
    enabled: AtomicBool,
    /// At least one translator exists.
    live: AtomicBool,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    peers: HashMap<HostId, Translator>,
    /// Computers of this computer's own kind: their keys pass as they are.
    plain: Vec<HostId>,
    buf: Vec<Emit>,
}

impl ShortcutLayer {
    pub(super) fn new(enabled: bool) -> Self {
        Self { enabled: AtomicBool::new(enabled), ..Self::default() }
    }

    /// Returns whether the value changed.
    pub(super) fn set_enabled(&self, enabled: bool) -> bool {
        self.enabled.swap(enabled, Ordering::AcqRel) != enabled
    }

    #[inline]
    pub(super) fn in_use(&self) -> bool {
        self.enabled.load(Ordering::Relaxed) || self.live.load(Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A click or the wheel on behalf of `from`: a modifier held for it was not a tap.
    pub(super) fn pointer_used(&self, from: HostId) {
        if self.live.load(Ordering::Relaxed) {
            if let Some(translator) = self.lock().peers.get_mut(&from) {
                translator.pointer_used();
            }
        }
    }
}

fn inject_emits(shared: &SharedEngine, emits: &[Emit]) {
    for emit in emits {
        match *emit {
            Emit::Down(usage) => timed_inject(&shared.inject_latency, "key", || shared.inject.key(usage, true)),
            Emit::Up(usage) => timed_inject(&shared.inject_latency, "key", || shared.inject.key(usage, false)),
            Emit::Repeat(usage) => {
                timed_inject(&shared.inject_latency, "key_repeat", || shared.inject.key_repeat(usage));
            }
            Emit::Action(Action::Lock) => shared.inject.lock_screen(),
        }
    }
}

/// A key of `from` is to be injected here. Returns `false` when it is not translated and the
/// caller must inject it as it is.
///
/// `by_hand`: the user let go of the key while this computer has the cursor. Only then may a
/// release press anything (the Windows key alone opening the Mac's Spotlight).
pub(super) fn key(shared: &SharedEngine, from: HostId, usage: u16, down: bool, hops: u8, by_hand: bool) -> bool {
    let layer = &shared.shortcuts;
    let enabled = layer.enabled.load(Ordering::Relaxed);
    let mut guard = layer.lock();
    let inner = &mut *guard;
    if !inner.peers.contains_key(&from) {
        if !enabled || !down || inner.plain.contains(&from) {
            return false;
        }
        let kinds = {
            let hot = shared.hot.lock().expect("hot lock");
            hot.peer_routes.get(&from).map(|(os, _)| (Convention::from_os(*os), Convention::from_os(hot.session.local_os())))
        };
        match kinds {
            Some((theirs, ours)) if theirs.translates_to(ours) => {
                inner.peers.insert(from, Translator::new(theirs, ours));
                layer.live.store(true, Ordering::Relaxed);
            }
            Some(_) => {
                inner.plain.push(from);
                return false;
            }
            None => return false,
        }
    }
    let translator = inner.peers.get_mut(&from).expect("translator");
    if !enabled && translator.is_idle() {
        inner.peers.remove(&from);
        layer.live.store(!inner.peers.is_empty(), Ordering::Relaxed);
        return false;
    }
    inner.buf.clear();
    if !down {
        translator.key_up(usage, by_hand, &mut inner.buf);
    } else if hops > 0 {
        translator.raw_down(usage, &mut inner.buf);
    } else {
        // Only a modifier needs the Space's layout: it is what the capturing computer changed.
        let layout = if is_modifier(usage) {
            shared.hot.lock().expect("hot lock").session.modifier_layout()
        } else {
            ModifierLayout::None
        };
        translator.key_down(usage, layout, &mut inner.buf);
    }
    inject_emits(shared, &inner.buf);
    true
}

/// As [`key`] for a repeat.
pub(super) fn key_repeat(shared: &SharedEngine, from: HostId, usage: u16) -> bool {
    let mut guard = shared.shortcuts.lock();
    let inner = &mut *guard;
    let Some(translator) = inner.peers.get_mut(&from) else {
        return false;
    };
    inner.buf.clear();
    translator.key_repeat(usage, &mut inner.buf);
    inject_emits(shared, &inner.buf);
    true
}

/// Turn the releases of what `from` (or, with `None`, anyone) held here into the releases of
/// what is down on this computer for it. These are releases Seam makes up, so they press
/// nothing. With `everything`, that was all the computer held: its translator ends, and any
/// key it still had down comes up too.
pub(super) fn translate_releases(
    shared: &SharedEngine,
    from: Option<HostId>,
    releases: &[ReleaseEvent],
    everything: bool,
) -> Vec<ReleaseEvent> {
    let layer = &shared.shortcuts;
    let mut guard = layer.lock();
    let inner = &mut *guard;
    let mut out = Vec::with_capacity(releases.len() + 4);
    inner.buf.clear();
    for release in releases {
        let ReleaseEvent::KeyUp { usage } = *release else {
            out.push(*release);
            continue;
        };
        let owner = match from {
            Some(peer) => inner.peers.get_mut(&peer),
            None => inner.peers.values_mut().find(|t| t.holds_input(usage)),
        };
        match owner {
            Some(translator) => translator.key_up(usage, false, &mut inner.buf),
            None => inner.buf.push(Emit::Up(usage)),
        }
        drain_ups(&mut inner.buf, &mut out);
    }
    if everything {
        match from {
            Some(peer) => {
                if let Some(mut translator) = inner.peers.remove(&peer) {
                    translator.release_all(&mut inner.buf);
                }
                inner.plain.retain(|p| *p != peer);
            }
            None => {
                for (_, mut translator) in inner.peers.drain() {
                    translator.release_all(&mut inner.buf);
                }
                inner.plain.clear();
            }
        }
        drain_ups(&mut inner.buf, &mut out);
        layer.live.store(!inner.peers.is_empty(), Ordering::Relaxed);
    }
    out
}

fn drain_ups(buf: &mut Vec<Emit>, out: &mut Vec<ReleaseEvent>) {
    for emit in buf.drain(..) {
        match emit {
            Emit::Up(usage) => out.push(ReleaseEvent::KeyUp { usage }),
            // A release that Seam made up never presses, repeats or acts.
            Emit::Down(_) | Emit::Repeat(_) | Emit::Action(_) => {
                debug_assert!(false, "a forced release produced {emit:?}");
            }
        }
    }
}
