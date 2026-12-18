use std::collections::HashSet;

use super::*;

const HOUR: u64 = 60 * 60 * 1000;

fn text(plain: &str) -> Arc<ClipboardContent> {
    Arc::new(ClipboardContent::Text { plain: plain.into(), html: None })
}

fn rich(plain: &str, html: &str) -> Arc<ClipboardContent> {
    Arc::new(ClipboardContent::Text { plain: plain.into(), html: Some(html.into()) })
}

fn encode(width: u32, height: u32, color: png::ColorType, pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(pixels).unwrap();
    writer.finish().unwrap();
    out
}

fn picture(width: u32, height: u32, rgba: [u8; 4]) -> Arc<ClipboardContent> {
    let pixels = rgba.repeat((width * height) as usize);
    Arc::new(ClipboardContent::Image { png: encode(width, height, png::ColorType::Rgba, &pixels) })
}

fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    (info.width, info.height, pixels)
}

fn on() -> ClipboardHistory {
    let mut history = ClipboardHistory::default();
    history.set_enabled(true);
    history
}

fn copy(history: &mut ClipboardHistory, content: &Arc<ClipboardContent>, now_ms: u64) -> Recorded {
    let candidate = HistoryCandidate::new(Arc::clone(content)).expect("content");
    history.record(candidate, HistorySource::ThisComputer, now_ms)
}

fn previews(history: &mut ClipboardHistory, now_ms: u64) -> Vec<String> {
    history.list(now_ms).into_iter().map(|item| item.preview).collect()
}

#[test]
fn off_by_default_and_then_nothing_is_kept() {
    let mut history = ClipboardHistory::default();
    assert!(!history.enabled());
    assert_eq!(copy(&mut history, &text("a"), 0), Recorded::Ignored);
    assert!(history.list(0).is_empty());
    assert_eq!(history.memory(), 0);
}

#[test]
fn the_newest_copy_comes_first_and_the_list_ends_at_twenty() {
    let mut history = on();
    for n in 0..25 {
        copy(&mut history, &text(&format!("copy {n}")), n);
    }
    let expected: Vec<String> = (5..25).rev().map(|n| format!("copy {n}")).collect();
    assert_eq!(previews(&mut history, 25), expected);
}

#[test]
fn the_same_text_again_moves_up_and_takes_the_newest_formatting() {
    let mut history = on();
    let Recorded::Added(first) = copy(&mut history, &rich("one\r\ntwo", "<b>old</b>"), 1) else { panic!() };
    copy(&mut history, &text("between"), 2);
    assert_eq!(copy(&mut history, &rich("one\ntwo", "<i>new</i>"), 3), Recorded::Moved(first));
    assert_eq!(previews(&mut history, 3), ["one two", "between"]);
    assert_eq!(history.list(3)[0].at_ms, 3);
    assert_eq!(*history.restore(first, 3).unwrap(), *rich("one\ntwo", "<i>new</i>"));
}

#[test]
fn line_ends_are_the_only_difference_that_does_not_count() {
    let key = |plain: &str| HistoryKey::of(&text(plain)).unwrap();
    assert!(key("a\r\nb\r\n") == key("a\nb\n"));
    assert!(key("a\r\r\nb") != key("a\nb"));
    for other in ["a\rb\n", "a b\n", "a\nb", "a\nb\n ", "A\nb\n", ""] {
        if let Some(other) = HistoryKey::of(&text(other)) {
            assert!(other != key("a\nb\n"));
        }
    }
    let html = HistoryKey::of(&rich("", "a\nb\n")).unwrap();
    assert!(html != key("a\nb\n"));
}

#[test]
fn a_repeated_notice_changes_nothing_and_does_not_bring_a_removed_item_back() {
    let mut history = on();
    let Recorded::Added(id) = copy(&mut history, &text("a"), 1) else { panic!() };
    let revision = history.revision();
    assert_eq!(copy(&mut history, &text("a"), 2), Recorded::Ignored);
    assert_eq!(history.revision(), revision);
    assert!(history.remove(id));
    assert!(!history.remove(id));
    assert_eq!(copy(&mut history, &text("a"), 3), Recorded::Ignored);
    assert!(history.is_empty());

    copy(&mut history, &text("b"), 4);
    assert!(matches!(copy(&mut history, &text("a"), 5), Recorded::Added(new) if new != id));
    assert!(history.clear());
    assert!(!history.clear());
    assert_eq!(copy(&mut history, &text("a"), 6), Recorded::Ignored);
    history.saw_something_else();
    assert!(matches!(copy(&mut history, &text("a"), 7), Recorded::Added(_)));
}

