//! Title memory for the control port: `read_memory`, `scan_memory` and
//! `write_memory` (the title's globals sit
//! at fixed offsets of its image, found by a memory diff).
//!
//! Reads go through the host's own copy of title memory (`crate::host`'s
//! `read`: [`crate::safecopy`], or the kernel with `VICTORY_SAFE_COPY=0`),
//! so a page that is not there fails the read instead of faulting the
//! process, and a read never meets the write guards (a guarded block is
//! read-only, so it reads without a fault; the fault handler sends faults of
//! these copies to their failing exit, never to the guards). Pages that are
//! not committed, are guard pages (touching one would use up a title
//! thread's stack guard), no-access, uncached or write-combined are not
//! read at all: they are asked of Windows first.
//!
//! Writes are refused unless `VICTORY_CONTROL_WRITE=1` and the whole range
//! lies inside one line of the allow-list (`VICTORY_CONTROL_WRITE_ALLOW`,
//! else `memory-write-allow.txt` in `VICTORY_RUN_DIR`), read again at each
//! write. A write is done as the host's copies into title memory at a
//! submission are: the guards are told first (`crate::watch::writing`, as
//! for the kernel's writes), the bytes go in by the same safe copy, then the
//! journal (`crate::watch::wrote`) and the card's copies
//! (`crate::shadow::send_copied`) learn of it. Each write is logged (warn).
//!
//! Addresses are `0x...` (absolute) or `image+0x...` (from the title
//! image's base, the same in every launch of one exe build).

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::json::{Value, n, obj, s};

const PAGE: usize = 4096;
/// The longest read.
pub(crate) const MOST_READ: usize = 64 << 10;
/// The longest write.
pub(crate) const MOST_WRITE: usize = 256;
/// Hits a reply lists at most.
pub(crate) const MOST_SHOWN: usize = 1000;
/// Hits kept between scans at most (12 bytes each).
pub(crate) const MOST_KEPT: usize = 4 << 20;
/// What one scan reads at most.
const MOST_SCANNED: usize = 8 << 30;
/// What one copy of a scan takes.
const CHUNK: usize = 1 << 20;

static IMAGE: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

/// The title's main image: its base, and its size (0: found when first
/// asked, from its PE headers, else its allocation). The runtime says, once.
pub fn set_title_image(base: usize, size: usize) {
    IMAGE[1].store(size, Ordering::Relaxed);
    IMAGE[0].store(base, Ordering::Release);
}

pub(crate) fn image() -> Option<(usize, usize)> {
    let base = IMAGE[0].load(Ordering::Acquire);
    if base == 0 {
        return None;
    }
    let mut size = IMAGE[1].load(Ordering::Relaxed);
    if size == 0 {
        size = image_size(base);
        IMAGE[1].store(size, Ordering::Relaxed);
    }
    Some((base, size))
}

/// `SizeOfImage` of the PE headers at `base` if they are there, else how
/// far the allocation at `base` reaches.
fn image_size(base: usize) -> usize {
    let mut head = [0u8; 0x400];
    if read_title(base, &mut head).is_empty() && head[..2] == *b"MZ" {
        let nt = u32::from_le_bytes(head[0x3c..0x40].try_into().unwrap()) as usize;
        if nt + 0x54 <= head.len() && head[nt..nt + 4] == *b"PE\0\0" {
            let size = u32::from_le_bytes(head[nt + 0x50..nt + 0x54].try_into().unwrap()) as usize;
            if size != 0 {
                return size;
            }
        }
    }
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut at = base;
    loop {
        // SAFETY: plain data the query fills in, a valid out pointer.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0
            || info.AllocationBase as usize != base
            || info.RegionSize == 0
        {
            return at - base;
        }
        at = info.BaseAddress as usize + info.RegionSize;
    }
}

/// `at` as `0x...`.
pub(crate) fn hex(at: usize) -> String {
    format!("{at:#x}")
}

/// `at` as `image+0x...` if it lies in the image.
pub(crate) fn in_image(at: usize, image: Option<(usize, usize)>) -> Option<String> {
    let (base, size) = image?;
    (base..base + size).contains(&at).then(|| format!("image+{:#x}", at - base))
}

fn hex_number(text: &str) -> Option<usize> {
    let t = text.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if t.is_empty() || t.len() > 16 {
        return None;
    }
    usize::from_str_radix(t, 16).ok()
}

/// An address: `0x7ff6...`, `image+0x1234` (hexadecimal, `0x` optional
/// after `image+`), or a whole JSON number.
pub(crate) fn parse_address(v: Option<&Value>, image: Option<(usize, usize)>) -> Result<usize, String> {
    match v {
        Some(Value::Str(text)) => address_text(text, image),
        Some(Value::Num(x)) if *x >= 0.0 && x.fract() == 0.0 && *x < 9.0e15 => Ok(*x as usize),
        _ => Err("an address is \"0x...\" or \"image+0x...\"".into()),
    }
}

