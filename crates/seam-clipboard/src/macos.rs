//! Native macOS clipboard backend using `NSPasteboard` with 250 ms `changeCount` polling on a
//! dedicated background thread.
//!
//! Supported types:
//! - `public.utf8-plain-text` (`NSPasteboardTypeString`)
//! - `public.html` (`NSPasteboardTypeHTML`)
//! - `public.png` (`NSPasteboardTypePNG`) and `public.tiff` (`NSPasteboardTypeTIFF`, converted to
//!   PNG via `NSBitmapImageRep`)
//! - `public.file-url` (`NSPasteboardTypeFileURL`)

mod provider;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};
use objc2::rc::autoreleasepool;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardItem,
    NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypePNG, NSPasteboardTypeString,
    NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL};

use crate::{marks, quick_content_fingerprint, ClipboardBackend, ClipboardContent, MarkedContent};

/// Polling cadence for `NSPasteboard.changeCount` (SPEC §F: 250 ms).
const POLL_INTERVAL: Duration = Duration::from_millis(250);

struct MacShared {
    write_lock: Mutex<()>,
    last_self_change_count: AtomicIsize,
    /// The fingerprint of what Seam wrote last, and whether it wrote it with the private mark.
    last_self_fp: Mutex<Option<([u8; 32], bool)>>,
    stop: AtomicBool,
    pending: Mutex<Option<(isize, Arc<crate::FilePromise>)>>,
    stop_cv: Condvar,
}

/// Native macOS `NSPasteboard` implementation.
pub struct MacOsClipboard {
    shared: Arc<MacShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for MacOsClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsClipboard {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(MacShared {
                write_lock: Mutex::new(()),
                last_self_change_count: AtomicIsize::new(isize::MIN),
                last_self_fp: Mutex::new(None),
                stop: AtomicBool::new(false),
                pending: Mutex::default(),
                stop_cv: Condvar::new(),
            }),
            thread: Mutex::new(None),
        }
    }
}

impl Drop for MacOsClipboard {
    fn drop(&mut self) {
        self.stop_watch();
    }
}

/// The content and its mark. The pasteboard cannot be locked, so a change while reading means
/// reading again; content that will not hold still counts as private.
fn read_pasteboard_marked() -> Result<Option<MarkedContent>> {
    let mut last = None;
    for _ in 0..3 {
        let before = autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount());
        let private = pasteboard_is_private();
        let content = read_pasteboard_inner()?;
        // Some programs add the mark after the content.
        let private = private || pasteboard_is_private();
        let after = autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount());
        let settled = before == after;
        last = content.map(|content| MarkedContent { content, private: private || !settled });
        if settled {
            break;
        }
    }
    Ok(last)
}

fn pasteboard_is_private() -> bool {
    autoreleasepool(|_| {
        let pb = NSPasteboard::generalPasteboard();
        let marked = |types: &NSArray<NSString>| {
            marks::MACOS_PRIVATE_TYPES.into_iter().any(|name| types.containsObject(&NSString::from_str(name)))
        };
        if pb.types().is_some_and(|types| marked(&types)) {
            return true;
        }
        // The types of the pasteboard are those of its first item.
        pb.pasteboardItems()
            .is_some_and(|items| (0..items.count()).any(|index| marked(&items.objectAtIndex(index).types())))
    })
}