#[test]
fn files_and_nothing_are_not_candidates() {
    for content in [
        ClipboardContent::Text { plain: String::new(), html: None },
        ClipboardContent::Text { plain: String::new(), html: Some(String::new()) },
        ClipboardContent::Image { png: Vec::new() },
        ClipboardContent::Files { paths: vec!["a.txt".into()] },
    ] {
        assert!(HistoryCandidate::new(Arc::new(content)).is_none());
    }
}

#[test]
fn a_secret_is_never_listed_and_takes_its_copy_with_it() {
    let mut history = on();
    let secret = text("hunter2");
    copy(&mut history, &secret, 1);
    copy(&mut history, &text("other"), 2);
    assert!(history.refuse(HistoryKey::of(&secret).unwrap()));
    assert_eq!(previews(&mut history, 2), ["other"]);

    // The same content without its mark, also after other copies and after "Clear all".
    copy(&mut history, &text("more"), 3);
    assert_eq!(copy(&mut history, &secret, 4), Recorded::Refused);
    history.clear();
    copy(&mut history, &text("even more"), 5);
    assert_eq!(copy(&mut history, &secret, 6), Recorded::Refused);
    assert_eq!(previews(&mut history, 6), ["even more"]);
}

#[test]
fn only_so_many_refused_hashes_are_remembered() {
    let mut history = on();
    for n in 0..MAX_REFUSED + 10 {
        history.refuse(HistoryKey::of(&text(&format!("secret {n}"))).unwrap());
    }
    assert_eq!(history.refused.len(), MAX_REFUSED);
    assert_eq!(copy(&mut history, &text("secret 73"), 1), Recorded::Refused);
}

#[test]
fn switching_off_drops_everything_and_on_again_starts_empty() {
    let mut history = on();
    copy(&mut history, &text("a"), 1);
    history.refuse(HistoryKey::of(&text("s")).unwrap());
    assert!(history.set_enabled(false));
    assert!(!history.set_enabled(false));
    assert!(history.items.is_empty() && history.refused.is_empty() && history.last_seen.is_none());
    assert!(!history.refuse(HistoryKey::of(&text("s")).unwrap()));
    assert!(history.refused.is_empty(), "nothing is remembered while off");
    history.set_enabled(true);
    assert!(history.list(2).is_empty());
    // What was copied before switching on can be copied again.
    assert!(matches!(copy(&mut history, &text("a"), 3), Recorded::Added(_)));
}

#[test]
fn items_end_after_eight_hours_also_when_the_clock_moves() {
    let mut history = on();
    let start = 100 * HOUR;
    copy(&mut history, &text("old"), start);
    copy(&mut history, &text("young"), start + HOUR);
    assert_eq!(history.list(start + 8 * HOUR - 1).len(), 2);
    assert_eq!(previews(&mut history, start + 8 * HOUR), ["young"]);
    // Set back by a day: the item lives at most eight hours from here, not thirty-two.
    let back = start - 24 * HOUR;
    assert_eq!(history.list(back).len(), 1);
    assert!(history.expire(back + 8 * HOUR));
    assert!(history.is_empty());
}

#[test]
fn an_item_over_the_cap_is_listed_but_cannot_be_put_back() {
    let mut history = ClipboardHistory::new(HistoryLimits { item_bytes: 10, ..HistoryLimits::default() });
    history.set_enabled(true);
    let Recorded::Added(id) = copy(&mut history, &text("exactly 10"), 1) else { panic!() };
    assert!(history.restore(id, 1).is_ok());
    let Recorded::Added(id) = copy(&mut history, &text("one more 11"), 1) else { panic!() };
    assert_eq!(history.restore(id, 1).unwrap_err(), RestoreError::TooLarge);
    let item = &history.list(1)[0];
    assert!(!item.restorable);
    assert_eq!(item.bytes, 11);
    assert!(history.items[0].content.is_none());
}

