//! What a system must offer to show a focus cue (see `seam_core::cue`).

use seam_core::cue::{CuePicture, LiveCue, TextMask};

/// Draws one cue at a time in a window that takes no focus, no clicks and no keys, and that does
/// not exist (or is not on the screen) while nothing is shown.
///
/// Made on the thread that uses it and never used on another. That thread is not an input thread,
/// and no implementation may take a lock that an input thread can wait for.
pub trait CueSurface {
    /// Get ready to show `picture` for `cue`, in place of what is shown now. `false`: the window
    /// or its display is not there, so there is no cue.
    ///
    /// Where [`Self::plays_itself`] this also starts the whole animation, which ends by itself.
    fn begin(&mut self, cue: &LiveCue, picture: &CuePicture) -> bool;

    /// Show the next moment. `pixels` are premultiplied `0xAARRGGBB`, or `None` when only the
    /// opacity is new. `false`: the window or its display is gone.
    fn draw(&mut self, pixels: Option<&[u32]>, opacity: f32) -> bool;

    /// Whether the system plays the animation, so that [`Self::draw`] is not needed.
    fn plays_itself(&self) -> bool {
        false
    }

    /// The cursor left: fade out from the present light. Only where [`Self::plays_itself`].
    fn fade_out(&mut self, _ms: u32) {}

    /// Take the cue off the screen now and free everything.
    fn end(&mut self);

    /// A line of text in the system's font, `px` pixels high. `None` where text cannot be drawn.
    fn text(&mut self, text: &str, px: f32) -> Option<TextMask>;

    /// Where the cursor is: display and position in its logical units.
    fn cursor(&mut self) -> Option<(u32, f64, f64)>;

    /// The user asked the system for less motion: the light then only fades, without spreading.
    fn reduced_motion(&mut self) -> bool {
        false
    }
}