fn address_text(text: &str, image: Option<(usize, usize)>) -> Result<usize, String> {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix("image+") {
        let (base, size) = image.ok_or("the title's image is not known yet")?;
        let off = hex_number(rest).ok_or_else(|| format!("{t:?}: not an offset in hexadecimal"))?;
        if off >= size {
            return Err(format!("{t:?}: beyond the image ({size:#x} bytes)"));
        }
        return Ok(base + off);
    }
    if t.starts_with("0x") || t.starts_with("0X") {
        return hex_number(t).ok_or_else(|| format!("{t:?}: not an address"));
    }
    Err(format!("{t:?}: an address is \"0x...\" or \"image+0x...\""))
}

/// A run of pages Windows says can be read: committed, readable, no guard
/// page, not no-access, uncached or write-combined. `writable`: only those
/// that can also be written.
fn readable(protect: u32, writable: bool) -> bool {
    const GUARD: u32 = 0x100;
    const NOCACHE: u32 = 0x200;
    const WRITECOMBINE: u32 = 0x400;
    if protect & (GUARD | NOCACHE | WRITECOMBINE) != 0 {
        return false;
    }
    match protect & 0xff {
        0x04 | 0x08 | 0x40 | 0x80 => true,
        0x02 | 0x20 => !writable,
        _ => false,
    }
}

/// The readable runs of `[from, to)`, in order, each cut to it.
pub(crate) fn regions(from: usize, to: usize, writable: bool) -> Vec<(usize, usize)> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut at = from;
    while at < to {
        // SAFETY: plain data the query fills in.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0 {
            break;
        }
        let end = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(to);
        if end <= at {
            break;
        }
        if info.State == MEM_COMMIT && readable(info.Protect, writable) {
            match out.last_mut() {
                Some(last) if last.1 == at => last.1 = end,
                _ => out.push((at, end)),
            }
        }
        at = end;
    }
    out
}

/// Copies title memory `[at, at + out.len())` into `out` (the host's copy:
/// fails, never faults); the runs of `out` (offsets) that could not be
/// read, in order. Those bytes are 0.
pub(crate) fn read_title(at: usize, out: &mut [u8]) -> Vec<(usize, usize)> {
    let end = at + out.len();
    let mut missing = Vec::new();
    let mut seen = at;
    for (from, to) in regions(at, end, false) {
        if from > seen {
            out[seen - at..from - at].fill(0);
            push_run(&mut missing, seen - at, from - at);
        }
        for (a, b) in read_known(from, &mut out[from - at..to - at]) {
            push_run(&mut missing, from - at + a, from - at + b);
        }
        seen = to;
    }
    if seen < end {
        out[seen - at..].fill(0);
        push_run(&mut missing, seen - at, end - at);
    }
    missing
}

fn push_run(runs: &mut Vec<(usize, usize)>, a: usize, b: usize) {
    match runs.last_mut() {
        Some(last) if last.1 == a => last.1 = b,
        _ => runs.push((a, b)),
    }
}

/// [`read_title`] of memory Windows said can be read (no question asked):
/// one copy, else page by page.
fn read_known(at: usize, out: &mut [u8]) -> Vec<(usize, usize)> {
    let mut missing = Vec::new();
    if out.is_empty() || copy_in(at, out) {
        return missing;
    }
    let end = at + out.len();
    let mut piece = at;
    while piece < end {
        let next = ((piece / PAGE + 1) * PAGE).min(end);
        let (a, b) = (piece - at, next - at);
        if !copy_in(piece, &mut out[a..b]) {
            out[a..b].fill(0);
            push_run(&mut missing, a, b);
        }
        piece = next;
    }
    missing
}

fn copy_in(from: usize, out: &mut [u8]) -> bool {
    crate::host::read(from as *const u8, out.as_mut_ptr(), out.len())
}

/// A value's type for scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ty {
    U8,
    U32,
    I32,
    F32,
}

impl Ty {
    pub(crate) fn parse(text: Option<&str>) -> Result<Ty, String> {
        match text.unwrap_or("u32") {
            "u8" => Ok(Ty::U8),
            "u32" => Ok(Ty::U32),
            "i32" => Ok(Ty::I32),
            "f32" => Ok(Ty::F32),
            other => Err(format!("type {other:?}: u8, u32, i32 or f32")),
        }
    }

    pub(crate) fn size(self) -> usize {
        if self == Ty::U8 { 1 } else { 4 }
    }

    fn name(self) -> &'static str {
        match self {
            Ty::U8 => "u8",
            Ty::U32 => "u32",
            Ty::I32 => "i32",
            Ty::F32 => "f32",
        }
    }

    /// A JSON number as this type's bits.
    pub(crate) fn bits(self, v: f64) -> Result<u32, String> {
        let whole = v.fract() == 0.0;
        match self {
            Ty::U8 if whole && (0.0..=255.0).contains(&v) => Ok(v as u32),
            Ty::U32 if whole && (0.0..=u32::MAX as f64).contains(&v) => Ok(v as u32),
            Ty::I32 if whole && (i32::MIN as f64..=i32::MAX as f64).contains(&v) => Ok(v as i32 as u32),
            Ty::F32 if v.is_finite() => Ok((v as f32).to_bits()),
            _ => Err(format!("{v} is no {}", self.name())),
        }
    }

    /// Bits as a number.
    pub(crate) fn value(self, bits: u32) -> f64 {
        match self {
            Ty::U8 | Ty::U32 => f64::from(bits),
            Ty::I32 => f64::from(bits as i32),
            Ty::F32 => f64::from(f32::from_bits(bits)),
        }
    }

    fn at(self, bytes: &[u8], i: usize) -> u32 {
        match self {
            Ty::U8 => u32::from(bytes[i]),
            _ => u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]),
        }
    }

    /// Whether `bits` is `want` (an f32 within `tolerance`).
    fn equals(self, bits: u32, want: u32, tolerance: f64) -> bool {
        if self == Ty::F32 {
            let (a, b) = (f32::from_bits(bits), f32::from_bits(want));
            return a == b || (f64::from(a) - f64::from(b)).abs() <= tolerance;
        }
        bits == want
    }
}