#[test]
fn the_total_cap_drops_the_oldest_items() {
    let limits = HistoryLimits { total_bytes: 10_000, item_bytes: 4_000, ..HistoryLimits::default() };
    let mut history = ClipboardHistory::new(limits);
    history.set_enabled(true);
    for n in 0..4 {
        copy(&mut history, &text(&n.to_string().repeat(3_000)), n);
        assert!(history.memory() <= limits.total_bytes);
    }
    assert_eq!(history.len(), 2);
    assert!(previews(&mut history, 4)[0].starts_with('3'));
}

#[test]
fn putting_back_moves_up_without_a_duplicate_and_keeps_the_origin() {
    let mut history = on();
    let from = HistorySource::Computer("Studio".into());
    let Recorded::Added(id) =
        history.record(HistoryCandidate::new(text("a")).unwrap(), from.clone(), 1)
    else {
        panic!()
    };
    copy(&mut history, &text("b"), 2);
    assert_eq!(*history.restore(id, 3).unwrap(), *text("a"));
    // The system's own notice about that write.
    assert_eq!(copy(&mut history, &text("a"), 4), Recorded::Ignored);
    let items = history.list(4);
    assert_eq!(items.iter().map(|item| item.preview.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!((items[0].id, &items[0].source, items[0].at_ms), (id, &from, 3));

    history.remove(id);
    assert_eq!(history.restore(id, 5).unwrap_err(), RestoreError::Gone);
}

#[test]
fn a_preview_is_one_short_harmless_line() {
    assert_eq!(preview_of("  a\r\n\t b\u{2028}c  "), "a b c");
    assert_eq!(preview_of("x\u{202E}gnp.exe\u{2066}\u{0}\u{1b}[31m"), "xgnp.exe[31m");
    assert_eq!(preview_of(" \n\t "), "");
    assert_eq!(preview_of("<img src=x onerror=alert(1)>"), "<img src=x onerror=alert(1)>");
    assert_eq!(preview_of("👩‍👩‍👧 שלום"), "👩‍👩‍👧 שלום");
    let long = preview_of(&"я".repeat(10_000_000));
    assert_eq!(long.chars().count(), PREVIEW_CHARS + 1);
    assert!(long.ends_with('…'));
    assert!(!preview_of(&"я".repeat(PREVIEW_CHARS)).ends_with('…'));
    assert_eq!(preview_of(&(" ".repeat(50_000_000) + "end")), "…");
}

#[test]
fn debug_output_holds_no_content() {
    let mut history = on();
    let candidate = HistoryCandidate::new(text("hunter2")).unwrap();
    assert!(!format!("{candidate:?} {:?}", candidate.key()).contains("hunter2"));
    history.record(candidate, HistorySource::ThisComputer, 1);
    assert!(!format!("{history:?} {:?}", history.list(1)).contains("hunter2"));
}

#[test]
fn a_thumbnail_is_small_and_keeps_shape_and_color() {
    let ClipboardContent::Image { png } = &*picture(1000, 250, [200, 100, 50, 255]) else { panic!() };
    let (width, height, pixels) = decode(&thumbnail_png(png).unwrap());
    assert_eq!((width, height), (128, 32));
    assert!(pixels.as_chunks::<4>().0.iter().all(|pixel| *pixel == [200, 100, 50, 255]));

    // A line: one side would round to nothing.
    let ClipboardContent::Image { png } = &*picture(4000, 1, [1, 2, 3, 255]) else { panic!() };
    assert_eq!(decode(&thumbnail_png(png).unwrap()).1, 1);
    // Small pictures are not blown up.
    let ClipboardContent::Image { png } = &*picture(3, 5, [0, 0, 0, 0]) else { panic!() };
    let (width, height, pixels) = decode(&thumbnail_png(png).unwrap());
    assert_eq!((width, height, pixels[3]), (3, 5, 0));
}

#[test]
fn a_thumbnail_works_for_every_color_type_and_ignores_transparent_color() {
    let gray = encode(256, 256, png::ColorType::Grayscale, &vec![77; 256 * 256]);
    assert!(decode(&thumbnail_png(&gray).unwrap()).2.as_chunks::<4>().0.iter().all(|p| *p == [77, 77, 77, 255]));
    let gray_alpha = encode(2, 1, png::ColorType::GrayscaleAlpha, &[9, 0, 9, 128]);
    assert_eq!(decode(&thumbnail_png(&gray_alpha).unwrap()).2, [0, 0, 0, 0, 9, 9, 9, 128]);
    // Opaque red beside invisible green averages to half visible red, not to brown.
    let pair = [[255, 0, 0, 255], [0, 255, 0, 0]].concat().repeat(128);
    let mixed = encode(256, 1, png::ColorType::Rgba, &pair);
    assert!(decode(&thumbnail_png(&mixed).unwrap()).2.as_chunks::<4>().0.iter().all(|p| *p == [255, 0, 0, 127]));
}

#[test]
fn broken_pictures_give_no_thumbnail_and_no_panic() {
    let ClipboardContent::Image { png } = &*picture(64, 64, [1, 2, 3, 4]) else { panic!() };
    assert!(thumbnail_png(b"").is_err());
    let mut random = Random(7);
    for cut in 0..png.len() {
        let _ = thumbnail_png(&png[..cut]);
        let mut damaged = png.clone();
        damaged[cut] ^= 1 << random.below(8);
        let _ = thumbnail_png(&damaged);
    }
}

#[test]
fn thumbnail_work_is_handed_out_once_and_ends_with_its_item() {
    let mut history = on();
    let Recorded::Added(id) = copy(&mut history, &picture(300, 200, [9, 9, 9, 255]), 1) else { panic!() };
    assert_eq!(history.list(1)[0].size, Some((300, 200)));
    let job = history.take_thumbnail_job().unwrap();
    assert!(history.take_thumbnail_job().is_none());
    assert!(history.set_thumbnail(id, job.run().unwrap()));
    assert!(history.list(1)[0].thumbnail.is_some());
    assert!(!history.set_thumbnail(id, vec![0; MAX_THUMBNAIL_BYTES + 1]));
    history.clear();
    assert!(!history.set_thumbnail(id, vec![1]), "a late result does not bring the item back");
}

#[test]
fn a_picture_over_the_cap_gets_a_thumbnail_and_is_then_let_go() {
    let mut history = ClipboardHistory::new(HistoryLimits { item_bytes: 50, ..HistoryLimits::default() });
    history.set_enabled(true);
    let large = picture(400, 400, [5, 6, 7, 255]);
    let Recorded::Added(id) = copy(&mut history, &large, 1) else { panic!() };
    let job = history.take_thumbnail_job().unwrap();
    assert!(history.large_source.is_none());
    assert!(history.set_thumbnail(id, job.run().unwrap()));
    drop(job);
    assert_eq!(Arc::strong_count(&large), 1, "only the thumbnail is kept");

    let Recorded::Added(other) = copy(&mut history, &picture(401, 400, [5, 6, 7, 255]), 2) else { panic!() };
    history.remove(other);
    assert!(history.take_thumbnail_job().is_none(), "a removed item leaves no source behind");
}

#[test]
fn preview_truncation_does_not_leave_dangling_zwj_or_half_flag() {
    let zwj = format!("{}👩\u{200D}👩", "a".repeat(PREVIEW_CHARS - 2));
    let preview = preview_of(&zwj);
    assert!(preview.ends_with('…'));
    assert!(!preview.ends_with("\u{200D}…"), "dangling ZWJ before ellipsis: {preview:?}");

    let flag = format!("{}🇺🇦", "a".repeat(PREVIEW_CHARS - 1));
    let preview = preview_of(&flag);
    assert!(preview.ends_with('…'));
    let before_ellipsis = preview.strip_suffix('…').unwrap();
    let trailing_ri = before_ellipsis.chars().rev().take_while(|c| ('\u{1F1E6}'..='\u{1F1FF}').contains(c)).count();
    assert_eq!(trailing_ri % 2, 0, "split regional-indicator flag before ellipsis: {preview:?}");
}

#[test]
fn png_iccp_bomb_and_huge_dimensions_are_handled_safely() {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_in = Vec::with_capacity(4 + data.len());
        crc_in.extend_from_slice(kind);
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
    }

    // Build a valid 16384x2 RGBA PNG, then inject small zlib-compressed iCCP and zTXt chunks that
    // each expand to ~65.6 MiB of zeroes (over png::Limits::default() of 64 MiB, so both would
    // fail validate_png_bytes and thumbnail_png unless iCCP and text chunks are ignored).
    let base = encode(16_384, 2, png::ColorType::Rgba, &vec![0u8; 16_384 * 2 * 4]);
    let mut dummy_png = Vec::new();
    {
        use std::io::Write as _;
        let mut enc = png::Encoder::new(&mut dummy_png, 16_384, 4_200);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let mut stream = writer.stream_writer().unwrap();
        let row = vec![0u8; 16_384];
        for _ in 0..4_200 {
            stream.write_all(&row).unwrap();
        }
        stream.finish().unwrap();
    }
    let mut zlib = Vec::new();
    let mut pos = 8usize;
    while pos + 12 <= dummy_png.len() {
        let len = u32::from_be_bytes(dummy_png[pos..pos + 4].try_into().unwrap()) as usize;
        if &dummy_png[pos + 4..pos + 8] == b"IDAT" {
            zlib.extend_from_slice(&dummy_png[pos + 8..pos + 8 + len]);
        }
        pos += 12 + len;
    }
    let mut iccp = b"bomb\0\0".to_vec();
    iccp.extend_from_slice(&zlib);
    let mut ztxt = b"comment\0\0".to_vec();
    ztxt.extend_from_slice(&zlib);
    assert!(iccp.len() < 512 * 1024, "compressed iCCP should be small: {} bytes", iccp.len());

    // Splice iCCP and zTXt right after IHDR (8 byte sig + 25 byte IHDR chunk = 33).
    let mut with_bomb = Vec::with_capacity(base.len() + iccp.len() + ztxt.len() + 24);
    with_bomb.extend_from_slice(&base[..33]);
    push_chunk(&mut with_bomb, b"iCCP", &iccp);
    push_chunk(&mut with_bomb, b"zTXt", &ztxt);
    with_bomb.extend_from_slice(&base[33..]);

    assert_eq!(validate_png_bytes(&with_bomb).unwrap(), (16_384, 2));
    let thumb = thumbnail_png(&with_bomb).expect("iCCP/zTXt metadata bombs must be ignored, not exhaust decoder limits");
    assert_eq!(decode(&thumb).0, 128);

    // Oversized dimensions (16385x1 and 16384x2049 > 128 MiB RGBA) must be rejected without OOM.
    for (w, h) in [(16_385u32, 1u32), (16_384, 2049), (16_384, 16_384)] {
        let mut fake = Vec::new();
        fake.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut fake, b"IHDR", &ihdr);
        push_chunk(&mut fake, b"IEND", &[]);
        assert!(thumbnail_png(&fake).is_err(), "{w}x{h} must be rejected");
    }

    // Interlaced image over MAX_INTERLACED_PIXELS is rejected cleanly.
    let mut fake_interlaced = Vec::new();
    fake_interlaced.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&2049u32.to_be_bytes());
    ihdr.extend_from_slice(&2048u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 1]); // interlaced = 1
    push_chunk(&mut fake_interlaced, b"IHDR", &ihdr);
    push_chunk(&mut fake_interlaced, b"IDAT", &[]);
    push_chunk(&mut fake_interlaced, b"IEND", &[]);
    assert!(thumbnail_png(&fake_interlaced).is_err());
}