fn read_pasteboard_inner() -> Result<Option<ClipboardContent>> {
    autoreleasepool(|_| {
        let pb = NSPasteboard::generalPasteboard();

        // 1. File URLs (`public.file-url`).
        if let Some(items) = pb.pasteboardItems() {
            let mut paths = Vec::new();
            let file_url_type = unsafe { NSPasteboardTypeFileURL };
            for idx in 0..items.count() {
                let item = items.objectAtIndex(idx);
                if item
                    .types()
                    .containsObject(&NSString::from_str(provider::MARKER))
                {
                    return Ok(None);
                }
                if let Some(url_str) = item.stringForType(file_url_type) {
                    if let Some(url) = NSURL::URLWithString(&url_str) {
                        if url.isFileURL() {
                            let resolved = url.filePathURL().unwrap_or(url);
                            if let Some(path_ns) = resolved.path() {
                                let path_str = path_ns.to_string();
                                if !path_str.is_empty() {
                                    paths.push(PathBuf::from(path_str));
                                }
                            }
                        }
                    }
                }
            }
            if !paths.is_empty() {
                return Ok(Some(ClipboardContent::Files { paths }));
            }
        }

        // 2. Images (`public.png` directly, else `public.tiff` converted to PNG via NSBitmapImageRep).
        let png_type = unsafe { NSPasteboardTypePNG };
        if let Some(data) = pb.dataForType(png_type) {
            let bytes = data.to_vec();
            if !bytes.is_empty() {
                return Ok(Some(ClipboardContent::Image { png: bytes }));
            }
        }
        let tiff_type = unsafe { NSPasteboardTypeTIFF };
        if let Some(tiff_data) = pb.dataForType(tiff_type) {
            if let Some(rep) = NSBitmapImageRep::imageRepWithData(&tiff_data) {
                let props = NSDictionary::new();
                if let Some(png_data) =
                    unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) }
                {
                    let bytes = png_data.to_vec();
                    if !bytes.is_empty() {
                        return Ok(Some(ClipboardContent::Image { png: bytes }));
                    }
                }
            }
        }

        // 3. Plain UTF-8 text (`public.utf8-plain-text`) + optional HTML (`public.html`).
        let str_type = unsafe { NSPasteboardTypeString };
        let html_type = unsafe { NSPasteboardTypeHTML };
        let plain = pb.stringForType(str_type).map(|s| s.to_string());
        let html = pb.stringForType(html_type).map(|s| s.to_string());

        match (plain, html) {
            (Some(p), h) => Ok(Some(ClipboardContent::Text { plain: p, html: h })),
            (None, Some(h)) => Ok(Some(ClipboardContent::Text {
                plain: String::new(),
                html: Some(h),
            })),
            (None, None) => Ok(None),
        }
    })
}

/// Add the private marks to an item before it is written, so content and mark arrive on the
/// pasteboard in one step. Nothing for ordinary content.
fn mark_item(item: &NSPasteboardItem, private: bool) -> Result<()> {
    for name in marks::macos_write_marks(private) {
        // The type counts by being there; its data is empty by convention.
        if !item.setString_forType(&NSString::from_str(""), &NSString::from_str(name)) {
            return Err(anyhow!("NSPasteboardItem setString_forType(private mark) failed"));
        }
    }
    Ok(())
}

fn write_pasteboard_inner(content: &ClipboardContent, private: bool) -> Result<isize> {
    autoreleasepool(|_| {
        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents();

        match content {
            ClipboardContent::Text { plain, html } => {
                let item = NSPasteboardItem::new();
                mark_item(&item, private)?;
                let str_type = unsafe { NSPasteboardTypeString };
                let ns_plain = NSString::from_str(plain);
                if !item.setString_forType(&ns_plain, str_type) {
                    return Err(anyhow!("NSPasteboardItem setString_forType(string) failed"));
                }
                if let Some(html_str) = html {
                    let html_type = unsafe { NSPasteboardTypeHTML };
                    let ns_html = NSString::from_str(html_str);
                    let _ = item.setString_forType(&ns_html, html_type);
                }
                let objs = [ProtocolObject::from_retained(item)];
                let array = NSArray::from_retained_slice(&objs);
                if !pb.writeObjects(&array) {
                    return Err(anyhow!("NSPasteboard writeObjects(text) failed"));
                }
            }
            // A private picture goes as one item, like text, so that it is never on the
            // pasteboard without its mark. An ordinary one is written as it always was.
            ClipboardContent::Image { png } if private => {
                let item = NSPasteboardItem::new();
                mark_item(&item, private)?;
                let png_type = unsafe { NSPasteboardTypePNG };
                if !item.setData_forType(&NSData::with_bytes(png), png_type) {
                    return Err(anyhow!("NSPasteboardItem setData_forType(png) failed"));
                }
                let objs = [ProtocolObject::from_retained(item)];
                let array = NSArray::from_retained_slice(&objs);
                if !pb.writeObjects(&array) {
                    return Err(anyhow!("NSPasteboard writeObjects(private png) failed"));
                }
            }
            ClipboardContent::Image { png } => {
                let png_type = unsafe { NSPasteboardTypePNG };
                let ns_data = NSData::with_bytes(png);
                if !pb.setData_forType(Some(&ns_data), png_type) {
                    return Err(anyhow!("NSPasteboard setData_forType(png) failed"));
                }
            }
            ClipboardContent::Files { paths } => {
                let file_url_type = unsafe { NSPasteboardTypeFileURL };
                let mut objs = Vec::with_capacity(paths.len());
                for path in paths {
                    let ns_path = NSString::from_str(&path.to_string_lossy());
                    let url = NSURL::fileURLWithPath(&ns_path);
                    if let Some(abs_str) = url.absoluteString() {
                        let item = NSPasteboardItem::new();
                        mark_item(&item, private)?;
                        item.setString_forType(&abs_str, file_url_type);
                        objs.push(ProtocolObject::from_retained(item));
                    }
                }
                if !objs.is_empty() {
                    let array = NSArray::from_retained_slice(&objs);
                    if !pb.writeObjects(&array) {
                        tracing::debug!("NSPasteboard writeObjects(file URLs) returned false");
                        return Err(anyhow!("NSPasteboard writeObjects(file URLs) failed"));
                    }
                }
            }
        }

        Ok(pb.changeCount())
    })
}

