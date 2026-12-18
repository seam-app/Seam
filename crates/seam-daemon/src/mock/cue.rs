//! A screen that only writes down which focus cues it was asked to show. Nothing is drawn.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use seam_core::cue::{CuePicture, CueSubject, LiveCue, TextMask};
use seam_platform::CueSurface;

/// What the mock screen does with a cue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MockCueMode {
    #[default]
    Works,
    /// Plays the animation itself, as macOS does.
    PlaysItself,
    /// This system cannot show cues at all.
    Absent,
    /// No window can be made.
    NoWindow,
    /// Every call takes this long.
    Slow(Duration),
    /// A bug in the drawing code.
    Panics,
}

/// One cue that reached the screen.
#[derive(Debug, Clone, PartialEq)]
pub struct ShownCue {
    pub display_id: u32,
    pub subject: CueSubject,
    pub begun: Instant,
    pub drawn: u32,
    pub brightest: f32,
    /// When it left the screen or another took its place.
    pub ended: Option<Instant>,
}

#[derive(Default)]
struct Screen {
    mode: MockCueMode,
    cues: Vec<ShownCue>,
    cursor: Option<(u32, f64, f64)>,
    asked_for: u32,
}

/// Shared between the mock displays and the test.
#[derive(Clone, Default)]
pub struct MockCueScreen(Arc<Mutex<Screen>>);

impl MockCueScreen {
    fn with<T>(&self, f: impl FnOnce(&mut Screen) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn set_mode(&self, mode: MockCueMode) {
        self.with(|s| s.mode = mode);
    }

    /// Where the system says the cursor is, when the engine has to ask.
    pub fn set_cursor(&self, cursor: Option<(u32, f64, f64)>) {
        self.with(|s| s.cursor = cursor);
    }

    /// Every cue so far, in order.
    pub fn cues(&self) -> Vec<ShownCue> {
        self.with(|s| s.cues.clone())
    }

    /// The cue on the screen now.
    pub fn live(&self) -> Option<ShownCue> {
        self.with(|s| s.cues.last().filter(|c| c.ended.is_none()).cloned())
    }

    /// How often the engine asked for a way to draw.
    pub fn asked_for(&self) -> u32 {
        self.with(|s| s.asked_for)
    }

    pub(super) fn surface(&self) -> Option<Box<dyn CueSurface>> {
        let mode = self.with(|s| {
            s.asked_for += 1;
            s.mode
        });
        (mode != MockCueMode::Absent).then(|| Box::new(MockCueSurface(self.clone())) as Box<dyn CueSurface>)
    }
}

struct MockCueSurface(MockCueScreen);

impl MockCueSurface {
    fn mode(&self) -> MockCueMode {
        let mode = self.0.with(|s| s.mode);
        match mode {
            MockCueMode::Slow(time) => std::thread::sleep(time),
            MockCueMode::Panics => panic!("the mock screen was told to fail (expected in this test)"),
            _ => {}
        }
        mode
    }
}

impl CueSurface for MockCueSurface {
    fn begin(&mut self, cue: &LiveCue, picture: &CuePicture) -> bool {
        self.end();
        if self.mode() == MockCueMode::NoWindow {
            return false;
        }
        assert_eq!(picture.display_id, cue.screen.id);
        self.0.with(|s| {
            s.cues.push(ShownCue {
                display_id: cue.screen.id,
                subject: cue.subject.clone(),
                begun: Instant::now(),
                drawn: 0,
                brightest: 0.0,
                ended: None,
            })
        });
        true
    }

    fn draw(&mut self, pixels: Option<&[u32]>, opacity: f32) -> bool {
        self.mode();
        self.0.with(|s| {
            let Some(cue) = s.cues.last_mut().filter(|c| c.ended.is_none()) else { return false };
            assert!(pixels.is_some() || cue.drawn > 0, "the first picture has pixels");
            cue.drawn += 1;
            cue.brightest = cue.brightest.max(opacity);
            true
        })
    }

    fn plays_itself(&self) -> bool {
        self.0.with(|s| s.mode) == MockCueMode::PlaysItself
    }

    fn end(&mut self) {
        self.0.with(|s| {
            if let Some(cue) = s.cues.last_mut().filter(|c| c.ended.is_none()) {
                cue.ended = Some(Instant::now());
            }
        });
    }

    fn text(&mut self, text: &str, px: f32) -> Option<TextMask> {
        let (w, h) = ((text.chars().count() as f32 * px * 0.5) as u32, (px * 1.3) as u32);
        Some(TextMask { w, h, coverage: vec![255; (w * h) as usize] })
    }

    fn cursor(&mut self) -> Option<(u32, f64, f64)> {
        self.0.with(|s| s.cursor)
    }
}
