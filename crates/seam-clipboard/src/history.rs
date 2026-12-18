//! Clipboard history: what this computer's clipboard held lately, so it can be put back.
//!
//! Pure bookkeeping with no threads, no clock and no system calls: the caller passes the time in
//! and takes the thumbnail work out. Three promises are kept here and nowhere else:
//!
//! - **Off means empty.** While the history is off nothing is stored, and switching it off drops
//!   everything, also the fingerprints of refused secrets.
//! - **A secret is never stored.** Content its owner marked as private goes to
//!   [`ClipboardHistory::refuse`], which keeps only a hash, so the same content is also refused
//!   when it comes back without its mark.
//! - **Memory is bounded** by [`HistoryLimits`]: the number of items, the bytes of one item, the
//!   bytes of all of them, and their age.
//!
//! No type here prints content in its `Debug` output.

use std::collections::VecDeque;
use std::fmt;
use std::io::Cursor;
use std::sync::Arc;

use anyhow::{bail, Result};

use crate::{validate_png_bytes, ClipboardContent};

/// Longest side of a thumbnail in pixels.
pub const THUMBNAIL_SIDE: u32 = 128;
/// A 128 x 128 RGBA picture that does not compress at all still fits.
const MAX_THUMBNAIL_BYTES: usize = 80 * 1024;
/// An interlaced picture cannot be read row by row; above this it goes without a thumbnail.
const MAX_INTERLACED_PIXELS: u64 = 4 * 1024 * 1024;
/// Memory the PNG decoder itself may allocate while streaming a thumbnail (row buffers + chunks).
const MAX_THUMBNAIL_DECODER_BYTES: usize = 4 * 1024 * 1024;
const PREVIEW_CHARS: usize = 240;
/// How much of a text is looked at for the preview: a text can start with megabytes of spaces.
const PREVIEW_SCAN_CHARS: usize = 8 * 1024;
/// How many refused secrets are remembered, as hashes.
const MAX_REFUSED: usize = 64;
/// Bookkeeping charged per item on top of its content.
const ITEM_OVERHEAD: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    pub items: usize,
    /// Content, previews and thumbnails of all items together.
    pub total_bytes: usize,
    /// Content of one item. A larger one is listed, but cannot be put back.
    pub item_bytes: usize,
    pub max_age_ms: u64,
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            items: 20,
            total_bytes: 64 * 1024 * 1024,
            item_bytes: 16 * 1024 * 1024,
            max_age_ms: 8 * 60 * 60 * 1000,
        }
    }
}

/// Where an item was copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistorySource {
    ThisComputer,
    /// Another computer of the Space, by its id. The caller knows its name.
    Computer(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryKind {
    Text,
    Image,
}

/// Identity of a piece of content. Two copies of the same text are the same item, whatever
/// formatting or line endings came with them.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct HistoryKey([u8; 32]);

impl HistoryKey {
    /// `None` for content the history does not keep: files, and nothing at all.
    pub fn of(content: &ClipboardContent) -> Option<Self> {
        let mut hasher = blake3::Hasher::new();
        match content {
            ClipboardContent::Text { plain, html } => {
                if !plain.is_empty() {
                    hasher.update(b"seam-history-v1:text");
                    hash_with_unix_line_ends(&mut hasher, plain.as_bytes());
                } else {
                    let html = html.as_deref().filter(|html| !html.is_empty())?;
                    hasher.update(b"seam-history-v1:html");
                    hasher.update(html.as_bytes());
                }
            }
            ClipboardContent::Image { png } => {
                if png.is_empty() {
                    return None;
                }
                hasher.update(b"seam-history-v1:image");
                hasher.update(png);
            }
            ClipboardContent::Files { .. } => return None,
        }
        Some(Self(*hasher.finalize().as_bytes()))
    }
}

impl fmt::Debug for HistoryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HistoryKey(..)")
    }
}

/// Windows writes CRLF where the others write LF, and a text changes between the two on its way.
fn hash_with_unix_line_ends(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let mut from = 0;
    for (at, pair) in bytes.windows(2).enumerate() {
        if pair == b"\r\n" {
            hasher.update(&bytes[from..at]);
            from = at + 1;
        }
    }
    hasher.update(&bytes[from..]);
}