/// How the hits of the last scan are narrowed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Filter {
    Changed,
    Unchanged,
    Equals(u32),
    Increased,
    Decreased,
}

impl Filter {
    pub(crate) fn parse(text: &str, ty: Ty, value: Option<f64>) -> Result<Filter, String> {
        Ok(match text {
            "changed" => Filter::Changed,
            "unchanged" => Filter::Unchanged,
            "increased" => Filter::Increased,
            "decreased" => Filter::Decreased,
            "equals" => Filter::Equals(ty.bits(value.ok_or("filter \"equals\" needs \"value\"")?)?),
            other => return Err(format!("filter {other:?}: changed, unchanged, equals, increased or decreased")),
        })
    }

    fn keeps(self, ty: Ty, was: u32, now: u32, tolerance: f64) -> bool {
        match self {
            Filter::Changed => was != now,
            Filter::Unchanged => was == now,
            Filter::Equals(want) => ty.equals(now, want, tolerance),
            Filter::Increased => ty.value(now) > ty.value(was),
            Filter::Decreased => ty.value(now) < ty.value(was),
        }
    }
}

/// The hits a scan keeps for the next filter.
#[derive(Debug, Default)]
pub(crate) struct Hits {
    pub(crate) ty: Option<Ty>,
    pub(crate) at: Vec<usize>,
    pub(crate) was: Vec<u32>,
    /// More matched than [`MOST_KEPT`]: the rest were not kept.
    pub(crate) truncated: bool,
    pub(crate) scanned: usize,
}

static HITS: Mutex<Hits> = Mutex::new(Hits { ty: None, at: Vec::new(), was: Vec::new(), truncated: false, scanned: 0 });

/// A new scan of `ranges` (readable runs, from [`regions`], in order) for
/// `want`.
pub(crate) fn scan(ranges: &[(usize, usize)], ty: Ty, want: u32, tolerance: f64, keep: usize) -> Hits {
    let mut hits = Hits { ty: Some(ty), ..Hits::default() };
    let size = ty.size();
    let mut buf = vec![0u8; CHUNK];
    'all: for &(from, to) in ranges {
        let mut at = from.next_multiple_of(size);
        while at + size <= to {
            if hits.scanned >= MOST_SCANNED {
                hits.truncated = true;
                break 'all;
            }
            let len = (CHUNK - at % PAGE).min(to - at);
            let piece = &mut buf[..len];
            let missing = read_known(at, piece);
            hits.scanned += len;
            let mut gaps = missing.iter().peekable();
            let mut i = 0;
            while i + size <= len {
                // Bytes that could not be read match nothing.
                while gaps.peek().is_some_and(|g| g.1 <= i) {
                    gaps.next();
                }
                if let Some(&&(a, b)) = gaps.peek()
                    && i + size > a
                {
                    i = b.next_multiple_of(size);
                    continue;
                }
                let bits = ty.at(piece, i);
                if ty.equals(bits, want, tolerance) {
                    if hits.at.len() >= keep {
                        hits.truncated = true;
                        break 'all;
                    }
                    hits.at.push(at + i);
                    hits.was.push(bits);
                }
                i += size;
            }
            // A value is never cut (pieces end at a multiple of its size).
            at += len / size * size;
        }
    }
    hits
}

/// `hits` narrowed by `filter`, each kept one's value now taken as its last.
pub(crate) fn narrow(hits: &mut Hits, filter: Filter, tolerance: f64) {
    let Some(ty) = hits.ty else { return };
    let size = ty.size();
    let mut kept = 0;
    let mut bytes = [0u8; 4];
    let (Some(&first), Some(&last)) = (hits.at.first(), hits.at.last()) else { return };
    // One walk of Windows' regions for all (the hits are in order).
    let known = regions(first, last + size, false);
    let mut r = 0;
    for i in 0..hits.at.len() {
        let at = hits.at[i];
        while r < known.len() && known[r].1 < at + size {
            r += 1;
        }
        if r == known.len() || known[r].0 > at || !copy_in(at, &mut bytes[..size]) {
            continue;
        }
        let now = ty.at(&bytes, 0);
        if filter.keeps(ty, hits.was[i], now, tolerance) {
            hits.at[kept] = at;
            hits.was[kept] = now;
            kept += 1;
        }
    }
    hits.at.truncate(kept);
    hits.was.truncate(kept);
}

