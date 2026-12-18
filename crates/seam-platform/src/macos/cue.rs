//! Focus cue on macOS: one transparent panel that ignores the mouse, never becomes key, joins
//! every Space and stands above full-screen apps.
//!
//! AppKit belongs to the main thread, so everything here is a job for the main queue. The cue
//! thread never waits for it: it leaves the newest job in a mailbox, and at most one block is
//! queued whatever happens. If the main thread is busy for long, the job is stale and nothing is
//! shown. Core Animation plays the whole cue in the window server, so no thread of Seam works
//! while it runs; the layer itself stays at opacity zero, which is where every animation ends.
//!
//! Type-checked only; needs a look on a Mac.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dispatch2::DispatchQueue;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSPanel, NSScreenSaverWindowLevel, NSWindowAnimationBehavior,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{
    CFAttributedString, CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetBytesPerRow, CGBitmapContextGetData,
    CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGMainDisplayID,
};
use objc2_core_text::{
    kCTFontAttributeName, kCTForegroundColorFromContextAttributeName, CTFont, CTFontUIFontType, CTLine,
};
use objc2_foundation::{NSArray, NSNumber, NSString};
use objc2_quartz_core::{CABasicAnimation, CAKeyframeAnimation, CALayer, CAMediaTiming, CATransaction};
use seam_core::cue::{CuePicture, LiveCue, TextMask};

use super::displays::{active_display_rects, display_scale};
use super::inject::query_os_cursor_global;
use super::logic::global_to_display_local;

/// A job that waited longer than this on a busy main thread is not worth showing.
const STALE: Duration = Duration::from_millis(400);

/// Everything the main thread needs to show one cue.
struct Job {
    made: Instant,
    /// Top-left corner and size in global Quartz points.
    frame: CGRect,
    pixels: Vec<u32>,
    size: (usize, usize),
    /// `(seconds from 0 to 1, opacity, spread)`.
    keyframes: Vec<(f64, f64, f64)>,
    life: f64,
    /// The point that stays in place, from the top-left corner, and the directions that grow.
    growth: Option<((f32, f32), (bool, bool))>,
}

enum Mail {
    Show(Box<Job>),
    Fade(f64),
    Hide,
}

#[derive(Default)]
struct Mailbox {
    newest: Option<Mail>,
    queued: bool,
}

pub(crate) struct MacCueSurface {
    mailbox: Arc<Mutex<Mailbox>>,
}

impl MacCueSurface {
    pub fn new() -> Self {
        Self { mailbox: Arc::default() }
    }

    fn post(&self, mail: Mail) {
        let mut mailbox = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        mailbox.newest = Some(mail);
        if std::mem::replace(&mut mailbox.queued, true) {
            return;
        }
        drop(mailbox);
        let mailbox = Arc::clone(&self.mailbox);
        DispatchQueue::main().exec_async(move || {
            let mail = {
                let mut mailbox = mailbox.lock().unwrap_or_else(|e| e.into_inner());
                mailbox.queued = false;
                mailbox.newest.take()
            };
            if let (Some(mail), Some(mtm)) = (mail, MainThreadMarker::new()) {
                autoreleasepool(|_| on_main(mail, mtm));
            }
        });
    }
}

impl crate::CueSurface for MacCueSurface {
    fn begin(&mut self, cue: &LiveCue, picture: &CuePicture) -> bool {
        let rects = active_display_rects();
        let Some(rect) = rects.iter().find(|r| r.id == picture.display_id) else {
            return false;
        };
        let screen = &cue.screen;
        let same = rect.x.round() as i32 == screen.local_x
            && rect.y.round() as i32 == screen.local_y
            && rect.w.round() as u32 == screen.width
            && rect.h.round() as u32 == screen.height
            && display_scale(rect.id) == screen.scale;
        let scale = f64::from(screen.scale);
        let px = |v: f64| (v * scale).round() as i32;
        let Some((x, y)) = picture.origin_on(px(rect.w), px(rect.h)).filter(|_| same) else {
            return false;
        };
        let mut pixels = Vec::new();
        picture.paint(1.0, &mut pixels);
        let keyframes = cue.keyframes();
        let life = f64::from(keyframes.last().map_or(1, |(ms, _)| (*ms).max(1)));
        self.post(Mail::Show(Box::new(Job {
            made: Instant::now(),
            frame: CGRect::new(
                CGPoint::new(rect.x + f64::from(x) / scale, rect.y + f64::from(y) / scale),
                CGSize::new(f64::from(picture.w) / scale, f64::from(picture.h) / scale),
            ),
            pixels,
            size: (picture.w as usize, picture.h as usize),
            keyframes: keyframes
                .iter()
                .map(|(ms, light)| (f64::from(*ms) / life, f64::from(light.opacity), f64::from(light.spread)))
                .collect(),
            life: life / 1000.0,
            growth: picture.growth(),
        })));
        true
    }

    fn draw(&mut self, _pixels: Option<&[u32]>, _opacity: f32) -> bool {
        true
    }

