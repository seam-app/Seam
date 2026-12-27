//! A bounded observation of a return, separate from the Mac standstill watch.
//! The hot lock serializes producers. Nothing in input handling consults the result.
use seam_core::focus::{Clearance, ExitObservation};
use seam_core::{DisplayInfo, Edge, HostId, Layout};
use seam_platform::warp::crossing;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CAP: usize = 64;
const PER_MINUTE: usize = 60;
const NONE: i64 = i64::MIN;
type Point = (u32, f64, f64);
pub(crate) const COLUMNS: [&str; 29] = [
    "unix_ms",
    "arrived",
    "conn",
    "park_ms",
    "park",
    "owed",
    "pre_place",
    "rule",
    "elapsed_ms",
    "reports",
    "button",
    "dx",
    "dy",
    "in_screen",
    "in_edge",
    "in_tenth",
    "in_corner",
    "out_screen",
    "out_edge",
    "out_tenth",
    "out_corner",
    "filter",
    "doubt",
    "clear",
    "fit",
    "early",
    "early_doubt",
    "large_pre",
    "large_post",
];
const WIDTH: usize = COLUMNS.len();
type Row = [i64; WIDTH];

struct Ring {
    head: AtomicUsize,
    tail: AtomicUsize,
    stop: AtomicBool,
    slots: [[AtomicI64; WIDTH]; CAP],
}

impl Ring {
    fn new() -> Self {
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            slots: [const { [const { AtomicI64::new(0) }; WIDTH] }; CAP],
        }
    }

    // Only the current holder of the engine hot lock publishes. Never spin or evict a reader.
    fn push(&self, row: Row) -> bool {
        let tail = self.tail.load(Relaxed);
        if tail.wrapping_sub(self.head.load(Acquire)) >= CAP {
            return false;
        }
        for (slot, value) in self.slots[tail % CAP].iter().zip(row) {
            slot.store(value, Relaxed);
        }
        self.tail.store(tail.wrapping_add(1), Release);
        true
    }

    fn pop(&self) -> Option<Row> {
        let head = self.head.load(Relaxed);
        if self.tail.load(Acquire) == head {
            return None;
        }
        let row = std::array::from_fn(|i| self.slots[head % CAP][i].load(Relaxed));
        self.head.store(head.wrapping_add(1), Release);
        Some(row)
    }
}

struct Output {
    ring: Arc<Ring>,
    admitted: [Option<Instant>; PER_MINUTE],
    next: usize,
    lost: u64,
}

impl Output {
    fn new(ring: Arc<Ring>) -> Self {
        Self {
            ring,
            admitted: [None; PER_MINUTE],
            next: 0,
            lost: 0,
        }
    }

    fn send(&mut self, now: Instant, row: Row) {
        if self.admitted[self.next]
            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(60))
            || !self.ring.push(row)
        {
            self.lost = self.lost.saturating_add(1);
            return;
        }
        self.admitted[self.next] = Some(now);
        self.next = (self.next + 1) % PER_MINUTE;
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.ring.stop.store(true, Release);
    }
}

fn endpoint(displays: &[DisplayInfo], (id, x, y): Point, edge: Option<Edge>) -> [i64; 4] {
    let unknown = [NONE; 4];
    let Some((index, d)) = displays.iter().enumerate().find(|(_, d)| d.id == id) else {
        return unknown;
    };
    let (w, h) = (f64::from(d.width), f64::from(d.height));
    if index > 255 || !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
        return unknown;
    }
    let edge = match edge {
        Some(e) => e,
        None => match (x == 0.0, x == w - 1.0, y == 0.0, y == h - 1.0) {
            (true, false, false, false) => Edge::Left,
            (false, true, false, false) => Edge::Right,
            (false, false, true, false) => Edge::Top,
            (false, false, false, true) => Edge::Bottom,
            _ => return unknown,
        },
    };
    let (side, along, len) = match edge {
        Edge::Left => (1, y, h),
        Edge::Right => (2, y, h),
        Edge::Top => (3, x, w),
        Edge::Bottom => (4, x, w),
    };
    let corner = match along.min(len - 1.0 - along).max(0.0) as u32 {
        0..=10 => 1,
        11..=50 => 2,
        51..=200 => 3,
        _ => 4,
    };
    [
        index as i64,
        side,
        (along * 10.0 / len).floor().min(9.0) as i64,
        corner,
    ]
}

fn movement(value: f64) -> i64 {
    if !value.is_finite() {
        return NONE;
    }
    (value.abs().min(5000.0) / 10.0).ceil().copysign(value) as i64 * 10
}

fn fit(displays: &[DisplayInfo], before: Point, after: Point, delta: (f64, f64)) -> i64 {
    let position = |(id, x, y): Point| {
        let d = displays.iter().find(|d| d.id == id)?;
        Some((x + f64::from(d.local_x), y + f64::from(d.local_y)))
    };
    let (Some((x, y)), Some((a, b))) = (position(before), position(after)) else {
        return 0;
    };
    if ![x, y, a, b, delta.0, delta.1].iter().all(|v| v.is_finite()) {
        return 0;
    }
    if (x - a).abs() <= 2.0 * delta.0.abs() + 4.0 && (y - b).abs() <= 2.0 * delta.1.abs() + 4.0 {
        1
    } else {
        2
    }
}

