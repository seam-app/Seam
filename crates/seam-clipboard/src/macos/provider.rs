//! General pasteboard file URL promises, fulfilled by an AppKit item data provider.
//! The receiver communicates its destination through the Carbon Pasteboard Manager.
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_app_kit::{
    NSPasteboard, NSPasteboardItem, NSPasteboardItemDataProvider, NSPasteboardTypeFileURL,
};
use objc2_foundation::{NSArray, NSData, NSObject, NSObjectProtocol, NSString, NSURL};

use crate::{unique_destination_path, FilePromise};

const URL_PROMISE: &str = "com.apple.pasteboard.promised-file-url";
const CONTENT_TYPE: &str = "com.apple.pasteboard.promised-file-content-type";
pub(super) const MARKER: &str = "one.seam.file-promise";

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn PasteboardCreate(name: *const NSString, out: *mut *const c_void) -> i32;
    fn PasteboardCopyPasteLocation(pb: *const c_void, out: *mut *const NSURL) -> i32;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: *const c_void);
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
}

/// Service pending pasteboard messages on the thread that installed the provider.
pub(super) fn service_callbacks() {
    autoreleasepool(|_| unsafe {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, 0);
    });
}

fn paste_location() -> Option<PathBuf> {
    // Pasteboard.h marks these Carbon calls as non-thread-safe. Item providers can be
    // invoked concurrently; keep only the short destination lookup inside this lock.
    static LOCATION_LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCATION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let name = NSString::from_str("com.apple.pasteboard.clipboard");
    unsafe {
        // CFString/NSString and CFURL/NSURL are toll-free bridged. Both Create and Copy return
        // +1 owned references. Copy the path while the URL is live, then balance each retain.
        let mut pb = std::ptr::null();
        if PasteboardCreate(&*name, &mut pb) != 0 || pb.is_null() {
            return None;
        }
        let mut url = std::ptr::null();
        let status = PasteboardCopyPasteLocation(pb, &mut url);
        CFRelease(pb);
        if status != 0 || url.is_null() {
            return None;
        }
        let path = (*url)
            .isFileURL()
            .then(|| (*url).path())
            .flatten()
            .map(|s| PathBuf::from(s.to_string()));
        CFRelease(url.cast());
        path
    }
}

struct Item {
    promise: Arc<FilePromise>,
    root: usize,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Item]
    #[name = "SeamFilePasteboardProvider"]
    struct Provider;
    unsafe impl NSObjectProtocol for Provider {}
    unsafe impl NSPasteboardItemDataProvider for Provider {
        #[unsafe(method(pasteboard:item:provideDataForType:))]
        fn provide(&self, _pb: Option<&NSPasteboard>, item: &NSPasteboardItem, kind: &NSString) {
            autoreleasepool(|_| {
                let source = self.ivars();
                let result = if kind.to_string() == URL_PROMISE {
                    match paste_location() {
                        Some(dir) => fulfill(&source.promise, source.root, &dir),
                        None => staged(source),
                    }
                } else {
                    staged(source)
                };
                match result {
                    Ok(path) => {
                        let url =
                            NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                        if let Some(value) = url.absoluteString() {
                            item.setData_forType(
                                &NSData::with_bytes(value.to_string().as_bytes()),
                                kind,
                            );
                        }
                    }
                    Err(err) => tracing::warn!(%err, "failed to fulfill pasteboard file promise"),
                }
            });
        }
    }
);

fn staged(source: &Item) -> Result<PathBuf> {
    source
        .promise
        .paths()?
        .get(source.root)
        .cloned()
        .ok_or_else(|| anyhow!("missing promised root"))
}

fn fulfill(promise: &FilePromise, root: usize, dir: &Path) -> Result<PathBuf> {
    let name = &promise.roots()[root];
    promise.request()?;
    // A private sibling scratch directory keeps partial content out of the final tree.
    let scratch = tempfile::Builder::new()
        .prefix(".seam-paste-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dir)?;
    let mut buf = vec![0; 256 * 1024];
    for (index, entry) in promise.entries.iter().enumerate() {
        let path = Path::new(&entry.rel_path);
        if !path.starts_with(name) {
            continue;
        }
        let target = scratch.path().join(path);
        if entry.is_dir {
            fs::create_dir(&target)?;
            continue;
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;
        let mut offset = 0;
        loop {
            let n = promise.read_at(index, offset, &mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            offset += n as u64;
        }
    }
    promise.paths()?; // Also requires verified completion for directory-only offers.
    let src = scratch.path().join(name);
    loop {
        let dest = unique_destination_path(dir, name);
        match crate::sanitize::rename_to_free_path(&src, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Keep explicit +1 references on the pasteboard owner thread until the next publication.
pub(super) struct Owner {
    _providers: Vec<Retained<Provider>>,
}

pub(super) fn install(promise: Arc<FilePromise>) -> Result<(isize, Owner)> {
    autoreleasepool(|_| {
        let pb = NSPasteboard::generalPasteboard();
        let url = NSString::from_str(URL_PROMISE);
        let types = NSArray::from_slice(&[&*url, unsafe { NSPasteboardTypeFileURL }]);
        let mut objects = Vec::new();
        let mut providers = Vec::new();
        for (root, entry) in promise
            .entries
            .iter()
            .filter(|e| !e.rel_path.contains('/'))
            .enumerate()
        {
            let item = NSPasteboardItem::new();
            let provider = Provider::alloc().set_ivars(Item {
                promise: promise.clone(),
                root,
            });
            let provider: Retained<Provider> = unsafe { msg_send![super(provider), init] };
            let object = ProtocolObject::from_ref(&*provider);
            let uti = if entry.is_dir {
                "public.folder"
            } else {
                "public.data"
            };
            if !item.setData_forType(
                &NSData::with_bytes(uti.as_bytes()),
                &NSString::from_str(CONTENT_TYPE),
            ) || !item.setData_forType(&NSData::with_bytes(&[1]), &NSString::from_str(MARKER))
                || !item.setDataProvider_forTypes(object, &types)
            {
                bail!("cannot register file URL promise");
            }
            providers.push(provider);
            objects.push(ProtocolObject::from_retained(item));
        }
        pb.clearContents();
        if !pb.writeObjects(&NSArray::from_retained_slice(&objects)) {
            bail!("cannot publish file URL promises");
        }
        Ok((
            pb.changeCount(),
            Owner {
                _providers: providers,
            },
        ))
    })
}