    fn plays_itself(&self) -> bool {
        true
    }

    fn fade_out(&mut self, ms: u32) {
        self.post(Mail::Fade(f64::from(ms) / 1000.0));
    }

    fn end(&mut self) {
        self.post(Mail::Hide);
    }

    fn text(&mut self, text: &str, px: f32) -> Option<TextMask> {
        autoreleasepool(|_| text_mask(text, f64::from(px)))
    }

    fn cursor(&mut self) -> Option<(u32, f64, f64)> {
        let (x, y) = query_os_cursor_global()?;
        Some(global_to_display_local(x, y, &active_display_rects(), CGMainDisplayID()))
    }
}

impl Drop for MacCueSurface {
    fn drop(&mut self) {
        self.post(Mail::Hide);
    }
}

// --- On the main thread ---------------------------------------------------------------------

struct Panel {
    window: Retained<NSPanel>,
    light: Retained<CALayer>,
}

thread_local! {
    /// Made with the first cue and kept, ordered out, after it. Used only on the main thread.
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

fn on_main(mail: Mail, mtm: MainThreadMarker) {
    PANEL.with(|panel| {
        // Never borrowed twice, unless AppKit ran the main queue inside a call of ours.
        if let Ok(mut panel) = panel.try_borrow_mut() {
            handle(mail, &mut panel, mtm);
        }
    });
}

fn handle(mail: Mail, panel: &mut Option<Panel>, mtm: MainThreadMarker) {
    match mail {
        Mail::Show(job) => {
            if job.made.elapsed() > STALE {
                if let Some(panel) = panel {
                    hide(panel);
                }
                return;
            }
            if panel.is_none() {
                *panel = make_panel(mtm);
            }
            if let Some(panel) = panel {
                show(panel, &job);
            }
        }
        Mail::Fade(seconds) => {
            if let Some(panel) = panel {
                fade(panel, seconds);
            }
        }
        Mail::Hide => {
            if let Some(panel) = panel {
                hide(panel);
            }
        }
    }
}

fn make_panel(mtm: MainThreadMarker) -> Option<Panel> {
    let window = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)),
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: `window` is owned by `Retained`, so closing must not release it once more.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setIgnoresMouseEvents(true);
    window.setBecomesKeyOnlyIfNeeded(true);
    window.setHidesOnDeactivate(false);
    window.setCanHide(false);
    window.setExcludedFromWindowsMenu(true);
    window.setOpaque(false);
    window.setHasShadow(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window.setAnimationBehavior(NSWindowAnimationBehavior::None);
    window.setLevel(NSScreenSaverWindowLevel);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    let view = window.contentView()?;
    view.setWantsLayer(true);
    let light = CALayer::new();
    light.setOpacity(0.0);
    view.layer()?.addSublayer(&light);
    Some(Panel { window, light })
}

/// Changes of layers inside `change` happen at once, without Core Animation's own transitions.
fn at_once(change: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    change();
    CATransaction::commit();
}

fn show(panel: &Panel, job: &Job) {
    let Some(image) = image_of(&job.pixels, job.size) else {
        return hide(panel);
    };
    // Cocoa counts from the bottom of the main display upwards.
    let main = objc2_core_graphics::CGDisplayBounds(CGMainDisplayID());
    let (w, h) = (job.frame.size.width, job.frame.size.height);
    let origin = CGPoint::new(job.frame.origin.x, main.size.height - job.frame.origin.y - h);
    let still = NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion();
    let ((px, py), (grow_x, grow_y)) = job.growth.unwrap_or(((0.5, 0.5), (false, false)));
    let anchor = CGPoint::new(f64::from(px), 1.0 - f64::from(py));

    at_once(|| {
        panel.light.removeAllAnimations();
        panel.window.setFrame_display(CGRect::new(origin, job.frame.size), false);
        panel.light.setBounds(CGRect::new(CGPoint::new(0.0, 0.0), job.frame.size));
        panel.light.setAnchorPoint(anchor);
        panel.light.setPosition(CGPoint::new(anchor.x * w, anchor.y * h));
        let image: &AnyObject = AsRef::<CFType>::as_ref(&*image).as_ref();
        // SAFETY: a layer takes a `CGImage` as its contents.
        unsafe { panel.light.setContents(Some(image)) };
        panel.light.setOpacity(0.0);
        let key_times: Vec<_> = job.keyframes.iter().map(|k| NSNumber::new_f64(k.0)).collect();
        let key_times = NSArray::from_retained_slice(&key_times);
        let play = |path: &str, value: &dyn Fn(&(f64, f64, f64)) -> f64| {
            let path = NSString::from_str(path);
            let animation = CAKeyframeAnimation::animationWithKeyPath(Some(&path));
            let values: Vec<_> = job.keyframes.iter().map(|k| NSNumber::new_f64(value(k))).collect();
            let values = NSArray::from_retained_slice(&values);
            // SAFETY: numbers are what both animated properties take.
            unsafe { animation.setValues(Some(values.cast_unchecked())) };
            animation.setKeyTimes(Some(&key_times));
            animation.setDuration(job.life);
            panel.light.addAnimation_forKey(&animation, Some(&path));
        };
        play("opacity", &|k| k.1);
        if grow_x && !still {
            play("transform.scale.x", &|k| k.2);
        }
        if grow_y && !still {
            play("transform.scale.y", &|k| k.2);
        }
    });
    // Shows the panel without making Seam the active app.
    panel.window.orderFrontRegardless();
}

