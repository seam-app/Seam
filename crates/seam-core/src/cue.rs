//! Focus cue: what a computer shows on its own screen when the cursor arrives on it, and the few
//! words it shows when one of Seam's keys could not do what it was asked.
//!
//! Everything that can be decided without an operating system is here: which edge the cursor came
//! through, where the cue stands on a monitor of any scale, how its light rises and fades
//! ([`CueStage`]), and the picture itself, pixel by pixel ([`CuePicture`], in [`paint`]). A
//! platform only puts the finished pixels on the screen. Nothing here knows the time: the caller
//! passes it in.

use std::time::Duration;

use seam_proto::{DisplayInfo, HostId, Layout};

use crate::layout::{resolve_exit_with_deadzone, Edge, Point};

mod paint;
pub use paint::{CuePicture, TextMask};

/// How long an arrival cue lives, from the first light to nothing.
pub const ARRIVAL_LIFE: Duration = Duration::from_millis(720);
/// How long a short message stays readable.
pub const NOTICE_LIFE: Duration = Duration::from_millis(1900);
/// When the cursor leaves during its cue, the rest of the light goes away in this time.
pub const LEAVE_FADE: Duration = Duration::from_millis(120);

const ARRIVAL_RISE: f32 = 90.0;
const ARRIVAL_HOLD: f32 = 200.0;
const ARRIVAL_SPREAD: f32 = 520.0;
/// How wide the light is when it starts to spread.
const SPREAD_FROM: f32 = 0.62;
const NOTICE_RISE: f32 = 120.0;
const NOTICE_FADE: f32 = 320.0;

/// Longest computer name shown in a message, in characters.
const MAX_NAME: usize = 28;

/// Where on a display the cursor arrived, in that display's logical units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CuePlace {
    /// Through this edge, at this distance along it (from the top or the left).
    Edge { edge: Edge, at: f64 },
    /// Without travel: after a jump, or when the cursor came home by itself.
    Point { x: f64, y: f64 },
}

/// The small drawing in front of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CueIcon {
    Refused,
    Pinned,
    Free,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CueEvent {
    /// The option was turned on or off. Off ends what is shown at once.
    Enabled(bool),
    /// This computer's displays, at the start and after every change. A cue on a display that is
    /// gone or different ends at once.
    Screens(Vec<DisplayInfo>),
    Arrived { display_id: u32, place: CuePlace },
    /// The cursor went to another computer.
    Left,
    /// `display_id`: where the cursor is, if it is here. Otherwise the main display is used.
    Notice { icon: CueIcon, text: String, display_id: Option<u32> },
    /// The screen is locked or asleep, or Seam stops.
    Clear,
}

/// What a live cue shows.
#[derive(Debug, Clone, PartialEq)]
pub enum CueSubject {
    Arrival(CuePlace),
    Notice { icon: CueIcon, text: String },
}

/// How a cue looks at one moment. `spread` scales the light about the place of arrival.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CueLight {
    pub opacity: f32,
    pub spread: f32,
}

const DARK: CueLight = CueLight { opacity: 0.0, spread: SPREAD_FROM };

/// The cue that is on the screen now.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveCue {
    /// Different for every cue, so the drawing side knows when to start a new one.
    pub id: u64,
    pub screen: DisplayInfo,
    pub subject: CueSubject,
    begun: Duration,
    /// The light a cue at the same spot had when this one replaced it, so that it does not blink.
    from: CueLight,
    leaving: Option<(Duration, CueLight)>,
}

impl LiveCue {
    fn life(&self) -> Duration {
        match self.subject {
            CueSubject::Arrival(_) => ARRIVAL_LIFE,
            CueSubject::Notice { .. } => NOTICE_LIFE,
        }
    }

    /// The light `now`, or `None` once the cue is over.
    fn light(&self, now: Duration) -> Option<CueLight> {
        if let Some((at, light)) = self.leaving {
            let gone = now.saturating_sub(at);
            if gone >= LEAVE_FADE {
                return None;
            }
            let left = 1.0 - gone.as_secs_f32() / LEAVE_FADE.as_secs_f32();
            return Some(CueLight { opacity: light.opacity * left, ..light });
        }
        let age = now.saturating_sub(self.begun);
        if age >= self.life() {
            return None;
        }
        Some(self.light_at_age(age))
    }

    fn light_at_age(&self, age: Duration) -> CueLight {
        let t = age.as_secs_f32() * 1000.0;
        let life = self.life().as_secs_f32() * 1000.0;
        let (rise, fade_from, spread) = match self.subject {
            CueSubject::Arrival(_) => {
                let k = ease_out(t / ARRIVAL_SPREAD);
                (ARRIVAL_RISE, ARRIVAL_HOLD, self.from.spread + (1.0 - self.from.spread) * k)
            }
            CueSubject::Notice { .. } => (NOTICE_RISE, life - NOTICE_FADE, 1.0),
        };
        let risen = self.from.opacity + (1.0 - self.from.opacity) * smooth(t / rise);
        let faded = 1.0 - smooth((t - fade_from) / (life - fade_from));
        CueLight { opacity: (risen * faded).clamp(0.0, 1.0), spread }
    }
}