/// Content made ready for the history. Hashing and the preview cost time on a large copy, so this
/// is done before any lock is taken.
pub struct HistoryCandidate {
    key: HistoryKey,
    kind: HistoryKind,
    preview: String,
    bytes: usize,
    size: Option<(u32, u32)>,
    content: Arc<ClipboardContent>,
}

impl HistoryCandidate {
    /// `None` for content the history does not keep: files, and nothing at all.
    pub fn new(content: Arc<ClipboardContent>) -> Option<Self> {
        let key = HistoryKey::of(&content)?;
        let (kind, preview, size) = match &*content {
            ClipboardContent::Text { plain, .. } => (HistoryKind::Text, preview_of(plain), None),
            ClipboardContent::Image { png } => {
                (HistoryKind::Image, String::new(), validate_png_bytes(png).ok())
            }
            ClipboardContent::Files { .. } => return None,
        };
        Some(Self { key, kind, preview, bytes: content.inline_len(), size, content })
    }

    pub fn key(&self) -> HistoryKey {
        self.key
    }
}

impl fmt::Debug for HistoryCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HistoryCandidate(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Added(u64),
    /// The same content was already in the list; it is now the newest item.
    Moved(u64),
    /// This content was marked private before.
    Refused,
    /// The history is off, or the clipboard still holds what it held.
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RestoreError {
    #[error("This item is no longer in the history.")]
    Gone,
    #[error("This item was too large to keep.")]
    TooLarge,
}

/// One line of the list.
#[derive(Clone)]
pub struct HistoryItem {
    pub id: u64,
    pub kind: HistoryKind,
    /// The start of a text on one line, without control characters. Empty for an image.
    pub preview: String,
    pub source: HistorySource,
    pub at_ms: u64,
    pub bytes: usize,
    /// Width and height of an image.
    pub size: Option<(u32, u32)>,
    /// PNG.
    pub thumbnail: Option<Arc<Vec<u8>>>,
    /// `false`: too large to keep, only the preview is here.
    pub restorable: bool,
}

impl fmt::Debug for HistoryItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryItem").field("id", &self.id).finish_non_exhaustive()
    }
}

struct Entry {
    id: u64,
    key: HistoryKey,
    kind: HistoryKind,
    preview: String,
    source: HistorySource,
    at_ms: u64,
    bytes: usize,
    size: Option<(u32, u32)>,
    thumbnail: Option<Arc<Vec<u8>>>,
    wants_thumbnail: bool,
    content: Option<Arc<ClipboardContent>>,
}

impl Entry {
    fn charge(&self) -> usize {
        ITEM_OVERHEAD
            + self.preview.len()
            + self.thumbnail.as_ref().map_or(0, |png| png.len())
            + self.content.as_ref().map_or(0, |content| content.inline_len())
    }
}

/// A picture that still needs its thumbnail. Made away from the store, because decoding a large
/// picture takes a noticeable fraction of a second.
pub struct ThumbnailJob {
    pub id: u64,
    content: Arc<ClipboardContent>,
}

impl ThumbnailJob {
    /// `None` when the picture cannot be read.
    pub fn run(&self) -> Option<Vec<u8>> {
        let ClipboardContent::Image { png } = &*self.content else { return None };
        // The bytes may come from another program or another computer.
        std::panic::catch_unwind(|| thumbnail_png(png).ok()).ok().flatten()
    }
}

/// The history of one computer. Newest item first.
pub struct ClipboardHistory {
    limits: HistoryLimits,
    enabled: bool,
    items: VecDeque<Entry>,
    refused: VecDeque<HistoryKey>,
    /// What the clipboard holds as far as the history knows. Systems announce a clipboard change
    /// more than once, and a removed item must not come back because of that.
    last_seen: Option<HistoryKey>,
    /// A picture too large to keep, held only until its thumbnail is made.
    large_source: Option<ThumbnailJob>,
    next_id: u64,
    revision: u64,
}

impl fmt::Debug for ClipboardHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardHistory").field("enabled", &self.enabled).finish_non_exhaustive()
    }
}

impl Default for ClipboardHistory {
    fn default() -> Self {
        Self::new(HistoryLimits::default())
    }
}