fn fade(panel: &Panel, seconds: f64) {
    // SAFETY: the presentation layer is only read, here on the main thread.
    let Some(shown) = (unsafe { panel.light.presentationLayer() }) else { return };
    let from = shown.opacity();
    at_once(|| {
        let path = NSString::from_str("opacity");
        let animation = CABasicAnimation::animationWithKeyPath(Some(&path));
        // SAFETY: opacity is a number. It takes the place of the animation with the same key.
        unsafe {
            animation.setFromValue(Some(&NSNumber::new_f32(from)));
            animation.setToValue(Some(&NSNumber::new_f32(0.0)));
        }
        animation.setDuration(seconds);
        panel.light.addAnimation_forKey(&animation, Some(&path));
    });
}

fn hide(panel: &Panel) {
    panel.window.orderOut(None);
    at_once(|| {
        panel.light.removeAllAnimations();
        // SAFETY: no contents.
        unsafe { panel.light.setContents(None) };
    });
}

// --- Pixels and text --------------------------------------------------------------------------

/// A bitmap whose memory Core Graphics owns: 32 bits, premultiplied, `0xAARRGGBB`, top row first.
fn bitmap(w: usize, h: usize) -> Option<CFRetained<CGContext>> {
    let space = CGColorSpace::new_device_rgb()?;
    let info = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    // SAFETY: no memory of ours is passed; sizes and format fit each other.
    unsafe { CGBitmapContextCreate(std::ptr::null_mut(), w, h, 8, 0, Some(&space), info) }
}

/// The rows of a context made by [`bitmap`].
fn rows(context: &CGContext, w: usize, h: usize, mut row: impl FnMut(usize, &mut [u32])) -> Option<()> {
    let data = CGBitmapContextGetData(Some(context)).cast::<u8>();
    let stride = CGBitmapContextGetBytesPerRow(Some(context));
    if data.is_null() || stride < w * 4 || !stride.is_multiple_of(4) {
        return None;
    }
    for y in 0..h {
        // SAFETY: the context owns `stride * h` bytes, aligned for 32-bit pixels, and lives
        // through this call; nothing else uses them meanwhile.
        row(y, unsafe { std::slice::from_raw_parts_mut(data.add(y * stride).cast::<u32>(), w) });
    }
    Some(())
}

fn image_of(pixels: &[u32], (w, h): (usize, usize)) -> Option<CFRetained<CGImage>> {
    if w == 0 || pixels.len() != w * h {
        return None;
    }
    let context = bitmap(w, h)?;
    rows(&context, w, h, |y, row| row.copy_from_slice(&pixels[y * w..(y + 1) * w]))?;
    CGBitmapContextCreateImage(Some(&context))
}

/// One line of the system font as coverage.
fn text_mask(text: &str, px: f64) -> Option<TextMask> {
    if text.is_empty() || !(4.0..=200.0).contains(&px) {
        return None;
    }
    // SAFETY: plain values; Core Text objects may be used on any one thread.
    let (line, width, ascent, descent) = unsafe {
        let font = CTFont::new_ui_font_for_language(CTFontUIFontType::System, px, None)?;
        let yes = CFBoolean::new(true);
        let attributes = CFDictionary::<CFString, CFType>::from_slices(
            &[kCTFontAttributeName, kCTForegroundColorFromContextAttributeName],
            &[font.as_ref(), yes.as_ref()],
        );
        let string = CFString::from_str(text);
        let string = CFAttributedString::new(None, Some(&string), Some(attributes.as_opaque()))?;
        let line = CTLine::with_attributed_string(&string);
        let (mut ascent, mut descent, mut leading) = (0.0, 0.0, 0.0);
        let width = line.typographic_bounds(&mut ascent, &mut descent, &mut leading);
        (line, width, ascent, descent)
    };
    let (w, h) = (width.ceil(), ascent.ceil() + descent.ceil());
    if !(1.0..=8192.0).contains(&w) || !(1.0..=1024.0).contains(&h) {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let context = bitmap(w, h)?;
    CGContext::set_gray_fill_color(Some(&context), 1.0, 1.0);
    CGContext::set_text_position(Some(&context), 0.0, descent.ceil());
    // SAFETY: both objects live here.
    unsafe { line.draw(&context) };
    let mut coverage = Vec::with_capacity(w * h);
    rows(&context, w, h, |_, row| coverage.extend(row.iter().map(|p| (*p >> 24) as u8)))?;
    Some(TextMask { w: w as u32, h: h as u32, coverage })
}