fn shown(hits: &Hits, most: usize, image: Option<(usize, usize)>) -> Value {
    let ty = hits.ty.unwrap_or(Ty::U32);
    Value::Arr(
        hits.at
            .iter()
            .zip(&hits.was)
            .take(most)
            .map(|(&at, &bits)| {
                obj(vec![
                    ("addr", s(hex(at))),
                    ("at", in_image(at, image).map_or(Value::Null, s)),
                    ("value", n(ty.value(bits))),
                ])
            })
            .collect(),
    )
}

/// The ranges a scan reads: `start`..`end` if given (readable pages), else
/// the image's writable pages.
fn scan_ranges(request: &Value, image: Option<(usize, usize)>) -> Result<(Vec<(usize, usize)>, String), String> {
    match (request.get("start"), request.get("end")) {
        (None, None) => {
            let (base, size) = image.ok_or("the title's image is not known yet: give \"start\" and \"end\"")?;
            Ok((regions(base, base + size, true), "the image's writable pages".into()))
        }
        (Some(a), Some(b)) => {
            let (from, to) = (parse_address(Some(a), image)?, parse_address(Some(b), image)?);
            if to <= from {
                return Err("\"end\" must lie above \"start\"".into());
            }
            Ok((regions(from, to, false), format!("{}..{}", hex(from), hex(to))))
        }
        _ => Err("give both \"start\" and \"end\", or neither (the image)".into()),
    }
}

/// `read_memory` {`addr`, `len` (at most 64 KiB)}.
pub(crate) fn read_command(request: &Value) -> Result<Value, String> {
    let image = image();
    let at = parse_address(request.get("addr"), image)?;
    let len = request.get("len").and_then(Value::as_f64).map_or(Ok(64), |v| {
        if v >= 1.0 && v <= MOST_READ as f64 && v.fract() == 0.0 { Ok(v as usize) } else { Err("len: 1 to 65536 bytes") }
    })?;
    if at.checked_add(len).is_none() {
        return Err("the range wraps".into());
    }
    let mut bytes = vec![0u8; len];
    let missing = read_title(at, &mut bytes);
    let mut text = String::with_capacity(len * 2);
    let mut gaps = missing.iter().peekable();
    for (i, b) in bytes.iter().enumerate() {
        while gaps.peek().is_some_and(|g| g.1 <= i) {
            gaps.next();
        }
        if gaps.peek().is_some_and(|g| g.0 <= i) {
            text.push_str("??");
        } else {
            text.push_str(&format!("{b:02x}"));
        }
    }
    Ok(obj(vec![
        ("addr", s(hex(at))),
        ("at", in_image(at, image).map_or(Value::Null, s)),
        ("len", n(len as f64)),
        ("hex", s(text)),
        (
            "unreadable",
            Value::Arr(missing.iter().map(|&(a, b)| obj(vec![("offset", n(a as f64)), ("len", n((b - a) as f64))])).collect()),
        ),
    ]))
}

/// `scan_memory` {`value`, `type` (u32), `start`/`end` (else the image),
/// `tolerance` (f32), `max` (100, at most 1000)}, or {`filter`, `value`
/// for `equals`, `max`}: the hits of the last scan narrowed.
pub(crate) fn scan_command(request: &Value) -> Result<Value, String> {
    let image = image();
    let most = request.get("max").and_then(Value::as_f64).map_or(100, |v| v.clamp(0.0, MOST_SHOWN as f64) as usize);
    let tolerance = request.get("tolerance").and_then(Value::as_f64).map_or(1e-4, |v| v.abs());
    let value = request.get("value").and_then(Value::as_f64);
    let started = std::time::Instant::now();
    let mut hits = HITS.lock().unwrap_or_else(|e| e.into_inner());
    let (what, before) = if let Some(filter) = request.get("filter").and_then(Value::as_str) {
        let ty = hits.ty.ok_or("no scan to filter yet: scan for a value first")?;
        if let Some(asked) = request.get("type").and_then(Value::as_str)
            && Ty::parse(Some(asked))? != ty
        {
            return Err(format!("the last scan was of {}; a filter keeps its type", ty.name()));
        }
        let filter = Filter::parse(filter, ty, value)?;
        let before = hits.at.len();
        narrow(&mut hits, filter, tolerance);
        (format!("filter {filter:?}"), Some(before))
    } else {
        let ty = Ty::parse(request.get("type").and_then(Value::as_str))?;
        let want = ty.bits(value.ok_or("scan_memory needs \"value\" (or \"filter\" for the last scan's hits)")?)?;
        let (ranges, said) = scan_ranges(request, image)?;
        *hits = scan(&ranges, ty, want, tolerance, MOST_KEPT);
        (format!("scan of {said} for {} {}", ty.name(), ty.value(want)), None)
    };
    let mut reply = vec![
        ("did", s(what)),
        ("type", s(hits.ty.map_or("u32", Ty::name))),
        ("hits", n(hits.at.len() as f64)),
        ("truncated", Value::Bool(hits.truncated)),
        ("scanned_mb", n((hits.scanned as f64 / 1048576.0 * 10.0).round() / 10.0)),
        ("ms", n(started.elapsed().as_millis() as f64)),
        ("first", shown(&hits, most, image)),
    ];
    if let Some(before) = before {
        reply.insert(3, ("before", n(before as f64)));
    }
    Ok(obj(reply))
}