impl ClipboardHistory {
    pub fn new(limits: HistoryLimits) -> Self {
        Self {
            limits,
            enabled: false,
            items: VecDeque::new(),
            refused: VecDeque::new(),
            last_seen: None,
            large_source: None,
            next_id: 1,
            revision: 0,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Switching off wipes. Returns whether anything changed.
    pub fn set_enabled(&mut self, enabled: bool) -> bool {
        if self.enabled == enabled {
            return false;
        }
        self.enabled = enabled;
        self.wipe();
        true
    }

    /// Forget everything, also the refused secrets: leaving the Space, quitting, switching off.
    pub fn wipe(&mut self) {
        self.items = VecDeque::new();
        self.refused = VecDeque::new();
        self.last_seen = None;
        self.large_source = None;
        self.revision += 1;
    }

    /// "Clear all". What was refused stays refused, and what the clipboard still holds does not
    /// return to the list by itself.
    pub fn clear(&mut self) -> bool {
        self.large_source = None;
        if self.items.is_empty() {
            return false;
        }
        self.items = VecDeque::new();
        self.revision += 1;
        true
    }

    /// Changes whenever the list does.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Bytes charged against [`HistoryLimits::total_bytes`].
    pub fn memory(&self) -> usize {
        self.items.iter().map(Entry::charge).sum()
    }

    /// The clipboard now holds `candidate`, copied on `source`.
    pub fn record(&mut self, candidate: HistoryCandidate, source: HistorySource, now_ms: u64) -> Recorded {
        if !self.enabled {
            return Recorded::Ignored;
        }
        self.expire(now_ms);
        let HistoryCandidate { key, kind, preview, bytes, size, content } = candidate;
        if self.refused.contains(&key) {
            self.last_seen = Some(key);
            return Recorded::Refused;
        }
        if self.last_seen == Some(key) {
            return Recorded::Ignored;
        }
        self.last_seen = Some(key);

        let before = self.take(|entry| entry.key == key);
        let (id, moved) = match &before {
            Some(entry) => (entry.id, true),
            None => {
                let id = self.next_id;
                self.next_id += 1;
                (id, false)
            }
        };
        let keep = bytes <= self.limits.item_bytes;
        let thumbnail = before.and_then(|entry| entry.thumbnail);
        let wants_thumbnail = kind == HistoryKind::Image && thumbnail.is_none();
        if wants_thumbnail && !keep {
            self.large_source = Some(ThumbnailJob { id, content: Arc::clone(&content) });
        }
        self.items.push_front(Entry {
            id,
            key,
            kind,
            preview,
            source,
            at_ms: now_ms,
            bytes,
            size,
            thumbnail,
            wants_thumbnail: wants_thumbnail && keep,
            content: keep.then_some(content),
        });
        self.enforce_limits();
        self.revision += 1;
        if moved { Recorded::Moved(id) } else { Recorded::Added(id) }
    }

    /// The clipboard now holds content its owner marked as private. Returns whether the list
    /// changed: an item with the same content goes away.
    pub fn refuse(&mut self, key: HistoryKey) -> bool {
        if !self.enabled {
            return false;
        }
        self.last_seen = Some(key);
        self.refused.retain(|known| *known != key);
        self.refused.push_front(key);
        self.refused.truncate(MAX_REFUSED);
        let removed = self.take(|entry| entry.key == key).is_some();
        if removed {
            self.revision += 1;
        }
        removed
    }

    /// The clipboard now holds something the history does not keep, such as files. A copy of the
    /// item that was there before is a new copy again.
    pub fn saw_something_else(&mut self) {
        self.last_seen = None;
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let removed = self.take(|entry| entry.id == id).is_some();
        if removed {
            self.revision += 1;
        }
        removed
    }

    /// The content of an item that is about to be put back on the clipboard. The item becomes the
    /// newest one right away and keeps its origin: the system's notice about that write then
    /// changes nothing, and a copy made after it lands above it.
    pub fn restore(&mut self, id: u64, now_ms: u64) -> Result<Arc<ClipboardContent>, RestoreError> {
        self.expire(now_ms);
        let at = self.items.iter().position(|entry| entry.id == id).ok_or(RestoreError::Gone)?;
        let content = self.items[at].content.clone().ok_or(RestoreError::TooLarge)?;
        if let Some(mut entry) = self.items.remove(at) {
            entry.at_ms = now_ms;
            self.last_seen = Some(entry.key);
            self.items.push_front(entry);
            self.revision += 1;
        }
        Ok(content)
    }

    /// The clipboard now holds `key`, and it is not to be listed.
    pub fn saw(&mut self, key: HistoryKey) {
        if self.enabled {
            self.last_seen = Some(key);
        }
    }

    pub fn last_seen(&self) -> Option<HistoryKey> {
        self.last_seen
    }

    pub fn set_last_seen(&mut self, key: Option<HistoryKey>) {
        if self.enabled {
            self.last_seen = key;
        }
    }

    pub fn has_refused(&self) -> bool {
        !self.refused.is_empty()
    }

    pub fn is_refused(&self, key: HistoryKey) -> bool {
        self.refused.contains(&key)
    }

    /// Drop what is older than the limit. Returns whether the list changed.
    pub fn expire(&mut self, now_ms: u64) -> bool {
        let before = self.items.len();
        for entry in &mut self.items {
            // The clock was set back: count the age from now, so the item still ends.
            entry.at_ms = entry.at_ms.min(now_ms);
        }
        let max_age_ms = self.limits.max_age_ms;
        self.items.retain(|entry| now_ms - entry.at_ms < max_age_ms);
        self.forget_orphaned_source();
        let changed = self.items.len() != before;
        if changed {
            self.revision += 1;
        }
        changed
    }

    /// Newest first.
    pub fn list(&mut self, now_ms: u64) -> Vec<HistoryItem> {
        self.expire(now_ms);
        self.items
            .iter()
            .map(|entry| HistoryItem {
                id: entry.id,
                kind: entry.kind,
                preview: entry.preview.clone(),
                source: entry.source.clone(),
                at_ms: entry.at_ms,
                bytes: entry.bytes,
                size: entry.size,
                thumbnail: entry.thumbnail.clone(),
                restorable: entry.content.is_some(),
            })
            .collect()
    }

    /// The next picture without a thumbnail. Each one is handed out once.
    pub fn take_thumbnail_job(&mut self) -> Option<ThumbnailJob> {
        if let Some(job) = self.large_source.take() {
            return Some(job);
        }
        let entry = self.items.iter_mut().find(|entry| entry.wants_thumbnail)?;
        entry.wants_thumbnail = false;
        Some(ThumbnailJob { id: entry.id, content: Arc::clone(entry.content.as_ref()?) })
    }

    /// `false` when the item is gone meanwhile.
    pub fn set_thumbnail(&mut self, id: u64, png: Vec<u8>) -> bool {
        if png.len() > MAX_THUMBNAIL_BYTES {
            return false;
        }
        let Some(entry) = self.items.iter_mut().find(|entry| entry.id == id) else { return false };
        entry.thumbnail = Some(Arc::new(png));
        self.enforce_limits();
        self.revision += 1;
        true
    }

    fn take(&mut self, matches: impl Fn(&Entry) -> bool) -> Option<Entry> {
        let at = self.items.iter().position(matches)?;
        let entry = self.items.remove(at);
        self.forget_orphaned_source();
        entry
    }

    fn enforce_limits(&mut self) {
        self.items.truncate(self.limits.items);
        let mut total = self.memory();
        while total > self.limits.total_bytes {
            let Some(oldest) = self.items.pop_back() else { break };
            total -= oldest.charge();
        }
        self.forget_orphaned_source();
    }

    fn forget_orphaned_source(&mut self) {
        if let Some(job) = &self.large_source {
            if !self.items.iter().any(|entry| entry.id == job.id) {
                self.large_source = None;
            }
        }
    }
}

/// The start of `text` on one line. Characters that would act on the text around them instead of
/// showing up are left out: controls, and the ones that reverse the writing direction.
fn preview_of(text: &str) -> String {
    let mut out = String::new();
    let mut chars = 0;
    let mut gap = false;
    for (seen, c) in text.chars().enumerate() {
        if seen >= PREVIEW_SCAN_CHARS {
            trim_truncated_end(&mut out);
            out.push('…');
            break;
        }
        if c.is_whitespace() {
            gap = !out.is_empty();
            continue;
        }
        if c.is_control() || acts_on_its_surroundings(c) {
            continue;
        }
        let needed = if gap { 2 } else { 1 };
        if chars + needed > PREVIEW_CHARS {
            trim_truncated_end(&mut out);
            out.push('…');
            break;
        }
        if gap {
            out.push(' ');
            gap = false;
        }
        out.push(c);
        chars += needed;
    }
    out
}

/// Avoid ending a truncated preview with a dangling ZWJ or half of a regional-indicator flag.
fn trim_truncated_end(out: &mut String) {
    while out.ends_with('\u{200D}') {
        out.pop();
    }
    let trailing_ri = out.chars().rev().take_while(|c| ('\u{1F1E6}'..='\u{1F1FF}').contains(c)).count();
    if trailing_ri % 2 == 1 {
        out.pop();
    }
}

fn acts_on_its_surroundings(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}'     // direction embeddings and overrides
            | '\u{2066}'..='\u{2069}' // direction isolates
            | '\u{200B}' | '\u{2060}' | '\u{FEFF}' // nothing to see
            | '\u{FFF9}'..='\u{FFFB}' // ruby annotations
            | '\u{E0000}'..='\u{E007F}' // invisible tags
    )
}