fn smooth(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn ease_out(t: f32) -> f32 {
    let left = 1.0 - t.clamp(0.0, 1.0);
    1.0 - left * left * left
}

/// Holds the one cue of this computer. At most one is live; a new one takes the place of the old.
#[derive(Debug, Default)]
pub struct CueStage {
    enabled: bool,
    screens: Vec<DisplayInfo>,
    live: Option<LiveCue>,
    last_id: u64,
}

impl CueStage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn live(&self) -> Option<&LiveCue> {
        self.live.as_ref()
    }

    pub fn screens(&self) -> &[DisplayInfo] {
        &self.screens
    }

    /// End the live cue now, for example because it could not be drawn.
    pub fn drop_live(&mut self) {
        self.live = None;
    }

    pub fn handle(&mut self, event: CueEvent, now: Duration) {
        match event {
            CueEvent::Enabled(on) => {
                self.enabled = on;
                if !on {
                    self.live = None;
                }
            }
            CueEvent::Screens(screens) => {
                if self.live.as_ref().is_some_and(|live| !screens.contains(&live.screen)) {
                    self.live = None;
                }
                self.screens = screens;
            }
            CueEvent::Clear => self.live = None,
            CueEvent::Left => {
                let light = self.light(now);
                if let (Some(live), Some(light)) = (self.live.as_mut(), light) {
                    // A message belongs to the keyboard, not to the cursor: it stays.
                    if matches!(live.subject, CueSubject::Arrival(_)) && live.leaving.is_none() {
                        if light.opacity <= 0.0 {
                            self.live = None;
                        } else {
                            live.leaving = Some((now, light));
                        }
                    }
                }
            }
            CueEvent::Arrived { display_id, place } => {
                let Some(screen) = self.screens.iter().find(|s| s.id == display_id && usable(s)).cloned() else {
                    // Not a display this computer has now: better no cue than one in a wrong
                    // place, and what was shown about the place before is old.
                    self.live = None;
                    return;
                };
                let place = clamp_place(place, &screen);
                self.begin(screen, CueSubject::Arrival(place), now);
            }
            CueEvent::Notice { icon, text, display_id } => {
                let screen = self
                    .screens
                    .iter()
                    .filter(|s| usable(s))
                    .max_by_key(|s| (Some(s.id) == display_id, s.primary))
                    .cloned();
                if let Some(screen) = screen {
                    self.begin(screen, CueSubject::Notice { icon, text }, now);
                }
            }
        }
    }

    fn begin(&mut self, screen: DisplayInfo, subject: CueSubject, now: Duration) {
        if !self.enabled {
            return;
        }
        let from = match (self.light(now), self.live.as_ref()) {
            (Some(light), Some(live)) if live.screen == screen && same_spot(&live.subject, &subject) => light,
            _ => DARK,
        };
        self.last_id += 1;
        self.live = Some(LiveCue { id: self.last_id, screen, subject, begun: now, from, leaving: None });
    }

    /// The light of the live cue `now`. Once it is over the cue is gone and this is `None`.
    pub fn light(&mut self, now: Duration) -> Option<CueLight> {
        let light = self.live.as_ref().and_then(|live| live.light(now));
        if light.is_none() {
            self.live = None;
        }
        light
    }
}

impl LiveCue {
    /// The whole life of this cue as `(milliseconds, light)`, for a system that plays animations
    /// by itself. Ends with no light.
    pub fn keyframes(&self) -> Vec<(u32, CueLight)> {
        const STEPS: u32 = 24;
        let life = self.life().as_millis() as u32;
        let mut frames: Vec<_> = (0..STEPS)
            .map(|i| life * i / STEPS)
            .map(|ms| (ms, self.light_at_age(Duration::from_millis(ms.into()))))
            .collect();
        frames.push((life, CueLight { opacity: 0.0, spread: 1.0 }));
        frames
    }

    /// Whether the cursor has left and the light is only going away.
    pub fn is_leaving(&self) -> bool {
        self.leaving.is_some()
    }
}

fn usable(screen: &DisplayInfo) -> bool {
    screen.width > 0 && screen.height > 0 && screen.scale.is_finite()
}

