//! Focus cue on Windows: a layered window that exists only while a cue is shown.
//!
//! Like the pointer overlay it is `WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE |
//! WS_EX_TOOLWINDOW`: it takes no clicks, no focus and no keys, and has no taskbar or Alt+Tab
//! entry. It is destroyed at the end of every cue, so an idle thread never owns a window whose
//! messages nobody reads. It belongs to this process; Windows removes it if Seam dies.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Once};

use seam_core::cue::{CuePicture, LiveCue, TextMask};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_EXCLUDED_FROM_PEEK};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GdiFlush, GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, TextOutW,
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    FW_NORMAL, HFONT, OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetWindowLongPtrW,
    PeekMessageW, RegisterClassW, SetWindowLongPtrW, SetWindowPos, SystemParametersInfoW, UpdateLayeredWindow,
    GWLP_USERDATA, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE, MSG, PM_REMOVE, SPI_GETCLIENTAREAANIMATION,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    ULW_ALPHA, WM_CLOSE, WM_DISPLAYCHANGE, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::displays::DisplayCache;
use super::overlay::Canvas;

const CLASS_NAME: PCWSTR = w!("SeamFocusCueWindow");
static REGISTER_CLASS: Once = Once::new();

unsafe extern "system" fn cue_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // Never the target of the mouse, next to `WS_EX_TRANSPARENT`.
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        // Only its own thread ends the window.
        WM_CLOSE => return LRESULT(0),
        // The monitors changed: what is drawn may now be in a wrong place.
        // SAFETY: plain per-window value of our own window.
        WM_DISPLAYCHANGE => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
        },
        _ => {}
    }
    // SAFETY: default processing of this very message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The window itself, destroyed on drop. Stays on the thread that made it.
struct CueWindow(HWND);

impl CueWindow {
    fn create() -> Option<Self> {
        // SAFETY: returns the module handle of this executable.
        let instance = unsafe { GetModuleHandleW(None) }.ok();
        REGISTER_CLASS.call_once(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(cue_wnd_proc),
                hInstance: instance.map(Into::into).unwrap_or_default(),
                lpszClassName: CLASS_NAME,
                ..Default::default()
            };
            // SAFETY: static class name, valid window procedure.
            unsafe { RegisterClassW(&class) };
        });
        // SAFETY: registered class and valid styles. No `WS_VISIBLE`: it appears with its picture.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                CLASS_NAME,
                w!("SeamFocusCue"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                instance.map(Into::into),
                None,
            )
        }
        .map_err(|err| tracing::debug!(error = %err, "no window for the focus cue"))
        .ok()?;
        let exclude: i32 = 1;
        // SAFETY: a 4-byte BOOL attribute of our own window, read during the call.
        let _ = unsafe {
            DwmSetWindowAttribute(hwnd, DWMWA_EXCLUDED_FROM_PEEK, (&exclude as *const i32).cast(), size_of::<i32>() as u32)
        };
        Some(Self(hwnd))
    }

    /// Handle what is waiting for the window. `false` once the monitors changed.
    fn pump(&self) -> bool {
        let mut msg = MSG::default();
        // SAFETY: takes the messages of our own window on its own thread; never blocks.
        unsafe {
            while PeekMessageW(&mut msg, Some(self.0), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            GetWindowLongPtrW(self.0, GWLP_USERDATA) == 0
        }
    }
}