fn clearance(source: Clearance) -> i64 {
    match source {
        Clearance::Unknown => 0,
        Clearance::Hand => 1,
        Clearance::Echo => 2,
        Clearance::Injection => 3,
        Clearance::Provisional => 4,
        Clearance::Expired => 5,
        Clearance::OtherDisplay => 6,
        Clearance::Other => 7,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Step {
    Hand(u64, Option<bool>),
    Echo,
    Grant,
    Peer,
    Repair,
}

impl Step {
    fn rule(self) -> i64 {
        match self {
            Self::Hand(..) => 1,
            Self::Echo => 2,
            Self::Grant => 3,
            Self::Peer => 4,
            Self::Repair => 5,
        }
    }
}

enum PlacementWatch {
    Off,
    AwaitingGrant,
    Granted,
}

struct Pending {
    start: Instant,
    start_ms: u64,
    row: Row,
    reports: u16,
    previous: Option<Point>,
    park: Option<(f64, f64)>,
    release: Option<u64>,
    placement: PlacementWatch,
}

impl Pending {
    fn report(&mut self, now_ms: u64, doubt: Option<bool>) {
        self.reports = (self.reports + 1).min(1000);
        if now_ms < self.start_ms {
            self.row[25] = NONE;
            self.row[26] = 0;
        } else if now_ms - self.start_ms <= 20 && self.row[25] != NONE {
            self.row[25] = (self.row[25] + 1).min(1000);
            if let Some(doubted) = doubt {
                self.row[26] = self.row[26].max(1 + i64::from(doubted));
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Recorder {
    pub(crate) clock_origin: Option<Instant>,
    output: Option<Box<Output>>,
    pending: Option<Pending>,
    claim: Option<u64>,
    mac: bool,
}

impl Recorder {
    #[cfg(test)]
    pub(crate) fn for_test(mode: u8) -> Self {
        if mode == 0 {
            return Self::default();
        }
        let ring = Arc::new(Ring::new());
        if mode == 2 {
            for _ in 0..CAP {
                assert!(ring.push([0; WIDTH]));
            }
        }
        Self {
            output: Some(Box::new(Output::new(ring))),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn test_start_ms(&mut self, ms: u64) {
        if let Some(p) = &mut self.pending {
            p.start_ms = ms;
        }
    }

    #[cfg(test)]
    pub(crate) fn test_fields(&self) -> Option<(Row, u16)> {
        self.pending.as_ref().map(|p| (p.row, p.reports))
    }

    #[cfg(test)]
    pub(crate) fn check_test_result(&self, mode: u8) {
        let Some(out) = &self.output else {
            assert_eq!(mode, 0);
            return;
        };
        if mode == 2 {
            assert_eq!(out.lost, 1);
        } else {
            let row = out.ring.pop().expect("a completed return");
            assert_eq!((row[1], row[7], row[11], row[24]), (1, 1, 10, 2));
            assert!(out.ring.pop().is_none());
        }
    }

    pub(crate) fn arrive(&mut self, reason: &str, conn: Option<u64>, epoch: u64) {
        if self.output.is_none() {
            return;
        }
        let now = Instant::now();
        self.finish(now, None);
        let mut row = [NONE; WIDTH];
        row[0] = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(253402300799999) as i64;
        row[1] = match reason {
            "grant" => 1,
            "focus_msg" | "device_call" | "take_granted" => 2,
            "recovery"
            | "release_capture_inactive"
            | "member_removed"
            | "timeout_or_disconnect" => 3,
            _ => 4,
        };
        row[2] = conn.unwrap_or(0) as i64;
        row[4] = 0;
        row[5] = 0;
        row[21..27].copy_from_slice(&[0, 3, 0, 0, 0, 0]);
        self.claim = (row[1] == 2).then_some(epoch);
        // A claim can make the hand local before its matching grant posts the entry.
        let placement = if self.mac && self.claim.is_some() {
            crossing::PLACEMENT.arm();
            PlacementWatch::AwaitingGrant
        } else {
            PlacementWatch::Off
        };
        let park = if self.mac { crossing::park() } else { None };
        if let Some((age, class, _)) = park {
            row[3] = age as i64;
            row[4] = i64::from(class);
        }
        self.pending = Some(Pending {
            start: now,
            start_ms: self.clock_origin.map_or(0, |base| {
                now.saturating_duration_since(base).as_millis().max(1) as u64
            }),
            row,
            reports: 0,
            previous: None,
            park: park.map(|(_, _, point)| point),
            release: self.mac.then(crossing::begin_release),
            placement,
        });
    }

    pub(crate) fn grant(
        &mut self,
        focus: seam_core::FocusState,
        sender: (HostId, Option<u64>),
        was_remote: bool,
        displays: &[DisplayInfo],
        layout: &Layout,
        at: Point,
    ) {
        if self.output.is_none() {
            return;
        }
        let (from, conn) = sender;
        let matching_claim = self.claim.take() == Some(focus.epoch);
        if !was_remote && !matching_claim {
            return;
        }
        if !matching_claim || self.pending.is_none() {
            let reason = if seam_core::is_jump_entry(displays, at.0, at.1, at.2) {
                "other"
            } else {
                "grant"
            };
            self.arrive(reason, conn, focus.epoch);
        }
        let Some(p) = &mut self.pending else { return };
        if self.mac {
            if matches!(p.placement, PlacementWatch::Off) {
                crossing::PLACEMENT.arm();
            }
            p.placement = PlacementWatch::Granted;
        }
        let tuple = endpoint(displays, at, None);
        let side = match tuple[1] {
            1 => Edge::Left,
            2 => Edge::Right,
            3 => Edge::Top,
            4 => Edge::Bottom,
            _ => return,
        };
        if seam_core::resolve_exit_with_deadzone(
            layout,
            focus.host,
            at.0,
            seam_core::Point::new(at.1, at.2),
            side,
            0.0,
        )
        .is_some_and(|t| t.host == from)
        {
            p.row[13..17].copy_from_slice(&tuple);
        }
    }

    pub(crate) fn report(&mut self, now_ms: u64) {
        if let Some(p) = &mut self.pending {
            p.report(now_ms, None);
            p.previous = None;
        }
    }

    pub(crate) fn step(
        &mut self,
        kind: Step,
        displays: &[DisplayInfo],
        before: Point,
        at: Point,
        delta: (f64, f64),
        exit: Option<ExitObservation>,
    ) {
        let Some(p) = &mut self.pending else { return };
        if let Step::Hand(now_ms, doubt) = kind {
            p.report(now_ms, doubt);
        }
        let Some(exit) = exit else {
            p.previous = Some(at);
            return;
        };
        let raw = if matches!(kind, Step::Hand(..)) {
            crossing::CORRECTED.get()
        } else {
            None
        };
        let delta = raw.unwrap_or(delta);
        p.row[7] = kind.rule();
        p.row[10] = i64::from(exit.button);
        p.row[11] = movement(delta.0);
        p.row[12] = movement(delta.1);
        p.row[17..21].copy_from_slice(&endpoint(displays, at, Some(exit.edge)));
        p.row[23] = clearance(exit.clearance);
        if matches!(kind, Step::Hand(..)) {
            p.row[21] = if raw.is_some() { 2 } else { 1 };
            p.row[22] = if !exit.doubted {
                0
            } else if !exit.continued {
                3
            } else {
                let near = p.previous.zip(p.park).and_then(|((id, x, y), (px, py))| {
                    let display = displays.iter().find(|d| d.id == id)?;
                    [x, y, px, py].iter().all(|v| v.is_finite()).then(|| {
                        (x + f64::from(display.local_x) - px).abs() <= 4.
                            && (y + f64::from(display.local_y) - py).abs() <= 4.
                    })
                });
                match near {
                    Some(true) => 1,
                    Some(false) => 2,
                    None => 3,
                }
            };
            p.row[24] = fit(displays, before, at, delta);
        }
    }

    pub(crate) fn depart(&mut self, reason: &str) {
        self.claim = None;
        if self.pending.is_some() {
            self.finish(Instant::now(), Some(reason));
        }
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| now.saturating_duration_since(p.start).as_millis() > 1000)
        {
            self.finish(now, None);
        }
    }

    fn finish(&mut self, now: Instant, exit: Option<&str>) {
        let Some(mut p) = self.pending.take() else {
            return;
        };
        if let Some(token) = p.release {
            p.row[5] = i64::from(crossing::owed(token));
        }
        if !matches!(p.placement, PlacementWatch::Off) {
            if let (PlacementWatch::Granted, Some([pre, large_pre, large_post])) =
                (p.placement, crossing::PLACEMENT.close())
            {
                p.row[6] = i64::from(pre);
                p.row[27] = i64::from(large_pre);
                p.row[28] = i64::from(large_post);
            }
        }
        let elapsed = now.saturating_duration_since(p.start).as_millis();
        if let Some(reason) = exit.filter(|_| elapsed <= 1000) {
            if p.row[7] == NONE {
                p.row[7] = match reason {
                    "grant" => 6,
                    "focus_msg" | "take_granted" | "device_call" => 7,
                    "recovery" | "grant_bounced_no_accessibility" | "timeout_or_disconnect" => 8,
                    _ => 9,
                };
                p.row[23] = 7;
            }
            p.row[8] = elapsed as i64;
            p.row[9] = i64::from(p.reports);
        } else {
            p.row[7..13].fill(NONE);
            p.row[17..21].fill(NONE);
            p.row[21..25].copy_from_slice(&[0, 3, 0, 0]);
        }
        if let Some(out) = &mut self.output {
            out.send(now, p.row);
        }
    }
}

pub(crate) const CURRENT: &str = "cursor-crossing.tsv";
pub(crate) const PREVIOUS: &str = "cursor-crossing.previous.tsv";
const LIMIT: u64 = 256 * 1024;

pub(crate) fn valid(key: &str, s: &str) -> bool {
    if s == "-" {
        return matches!(
            key,
            "conn"
                | "park_ms"
                | "pre_place"
                | "large_pre"
                | "large_post"
                | "early"
                | "rule"
                | "elapsed_ms"
                | "reports"
                | "button"
                | "dx"
                | "dy"
                | "in_screen"
                | "in_edge"
                | "in_tenth"
                | "in_corner"
                | "out_screen"
                | "out_edge"
                | "out_tenth"
                | "out_corner"
        );
    }
    let signed = matches!(key, "dx" | "dy");
    let digits = if signed {
        s.strip_prefix('-').unwrap_or(s)
    } else {
        s
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) || (digits.starts_with('0') && s != "0") {
        return false;
    }
    let Ok(value) = digits.parse::<u64>() else {
        return false;
    };
    match key {
        "unix_ms" => value <= 253402300799999,
        "arrived" | "in_edge" | "out_edge" | "in_corner" | "out_corner" => (1..=4).contains(&value),
        "conn" => value > 0,
        "park_ms" => value <= 60000,
        "park" | "owed" | "filter" | "fit" | "early_doubt" => value <= 2,
        "doubt" => value <= 3,
        "clear" => value <= 7,
        "pre_place" | "elapsed_ms" | "reports" | "early" => value <= 1000,
        "large_pre" | "large_post" => value <= 5,
        "rule" => (1..=9).contains(&value),
        "button" => value <= 1,
        "dx" | "dy" => value <= 5000 && value.is_multiple_of(10),
        "in_screen" | "out_screen" => value <= 255,
        "in_tenth" | "out_tenth" => value <= 9,
        _ => false,
    }
}

pub(crate) fn consistent(line: &str) -> bool {
    let mut fields = line.split('\t');
    // The exporter has already required an exact header and matching row width.
    let width = fields.clone().count();
    if !matches!(width, 27 | WIDTH) {
        return false;
    }
    let row: [&str; WIDTH] = std::array::from_fn(|_| fields.next().unwrap_or_default());
    for start in [13, 17] {
        let group = &row[start..start + 4];
        if group != ["-"; 4] && group.iter().enumerate().any(|(i, s)| {
            *s == "-" || !valid(COLUMNS[start + i], s)
        }) {
            return false;
        }
    }
    if width == WIDTH && !consistent_counts(&row) {
        return false;
    }
    if matches!(row[25], "-" | "0") && row[26] != "0" {
        return false;
    }
    if row[8] == "-" {
        return row[7..13] == ["-"; 6]
            && row[17..21] == ["-"; 4]
            && row[21..25] == ["0", "3", "0", "0"];
    }
    if let (Ok(early), Ok(total)) = (row[25].parse::<u64>(), row[9].parse::<u64>()) {
        if early > total {
            return false;
        }
    }
    true
}

fn consistent_counts(row: &[&str; WIDTH]) -> bool {
    if row[6] == "-" {
        return row[27..] == ["-", "-"];
    }
    let (Ok(pre), Ok(large_pre)) = (row[6].parse::<u16>(), row[27].parse::<u16>()) else {
        return false;
    };
    large_pre <= pre && row[28] != "-" && [6, 27, 28].iter().all(|&i| valid(COLUMNS[i], row[i]))
}

fn format_row(row: Row) -> String {
    use std::fmt::Write;
    let mut line = String::new();
    for (index, value) in row.into_iter().enumerate() {
        if index != 0 {
            line.push('\t');
        }
        match (index, value) {
            (2, 0) => line.push('-'),
            (2, n) => write!(line, "{}", n as u64).unwrap(),
            (_, NONE) => line.push('-'),
            _ => write!(line, "{value}").unwrap(),
        }
    }
    line.push('\n');
    line
}

fn append(dir: &std::path::Path, row: Row) -> std::io::Result<()> {
    use std::{
        fs::{self, OpenOptions},
        io::{Error, Read, Seek, SeekFrom, Write},
    };
    let header = COLUMNS.join("\t") + "\n";
    let line = format_row(row);
    let path = dir.join(CURRENT);
    match crate::diagnostics::open_diagnostic(&path, true) {
        Err("absent") => {}
        Err(_) => return Err(Error::other("refused")),
        Ok((mut file, size)) => {
            if size > LIMIT {
                return Err(Error::other("oversized"));
            }
            let mut bytes = vec![0; header.len()];
            if size >= header.len() as u64 && size + line.len() as u64 <= LIMIT {
                file.read_exact(&mut bytes)?;
                if bytes == header.as_bytes() {
                    file.seek(SeekFrom::End(-1))?;
                    let mut last = [0];
                    file.read_exact(&mut last)?;
                    if last == *b"\n" {
                        return file.write_all(line.as_bytes());
                    }
                }
            }
            drop(file);
            fs::rename(&path, dir.join(PREVIOUS))?;
        }
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(header.as_bytes())?;
    file.write_all(line.as_bytes())
}

fn write_rows(ring: &Ring, dir: &std::path::Path) {
    let mut draining = None;
    loop {
        if ring.stop.load(Acquire) {
            let start = draining.get_or_insert_with(Instant::now);
            if start.elapsed() >= Duration::from_millis(25) {
                break;
            }
        }
        if let Some(row) = ring.pop() {
            let _ = append(dir, row);
        } else if draining.is_some() {
            break;
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Recorder {
    pub(crate) fn start(dir: std::path::PathBuf) -> Self {
        if !cfg!(any(windows, target_os = "macos")) {
            return Self::default();
        }
        let ring = Arc::new(Ring::new());
        let reader = ring.clone();
        if std::thread::Builder::new()
            .name("seam-crossing-log".into())
            .spawn(move || write_rows(&reader, &dir))
            .is_err()
        {
            return Self::default();
        }
        Self {
            output: Some(Box::new(Output::new(ring))),
            mac: cfg!(target_os = "macos"),
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[test]
fn crossing_record_checks_each_field_before_generic_numeric_handling() {
    for key in COLUMNS {
        let (low, high, above, optional) = match key {
            "unix_ms" => ("0", "253402300799999", "253402300800000", false),
            "arrived" => ("1", "4", "5", false),
            "conn" => ("1", "18446744073709551615", "18446744073709551616", true),
            "park_ms" => ("0", "60000", "60001", true),
            "pre_place" | "elapsed_ms" | "reports" | "early" => ("0", "1000", "1001", true),
            "large_pre" | "large_post" => ("0", "5", "6", true),
            "park" | "owed" | "filter" | "fit" | "early_doubt" => ("0", "2", "3", false),
            "rule" => ("1", "9", "10", true),
            "button" => ("0", "1", "2", true),
            "dx" | "dy" => ("-5000", "5000", "5010", true),
            "in_screen" | "out_screen" => ("0", "255", "256", true),
            "in_edge" | "in_corner" | "out_edge" | "out_corner" => ("1", "4", "5", true),
            "in_tenth" | "out_tenth" => ("0", "9", "10", true),
            "doubt" => ("0", "3", "4", false),
            "clear" => ("0", "7", "8", false),
            _ => unreachable!(),
        };
        assert!(valid(key, low) && valid(key, high), "{key}");
        assert_eq!(valid(key, "-"), optional, "{key}");
        if low == "1" {
            assert!(!valid(key, "0"));
        }
        for s in [
            "",
            above,
            "+1",
            "-1",
            "-0",
            "01",
            " 1",
            "free text",
            "1.0",
            "1e0",
            "18446744073709551616",
            "-5010",
        ] {
            assert!(!valid(key, s), "{key} accepted {s}");
        }
    }
    for n in -100..=100 {
        assert_eq!(valid("owed", &n.to_string()), (0..=2).contains(&n));
        assert_eq!(valid("dx", &n.to_string()), n % 10 == 0);
    }
}

#[cfg(test)]
#[test]
fn crossing_record_writes_one_generation_and_rotates_before_the_limit() {
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join(CURRENT);
    let prev = dir.join(PREVIOUS);
    let row = [0; WIDTH];
    assert!(append(&dir.join("absent"), row).is_err());
    fs::write(&path, b"bad header\n").unwrap();
    append(dir, row).unwrap();
    assert_eq!(fs::read(&prev).unwrap(), b"bad header\n");
    let header = COLUMNS.join("\t") + "\n";
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        header.clone() + &format_row(row)
    );
    let padded = header.clone() + &"0".repeat(LIMIT as usize - header.len() - 1) + "\n";
    fs::write(&path, &padded).unwrap();
    let ring = Arc::new(Ring::new());
    let mut out = Output::new(ring.clone());
    out.send(Instant::now(), row);
    drop(out);
    write_rows(&ring, dir);
    assert_eq!(fs::read_to_string(&prev).unwrap(), padded);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        header + &format_row(row)
    );
    assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
}
#[cfg(test)]
#[test]
fn crossing_record_cost_per_report() {
    use std::hint::black_box;
    for mode in ["idle", "pending", "relative post", "entry post"] {
        let run = |on| {
            let mut rec = Recorder::for_test(1);
            let word = crossing::Placement::default();
            if mode == "pending" {
                rec.arrive("grant", None, 1);
                word.arm();
            }
            let start = Instant::now();
            for i in 0..100_000 {
                let v = black_box((1, 200. + f64::from(i % 10), 100.));
                if on {
                    match mode {
                        "relative post" => word.posting(false),
                        "entry post" => word.posting(true),
                        _ => {
                            word.hand(1., 0.);
                            black_box(&mut rec).step(
                                Step::Hand((i % 100) as u64, Some(false)),
                                &[],
                                v,
                                v,
                                (1., 0.),
                                None,
                            );
                        }
                    }
                }
            }
            start.elapsed().as_nanos() as i64 / 100_000
        };
        run(true);
        let pairs: Vec<_> = (0..9)
            .map(|i| {
                if i % 2 == 0 {
                    let off = run(false);
                    run(true) - off
                } else {
                    let on = run(true);
                    on - run(false)
                }
            })
            .collect();
        println!("crossing simulated {mode} extra ns/report {pairs:?}");
    }
}

#[cfg(test)]
static MAC_OBSERVATIONS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
#[test]
fn crossing_record_release_never_waits_or_consumes_a_jump() {
    let _serial = MAC_OBSERVATIONS.lock().unwrap();
    let filter = std::sync::Mutex::new(seam_platform::warp::ParkWarpFilter::new());
    let token = crossing::begin_release();
    crossing::note_release(&filter);
    assert_eq!(crossing::owed(token), 1);
    let token = crossing::begin_release();
    let mut held = filter.lock().unwrap();
    held.note_warp(Some((80., 100.)), (20., 20.), 0);
    crossing::note_release(&filter);
    assert_eq!(crossing::owed(token), 0);
    drop(held);
    let next = crossing::begin_release();
    crossing::note_release(&filter);
    assert_eq!(crossing::owed(token), 0);
    assert_eq!(crossing::owed(next), 2);
    assert_eq!(filter.lock().unwrap().pending_jump(), Some((-60., -80.)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display() -> DisplayInfo {
        DisplayInfo {
            id: 41,
            name: String::new(),
            local_x: -1000,
            local_y: 0,
            width: 1000,
            height: 800,
            scale: 1.0,
            primary: true,
        }
    }

    #[test]
    fn crossing_record_classifies_only_the_selected_endpoint_and_final_step() {
        let d = [display()];
        for (x, y, side, tenth, corner) in [
            (0., 10., 1, 0, 1),
            (999., 11., 2, 0, 2),
            (50., 0., 3, 0, 2),
            (51., 799., 4, 0, 3),
            (0., 200., 1, 2, 3),
            (0., 201., 1, 2, 4),
            (999., 799. - 10., 2, 9, 1),
        ] {
            assert_eq!(endpoint(&d, (41, x, y), None), [0, side, tenth, corner]);
        }
        for point in [
            (41, 0., 0.),
            (42, 0., 4.),
            (41, 0., -1.),
            (41, 0., 800.),
            (41, f64::NAN, 4.),
        ] {
            assert_eq!(endpoint(&d, point, None), [NONE; 4]);
        }
        for (v, bin) in [
            (0., 0),
            (0.01, 10),
            (-0.01, -10),
            (10., 10),
            (-10.1, -20),
            (9001., 5000),
            (-5000., -5000),
            (f64::INFINITY, NONE),
            (f64::NAN, NONE),
        ] {
            assert_eq!(movement(v), bin);
        }
        let before = (41, 990., 400.);
        assert_eq!(fit(&d, before, (41, 999., 400.), (1., 0.)), 2);
        assert_eq!(fit(&d, before, (41, 999., 400.), (2.5, 0.)), 1);
        assert_eq!(fit(&d, before, (41, 990., 407.), (0., 1.)), 2);
        assert_eq!(fit(&d, before, (42, 0., 0.), (0., 0.)), 0);
    }

    #[test]
    fn crossing_record_finishes_once_even_with_a_late_tick_or_a_replacement() {
        let mut r = Recorder::for_test(1);
        let ring = r.output.as_ref().unwrap().ring.clone();
        r.depart("grant");
        assert!(ring.pop().is_none());
        for (reason, rule) in [
            ("grant", 6),
            ("take_granted", 7),
            ("recovery", 8),
            ("emergency", 9),
        ] {
            r.arrive("focus_msg", Some(u64::MAX), 1);
            let start = r.pending.as_ref().unwrap().start;
            r.tick(start + Duration::from_millis(1000));
            for _ in 0..1010 {
                r.report(1);
            }
            r.finish(start + Duration::from_millis(1000), Some(reason));
            assert_eq!(ring.pop().unwrap()[7..10], [rule, 1000, 1000]);
            r.depart(reason);
            assert!(ring.pop().is_none());
        }
        r.arrive("grant", Some(99), 1);
        r.arrive("recovery", None, 2);
        let start = r.pending.as_ref().unwrap().start;
        r.tick(start + Duration::from_millis(1001));
        r.arrive("other", None, 3);
        let start = r.pending.as_ref().unwrap().start;
        r.finish(start + Duration::from_millis(1001), Some("grant"));
        for code in [1, 3, 4] {
            let row = ring.pop().unwrap();
            assert_eq!(row[1], code);
            assert_eq!(row[7..13], [NONE; 6]);
            assert_eq!(row[17..21], [NONE; 4]);
            assert_eq!(row[21..], [0, 3, 0, 0, 0, 0, NONE, NONE]);
        }
        assert!(ring.pop().is_none());
    }

    #[test]
    fn crossing_record_early_reports_and_optional_mock_sample() {
        let d = [display()];
        let mut rec = Recorder::for_test(1);
        let ring = rec.output.as_ref().unwrap().ring.clone();
        let dir = tempfile::tempdir().unwrap();
        let hand = |rec: &mut Recorder, ms, doubt, exit| {
            rec.step(
                Step::Hand(ms, doubt),
                &d,
                (41, 990., 400.),
                (41, 999., 400.),
                (1., 0.),
                exit,
            )
        };
        rec.arrive("grant", Some(1), 1);
        hand(&mut rec, 20, Some(false), None);
        hand(&mut rec, 21, Some(true), None);
        let start = rec.pending.as_ref().unwrap().start;
        rec.tick(start + Duration::from_millis(1001));
        let held = ring.pop().unwrap();
        assert_eq!(held[8], NONE);
        assert_eq!(held[25..], [1, 1, NONE, NONE]);
        append(dir.path(), held).unwrap();

        rec.arrive("grant", Some(1), 2);
        let start = rec.pending.as_ref().unwrap().start;
        hand(
            &mut rec,
            5,
            Some(true),
            Some(ExitObservation {
                edge: Edge::Right,
                button: false,
                clearance: Clearance::Injection,
                doubted: true,
                continued: false,
            }),
        );
        rec.finish(start + Duration::from_millis(5), Some("crossing_local"));
        hand(&mut rec, 6, Some(true), None);
        let left = ring.pop().unwrap();
        assert_eq!(left[8..10], [5, 1]);
        assert_eq!(left[25..], [1, 2, NONE, NONE]);
        append(dir.path(), left).unwrap();

        rec.arrive("recovery", None, 3);
        let start = rec.pending.as_ref().unwrap().start;
        rec.tick(start + Duration::from_millis(1001));
        let quiet = ring.pop().unwrap();
        assert_eq!(quiet[25..], [0, 0, NONE, NONE]);
        append(dir.path(), quiet).unwrap();
        rec.arrive("other", None, 4);
        rec.pending.as_mut().unwrap().start_ms = 5;
        rec.report(4);
        rec.depart("focus_msg");
        let missing = ring.pop().unwrap();
        assert_eq!(missing[25..], [NONE, 0, NONE, NONE]);
        append(dir.path(), missing).unwrap();
        let data = std::fs::read_to_string(dir.path().join(CURRENT)).unwrap();
        assert_eq!(data.lines().count(), 5);
        for line in data.lines().skip(1) {
            assert!(consistent(line));
            assert_eq!(line.split('\t').count(), WIDTH);
            assert!(COLUMNS
                .iter()
                .zip(line.split('\t'))
                .all(|(key, s)| valid(key, s)));
        }
        if let Some(path) = std::env::var_os("SEAM_CROSSING_SAMPLE") {
            use std::io::Write;
            let mut file = std::fs::File::create_new(path).unwrap();
            file.write_all(data.as_bytes()).unwrap();
        }
    }

    #[test]
    fn crossing_record_mac_claim_grant_and_finish_read_the_same_release() {
        let _serial = MAC_OBSERVATIONS.lock().unwrap();
        let local = HostId::from_u128(1);
        let peer = HostId::from_u128(2);
        let mut rec = Recorder { mac: true, ..Recorder::for_test(1) };
        let ring = rec.output.as_ref().unwrap().ring.clone();
        let filter = std::sync::Mutex::new(seam_platform::warp::ParkWarpFilter::new());
        filter.lock().unwrap().note_warp(Some((700., 400.)), (800., 400.), 0);
        crossing::PLACEMENT.begin_grab();
        crossing::parked((800., 400.), true, seam_platform::uptime_ms());
        rec.arrive("focus_msg", Some(6), 3);
        crossing::note_release(&filter);
        crossing::PLACEMENT.hand(607., 0.); // Already local, still waiting for the grant.
        rec.grant(
            seam_core::FocusState::new(local, 3),
            (peer, Some(6)),
            false,
            &[display()],
            &Layout::new(1, local, vec![]),
            (41, 999., 400.),
        );
        crossing::PLACEMENT.hand(1., 0.);
        crossing::PLACEMENT.posting(true);
        crossing::PLACEMENT.posting(false);
        crossing::PLACEMENT.hand(-1279., 0.);
        crossing::PLACEMENT.own();
        crossing::PLACEMENT.hand(0., -720.);
        crossing::PLACEMENT.own();
        let start = rec.pending.as_ref().unwrap().start;
        rec.finish(start + Duration::from_millis(1001), None);
        let row = ring.pop().unwrap();
        assert_eq!(row[1..3], [2, 6]);
        assert_eq!(row[4..7], [2, 2, 3]);
        assert_eq!(row[27..], [2, 1]);
        assert_eq!(row[8], NONE);
        assert!(ring.pop().is_none());
        assert_eq!(filter.lock().unwrap().pending_jump(), Some((100., 0.)));
    }

    #[test]
    fn crossing_record_unknown_order_withholds_all_three_counts() {
        let _serial = MAC_OBSERVATIONS.lock().unwrap();
        let local = HostId::from_u128(1);
        let mut rec = Recorder { mac: true, ..Recorder::for_test(1) };
        let ring = rec.output.as_ref().unwrap().ring.clone();
        for ambiguous in [false, true] {
            crossing::PLACEMENT.begin_grab();
            rec.grant(
                seam_core::FocusState::new(local, 4),
                (HostId::from_u128(2), Some(6)),
                true,
                &[display()],
                &Layout::new(1, local, vec![]),
                (41, 999., 400.),
            );
            crossing::PLACEMENT.posting(true);
            if ambiguous {
                crossing::PLACEMENT.posting(false);
                crossing::PLACEMENT.own();
            }
            crossing::PLACEMENT.hand(-717., 0.);
            rec.depart("focus_msg");
            let row = ring.pop().unwrap();
            assert_eq!([row[6], row[27], row[28]], [NONE; 3]);
            assert!(consistent(format_row(row).trim_end()));
        }
        crossing::PLACEMENT.begin_grab();
    }

    #[test]
    fn crossing_record_mac_claim_without_grant_does_not_claim_a_placement() {
        let _serial = MAC_OBSERVATIONS.lock().unwrap();
        let mut rec = Recorder { mac: true, ..Recorder::for_test(1) };
        let ring = rec.output.as_ref().unwrap().ring.clone();
        crossing::PLACEMENT.begin_grab();
        rec.arrive("focus_msg", Some(6), 3);
        crossing::PLACEMENT.hand(1., 0.);
        crossing::PLACEMENT.posting(true);
        crossing::PLACEMENT.own();
        rec.depart("focus_msg");
        assert_eq!(ring.pop().unwrap()[6], NONE);

        // The abandoned watch must be closed before the next direct grant.
        rec.grant(
            seam_core::FocusState::new(HostId::from_u128(1), 4),
            (HostId::from_u128(2), Some(6)),
            true,
            &[display()],
            &Layout::new(1, HostId::from_u128(1), vec![]),
            (41, 999., 400.),
        );
        crossing::PLACEMENT.posting(true);
        crossing::PLACEMENT.own();
        rec.depart("focus_msg");
        assert_eq!(ring.pop().unwrap()[6], 0);
    }

    #[test]
    fn crossing_record_late_grant_fills_the_claim_once() {
        use seam_core::{FocusState, Placement};
        let local = HostId::from_u128(1);
        let remote = HostId::from_u128(2);
        let focus = FocusState::new(local, 3);
        let layout = Layout::new(
            1,
            local,
            vec![
                Placement {
                    host: local,
                    display_id: 41,
                    gx: 0,
                    gy: 0,
                    w: 1000,
                    h: 800,
                },
                Placement {
                    host: remote,
                    display_id: 42,
                    gx: 1000,
                    gy: 0,
                    w: 1000,
                    h: 800,
                },
            ],
        );
        let mut rec = Recorder::for_test(1);
        let ring = rec.output.as_ref().unwrap().ring.clone();
        let place = |rec: &mut Recorder| {
            rec.grant(
                focus,
                (remote, Some(6)),
                false,
                &[display()],
                &layout,
                (41, 999., 400.),
            )
        };
        place(&mut rec);
        assert!(rec.pending.is_none());
        rec.arrive("focus_msg", Some(5), 3);
        rec.report(1);
        place(&mut rec);
        place(&mut rec);
        rec.depart("take_granted");
        let row = ring.pop().unwrap();
        assert_eq!((row[1], row[2], row[9]), (2, 5, 1));
        assert_eq!(row[13..17], [0, 2, 5, 4]);
        assert!(ring.pop().is_none());
    }

    #[test]
    fn crossing_record_motion_rules_and_park_evidence() {
        let mut rec = Recorder::for_test(1);
        let ring = rec.output.as_ref().unwrap().ring.clone();
        let displays = [display()];
        for (i, source) in [
            Clearance::Unknown,
            Clearance::Hand,
            Clearance::Echo,
            Clearance::Injection,
            Clearance::Provisional,
            Clearance::Expired,
            Clearance::OtherDisplay,
            Clearance::Other,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(clearance(source), i as i64);
        }
        for (i, kind) in [
            Step::Hand(2, Some(true)),
            Step::Echo,
            Step::Grant,
            Step::Peer,
            Step::Repair,
        ]
        .into_iter()
        .enumerate()
        {
            for (park, doubt) in [
                (Some((-496., 404.)), 1),
                (Some((-495., 404.)), 2),
                (None, 3),
            ] {
                rec.arrive("grant", None, 1);
                rec.pending.as_mut().unwrap().park = park;
                let before = (41, 500., 400.);
                rec.step(
                    Step::Hand(1, Some(true)),
                    &displays,
                    before,
                    before,
                    (1., 0.),
                    None,
                );
                let exit = ExitObservation {
                    edge: Edge::Right,
                    clearance: Clearance::Provisional,
                    doubted: true,
                    continued: true,
                    button: true,
                };
                crossing::CORRECTED.set(Some((720., -19.)));
                rec.step(
                    kind,
                    &displays,
                    before,
                    (41, 999., 400.),
                    (3., 0.),
                    Some(exit),
                );
                crossing::CORRECTED.set(None);
                rec.depart("crossing_local");
                let row = ring.pop().unwrap();
                assert_eq!(row[7], 1 + i as i64);
                assert_eq!(row[10], 1);
                assert_eq!(row[17..21], [0, 2, 5, 4]);
                if i == 0 {
                    assert_eq!(row[11..13], [720, -20]);
                    assert_eq!(row[21..], [2, doubt, 4, 1, 2, 2, NONE, NONE]);
                } else {
                    assert_eq!(row[11..13], [10, 0]);
                    assert_eq!(row[21..], [0, 3, 4, 0, 1, 2, NONE, NONE]);
                }
            }
        }
    }

    #[test]
    fn crossing_record_rolling_limit_full_ring_and_restart() {
        let ring = Arc::new(Ring::new());
        let mut out = Output::new(ring.clone());
        let now = Instant::now();
        for n in 0..60 {
            out.send(now + Duration::from_millis(n), [n as i64; WIDTH]);
        }
        for _ in 0..500 {
            out.send(now + Duration::from_millis(59999), [999; WIDTH]);
        }
        for n in 60..65 {
            out.send(now + Duration::from_millis(59940 + n), [n as i64; WIDTH]);
        }
        assert_eq!(out.lost, 501);
        drop(out);
        assert!(ring.stop.load(Acquire));
        for n in 0..64 {
            assert_eq!(ring.pop(), Some([n; WIDTH]));
        }
        assert!(ring.pop().is_none());
        let mut next = Recorder::for_test(1);
        next.arrive("grant", None, 1);
        next.depart("recovery");
        assert!(next.output.as_ref().unwrap().ring.pop().is_some());
    }
}