/// SplitMix64: enough for tests, and the same on every system.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
}

/// Thousands of random steps against a plain model of what the list must hold. A failure prints
/// the seed; `SEAM_HISTORY_SEED=<seed>` repeats that run alone.
#[test]
fn random_use_keeps_every_promise() {
    let seeds: Vec<u64> = match std::env::var("SEAM_HISTORY_SEED") {
        Ok(seed) => vec![seed.parse().expect("SEAM_HISTORY_SEED")],
        Err(_) => (1..=40).collect(),
    };
    for seed in seeds {
        println!("seed {seed}");
        random_run(seed, 2_500);
    }
}

#[derive(Clone)]
struct Expected {
    content: Arc<ClipboardContent>,
    key: HistoryKey,
    source: HistorySource,
    at_ms: u64,
}

fn random_run(seed: u64, steps: usize) {
    let mut random = Random(seed);
    let limits = HistoryLimits { items: 20, total_bytes: 200_000, item_bytes: 30_000, max_age_ms: 8 * HOUR };
    let mut history = ClipboardHistory::new(limits);
    let pictures: Vec<_> =
        (1..12).map(|n| picture(n * 37, n * 11, [n as u8, 200, 9, 255 - n as u8])).collect();
    let mut now = 1_000 * HOUR;
    let mut model: Vec<Expected> = Vec::new();
    let mut secrets: HashSet<HistoryKey> = HashSet::new();
    let mut last: Option<HistoryKey> = None;
    let mut enabled = false;

    for step in 0..steps {
        let at = format!("seed {seed}, step {step}");
        now += random.below(5 * 60 * 1000);
        match random.below(100) {
            0..=59 => {
                let content = random_content(&mut random, &pictures);
                let source = match random.below(3) {
                    0 => HistorySource::ThisComputer,
                    n => HistorySource::Computer(format!("Computer {n}")),
                };
                let Some(candidate) = HistoryCandidate::new(Arc::clone(&content)) else {
                    history.saw_something_else();
                    last = None;
                    continue;
                };
                let key = candidate.key();
                let outcome = history.record(candidate, source.clone(), now);
                if !enabled {
                    assert_eq!(outcome, Recorded::Ignored, "{at}");
                } else if secrets.contains(&key) {
                    assert_eq!(outcome, Recorded::Refused, "{at}");
                    last = Some(key);
                } else if last == Some(key) {
                    assert_eq!(outcome, Recorded::Ignored, "{at}");
                } else {
                    last = Some(key);
                    model.retain(|item| now - item.at_ms < limits.max_age_ms);
                    let known = model.iter().any(|item| item.key == key);
                    assert_eq!(matches!(outcome, Recorded::Moved(_)), known, "{at}");
                    model.retain(|item| item.key != key);
                    model.insert(0, Expected { content, key, source, at_ms: now });
                }
            }
            60..=66 => {
                let content = random_content(&mut random, &pictures);
                if let Some(key) = HistoryKey::of(&content) {
                    history.refuse(key);
                    if enabled && secrets.len() < MAX_REFUSED {
                        secrets.insert(key);
                        model.retain(|item| item.key != key);
                        last = Some(key);
                    } else if enabled {
                        // The oldest hash fell out of the list: start the comparison over.
                        history.wipe();
                        (model, secrets, last) = (Vec::new(), HashSet::new(), None);
                    }
                }
            }
            67..=78 => {
                let items = history.list(now);
                if items.is_empty() {
                    continue;
                }
                let item = &items[random.below(items.len() as u64) as usize];
                model.retain(|item| now - item.at_ms < limits.max_age_ms);
                let place = items.iter().position(|other| other.id == item.id).unwrap();
                match history.restore(item.id, now) {
                    Ok(content) => {
                        assert!(content == model[place].content, "{at}: another item came back");
                        let mut back = model.remove(place);
                        back.at_ms = now;
                        last = Some(back.key);
                        model.insert(0, back);
                        // The system's own notice about that write.
                        assert!(matches!(copy(&mut history, &content, now), Recorded::Ignored), "{at}");
                        // Something new may arrive while the system clipboard is being written.
                        if random.below(3) == 0 {
                            let key = HistoryKey::of(&text("arrives meanwhile")).unwrap();
                            let outcome = copy(&mut history, &text("arrives meanwhile"), now);
                            if !secrets.contains(&key) && last != Some(key) {
                                assert!(!matches!(outcome, Recorded::Ignored | Recorded::Refused), "{at}");
                                model.retain(|item| item.key != key);
                                model.insert(0, Expected {
                                    content: text("arrives meanwhile"),
                                    key,
                                    source: HistorySource::ThisComputer,
                                    at_ms: now,
                                });
                                trim(&mut model, &history);
                            }
                            last = Some(key);
                        }
                    }
                    Err(error) => {
                        assert_eq!(error, RestoreError::TooLarge, "{at}");
                        assert!(item.bytes > limits.item_bytes, "{at}");
                    }
                }
            }
            79..=86 => {
                let items = history.list(now);
                if !items.is_empty() {
                    model.retain(|item| now - item.at_ms < limits.max_age_ms);
                    let place = random.below(items.len() as u64) as usize;
                    assert!(history.remove(items[place].id), "{at}");
                    model.remove(place);
                }
            }
            87..=94 => {
                // The thumbnail worker, sometimes slower than the next change.
                if let Some(job) = history.take_thumbnail_job() {
                    let png = job.run().expect("a valid picture");
                    history.set_thumbnail(job.id, png);
                    trim(&mut model, &history);
                }
            }
            95 => {
                history.clear();
                model.clear();
            }
            96 => {
                enabled = !enabled;
                history.set_enabled(enabled);
                (model, secrets, last) = (Vec::new(), HashSet::new(), None);
            }
            97 => {
                history.wipe();
                (model, secrets, last) = (Vec::new(), HashSet::new(), None);
            }
            98 => now += random.below(10 * HOUR),
            _ => {
                now -= random.below(3 * HOUR);
                for item in &mut model {
                    item.at_ms = item.at_ms.min(now);
                }
                history.expire(now);
            }
        }

        let items = history.list(now);
        model.retain(|item| now - item.at_ms < limits.max_age_ms);
        trim(&mut model, &history);
        assert!(enabled || items.is_empty(), "{at}: kept while off");
        assert!(items.len() <= limits.items, "{at}");
        assert!(history.memory() <= limits.total_bytes, "{at}");
        assert_eq!(items.len(), model.len(), "{at}");
        let ids: HashSet<u64> = items.iter().map(|item| item.id).collect();
        assert_eq!(ids.len(), items.len(), "{at}: two items share an id");
        assert!(items.windows(2).all(|pair| pair[0].at_ms >= pair[1].at_ms), "{at}: order");
        for ((item, entry), expected) in items.iter().zip(&history.items).zip(&model) {
            assert!(entry.key == expected.key, "{at}: order or identity");
            assert!(!secrets.contains(&entry.key), "{at}: a secret is in the list");
            assert_eq!(item.source, expected.source, "{at}");
            assert_eq!(item.at_ms, expected.at_ms, "{at}");
            assert_eq!(item.restorable, item.bytes <= limits.item_bytes, "{at}");
            if let Some(content) = &entry.content {
                assert!(*content == expected.content, "{at}: content changed");
            }
            assert!(item.preview.chars().count() <= PREVIEW_CHARS + 1, "{at}");
            assert!(!item.preview.chars().any(|c| c.is_control() || acts_on_its_surroundings(c)), "{at}");
        }
    }
}