/// Two cues so close to each other that one may take over the other's light.
fn same_spot(a: &CueSubject, b: &CueSubject) -> bool {
    const NEAR: f64 = 24.0;
    match (a, b) {
        (
            CueSubject::Arrival(CuePlace::Edge { edge: ea, at: a }),
            CueSubject::Arrival(CuePlace::Edge { edge: eb, at: b }),
        ) => ea == eb && (a - b).abs() <= NEAR,
        (
            CueSubject::Arrival(CuePlace::Point { x: ax, y: ay }),
            CueSubject::Arrival(CuePlace::Point { x: bx, y: by }),
        ) => (ax - bx).abs() <= NEAR && (ay - by).abs() <= NEAR,
        (CueSubject::Notice { .. }, CueSubject::Notice { .. }) => a == b,
        _ => false,
    }
}

fn clamp_place(place: CuePlace, screen: &DisplayInfo) -> CuePlace {
    let fit = |v: f64, size: u32| if v.is_finite() { v.clamp(0.0, f64::from(size)) } else { f64::from(size) / 2.0 };
    match place {
        CuePlace::Edge { edge, at } => {
            let size = if matches!(edge, Edge::Left | Edge::Right) { screen.height } else { screen.width };
            CuePlace::Edge { edge, at: fit(at, size) }
        }
        CuePlace::Point { x, y } => CuePlace::Point { x: fit(x, screen.width), y: fit(y, screen.height) },
    }
}

/// How the cursor arrived at `(x, y)` on display `display_id` of `local`, handed over by `from`.
///
/// A crossing enters on the outermost unit of an edge that touches another computer. In a corner
/// two edges qualify; the one that touches `from` wins. Anything else is a point.
pub fn arrival_place(layout: &Layout, local: HostId, from: HostId, display_id: u32, x: f64, y: f64) -> CuePlace {
    let point = CuePlace::Point { x, y };
    let Some(own) = layout.placements.iter().find(|p| p.host == local && p.display_id == display_id) else {
        return point;
    };
    let (w, h) = (f64::from(own.w), f64::from(own.h));
    let neighbour = |edge: Edge, distance: f64| {
        if distance > 1.0 {
            return None;
        }
        let target = resolve_exit_with_deadzone(layout, local, display_id, Point::new(x, y), edge, 0.0)?;
        Some((target.host == from, edge))
    };
    let best = [(Edge::Left, x), (Edge::Right, w - 1.0 - x), (Edge::Top, y), (Edge::Bottom, h - 1.0 - y)]
        .into_iter()
        .filter_map(|(edge, distance)| neighbour(edge, distance))
        // `max_by_key` keeps the last of equals; sides come before top and bottom in a tie.
        .rev()
        .max_by_key(|(is_from, _)| *is_from);
    match best {
        Some((_, edge @ (Edge::Left | Edge::Right))) => CuePlace::Edge { edge, at: y },
        Some((_, edge)) => CuePlace::Edge { edge, at: x },
        None => point,
    }
}

/// Why a computer cannot take the cursor, as far as this one knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueHostState {
    Offline,
    Asleep,
    /// Connected and awake, but locked, or refusing input.
    Busy,
}

/// The words for a refused hotkey. `code` is the engine's (`jump:unavailable`, ...), `name` the
/// computer it is about. `None` for a code that has no message.
pub fn refusal_text(code: &str, name: &str, state: CueHostState) -> Option<String> {
    let name = short_name(name);
    Some(match code {
        "jump:unavailable" | "stay:unavailable" | "clipboard:unavailable" => match state {
            CueHostState::Offline => format!("{name} is not connected"),
            CueHostState::Asleep => format!("{name} is asleep"),
            CueHostState::Busy if matches!(code, "stay:unavailable" | "clipboard:unavailable") => {
                format!("Can’t reach {name}")
            }
            CueHostState::Busy => format!("{name} can’t take the pointer now"),
        },
        "jump:noComputer" => "No computer has that number".into(),
        "jump:noBack" => "No computer to go back to yet".into(),
        "jump:alone" => "No other computer to go to".into(),
        "jump:drag" => "Release the mouse button first".into(),
        "jump:noCapture" => "This computer can’t share its keyboard now".into(),
        "stay:old" | "clipboard:old" => format!("{name} needs a newer Seam"),
        "stay:notDriving" | "clipboard:notDriving" => "Another computer is driving the pointer".into(),
        _ => return None,
    })
}

/// The words for "Stay here" turned on (`Some`, with the computer's name) or off.
pub fn stay_text(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("The pointer stays on {}", short_name(name)),
        None => "The pointer can cross again".into(),
    }
}

fn short_name(name: &str) -> String {
    let clean: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let clean = clean.trim();
    if clean.is_empty() {
        return "That computer".into();
    }
    if clean.chars().count() <= MAX_NAME {
        return clean.into();
    }
    let cut: String = clean.chars().take(MAX_NAME - 1).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests;