/// A small PNG of `png`, read row by row so a large picture never sits in memory decoded.
/// Everything but the pixels (metadata, animation) is dropped on the way.
pub fn thumbnail_png(png: &[u8]) -> Result<Vec<u8>> {
    let (width, height) = validate_png_bytes(png)?;
    let limits = png::Limits { bytes: MAX_THUMBNAIL_DECODER_BYTES };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png), limits);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight {
        bail!("unexpected bit depth");
    }
    let mut small = Downscaler::new(width, height, color.samples());
    if reader.info().interlaced {
        if u64::from(width) * u64::from(height) > MAX_INTERLACED_PIXELS {
            bail!("interlaced picture too large");
        }
        let mut pixels = vec![0; reader.output_buffer_size().unwrap_or(0)];
        let frame = reader.next_frame(&mut pixels)?;
        for row in pixels.chunks_exact(frame.line_size.max(1)).take(frame.height as usize) {
            small.push_row(row);
        }
    } else {
        while let Some(row) = reader.next_row()? {
            small.push_row(row.data());
        }
    }
    small.encode()
}

/// Averages every source pixel into the target pixel it falls in, weighted by its opacity.
struct Downscaler {
    width: usize,
    height: usize,
    out_width: usize,
    out_height: usize,
    samples: usize,
    next_row: usize,
    /// Red, green, blue (times alpha), alpha, pixel count.
    cells: Vec<[u64; 5]>,
}