impl ClipboardBackend for MacOsClipboard {
    fn read_marked(&self) -> Result<Option<MarkedContent>> {
        read_pasteboard_marked()
    }

    fn write_marked(&self, content: &ClipboardContent, private: bool) -> Result<()> {
        let _lock = self
            .shared
            .write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let new_count = write_pasteboard_inner(content, private)?;
        self.shared
            .last_self_change_count
            .store(new_count, Ordering::Release);
        *self
            .shared
            .last_self_fp
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((quick_content_fingerprint(content), private));
        Ok(())
    }

    fn offer_files(&self, promise: Arc<crate::FilePromise>) -> Result<()> {
        if self.thread.lock().unwrap().is_none() {
            return Err(anyhow!("pasteboard owner unavailable"));
        }
        let count = autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount());
        *self.shared.pending.lock().unwrap() = Some((count, promise));
        self.shared.stop_cv.notify_one();
        Ok(())
    }

    fn start_watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<()> {
        self.stop_watch();
        self.shared.stop.store(false, Ordering::Release);

        let shared = Arc::clone(&self.shared);
        let handle = std::thread::Builder::new()
            .name("seam-clipboard-mac".into())
            .spawn(move || {
                let mut provider_owner = None;
                let mut last_seen = autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount());

                while !shared.stop.load(Ordering::Acquire) {
                    let pending = {
                        let slot = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                        let (mut slot, _) = shared.stop_cv.wait_timeout_while(slot, POLL_INTERVAL, |p|
                            p.is_none() && !shared.stop.load(Ordering::Acquire)).unwrap_or_else(|e| e.into_inner());
                        slot.take()
                    };
                    if shared.stop.load(Ordering::Acquire) { break; }
                    if let Some((generation, promise)) = pending.filter(|(_, p)| !p.failed()) {
                        if generation != autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount()) {
                            promise.abort("Pasteboard changed before the file offer could be installed");
                            continue;
                        }
                        let result = {
                            let _lock = shared.write_lock.lock().unwrap_or_else(|e| e.into_inner());
                            provider::install(promise.clone()).map(|(count, owner)| {
                                provider_owner = Some((count, owner));
                                shared.last_self_change_count.store(count, Ordering::Release);
                                *shared.last_self_fp.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            })
                        };
                        if let Err(err) = result {
                            tracing::warn!(%err, "pasteboard promise unavailable; fetching real paths");
                            promise.use_eager_fallback();
                            let _ = promise.request();
                        }
                    }
                    provider::service_callbacks();

                    let (cur_count, is_self, expected_fp) = {
                        let _wlock = shared.write_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let c = autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount());
                        let self_c = shared.last_self_change_count.load(Ordering::Acquire);
                        let fp = *shared
                            .last_self_fp
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        (c, c == self_c, fp)
                    };

                    if cur_count != last_seen {
                        last_seen = cur_count;
                        if provider_owner.as_ref().is_some_and(|(count, _)| *count != cur_count) {
                            provider_owner = None;
                        }
                        if !is_self {
                            let fp_matched = if let Some(expected) = expected_fp {
                                match read_pasteboard_marked() {
                                    // The same content with another mark than Seam wrote
                                    // is a new copy.
                                    Ok(Some(ref current))
                                        if current.private == expected.1
                                            && quick_content_fingerprint(&current.content)
                                                == expected.0 =>
                                    {
                                        let _wlock = shared
                                            .write_lock
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        let fp_slot = shared
                                            .last_self_fp
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if *fp_slot == Some(expected) {
                                            shared
                                                .last_self_change_count
                                                .store(cur_count, Ordering::Release);
                                        }
                                        true
                                    }
                                    Ok(_) => {
                                        let _wlock = shared
                                            .write_lock
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        let mut fp_slot = shared
                                            .last_self_fp
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if *fp_slot == Some(expected) {
                                            *fp_slot = None;
                                        }
                                        false
                                    }
                                    Err(_) => false,
                                }
                            } else {
                                false
                            };
                            if !fp_matched {
                                on_change();
                            }
                        }
                    }
                }
            })?;

        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok(())
    }

    fn stop_watch(&self) {
        self.shared.stop.store(true, Ordering::Release);
        {
            let _guard = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.shared.stop_cv.notify_all();
        }
        if let Some(handle) = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}