impl Drop for CueWindow {
    fn drop(&mut self) {
        // SAFETY: our window, on the thread that made it.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

struct Shown {
    canvas: Canvas,
    /// In physical pixels of the desktop.
    origin: POINT,
    size: SIZE,
    visible: bool,
}

pub(crate) struct WindowsCueSurface {
    cache: Arc<DisplayCache>,
    window: Option<CueWindow>,
    shown: Option<Shown>,
}

impl WindowsCueSurface {
    pub fn new(cache: Arc<DisplayCache>) -> Self {
        // Positions and sizes are physical pixels of each monitor, whatever the process says.
        // SAFETY: a property of the calling thread only.
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self { cache, window: None, shown: None }
    }

    fn try_begin(&mut self, cue: &LiveCue, picture: &CuePicture) -> Option<()> {
        let snapshot = self.cache.snapshot();
        let display = snapshot.find_by_id(picture.display_id)?;
        if display.info != cue.screen {
            return None;
        }
        let (x, y) = picture.origin_on(display.phys_width(), display.phys_height())?;
        if self.window.as_ref().is_some_and(|w| !w.pump()) {
            self.window = None;
        }
        if self.window.is_none() {
            self.window = Some(CueWindow::create()?);
        }
        let (w, h) = (picture.w as i32, picture.h as i32);
        self.shown = Some(Shown {
            canvas: Canvas::new(w, h)?,
            origin: POINT { x: display.phys_left + x, y: display.phys_top + y },
            size: SIZE { cx: w, cy: h },
            visible: false,
        });
        Some(())
    }
}

impl crate::CueSurface for WindowsCueSurface {
    fn begin(&mut self, cue: &LiveCue, picture: &CuePicture) -> bool {
        let ready = self.try_begin(cue, picture).is_some();
        if !ready {
            self.end();
        }
        ready
    }

    fn draw(&mut self, pixels: Option<&[u32]>, opacity: f32) -> bool {
        let (Some(window), Some(shown)) = (&self.window, &mut self.shown) else {
            return false;
        };
        if !window.pump() {
            return false;
        }
        if let Some(pixels) = pixels {
            let canvas = shown.canvas.pixels();
            if canvas.len() != pixels.len() {
                return false;
            }
            canvas.copy_from_slice(pixels);
        }
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: our own window and memory DC; every pointer lives through the call. Position,
        // size and picture change together, so a replaced cue leaves no trace.
        let drawn = unsafe {
            UpdateLayeredWindow(
                window.0,
                None,
                Some(&shown.origin),
                Some(&shown.size),
                Some(shown.canvas.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
        if drawn.is_err() {
            return false;
        }
        if !shown.visible {
            let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
            // SAFETY: shows our own window above the others without activating it.
            if unsafe { SetWindowPos(window.0, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) }.is_err() {
                return false;
            }
            shown.visible = true;
        }
        true
    }

    fn end(&mut self) {
        self.shown = None;
        self.window = None;
    }

    fn text(&mut self, text: &str, px: f32) -> Option<TextMask> {
        text_mask(text, px)
    }

    fn cursor(&mut self) -> Option<(u32, f64, f64)> {
        let mut at = POINT::default();
        // SAFETY: `at` is a valid out value. Only reads.
        unsafe { GetCursorPos(&mut at) }.ok()?;
        let snapshot = self.cache.snapshot();
        (!snapshot.displays.is_empty()).then(|| snapshot.phys_to_display_local(at))
    }

    fn reduced_motion(&mut self) -> bool {
        let mut animate = BOOL(1);
        // SAFETY: the query writes one BOOL.
        let asked = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&mut animate as *mut BOOL).cast::<c_void>()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        asked.is_ok() && !animate.as_bool()
    }
}

/// One line of Segoe UI as coverage: white on black in a memory bitmap.
fn text_mask(text: &str, px: f32) -> Option<TextMask> {
    struct Font(HFONT);
    impl Drop for Font {
        fn drop(&mut self) {
            // SAFETY: created below and no longer selected into a live DC.
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() || !(4.0..=200.0).contains(&px) {
        return None;
    }
    // SAFETY: plain values and a static face name.
    let font = Font(unsafe {
        CreateFontW(
            -(px.round() as i32),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        )
    });
    if font.0.is_invalid() {
        return None;
    }
    let measure = |canvas: &Canvas| {
        let mut size = SIZE::default();
        // SAFETY: our own DC and font; `size` is a valid out value.
        unsafe {
            let old = SelectObject(canvas.dc, font.0.into());
            let ok = GetTextExtentPoint32W(canvas.dc, &wide, &mut size).as_bool();
            SelectObject(canvas.dc, old);
            ok.then_some(size)
        }
    };
    let size = measure(&Canvas::new(1, 1)?)?;
    if size.cx <= 0 || size.cy <= 0 || size.cx > 8192 || size.cy > 1024 {
        return None;
    }
    let mut canvas = Canvas::new(size.cx, size.cy)?;
    canvas.pixels().fill(0);
    // SAFETY: our own DC, font and text; the old font goes back before ours is deleted.
    let drawn = unsafe {
        let old = SelectObject(canvas.dc, font.0.into());
        SetBkMode(canvas.dc, TRANSPARENT);
        SetTextColor(canvas.dc, COLORREF(0x00ff_ffff));
        let drawn = TextOutW(canvas.dc, 0, 0, &wide).as_bool();
        SelectObject(canvas.dc, old);
        let _ = GdiFlush();
        drawn
    };
    let coverage: Vec<u8> = canvas.pixels().iter().map(|p| (p >> 8) as u8).collect();
    drawn.then_some(TextMask { w: size.cx as u32, h: size.cy as u32, coverage })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use seam_core::cue::{CueEvent, CueIcon, CuePlace, CueStage};

    use super::*;
    use crate::CueSurface;

    /// A cue on this computer's main display, made the way the engine makes it.
    fn cue(cache: &DisplayCache, event: impl Fn(u32) -> CueEvent) -> Option<LiveCue> {
        let snapshot = cache.snapshot();
        let id = snapshot.primary()?.info.id;
        let mut stage = CueStage::new();
        stage.handle(CueEvent::Enabled(true), Duration::ZERO);
        stage.handle(CueEvent::Screens(snapshot.display_infos()), Duration::ZERO);
        stage.handle(event(id), Duration::ZERO);
        stage.live().cloned()
    }

    /// The real window code, without ever showing the window.
    #[test]
    fn a_never_shown_window_is_made_and_gone_again() {
        let cache = Arc::new(DisplayCache::new());
        let mut surface = WindowsCueSurface::new(Arc::clone(&cache));
        let Some(cue) = cue(&cache, |display_id| CueEvent::Arrived { display_id, place: CuePlace::Point { x: 5.0, y: 5.0 } })
        else {
            return;
        };
        let picture = CuePicture::arrival(&cue.screen, CuePlace::Point { x: 5.0, y: 5.0 });
        assert!(surface.begin(&cue, &picture));
        let hwnd = surface.window.as_ref().unwrap().0;
        // SAFETY: messages to our own window on its own thread.
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{IsWindow, IsWindowVisible, SendMessageW};
            assert!(!IsWindowVisible(hwnd).as_bool());
            SendMessageW(hwnd, WM_CLOSE, None, None);
            assert!(IsWindow(Some(hwnd)).as_bool(), "nobody else may close it");
            assert_eq!(SendMessageW(hwnd, WM_NCHITTEST, None, None).0, HTTRANSPARENT as isize);
            assert_eq!(SendMessageW(hwnd, WM_MOUSEACTIVATE, None, None).0, MA_NOACTIVATE as isize);
            assert!(surface.window.as_ref().unwrap().pump());
            // The monitors changed while it was up: the next frame says so, nothing is drawn.
            SendMessageW(hwnd, WM_DISPLAYCHANGE, None, None);
            assert!(!surface.draw(Some(&vec![0; (picture.w * picture.h) as usize]), 1.0));
            surface.end();
            assert!(!IsWindow(Some(hwnd)).as_bool());
        }
        assert!(!surface.draw(None, 1.0));

        // A display that is not what the picture was made for.
        let mut other = cue.clone();
        other.screen.scale += 0.25;
        assert!(!surface.begin(&other, &picture));
        assert!(surface.window.is_none());
    }

    /// Shows one real cue for less than a second on the main display. It only reads the cursor
    /// and the foreground window, and saves nothing of the screen.
    #[test]
    #[ignore = "shows a real window for a moment"]
    fn a_real_cue_takes_no_focus_and_no_clicks() {
        use std::time::Instant;
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindow, IsWindowVisible, WindowFromPoint};

        // Before anything asks for a size: the test process itself is not DPI aware.
        // SAFETY: a property of this thread.
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let cache = Arc::new(DisplayCache::new());
        let snapshot = cache.snapshot();
        let height = snapshot.primary().expect("a display").info.height;
        let place = CuePlace::Edge { edge: seam_core::layout::Edge::Left, at: f64::from(height) / 2.0 };
        let mut stage = CueStage::new();
        stage.handle(CueEvent::Enabled(true), Duration::ZERO);
        stage.handle(CueEvent::Screens(snapshot.display_infos()), Duration::ZERO);
        let id = snapshot.primary().unwrap().info.id;
        stage.handle(CueEvent::Arrived { display_id: id, place }, Duration::ZERO);
        let cue = stage.live().unwrap().clone();
        let picture = CuePicture::arrival(&cue.screen, place);
        let mut surface = WindowsCueSurface::new(Arc::clone(&cache));
        // SAFETY: reads only.
        let front = unsafe { GetForegroundWindow() };
        let begun = Instant::now();
        assert!(surface.begin(&cue, &picture));
        let made = begun.elapsed();
        let hwnd = surface.window.as_ref().unwrap().0;
        let (mut frames, mut longest, mut work) = (0u32, Duration::ZERO, Duration::ZERO);
        let mut pixels = Vec::new();
        let begun = Instant::now();
        while let Some(light) = stage.light(begun.elapsed()) {
            let frame = Instant::now();
            picture.paint(light.spread, &mut pixels);
            assert!(surface.draw(Some(&pixels), light.opacity));
            frames += 1;
            longest = longest.max(frame.elapsed());
            work += frame.elapsed();
            let shown = surface.shown.as_ref().unwrap();
            let middle = POINT { x: shown.origin.x + 2, y: shown.origin.y + shown.size.cy / 2 };
            // SAFETY: reads only.
            unsafe {
                assert!(IsWindowVisible(hwnd).as_bool());
                assert_ne!(GetForegroundWindow(), hwnd);
                assert_ne!(WindowFromPoint(middle), hwnd, "clicks go through it");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let life = begun.elapsed();
        surface.end();
        // SAFETY: reads only.
        unsafe {
            assert!(!IsWindow(Some(hwnd)).as_bool());
            println!("the window in front stayed the same: {}", GetForegroundWindow() == front);
        }
        println!(
            "{}x{} at {}x: window {made:?}, {frames} pictures in {life:?}, work {work:?}, longest {longest:?}",
            picture.w, picture.h, cue.screen.scale
        );
    }

    #[test]
    fn text_becomes_coverage_at_every_scale() {
        for px in [14.0, 17.5, 21.0, 28.0] {
            let mask = text_mask("Studio Mac не на зв’язку", px).unwrap();
            assert_eq!(mask.coverage.len(), (mask.w * mask.h) as usize);
            assert!(mask.coverage.iter().any(|c| *c > 200) && mask.coverage.contains(&0));
            assert!((mask.h as f32) < px * 2.0);
        }
        assert!(text_mask("", 14.0).is_none());
    }

    /// For a look by eye: `SEAM_CUE_DUMP=<dir>` gets every kind of cue at several moments and
    /// scales, with real text, as raw ARGB.
    #[test]
    #[ignore = "writes files for a look by eye"]
    fn dump_pictures() {
        let Some(dir) = std::env::var_os("SEAM_CUE_DUMP").map(std::path::PathBuf::from) else { return };
        let notice = |icon, text: &str| CueEvent::Notice { icon, text: text.into(), display_id: None };
        let arrived = |place| CueEvent::Arrived { display_id: 1, place };
        let cues = [
            ("edge", arrived(CuePlace::Edge { edge: seam_core::layout::Edge::Left, at: 320.0 })),
            ("jump", arrived(CuePlace::Point { x: 470.0, y: 300.0 })),
            ("refused", notice(CueIcon::Refused, "Studio Mac is asleep")),
            ("pinned", notice(CueIcon::Pinned, "The pointer stays on Desk PC")),
            ("free", notice(CueIcon::Free, "The pointer can cross again")),
        ];
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let screen = seam_proto::DisplayInfo {
                id: 1,
                name: String::new(),
                local_x: 0,
                local_y: 0,
                width: 960,
                height: 600,
                scale,
                primary: true,
            };
            let mut stage = CueStage::new();
            stage.handle(CueEvent::Enabled(true), Duration::ZERO);
            stage.handle(CueEvent::Screens(vec![screen.clone()]), Duration::ZERO);
            for (name, event) in &cues {
                for ms in [40u64, 120, 240, 400, 560] {
                    stage.handle(CueEvent::Clear, Duration::ZERO);
                    stage.handle(event.clone(), Duration::ZERO);
                    let light = stage.light(Duration::from_millis(ms)).unwrap();
                    let picture = match event {
                        CueEvent::Arrived { place, .. } => CuePicture::arrival(&screen, *place),
                        CueEvent::Notice { icon, text, .. } => {
                            CuePicture::notice(&screen, *icon, text_mask(text, CuePicture::text_px(&screen)).unwrap())
                                .unwrap()
                        }
                        _ => unreachable!(),
                    };
                    let mut pixels = Vec::new();
                    picture.paint(light.spread, &mut pixels);
                    let bytes: Vec<u8> = pixels.iter().flat_map(|p| p.to_be_bytes()).collect();
                    let file = format!(
                        "{name}_{}_{ms}_{}_{}_{}_{}_{}.argb",
                        (scale * 100.0) as u32,
                        (light.opacity * 1000.0) as u32,
                        picture.x,
                        picture.y,
                        picture.w,
                        picture.h
                    );
                    std::fs::write(dir.join(file), bytes).unwrap();
                }
            }
        }
    }
}