/// The store drops from the old end to stay inside its caps; the model follows, and only there.
fn trim(model: &mut Vec<Expected>, history: &ClipboardHistory) {
    if model.len() > history.len() {
        let full = history.len() == 20 || history.memory() > 200_000 - 40_000 - MAX_THUMBNAIL_BYTES;
        assert!(full, "items went missing without need");
        model.truncate(history.len());
    }
}

fn random_content(random: &mut Random, pictures: &[Arc<ClipboardContent>]) -> Arc<ClipboardContent> {
    const HOSTILE: [&str; 10] = [
        "<script>alert(1)</script>",
        "\"><img src=x onerror=alert(1)>",
        "\u{202E}txt.exe",
        "e\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}",
        "👩‍👩‍👧‍👦🏳️‍🌈",
        "\u{0}\u{1}\u{7f}\u{85}",
        "שלום مرحبا",
        "\r\n\r\n",
        "${jndi:ldap://x} {{7*7}} %s%n",
        "\u{FEFF}\u{200B}\u{E0041}",
    ];
    match random.below(20) {
        0 => text(""),
        1 => Arc::new(ClipboardContent::Files { paths: vec!["a.txt".into()] }),
        2 => text(&"x".repeat(30_001 + random.below(50_000) as usize)),
        3 => text(&"й".repeat(random.below(15_000) as usize)),
        4..=6 => Arc::clone(&pictures[random.below(pictures.len() as u64) as usize]),
        7..=10 => text(HOSTILE[random.below(10) as usize]),
        11 => rich(&format!("rich {}", random.below(5)), "<b>rich</b>"),
        12 => rich("", "<i>only markup</i>"),
        13 => text(&format!("line\r\n{}", random.below(5))),
        14 => text(&format!("line\n{}", random.below(5))),
        _ => text(&format!("text {}", random.below(60))),
    }
}