impl Downscaler {
    fn new(width: u32, height: u32, samples: usize) -> Self {
        let longest = width.max(height).max(1);
        let scaled = |side: u32| {
            if longest <= THUMBNAIL_SIDE {
                side as usize
            } else {
                ((u64::from(side) * u64::from(THUMBNAIL_SIDE)).div_ceil(u64::from(longest)) as usize).max(1)
            }
        };
        let (out_width, out_height) = (scaled(width), scaled(height));
        Self {
            width: width as usize,
            height: height as usize,
            out_width,
            out_height,
            samples,
            next_row: 0,
            cells: vec![[0; 5]; out_width * out_height],
        }
    }

    fn push_row(&mut self, row: &[u8]) {
        if self.next_row >= self.height {
            return;
        }
        let line = self.next_row * self.out_height / self.height * self.out_width;
        self.next_row += 1;
        for (x, pixel) in row.chunks_exact(self.samples).take(self.width).enumerate() {
            let (r, g, b, a) = match *pixel {
                [v] => (v, v, v, 255),
                [v, a] => (v, v, v, a),
                [r, g, b] => (r, g, b, 255),
                [r, g, b, a] => (r, g, b, a),
                _ => return,
            };
            let a = u64::from(a);
            let cell = &mut self.cells[line + x * self.out_width / self.width];
            cell[0] += u64::from(r) * a;
            cell[1] += u64::from(g) * a;
            cell[2] += u64::from(b) * a;
            cell[3] += a;
            cell[4] += 1;
        }
    }

    fn encode(self) -> Result<Vec<u8>> {
        let mut pixels = Vec::with_capacity(self.cells.len() * 4);
        for [r, g, b, a, count] in self.cells {
            let color = |sum: u64| sum.checked_div(a).unwrap_or(0) as u8;
            pixels.extend_from_slice(&[color(r), color(g), color(b), a.checked_div(count).unwrap_or(0) as u8]);
        }
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.out_width as u32, self.out_height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&pixels)?;
        writer.finish()?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