victory_core::launch_var!("VICTORY_CONTROL_WRITE", "0", "Writes through the control port and the menu: memory (allow-listed), the clock, teleport, cash (1)");

/// Whether writes are asked for (`VICTORY_CONTROL_WRITE=1`).
pub(crate) fn write_on() -> bool {
    crate::switch::on("VICTORY_CONTROL_WRITE")
}

victory_core::launch_var!("VICTORY_CONTROL_WRITE_ALLOW", "", "The memory-write allow-list (unset: memory-write-allow.txt in VICTORY_RUN_DIR)");

/// Where the allow-list is.
pub(crate) fn allow_path() -> Option<std::path::PathBuf> {
    std::env::var_os("VICTORY_CONTROL_WRITE_ALLOW")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("VICTORY_RUN_DIR").map(|d| std::path::Path::new(&d).join("memory-write-allow.txt")))
}

/// The allow-list's ranges: a line `<address>:<bytes>` each (`image+0x1234:4`,
/// `0x7ff6...:8`), `#` to the end of a line a comment. A line that cannot
/// be read refuses the list.
pub(crate) fn parse_allow(text: &str, image: Option<(usize, usize)>) -> Result<Vec<(usize, usize)>, String> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        let bad = |why: String| format!("allow-list line {}: {why}", i + 1);
        let (addr, len) = line.rsplit_once(':').ok_or_else(|| bad(format!("{line:?} is not <address>:<bytes>")))?;
        let at = address_text(addr, image).map_err(bad)?;
        let len = len.trim();
        let len = if len.starts_with("0x") { hex_number(len) } else { len.parse().ok() }
            .filter(|&l: &usize| l >= 1 && l <= 1 << 20)
            .ok_or_else(|| bad(format!("{len:?} bytes")))?;
        out.push((at, len));
    }
    Ok(out)
}

/// Whether `[at, at + len)` lies inside one range of `allowed`.
pub(crate) fn allowed(allowed: &[(usize, usize)], at: usize, len: usize) -> bool {
    allowed.iter().any(|&(a, l)| at >= a && at.saturating_add(len) <= a.saturating_add(l))
}

/// The bytes a write asks for: `hex` ("0e000000"), or `value` and `type`.
fn write_bytes(request: &Value) -> Result<Vec<u8>, String> {
    if let Some(text) = request.get("hex").and_then(Value::as_str) {
        let digits: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        if digits.is_empty() || digits.len() % 2 != 0 {
            return Err("hex: an even number of hexadecimal digits".into());
        }
        return (0..digits.len() / 2)
            .map(|i| u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).map_err(|_| format!("hex {text:?}")))
            .collect();
    }
    let ty = Ty::parse(request.get("type").and_then(Value::as_str))?;
    let v = request.get("value").and_then(Value::as_f64).ok_or("write_memory needs \"hex\", or \"value\" and \"type\"")?;
    let bits = ty.bits(v)?;
    Ok(bits.to_le_bytes()[..ty.size()].to_vec())
}

