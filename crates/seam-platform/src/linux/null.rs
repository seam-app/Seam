//! The backend of a Linux process with no usable display server (a console, an ssh login, a
//! Wayland session before its input path exists). It reports no displays, captures nothing and
//! injects nothing, so the engine starts, the network runs and the app can say what is missing.

use anyhow::Result;
use seam_proto::{Button, DisplayInfo};

use crate::{Capture, CapturedEvent, Displays, Inject};

pub struct NullDisplays;

impl Displays for NullDisplays {
    fn list(&self) -> Vec<DisplayInfo> {
        Vec::new()
    }

    fn watch(&self, _cb: Box<dyn Fn() + Send>) {}
}

pub struct NullCapture;

impl Capture for NullCapture {
    /// Always an error, so the engine records that this computer's own mouse and keyboard are
    /// not shared and never waits for input that cannot come.
    fn start(&mut self, _sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>) -> Result<()> {
        anyhow::bail!("this session has no way to read the local mouse and keyboard")
    }

    fn set_grab(&self, _grab: bool) {}

    fn stop(&mut self) {}

    /// Never active: the engine must not hide a cursor this backend cannot take.
    fn is_active(&self) -> bool {
        false
    }
}

pub struct NullInject;

impl Inject for NullInject {
    fn input_ready(&self) -> bool {
        false
    }

    fn move_rel(&self, _dx: f64, _dy: f64) {}

    fn move_abs(&self, _display_id: u32, _x: f64, _y: f64) {}

    fn place_entry(&self, _display_id: u32, _x: f64, _y: f64) -> bool {
        false
    }

    fn button(&self, _b: Button, _down: bool) {}

    fn wheel(&self, _dx: f64, _dy: f64, _precise: bool) {}

    fn key(&self, _usage: u16, _down: bool) {}

    fn cursor_pos(&self) -> (u32, f64, f64) {
        (0, 0.0, 0.0)
    }
}