/// `write_memory` {`addr`, `hex` | `value` + `type`}, as [`write`] says.
pub(crate) fn write_command(request: &Value) -> Result<Value, String> {
    let image = image();
    let at = parse_address(request.get("addr"), image)?;
    let bytes = write_bytes(request)?;
    let list = match allow_path() {
        Some(path) => std::fs::read_to_string(&path)
            .map_err(|e| format!("allow-list {}: {e} (lines like image+0x1234:4)", path.display()))
            .map(|text| (path, text)),
        None => Err("no allow-list: VICTORY_RUN_DIR (or VICTORY_CONTROL_WRITE_ALLOW) is not set".into()),
    };
    let (before, after) = write(write_on(), list.as_ref().map(|(_, t)| t.as_str()).map_err(String::clone), image, at, &bytes)?;
    let landed = after == bytes;
    tracing::warn!(
        addr = %hex(at),
        at = %in_image(at, image).unwrap_or_default(),
        before = %to_hex(&before),
        after = %to_hex(&after),
        landed,
        "control port: wrote title memory (VICTORY_CONTROL_WRITE=1)"
    );
    Ok(obj(vec![
        ("addr", s(hex(at))),
        ("at", in_image(at, image).map_or(Value::Null, s)),
        ("len", n(bytes.len() as f64)),
        ("before", s(to_hex(&before))),
        ("after", s(to_hex(&after))),
        ("landed", Value::Bool(landed)),
    ]))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes `bytes` at `at` if `on` and the allow-list (`list`, its text)
/// holds the range; what was there before and is there after.
pub(crate) fn write(
    on: bool,
    list: Result<&str, String>,
    image: Option<(usize, usize)>,
    at: usize,
    bytes: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), String> {
    if !on {
        return Err("writes are off: the launch needs VICTORY_CONTROL_WRITE=1".into());
    }
    if bytes.is_empty() || bytes.len() > MOST_WRITE {
        return Err(format!("1 to {MOST_WRITE} bytes a write"));
    }
    let len = bytes.len();
    let end = at.checked_add(len).ok_or("the range wraps")?;
    if !allowed(&parse_allow(list?, image)?, at, len) {
        return Err(format!("{}..{} is not on the allow-list", hex(at), hex(end)));
    }
    // Committed, writable pages only (and no guard page): asked first.
    let writable: usize = regions(at, end, true).iter().map(|r| r.1 - r.0).sum();
    // Guarded blocks are read-only until a write opens them.
    let readable: usize = regions(at, end, false).iter().map(|r| r.1 - r.0).sum();
    if readable != len {
        return Err(format!("{}..{} is not all committed, readable memory", hex(at), hex(end)));
    }
    let mut before = vec![0u8; len];
    if !read_title(at, &mut before).is_empty() {
        return Err("the range could not be read".into());
    }
    if writable != len && !crate::watch::guarded(at, end) {
        return Err(format!("{}..{} is read-only memory, not guarded by us", hex(at), hex(end)));
    }
    // As the host's copies into title memory at a submission: the guards
    // first (a kernel copy does not fault into them), the bytes, then the
    // journal and the card's copies.
    crate::watch::kernel_will_write(at, len);
    let _ = crate::host::read(bytes.as_ptr(), at as *mut u8, len);
    crate::watch::wrote(at, len);
    if crate::host::send::own() {
        crate::shadow::send_copied(at, len);
    }
    let mut after = vec![0u8; len];
    let _ = read_title(at, &mut after);
    Ok((before, after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        VirtualAlloc, VirtualFree, VirtualProtect,
    };

    struct Pages(*mut u8, usize);

    impl Pages {
        fn new(len: usize) -> Pages {
            // SAFETY: plain allocation.
            let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
            assert!(!at.is_null());
            // SAFETY: the whole allocation, ours.
            unsafe { std::ptr::write_bytes(at.cast::<u8>(), 0, len) };
            Pages(at.cast(), len)
        }
        fn at(&self, i: usize) -> usize {
            self.0 as usize + i
        }
        fn put(&self, i: usize, bytes: &[u8]) {
            // SAFETY: inside the allocation.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.0.add(i), bytes.len()) };
        }
        fn protect(&self, i: usize, protect: u32) -> u32 {
            let mut old = 0;
            // SAFETY: a page of our allocation.
            unsafe { VirtualProtect(self.0.add(i).cast(), PAGE, protect, &mut old) };
            old
        }
    }

    impl Drop for Pages {
        fn drop(&mut self) {
            // SAFETY: our allocation.
            unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
        }
    }

    fn protection(at: usize) -> u32 {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
        // SAFETY: plain data, a valid out pointer.
        unsafe {
            let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            VirtualQuery(at as *const _, &mut info, size_of_val(&info));
            info.Protect
        }
    }

    #[test]
    fn addresses_parse() {
        let image = Some((0x1_4000_0000usize, 0x10_0000usize));
        assert_eq!(parse_address(Some(&s("0x7ff612340000")), None), Ok(0x7ff6_1234_0000));
        assert_eq!(parse_address(Some(&s("image+0x1234")), image), Ok(0x1_4000_1234));
        assert_eq!(parse_address(Some(&s("image+ff")), image), Ok(0x1_4000_00ff));
        assert_eq!(parse_address(Some(&n(4096)), None), Ok(4096));
        for bad in ["image+0x100000", "1234", "0x", "0xzz", "image+", "0x12345678901234567"] {
            assert!(parse_address(Some(&s(bad)), image).is_err(), "{bad}");
        }
        assert!(parse_address(Some(&s("image+0x10")), None).is_err());
        assert!(parse_address(None, image).is_err());
        assert!(parse_address(Some(&n(-1)), image).is_err());
        assert_eq!(in_image(0x1_4000_0010, image).as_deref(), Some("image+0x10"));
        assert_eq!(in_image(0x1_4010_0000, image), None);
    }

    #[test]
    fn types_and_filters() {
        assert_eq!(Ty::U32.bits(14.0), Ok(14));
        assert_eq!(Ty::I32.bits(-1.0), Ok(u32::MAX));
        assert_eq!(Ty::I32.value(u32::MAX), -1.0);
        assert!(Ty::U8.bits(256.0).is_err());
        assert!(Ty::U32.bits(1.5).is_err());
        assert!(Ty::U32.bits(-1.0).is_err());
        assert_eq!(Ty::F32.value(Ty::F32.bits(0.5).unwrap()), 0.5);
        assert!(Ty::parse(Some("f64")).is_err());
        assert_eq!(Ty::parse(None), Ok(Ty::U32));
        let f = |text, v| Filter::parse(text, Ty::I32, v);
        assert!(f("equals", None).is_err());
        assert!(f("bigger", None).is_err());
        assert!(f("increased", None).unwrap().keeps(Ty::I32, (-2i32) as u32, 1, 0.0));
        assert!(!f("increased", None).unwrap().keeps(Ty::U32, 5, 5, 0.0));
        assert!(f("decreased", None).unwrap().keeps(Ty::I32, 1, (-2i32) as u32, 0.0));
        assert!(f("changed", None).unwrap().keeps(Ty::U32, 1, 2, 0.0));
        assert!(f("unchanged", None).unwrap().keeps(Ty::U32, 2, 2, 0.0));
        assert!(Filter::Equals(Ty::F32.bits(12.0).unwrap()).keeps(Ty::F32, 0, Ty::F32.bits(12.00001).unwrap(), 1e-4));
        assert!(!Filter::Equals(Ty::F32.bits(12.0).unwrap()).keeps(Ty::F32, 0, Ty::F32.bits(12.1).unwrap(), 1e-4));
    }

    /// Reads: whole, across a page that is not there, and never through a
    /// guard page (which keeps its guard).
    #[test]
    fn reads_fail_instead_of_faulting_and_leave_guard_pages_alone() {
        assert!(crate::safecopy::on());
        let p = Pages::new(4 * PAGE);
        p.put(PAGE - 2, &[1, 2, 3, 4]);
        let mut out = [0u8; 4];
        assert!(read_title(p.at(PAGE - 2), &mut out).is_empty());
        assert_eq!(out, [1, 2, 3, 4]);
        // Page 1 not there, page 2 a guard page, page 3 no-access.
        // SAFETY: a page of our allocation.
        unsafe { VirtualFree(p.0.add(PAGE).cast(), PAGE, MEM_DECOMMIT) };
        p.protect(2 * PAGE, PAGE_READWRITE | PAGE_GUARD);
        p.protect(3 * PAGE, PAGE_NOACCESS);
        let mut all = vec![0xEEu8; 4 * PAGE];
        let missing = read_title(p.at(0), &mut all);
        assert_eq!(missing, [(PAGE, 4 * PAGE)]);
        assert_eq!(&all[PAGE - 2..PAGE], &[1, 2]);
        assert!(all[PAGE..].iter().all(|&b| b == 0));
        assert_eq!(protection(p.at(2 * PAGE)), PAGE_READWRITE | PAGE_GUARD, "the guard page is untouched");
        let r = read_command(&obj(vec![("addr", s(hex(p.at(PAGE - 2)))), ("len", n(6))])).unwrap();
        assert_eq!(r.get("hex").and_then(Value::as_str), Some("0102????????"));
        assert!(read_command(&obj(vec![("addr", s(hex(p.at(0)))), ("len", n(65537))])).is_err());
        // Read-only memory reads (guarded blocks are read-only).
        p.protect(0, PAGE_READONLY);
        assert!(read_title(p.at(PAGE - 2), &mut out[..2]).is_empty());
        assert_eq!(regions(p.at(0), p.at(4 * PAGE), true), []);
        assert_eq!(regions(p.at(0), p.at(4 * PAGE), false), [(p.at(0), p.at(PAGE))]);
        p.protect(2 * PAGE, PAGE_READWRITE);
    }

    /// A scan keeps every hit (not only those a reply shows), across pieces
    /// and holes, and the filters narrow them as the values change.
    #[test]
    fn scans_keep_all_hits_and_filters_narrow_them() {
        assert!(crate::safecopy::on());
        let p = Pages::new(CHUNK + 8 * PAGE);
        // 1500 hits of 14, one at the first piece's end.
        let mut spots: Vec<usize> = (0..1500).map(|i| i * 64 + 8).collect();
        spots.push(CHUNK - 4);
        spots.push(CHUNK + 4 * PAGE + 12);
        for &i in &spots {
            p.put(i, &14u32.to_le_bytes());
        }
        // Not aligned: no u32 hit.
        p.put(CHUNK + 4 * PAGE + 101, &14u32.to_le_bytes());
        // A hole in the middle: skipped.
        // SAFETY: a page of our allocation.
        unsafe { VirtualFree(p.0.add(CHUNK + 2 * PAGE).cast(), PAGE, MEM_DECOMMIT) };
        let range = [(p.at(0), p.at(CHUNK + 8 * PAGE))];
        let regions = regions(range[0].0, range[0].1, false);
        assert_eq!(regions.len(), 2);
        let mut hits = scan(&regions, Ty::U32, 14, 0.0, MOST_KEPT);
        assert!(!hits.truncated);
        let mut found = hits.at.clone();
        found.sort();
        assert_eq!(found, spots.iter().map(|&i| p.at(i)).collect::<Vec<_>>());
        // The reply shows 1000; all are kept.
        assert!(hits.at.len() > MOST_SHOWN);
        assert!(matches!(shown(&hits, MOST_SHOWN, None), Value::Arr(a) if a.len() == MOST_SHOWN));
        // u8: the unaligned one too.
        let bytes = scan(&regions, Ty::U8, 14, 0.0, MOST_KEPT);
        assert_eq!(bytes.at.len(), spots.len() + 1);
        // Too many to keep.
        let few = scan(&regions, Ty::U32, 14, 0.0, 10);
        assert!(few.truncated && few.at.len() == 10);
        // The clock moves: three of them tick to 15, one goes away.
        for &i in &spots[..3] {
            p.put(i, &15u32.to_le_bytes());
        }
        p.put(spots[3], &13u32.to_le_bytes());
        narrow(&mut hits, Filter::Changed, 0.0);
        assert_eq!(hits.at.len(), 4);
        narrow(&mut hits, Filter::Increased, 0.0);
        assert_eq!(hits.at.len(), 0, "the last values were taken: nothing rose since");
        let mut hits = scan(&regions, Ty::U32, 14, 0.0, MOST_KEPT);
        assert_eq!(hits.at.len(), spots.len() - 4);
        p.put(spots[4], &15u32.to_le_bytes());
        narrow(&mut hits, Filter::Unchanged, 0.0);
        assert_eq!(hits.at.len(), spots.len() - 5);
        narrow(&mut hits, Filter::Equals(14), 0.0);
        assert_eq!(hits.at.len(), spots.len() - 5);
        // Hits whose page went are dropped (the first 64 spots lie in it).
        // SAFETY: a page of our allocation.
        unsafe { VirtualFree(p.0.cast(), PAGE, MEM_DECOMMIT) };
        narrow(&mut hits, Filter::Unchanged, 0.0);
        assert!(hits.at.iter().all(|&a| a >= p.at(PAGE)));
        assert_eq!(hits.at.len(), spots.len() - 64);
    }

    #[test]
    fn the_allow_list() {
        let image = Some((0x1_4000_0000usize, 0x10_0000usize));
        let list = parse_allow("\u{feff}# clock\nimage+0x100:8  # hour, minute\n\n0x7ff600000000:0x10\n", image).unwrap();
        assert_eq!(list, [(0x1_4000_0100, 8), (0x7ff6_0000_0000, 16)]);
        assert!(allowed(&list, 0x1_4000_0104, 4));
        assert!(!allowed(&list, 0x1_4000_0106, 4), "a range must lie inside one line");
        assert!(!allowed(&list, 0x1_4000_00ff, 1));
        assert!(allowed(&list, 0x7ff6_0000_0000, 16));
        assert!(parse_allow("image+0x100", image).is_err());
        assert!(parse_allow("image+0x100:0", image).is_err());
        assert!(parse_allow("100:4", image).is_err());
        assert!(parse_allow("image+0x100:4", None).is_err());
        assert_eq!(parse_allow("", image), Ok(vec![]));
    }

    /// Writes: refused when off, without a list, off the list, or onto
    /// memory that is not there or read-only; else done, and a list edited
    /// meanwhile is read again.
    #[test]
    fn writes_need_the_switch_and_the_list() {
        assert!(crate::safecopy::on());
        let p = Pages::new(2 * PAGE);
        p.put(16, &[9, 9, 9, 9]);
        let line = format!("{}:8\n", hex(p.at(16)));
        let at = p.at(16);
        assert!(write(false, Ok(&line), None, at, &[1]).unwrap_err().contains("VICTORY_CONTROL_WRITE=1"));
        assert!(write(true, Err("no list".into()), None, at, &[1]).is_err());
        assert!(write(true, Ok(""), None, at, &[1]).unwrap_err().contains("allow-list"));
        assert!(write(true, Ok(&line), None, at + 6, &[1, 2, 3]).unwrap_err().contains("allow-list"));
        assert!(write(true, Ok(&line), None, at, &[]).is_err());
        assert_eq!(write(true, Ok(&line), None, at, &[14, 0, 0, 0]), Ok((vec![9, 9, 9, 9], vec![14, 0, 0, 0])));
        let mut now = [0u8; 4];
        assert!(read_title(at, &mut now).is_empty());
        assert_eq!(now, [14, 0, 0, 0]);
        // The list names a page that is read-only (and not ours): refused,
        // nothing written, no fault.
        let line = format!("{line}{}:4\n", hex(p.at(PAGE)));
        p.protect(PAGE, PAGE_READONLY);
        assert!(write(true, Ok(&line), None, p.at(PAGE), &[1, 2, 3, 4]).unwrap_err().contains("read-only"));
        p.protect(PAGE, PAGE_GUARD | PAGE_READWRITE);
        assert!(write(true, Ok(&line), None, p.at(PAGE), &[1, 2, 3, 4]).is_err());
        assert_eq!(protection(p.at(PAGE)), PAGE_GUARD | PAGE_READWRITE);
        p.protect(PAGE, PAGE_READWRITE);
        assert_eq!(write(true, Ok(&line), None, p.at(PAGE), &[1, 2, 3, 4]).map(|r| r.1), Ok(vec![1, 2, 3, 4]));
        // SAFETY: a page of our allocation.
        unsafe { VirtualFree(p.0.add(PAGE).cast(), PAGE, MEM_DECOMMIT) };
        assert!(write(true, Ok(&line), None, p.at(PAGE), &[1, 2, 3, 4]).unwrap_err().contains("committed"));
    }

    #[test]
    fn write_bytes_from_hex_or_a_value() {
        assert_eq!(write_bytes(&obj(vec![("hex", s("0e 00 00 00"))])), Ok(vec![14, 0, 0, 0]));
        assert!(write_bytes(&obj(vec![("hex", s("0e0"))])).is_err());
        assert!(write_bytes(&obj(vec![("hex", s("zz"))])).is_err());
        assert_eq!(write_bytes(&obj(vec![("value", n(6)), ("type", s("u8"))])), Ok(vec![6]));
        assert_eq!(write_bytes(&obj(vec![("value", n(-2)), ("type", s("i32"))])), Ok(vec![0xfe, 0xff, 0xff, 0xff]));
        assert_eq!(write_bytes(&obj(vec![("value", n(1.0))])), Ok(vec![1, 0, 0, 0]));
        assert!(write_bytes(&obj(vec![])).is_err());
    }
}
