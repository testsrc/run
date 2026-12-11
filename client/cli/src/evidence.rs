//! `--evidence`: for each case that doesn't pass, a folder (`evidence/<case id>/`) with what a bug report on the
//! player needs: a README to paste, the fact sheet, the events, the player's own log and a few pictures.
//!
//! Two halves. In the player process (`_play`), `Shots` keeps the few pictures that could show a problem (the ones
//! either side of a gap in the frame codes, the first, the unreadable ones) and writes them as PNG files once the
//! player has stopped, on the worker thread that reads frames and never on the callback that draws them. In the
//! runner, once the case has its verdict, `write` picks the pictures the failing checks call for and builds the folder.
//! Nothing here changes a verdict: the checks have run before `write` starts, and the player has ended.

use std::path::{Path, PathBuf};

use serde_json::Value;
use testsrc_core::{check::ranges, Line, Matrix, Pixels, Range, RgbFrame, Status, YuvFrame};

/// Most pictures in a bundle, and the widest one (a wider capture is scaled down)
pub const MAX_PNG: usize = 8;
pub const MAX_WIDTH: usize = 640;
/// Gaps in the frame codes the player process keeps pictures for (the runner uses the first three that matter)
const KEEP_GAPS: usize = 16;
/// Gaps shown in a bundle: two pictures each
const SHOW_GAPS: usize = 3;
const SHOW_UNREAD: usize = 2;

// ---------------------------------------------------------------------------------------------------------------
// In the player process

/// How the bytes of a captured picture are laid out
#[derive(Clone, Copy)]
pub enum Layout {
    Rgb { bpp: usize, stride: usize, order: &'static str },
    Yuv { matrix: Matrix, range: Range },
}

/// A captured picture as the adapter has it
#[derive(Clone)]
pub struct Shot {
    pub raw: Vec<u8>,
    pub w: usize,
    pub h: usize,
    pub layout: Layout,
}

/// A picture ready for a PNG: packed RGB, at most MAX_WIDTH wide
pub struct Pic {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

impl Shot {
    /// None when the bytes are too few for the size (a picture the reader could only sample)
    pub fn to_pic(&self) -> Option<Pic> {
        let (w, h) = (self.w, self.h);
        if w == 0 || h == 0 {
            return None;
        }
        match self.layout {
            Layout::Rgb { bpp, stride, order } => {
                if !["r", "g", "b"].iter().all(|c| order.contains(c)) || self.raw.len() < (h - 1) * stride + w * bpp {
                    return None;
                }
                Some(scale(&RgbFrame::with_layout(&self.raw, w, h, bpp, stride, order)))
            }
            Layout::Yuv { matrix, range } => {
                if self.raw.len() < YuvFrame::size(w, h) {
                    return None;
                }
                Some(scale(&YuvFrame::new(&self.raw, w, h, matrix, range)))
            }
        }
    }
}

/// Nearest-neighbour scaling to MAX_WIDTH (pictures that are narrower stay as they are)
fn scale(fr: &dyn Pixels) -> Pic {
    let (w, h) = (fr.width(), fr.height());
    let (nw, nh) = if w > MAX_WIDTH { (MAX_WIDTH, (h * MAX_WIDTH / w).max(1)) } else { (w, h) };
    let mut rgb = Vec::with_capacity(nw * nh * 3);
    for y in 0..nh {
        for x in 0..nw {
            let c = fr.rgb(x * w / nw, y * h / nh);
            rgb.extend(c.map(|v| v.clamp(0, 255) as u8));
        }
    }
    Pic { w: nw, h: nh, rgb }
}

pub fn write_png(path: &Path, pic: &Pic) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), pic.w as u32, pic.h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| e.to_string())?;
    w.write_image_data(&pic.rgb).map_err(|e| e.to_string())
}

/// Keeps the pictures that might show what went wrong, in memory, while the adapter reads frames; `finish` writes
/// them as `<dir>/<frame event number>-<kind>.png`. Kinds: `first`, `unread`, `before` and `after` (either side of a
/// break in the codes), `last`.
pub struct Shots {
    dir: PathBuf,
    kept: Vec<(usize, &'static str, Shot)>,
    prev: Option<(usize, Shot)>,
    last_code: Option<u32>,
    gaps: usize,
    unread: usize,
}

impl Shots {
    pub fn new(dir: PathBuf) -> Self {
        Shots { dir, kept: vec![], prev: None, last_code: None, gaps: 0, unread: 0 }
    }

    /// The frame event number `idx` (its place among the frame events the adapter writes) was read as `code`
    pub fn see(&mut self, idx: usize, code: Option<u32>, shot: Shot) {
        if idx == 0 {
            self.kept.push((0, "first", shot.clone()));
        }
        let Some(c) = code else {
            if self.unread < SHOW_UNREAD {
                self.unread += 1;
                self.kept.push((idx, "unread", shot));
            }
            return;
        };
        match (self.last_code, self.prev.take()) {
            (Some(last), Some((pi, ps))) if c != last.wrapping_add(1) && self.gaps < KEEP_GAPS => {
                self.gaps += 1;
                self.kept.push((pi, "before", ps));
                self.kept.push((idx, "after", shot.clone()));
            }
            (None, _) if idx > 0 => self.kept.push((idx, "after", shot.clone())),
            _ => {}
        }
        self.last_code = Some(c);
        self.prev = Some((idx, shot));
    }

    /// Writes the kept pictures; the player has stopped by now
    pub fn finish(mut self) {
        if let Some((i, s)) = self.prev.take() {
            self.kept.push((i, "last", s));
        }
        if self.kept.is_empty() || std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        for (idx, kind, shot) in &self.kept {
            if let Some(pic) = shot.to_pic() {
                let _ = write_png(&self.dir.join(format!("{idx:06}-{kind}.png")), &pic);
            }
        }
    }
}

/// Where a player process leaves its pictures for the runner: next to its events file
pub fn shots_dir(events: &Path) -> PathBuf {
    sidecar(events, "shots")
}

/// `<events file>.<ext>`: the player's own log files go here too
pub fn sidecar(events: &Path, ext: &str) -> PathBuf {
    let mut s = events.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

// ---------------------------------------------------------------------------------------------------------------
// In the runner

/// The run's settings for evidence
pub struct Ctx {
    /// `<out>/evidence`
    pub dir: PathBuf,
    pub snapshot: String,
    pub runner: String,
    pub started: String,
}

/// What `write` needs to know about a played case
pub struct Case<'a> {
    pub id: &'a str,
    pub status: &'a str,
    pub wall: f64,
    /// the `--player` name
    pub player: &'a str,
    /// the engine's own name and version, from the meta event
    pub engine: Option<&'a str>,
    pub path: &'a Path,
    pub facts: &'a Value,
    /// the expectation the case was judged against
    pub ex: &'a Value,
    pub checks: &'a [Line],
    pub events: &'a [Value],
    /// the tail of the player process's stderr, kept for a crash or a hang
    pub trace: &'a Value,
    /// the events file the player process wrote (its sidecar files are next to it)
    pub events_path: &'a Path,
    pub width: u32,
    pub capture: &'a str,
    pub command: Option<&'a str>,
}

/// A case that passed (a retry that did) has no bundle: remove an earlier attempt's
pub fn remove(ctx: &Ctx, id: &str) {
    if safe_id(id) {
        let _ = std::fs::remove_dir_all(ctx.dir.join(id));
    }
}

/// The player process's leftovers (pictures) are of no use once the bundle is made
pub fn clean(events: &Path) {
    let _ = std::fs::remove_dir_all(shots_dir(events));
}

/// The user's home folder, as the OS says it
fn home() -> Option<String> {
    ["HOME", "USERPROFILE"].iter().find_map(|k| std::env::var(k).ok()).map(|h| h.trim_end_matches(['/', '\\']).to_string()).filter(|h| h.len() > 1)
}

/// Words the bundle must never hold: the token, however it got into a log line; and the home folder (`~`), which holds
/// the user's name
fn scrub(text: &str) -> String {
    scrub_with(text, home().as_deref())
}

fn scrub_with(text: &str, home: Option<&str>) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"tsk_[A-Za-z0-9_-]{8,}|(?i:bearer)\s+[A-Za-z0-9._~+/=-]{12,}").unwrap());
    let mut t = re.replace_all(text, "<token removed>").into_owned();
    if let Some(tok) = std::env::var("TESTSRC_TOKEN").ok().filter(|t| t.len() >= 8) {
        t = t.replace(&tok, "<token removed>");
    }
    if let Some(h) = home {
        t = t.replace(h, "~");
    }
    t
}

/// A path for a shell command: single quotes (double on Windows), the home folder as "$HOME" (on Windows
/// %USERPROFILE%, which cmd expands inside double quotes) so it survives `scrub` and still works when pasted
fn sh_path(p: &str, home: Option<&str>) -> String {
    sh_path_for(p, home, cfg!(windows))
}

fn sh_path_for(p: &str, home: Option<&str>, windows: bool) -> String {
    if windows {
        return match home.and_then(|h| p.strip_prefix(h).filter(|r| r.starts_with('\\'))) {
            Some(rest) => format!("\"%USERPROFILE%{rest}\""),
            None => format!("\"{p}\""),
        };
    }
    let q = |t: &str| format!("'{}'", t.replace('\'', "'\\''"));
    match home.and_then(|h| p.strip_prefix(h).filter(|r| r.starts_with('/')).map(|r| (h, r))) {
        Some((_, rest)) => format!("\"$HOME\"{}", q(rest)),
        None => q(p),
    }
}

/// A fenced code block whose fence is longer than any run of backticks in the text
fn block(lang: &str, text: &str) -> String {
    let (mut run, mut longest) = (0, 0);
    for ch in text.chars() {
        run = if ch == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let f = "`".repeat((longest + 1).max(3));
    format!("{f}{lang}\n{text}\n{f}\n")
}

/// Ids come from the catalog; a folder is only made or removed for one that stays inside `evidence/`
fn safe_id(id: &str) -> bool {
    !id.is_empty() && !id.contains("..") && !id.contains('\\') && !id.starts_with('/') && !Path::new(id).is_absolute() && !id.contains(':')
}

/// Most of a player's log kept on each side when it is longer than twice this
const LOG_KEEP: usize = 2_000_000;
const LOG_CUT: &str = "[the runner cut the middle of this log:";

/// The first and last LOG_KEEP bytes of a log (whole lines), with a marker where the rest was
fn cap_log(bytes: &[u8], keep: usize) -> String {
    if bytes.len() <= 2 * keep {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut head = keep;
    while head > 0 && bytes[head - 1] != b'\n' {
        head -= 1;
    }
    let mut tail = bytes.len() - keep;
    while tail < bytes.len() && bytes[tail - 1] != b'\n' {
        tail += 1;
    }
    let (h, t) = (String::from_utf8_lossy(&bytes[..head]), String::from_utf8_lossy(&bytes[tail..]));
    format!("{h}{LOG_CUT} {} bytes, {} lines]\n{t}", tail - head, bytes[head..tail].iter().filter(|b| **b == b'\n').count())
}

fn en_dash(r: &str) -> String {
    r.replace('-', "\u{2013}")
}

fn kind(e: &Value) -> &str {
    e["t"].as_str().unwrap_or("")
}

/// The frame codes a correct player shows, as the checker reads them
fn wanted(ex: &Value) -> Vec<i64> {
    match ex["codes"].as_array() {
        Some(rs) => rs.iter().flat_map(|r| r[0].as_i64().unwrap_or(0)..=r[1].as_i64().unwrap_or(-1)).collect(),
        None => {
            let first = ex["first_code"].as_i64().unwrap_or(0);
            (first..first + ex["frames"].as_i64().unwrap_or(0)).collect()
        }
    }
}

/// A picture chosen for the bundle
#[derive(Debug, PartialEq)]
pub struct Pick {
    /// frame event number, and the kind the player process gave it
    pub idx: usize,
    pub kind: String,
    pub name: String,
    pub note: String,
}

/// "frame 5", "frames 173\u{2013}179"
fn plural_frames(missing: &[i64]) -> String {
    format!("{} {}", if missing.len() == 1 { "frame" } else { "frames" }, en_dash(&ranges(missing)))
}

fn pts_of(frames: &[&Value], k: usize) -> String {
    // the adapters' clocks start where they like (libvlc's is the machine's): the time is that after the first picture
    let first = frames.iter().find_map(|f| f["pts"].as_f64());
    match (frames.get(k).and_then(|f| f["pts"].as_f64()), first) {
        (Some(p), Some(f)) => format!(", shown {:.3} s after the first picture", p - f),
        _ => String::new(),
    }
}

/// The pictures the failing checks call for, from those the player process kept (`have`: frame event number and kind).
/// Frame failures: the last good one before each gap (the first three) and the first after it; orientation, aspect or
/// colour: the first picture; unreadable frames: the first two. At most MAX_PNG.
pub fn pick(events: &[Value], checks: &[Line], ex: &Value, have: &[(usize, String)]) -> Vec<Pick> {
    let has = |idx: usize, k: &str| have.iter().any(|(i, kk)| *i == idx && kk == k);
    let failing = |what: &str| checks.iter().any(|l| l.what == what && l.status == Status::Fail);
    let frames: Vec<&Value> = events.iter().filter(|e| kind(e) == "frame").collect();
    let mut out: Vec<Pick> = vec![];
    let add = |out: &mut Vec<Pick>, idx: usize, k: &str, name: String, note: String| {
        if has(idx, k) && !out.iter().any(|p| p.idx == idx) {
            out.push(Pick { idx, kind: k.into(), name, note });
        }
    };
    if failing("frames") {
        let want = wanted(ex);
        let read: Vec<(usize, i64)> = frames.iter().enumerate().filter_map(|(k, f)| f["code"].as_i64().map(|c| (k, c))).collect();
        // (picture before, picture after, what went missing)
        let mut gaps: Vec<(Option<(usize, i64)>, Option<(usize, i64)>, String)> = vec![];
        let seen: std::collections::HashSet<i64> = read.iter().map(|(_, c)| *c).collect();
        let missing_between = |lo: i64, hi: i64| -> Vec<i64> { want.iter().copied().filter(|c| *c > lo && *c < hi && !seen.contains(c)).collect() };
        if let Some(&(k, c)) = read.first() {
            let m = missing_between(i64::MIN, c);
            if !m.is_empty() {
                gaps.push((None, Some((k, c)), format!("{} never shown at the start", plural_frames(&m))));
            }
        }
        for w in read.windows(2) {
            let ((_, a), (_, b)) = (w[0], w[1]);
            let m = missing_between(a, b);
            if b < a {
                gaps.push((Some(w[0]), Some(w[1]), format!("the picture went back from frame {a} to frame {b}")));
            } else if !m.is_empty() {
                gaps.push((Some(w[0]), Some(w[1]), format!("{} never shown", plural_frames(&m))));
            }
        }
        if let Some(&(k, c)) = read.last() {
            let m = missing_between(c, i64::MAX);
            if !m.is_empty() {
                gaps.push((Some((k, c)), None, format!("{} never shown at the end", plural_frames(&m))));
            }
        }
        for (n, (before, after, what)) in gaps.into_iter().take(SHOW_GAPS).enumerate() {
            let n = n + 1;
            if let Some((k, c)) = before {
                let (k2, label) = if after.is_none() { ("last", "last picture") } else { ("before", "last good picture before the gap") };
                add(&mut out, k, k2, format!("gap{n}-before-frame{c}.png"), format!("frame {c}{}: the {label}, {what}", pts_of(&frames, k)));
            }
            if let Some((k, c)) = after {
                let label = if before.is_none() { "first good picture" } else { "first picture after the gap" };
                add(&mut out, k, "after", format!("gap{n}-after-frame{c}.png"), format!("frame {c}{}: the {label} ({what})", pts_of(&frames, k)));
            }
        }
    }
    let unread = checks.iter().any(|l| l.what == "frames" && l.status == Status::Fail && l.detail.contains("unreadable"));
    if unread {
        let mut n = 0;
        for (k, _) in frames.iter().enumerate().filter(|(_, f)| f["code"].is_null()) {
            if n >= SHOW_UNREAD {
                break;
            }
            let before = out.len();
            add(&mut out, k, "unread", format!("unreadable{}.png", n + 1), format!("picture {k}{}: no frame code could be read from it", pts_of(&frames, k)));
            n += out.len() - before;
        }
    }
    if ["orientation", "aspect", "colour"].iter().any(|w| failing(w)) {
        add(&mut out, 0, "first", "first-picture.png".into(), format!("the first picture{}, as the player showed it", pts_of(&frames, 0)));
    }
    out.truncate(MAX_PNG);
    out
}

fn pictures_kept(dir: &Path) -> Vec<(usize, String, PathBuf)> {
    let mut v = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some((idx, k)) = name.strip_suffix(".png").and_then(|s| s.split_once('-')) {
            if let Ok(i) = idx.parse::<usize>() {
                v.push((i, k.to_string(), e.path()));
            }
        }
    }
    v.sort();
    v
}

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn secs(v: &Value) -> Option<String> {
    v.as_f64().map(|s| format!("{s:.1} s"))
}

/// What a correct player does with this case, in a sentence: the parts that the failing checks (`failing`: their names)
/// are about, or all of them when none is named. In the words of `testsrc_core::check`: a damaged file, digital silence
/// and a file a player may refuse are judged differently. Nothing the API keeps behind a token (frame codes, tolerances,
/// the error-line limit, the exact orientation) is quoted: the README may go to a tracker.
fn expected_words(ex: &Value, facts: &Value, failing: &[&str]) -> String {
    let d = secs(&ex["duration_s"]);
    let flag = |k: &str| ex[k].as_bool() == Some(true);
    if ex["outcome"].as_str() == Some("may-refuse") {
        return "a correct player may refuse this file: it ends without crashing or hanging. Playing none of it, or all of it in order, is a pass; nothing else is judged.".into();
    }
    let (damaged, silence) = (flag("damaged"), flag("silence"));
    let mut parts: Vec<(&str, String)> = vec![];
    if ex["frames"].is_null() {
        let then = if silence { ", which is digital silence (no beep)" } else { ", a beep at the start of every second" };
        parts.push(("beeps", format!("plays the audio{}{then}", d.clone().map(|d| format!(" ({d})")).unwrap_or_default())));
    } else {
        let fps = text_of(&facts["video"]["fps"]).or_else(|| text_of(&ex["fps"])).map(|f| format!(" at {f} fps")).unwrap_or_default();
        let clip = d.clone().map(|d| format!(" of this {d} clip")).unwrap_or_default();
        parts.push(("frames", if damaged {
            format!("shows the frames it can read{fps}{clip}, in order the first time each appears (concealed, unreadable or repeated pictures are allowed in the damaged part)")
        } else {
            format!("shows every frame{fps}{clip}, each once and in order")
        }));
        if ex["orientation"].is_string() {
            parts.push(("orientation", "shows the picture the way the file says (rotation and mirroring)".into()));
        }
        if ex["display_aspect"].is_string() {
            parts.push(("aspect", "gives it the display aspect the file declares".into()));
        }
        if !damaged {
            if let Some(f) = ex["fps"].as_f64().filter(|f| *f > 0.0) {
                parts.push(("timestamps", format!("shows each frame on the {f} fps time grid")));
            }
        }
        if ex["colour"]["matrix"].is_string() && ex["colour"]["range"].is_string() {
            parts.push(("colour", "shows the colours the file's matrix and range say".into()));
        }
        if !damaged && ex["av_tol_ms"].is_number() {
            parts.push(("a/v sync", "plays the audio in sync with the video (each beep with its flash)".into()));
        }
    }
    if let Some(d) = d {
        parts.push(("duration", format!("reports a duration of {d}")));
    }
    let n = ex["max_log_errors"].as_i64().unwrap_or(0);
    parts.push(("log", if n == 0 { "writes no error lines to its log".to_string() } else { "writes no more error lines to its log than the case allows".to_string() }));
    parts.push(("run", if damaged { "ends (an error exit code is allowed for a damaged file; a crash or a hang is not)".into() } else { "exits with code 0".into() }));
    let chosen: Vec<&str> = parts.iter().filter(|(w, _)| failing.contains(w)).map(|(_, t)| t.as_str()).collect();
    let chosen = if chosen.is_empty() { parts.iter().map(|(_, t)| t.as_str()).collect() } else { chosen };
    format!("a correct player {}.", chosen.join(", "))
}

/// One failing check, in plain words
fn happened_words(l: &Line, c: &Case) -> String {
    let frames: Vec<&Value> = c.events.iter().filter(|e| kind(e) == "frame").collect();
    match l.what.as_str() {
        "frames" => {
            let want = wanted(c.ex);
            let seen: std::collections::HashSet<i64> = frames.iter().filter_map(|f| f["code"].as_i64()).collect();
            let missing: Vec<i64> = want.iter().copied().filter(|x| !seen.contains(x)).collect();
            let mut s = if missing.is_empty() {
                format!("The frames were not right: {}.", l.detail)
            } else {
                format!("{} {} never shown.", if missing.len() == 1 { "Frame" } else { "Frames" }, en_dash(&ranges(&missing)))
            };
            if ["unreadable", "repeated", "out of order"].iter().any(|w| l.detail.contains(w)) {
                s += &format!(" Checker: {}.", l.detail);
            }
            s
        }
        "run" if c.status == "hang" => format!("The player stopped responding and was killed after {:.1} s.", c.wall),
        "run" => format!("The player process ended badly: {}.", l.detail),
        "log" => format!("The player logged errors: {}.", l.detail),
        "orientation" => match l.detail.split_once(", expected ") {
            Some((got, _)) => format!("The picture was shown as \"{got}\", not the way the file says."),
            None => format!("The picture was shown as {}.", l.detail),
        },
        _ => format!("{}: {}.", l.what, l.detail),
    }
}

fn md_cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// The file's facts as the README gives them: the keys `public_facts` keeps (the API's publicView) and the file's own sha256
fn fact_lines(facts: &Value, path: &Path) -> Vec<String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut v = vec![format!("- File: `{name}`")];
    let size = std::fs::metadata(path).map(|m| m.len()).ok().or_else(|| facts["size_bytes"].as_u64());
    if let Some(s) = size {
        v.push(format!("- Size: {s} bytes ({:.1} MB)", s as f64 / 1e6));
    }
    if let Some(sha) = facts["sha256"][&name].as_str() {
        v.push(format!("- sha256: `{sha}` (of the file itself; the runner checked the cached file against it when it fetched it)"));
    }
    let c = &facts["container"];
    if let Some(f) = c["format"].as_str() {
        let d = secs(&c["duration_s"]).map(|d| format!(", declares {d}")).unwrap_or_default();
        v.push(format!("- Container: {f}{d}"));
    }
    let vd = &facts["video"];
    if let Some(codec) = vd["codec"].as_str() {
        let mut s = format!("- Video: {codec}");
        if let (Some(w), Some(h)) = (vd["width"].as_u64(), vd["height"].as_u64()) {
            s += &format!(", {w}x{h}");
        }
        if let Some(f) = text_of(&vd["fps"]) {
            s += &format!(", {f} fps");
        }
        v.push(s);
    }
    for (i, a) in facts["audio"].as_array().into_iter().flatten().enumerate() {
        let mut s = format!("- Audio {}: {}", i + 1, a["codec"].as_str().unwrap_or("?"));
        if let Some(r) = a["sample_rate"].as_u64() {
            s += &format!(", {r} Hz");
        }
        if let Some(ch) = text_of(&a["channels"]) {
            s += &format!(", {ch} channels");
        }
        v.push(s);
    }
    v
}

/// libvlc's options, for the README: what changes the decode, and what only the capture needs
fn reproduce(c: &Case, file: &str, snapshot: &str, has_log: bool) -> String {
    let mut s = String::new();
    match c.player {
        "libvlc" => {
            s += &format!("Plain VLC, as a user plays it:\n\n```sh\nvlc --play-and-exit {file}\n```\n\n");
            s += &format!("With the decoding options the adapter used and a debug log:\n\n```sh\nvlc --play-and-exit --avcodec-hw=none --no-spu --no-video-title-show --no-osd -vv --file-logging --logfile=vlc-debug.log {file}\n```\n\n");
            s += "The adapter starts libvlc (libvlc_new) with:\n\n";
            s += &block("", &crate::adapters::libvlc::args("<logfile>", crate::adapters::libvlc::EVIDENCE_VERBOSE).join(" "));
            s += "\n";
            s += "- Matter for the problem, and are in the second command: `--avcodec-hw=none` (software decoding) and `--no-spu` (no subtitles drawn into the picture).\n";
            s += "- Only matter for capture, and are not needed in VLC: `--aout=amem` and the audio callbacks (the sound goes to memory, as 44.1 kHz stereo S16N, not to a sound card), the video callbacks and format callback (the picture is delivered to the runner as ";
            s += &format!("{}, scaled by VLC to at most {} px wide), `--intf=dummy`, `--quiet`, `--no-video-title-show`, `--no-osd`, and the logging options.\n", if c.capture == "rgb" { "RV24 RGB" } else { "I420 YUV" }, c.width);
            s += "- If plain VLC plays the file correctly, the problem may sit in the callbacks path (frames dropped before the callback, a different picture size or chroma through `libvlc_video_set_format_callbacks`), not in the decoder.\n";
        }
        "gstreamer" => {
            s += &format!("```sh\ngst-play-1.0 {file}\nGST_DEBUG=3 gst-play-1.0 {file}\n```\n\nThe adapter plays through playbin with appsinks for video (I420) and audio, and reads the frames from the sink; only that capture is not needed in a plain player.\n");
        }
        "mpv" => {
            s += &format!("```sh\nmpv --no-config --hwdec=no {file}\n```\n\nThe adapter uses libmpv with the software render API (`vo=libmpv`, RGB frames) and no window; the render API and the JACK audio output are for capture only.\n");
        }
        "ffmpeg" => {
            s += &format!("```sh\nffmpeg -i {file} -f null -\nffplay {file}\n```\n\nThe adapter decodes with ffmpeg to raw pictures and PCM and reads those.\n");
        }
        _ => {
            s += &format!("The command the runner used: `{}` (the file's path replaces `{{file}}`).\n", c.command.unwrap_or("?"));
        }
    }
    match has_log {
        true if c.player == "cmd" => s += "\n`player.log` is what the command wrote to stderr, as far as the runner kept it.\n",
        true => s += "\n`player.log` is the player's debug log of the run (cut to its first and last 2 MB if it was longer).\n",
        false => s += "\nThe player's own log was not collected for this engine; `events.ndjson` holds the error and warning lines the adapter kept.\n",
    }
    let command = match (c.player, c.command) {
        ("cmd", Some(cmd)) => format!(" --command {}", sh_path(cmd, None)),
        _ => String::new(),
    };
    s += &format!("\nTo play this case again with the runner: `testsrc run --player {}{command} --snapshot {} --evidence {}`.\n", c.player, snapshot, c.id);
    s
}

/// The error and warning lines of a libvlc-style log (module, level, message), each distinct line once with how often it
/// came, in order of first appearance; the lines every capture run logs (libvlc's noise) left out
fn problem_lines(log: &str) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = vec![];
    for l in log.lines().map(|l| l.trim_start_matches('\u{feff}').trim_end()) {
        let level = l.split_whitespace().nth(1);
        if !matches!(level, Some("error:") | Some("warning:")) || crate::adapters::LIBVLC_NOISE.iter().any(|n| l.starts_with(n)) {
            continue;
        }
        match out.iter_mut().find(|(t, _)| t == l) {
            Some((_, n)) => *n += 1,
            None => out.push((l.to_string(), 1)),
        }
    }
    out
}

/// A few lines of the player's log around the first error that is about the file (libvlc's usual noise left out)
fn log_near_problem(log: &str) -> (String, &'static str) {
    let lines: Vec<&str> = log.lines().collect();
    let is_error = |l: &str| l.split_whitespace().nth(1) == Some("error:");
    let noise = |l: &str| crate::adapters::LIBVLC_NOISE.iter().any(|n| l.trim_start_matches('\u{feff}').starts_with(n));
    match lines.iter().position(|l| is_error(l) && !noise(l)) {
        Some(i) => (lines[i.saturating_sub(8)..(i + 12).min(lines.len())].join("\n"), "around the first error line"),
        None => (lines[lines.len().saturating_sub(25)..].join("\n"), "the last lines (no error line about the file)"),
    }
}

fn readme(c: &Case, ctx: &Ctx, picks: &[Pick], log: Option<&str>, has_events: bool) -> String {
    let file = c.path.display().to_string();
    let quoted = sh_path(&file, home().as_deref());
    let engine = c.engine.unwrap_or(c.player);
    let failing: Vec<&Line> = c.checks.iter().filter(|l| l.status == Status::Fail).collect();
    let mut m = String::new();
    m += &format!("# {}: {} does not play it correctly\n\n", c.id, engine);
    m += &format!("Draft written by the testsrc runner {} on {}. Read it before filing.\n\n", ctx.runner, ctx.started);
    m += "**Who this is for.** This bundle is for your own issue tracker and for the maintainers of the engine. A case that has no page on testsrc.com is not public: don't post its name, its facts or its pictures on a public tracker.\n\n";
    m += "## What was expected, and what happened\n\n";
    m += &format!("Expected: {}\n\n", expected_words(c.ex, c.facts, &failing.iter().map(|l| l.what.as_str()).collect::<Vec<_>>()));
    m += "Happened:\n\n";
    if failing.is_empty() {
        m += &format!("- The case ended as `{}`: {}\n", c.status, c.checks.first().map(|l| l.detail.as_str()).unwrap_or("no detail"));
    }
    for l in &failing {
        m += &format!("- {}\n", happened_words(l, c));
    }
    if let Some(t) = c.trace["log"].as_array().filter(|a| !a.is_empty()) {
        m += &format!("\nThe error lines the runner kept from the player:\n\n{}", block("text", &t.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")));
    }
    m += "\nAll checks:\n\n| Result | Check | Detail |\n|---|---|---|\n";
    for l in c.checks {
        m += &format!("| {} | {} | {} |\n", l.status.name(), md_cell(&l.what), md_cell(&l.detail));
    }
    m += "\n## Where\n\n";
    m += &format!("- Engine: {engine}\n- Runner: testsrc {} on {} {}\n- Snapshot: {}\n- Case: `{}`, played in {:.1} s, result `{}`\n",
                  ctx.runner, std::env::consts::OS, std::env::consts::ARCH, ctx.snapshot, c.id, c.wall, c.status);
    m += &format!("- Capture: {} px wide, {}\n\n", c.width, if c.player == "libvlc" { format!("video callbacks, {}", c.capture) } else { "the adapter's own".into() });
    m += "## The file\n\n";
    m += &fact_lines(c.facts, c.path).join("\n");
    m += &format!("\n\nThe sample is not in this folder. It is in the runner's cache at `{file}` (check the sha256 above); `facts.json` is its fact sheet, as far as the public API shows it.\n\n");
    m += "## How to reproduce\n\n";
    m += &reproduce(c, &quoted, &ctx.snapshot, log.is_some());
    if let Some(l) = log {
        let problems = problem_lines(l);
        if !problems.is_empty() {
            let lines: Vec<String> = problems.iter().take(25).map(|(t, n)| format!("{}{}", t, if *n > 1 { format!("  [x{n}]") } else { String::new() })).collect();
            m += &format!("\n## Error and warning lines in the log\n\n{} distinct lines; the first 25 (a line that came more than once says how often):\n\n{}", problems.len(), block("text", &scrub(&lines.join("\n"))));
        }
        let (near, how) = log_near_problem(l);
        m += &format!("\n## The player's log, {how}\n\n{}", block("text", &scrub(&near)));
    } else {
        let lines: Vec<String> = c.events.iter().filter(|e| kind(e) == "log").filter_map(|e| e["msg"].as_str()).take(20).map(String::from).collect();
        if !lines.is_empty() {
            m += &format!("\n## The log lines the adapter kept\n\n{}", block("text", &scrub(&lines.join("\n"))));
        }
    }
    m += "\n## Pictures\n\n";
    if picks.is_empty() {
        m += "None: no picture shows this failure, or the player process ended before it could keep one.\n";
    } else {
        m += "Captured as the player delivered them (scaled to at most 640 px wide), in `frames/`:\n\n";
        for p in picks {
            m += &format!("- `frames/{}`: {}\n", p.name, p.note);
        }
    }
    m += "\n## Files\n\n- `README.md`: this report\n- `facts.json`: the case's fact sheet, without the gated block (and cut to what the public API shows without a token)\n";
    m += if has_events { "- `events.ndjson`: the frame, audio and log events the adapter wrote\n" } else { "- no `events.ndjson`: the player process ended without writing its events\n" };
    m += if log.is_some_and(|l| l.contains(LOG_CUT)) { "- `player.log`: the player's own log, cut to its first and last 2 MB (a marker line says where)\n" } else if log.is_some() { "- `player.log`: the player's own log\n" } else { "- no `player.log`: not collected for this engine\n" };
    scrub(&m)
}

/// The log file the adapter of this player writes next to the events
fn player_log(player: &str, events: &Path) -> Option<PathBuf> {
    let ext = match player {
        "libvlc" => "vlclog",
        "gstreamer" => "gstlog",
        "mpv" => "mpvlog",
        _ => return None,
    };
    Some(sidecar(events, ext)).filter(|p| p.exists())
}

/// The fact sheet without the gated block, and without every key the public API doesn't serve to an anonymous caller
/// (the API's publicView): the recipe, the expectation, the checksums and the like stay out
pub fn public_facts(f: &Value) -> Value {
    let pick = |v: &Value, keys: &[&str]| -> Value {
        Value::Object(keys.iter().filter(|k| !v[**k].is_null()).map(|k| (k.to_string(), v[*k].clone())).collect())
    };
    let mut out = pick(f, &["id", "layer", "files", "size_bytes", "verified_with"]);
    out["container"] = pick(&f["container"], &["format", "duration_s"]);
    if f["video"].is_object() {
        out["video"] = pick(&f["video"], &["codec", "width", "height", "fps"]);
    }
    if let Some(a) = f["audio"].as_array() {
        out["audio"] = a.iter().map(|x| pick(x, &["codec", "channels", "sample_rate"])).collect();
    }
    out
}

/// Writes `evidence/<id>/` for a case that didn't pass; returns its path
pub fn write(ctx: &Ctx, c: &Case) -> std::io::Result<PathBuf> {
    if !safe_id(c.id) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a case id"));
    }
    let dir = ctx.dir.join(c.id);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    // the fact sheet as cached, else as read, cut to what the public API serves without a token: a bundle may be
    // attached to a public issue
    let facts_file = PathBuf::from(format!("{}.facts.json", c.path.display()));
    let cached: Option<Value> = std::fs::read(&facts_file).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let facts = serde_json::to_string_pretty(&public_facts(cached.as_ref().unwrap_or(c.facts))).unwrap_or_default();
    std::fs::write(dir.join("facts.json"), scrub(&facts))?;
    let has_events = c.events_path.exists();
    if has_events {
        std::fs::write(dir.join("events.ndjson"), scrub(&std::fs::read_to_string(c.events_path).unwrap_or_default()))?;
    }
    let log = player_log(c.player, c.events_path).map(|p| cap_log(&std::fs::read(p).unwrap_or_default(), LOG_KEEP)).or_else(|| {
        // a command has no log file: what it wrote to stderr is what the adapter kept as log events
        let lines: Vec<&str> = c.events.iter().filter(|e| kind(e) == "log").filter_map(|e| e["msg"].as_str()).collect();
        (c.player == "cmd" && !lines.is_empty()).then(|| lines.join("\n") + "\n")
    });
    if let Some(l) = &log {
        std::fs::write(dir.join("player.log"), scrub(l))?;
    }
    // pictures
    let kept = pictures_kept(&shots_dir(c.events_path));
    let have: Vec<(usize, String)> = kept.iter().map(|(i, k, _)| (*i, k.clone())).collect();
    let picks = pick(c.events, c.checks, c.ex, &have);
    if !picks.is_empty() {
        std::fs::create_dir_all(dir.join("frames"))?;
        for p in &picks {
            if let Some((_, _, src)) = kept.iter().find(|(i, k, _)| *i == p.idx && *k == p.kind) {
                std::fs::copy(src, dir.join("frames").join(&p.name))?;
            }
        }
    }
    std::fs::write(dir.join("README.md"), readme(c, ctx, &picks, log.as_deref(), has_events))?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shot(v: u8) -> Shot {
        Shot { raw: vec![v; 4 * 2 * 3], w: 4, h: 2, layout: Layout::Rgb { bpp: 3, stride: 12, order: "rgb" } }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("testsrc-ev-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn frame(code: Option<u32>) -> Value {
        json!({"t": "frame", "pts": 0.5, "code": code})
    }

    fn line(what: &str, detail: &str) -> Line {
        Line { status: Status::Fail, what: what.into(), detail: detail.into() }
    }

    #[test]
    fn pictures_are_kept_either_side_of_a_gap_and_written_as_png() {
        let dir = tmp("shots").join("s");
        let mut s = Shots::new(dir.clone());
        // 0 1 2 | 5 6 : a gap after frame 2; then an unreadable one, and a second gap
        for (i, c) in [Some(0), Some(1), Some(2), Some(5), Some(6), None, Some(9)].into_iter().enumerate() {
            s.see(i, c, shot(i as u8 * 10));
        }
        s.finish();
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["000000-first.png", "000002-before.png", "000003-after.png", "000004-before.png", "000005-unread.png",
                           "000006-after.png", "000006-last.png"]);
        let img = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(dir.join("000002-before.png")).unwrap())).read_info().unwrap();
        assert_eq!((img.info().width, img.info().height), (4, 2));
    }

    #[test]
    fn a_picture_wider_than_640_is_scaled_down_and_a_short_buffer_is_skipped() {
        let big = Shot { raw: vec![7; 1920 * 1080 * 3], w: 1920, h: 1080, layout: Layout::Rgb { bpp: 3, stride: 1920 * 3, order: "bgr" } };
        let p = big.to_pic().unwrap();
        assert_eq!((p.w, p.h, p.rgb.len()), (640, 360, 640 * 360 * 3));
        let yuv = Shot { raw: vec![128; YuvFrame::size(6, 4)], w: 6, h: 4, layout: Layout::Yuv { matrix: Matrix::Bt709, range: Range::Limited } };
        assert_eq!(yuv.to_pic().map(|p| (p.w, p.h)), Some((6, 4)));
        assert!(Shot { raw: vec![0; 5], ..yuv.clone() }.to_pic().is_none());
        assert!(Shot { raw: vec![0; 5], ..shot(0) }.to_pic().is_none());
        assert!(Shot { w: 0, ..shot(0) }.to_pic().is_none());
        assert!(Shot { layout: Layout::Rgb { bpp: 3, stride: 12, order: "xyz" }, ..shot(0) }.to_pic().is_none());
    }

    #[test]
    fn a_frame_failure_gets_the_pictures_either_side_of_each_gap_up_to_three_gaps() {
        // codes 0..=9, 20..=29, 40..=49, 60..: four gaps of 10, in 100 frames
        let codes: Vec<Option<u32>> = (0..100).filter(|c| (c / 10) % 2 == 0).map(Some).collect();
        let events: Vec<Value> = codes.iter().map(|c| frame(*c)).collect();
        let ex = json!({"frames": 100, "first_code": 0});
        // the player process kept a "before" and an "after" at the break points (frame events 9/10, 19/20, ...)
        let have: Vec<(usize, String)> = (0..4).flat_map(|g| [(g * 10 + 9, "before".to_string()), (g * 10 + 10, "after".to_string())]).collect();
        let picks = pick(&events, &[line("frames", "50/100 frames shown, missing 10-19, 30-39, 50-59, 70-79, 90-99")], &ex, &have);
        assert_eq!(picks.len(), 6, "three gaps, two each: {picks:?}");
        assert_eq!(picks[0].name, "gap1-before-frame9.png");
        assert_eq!(picks[1].name, "gap1-after-frame20.png");
        assert!(picks[0].note.contains("frames 10\u{2013}19 never shown"), "{}", picks[0].note);
        assert!(picks[0].note.contains("shown 0.000 s after the first picture"));
    }

    #[test]
    fn the_end_of_a_clip_that_stops_early_has_a_last_picture_and_no_after() {
        let events: Vec<Value> = (0..173).map(|c| frame(Some(c))).collect();
        let ex = json!({"frames": 180, "first_code": 0});
        let picks = pick(&events, &[line("frames", "173/180 frames shown, missing 173-179")], &ex, &[(172, "last".into()), (0, "first".into())]);
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].name, "gap1-before-frame172.png");
        assert!(picks[0].note.contains("frames 173\u{2013}179 never shown at the end"));
        // no picture was kept: nothing to show
        assert!(pick(&events, &[line("frames", "x")], &ex, &[]).is_empty());
    }

    #[test]
    fn a_start_that_is_late_and_a_picture_that_went_back_are_gaps_too() {
        let events: Vec<Value> = [3, 4, 5, 2, 3].iter().map(|c| frame(Some(*c))).collect();
        let ex = json!({"frames": 6, "first_code": 0});
        let have = [(0, "after"), (2, "before"), (3, "after")].map(|(i, k)| (i, k.to_string()));
        let picks = pick(&events, &[line("frames", "")], &ex, &have);
        let names: Vec<&str> = picks.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["gap1-after-frame3.png", "gap2-before-frame5.png", "gap2-after-frame2.png"]);
        assert!(picks[0].note.contains("never shown at the start"));
        assert!(picks[1].note.contains("went back from frame 5 to frame 2"));
    }

    #[test]
    fn unreadable_frames_and_a_wrong_orientation_get_their_pictures_and_the_total_is_capped() {
        let events: Vec<Value> = [Some(0), None, Some(1), None, None].iter().map(|c| frame(*c)).collect();
        let ex = json!({"frames": 3, "first_code": 0});
        let have: Vec<(usize, String)> = [(0, "first"), (1, "unread"), (3, "unread"), (4, "unread")].map(|(i, k)| (i, k.to_string())).to_vec();
        let picks = pick(&events, &[line("frames", "2/3 frames shown, 3 unreadable"), line("orientation", "mirrored, expected none")], &ex, &have);
        let names: Vec<&str> = picks.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["unreadable1.png", "unreadable2.png", "first-picture.png"], "the first two only");
        // orientation alone: the first picture, once even though it was also kept as a gap's picture
        let only = pick(&events, &[line("aspect", "x")], &ex, &have);
        assert_eq!(only.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["first-picture.png"]);
        // never more than MAX_PNG: four gaps (three shown, two pictures each), unreadable ones and the first picture
        let mut many: Vec<Value> = (0..6).flat_map(|r| (0..3).map(move |i| frame(Some(r * 10 + i)))).collect();
        many.extend((0..3).map(|_| frame(None)));
        let ex = json!({"frames": 60, "first_code": 0});
        let have: Vec<(usize, String)> = (0..5).flat_map(|g| [(g * 3 + 2, "before".to_string()), (g * 3 + 3, "after".to_string())])
            .chain([(0, "first".to_string()), (18, "unread".to_string()), (19, "unread".to_string()), (20, "unread".to_string())]).collect();
        let checks = [line("frames", "x unreadable"), line("orientation", "x")];
        let all = pick(&many, &checks[..1], &ex, &have);
        assert_eq!(all.len(), 8);
        let picks = pick(&many, &checks, &ex, &have);
        assert_eq!(picks.len(), MAX_PNG);
        assert!(!picks.iter().any(|p| p.name == "first-picture.png"), "the ninth is cut");
        // a passing frames check asks for none
        assert!(pick(&many, &[], &ex, &have).is_empty());
    }

    fn ctx(dir: &Path) -> Ctx {
        Ctx { dir: dir.join("evidence"), snapshot: "2026-11-13".into(), runner: "0.4.0".into(), started: "2026-12-10T10:00:00Z".into() }
    }

    #[test]
    fn a_bundle_has_readme_facts_events_log_and_pictures_and_never_the_token() {
        let dir = tmp("bundle");
        let cache = dir.join("cache").join("2026-11-13").join("edge");
        std::fs::create_dir_all(&cache).unwrap();
        let sample = cache.join("a.mp4");
        std::fs::write(&sample, b"media").unwrap();
        let facts = json!({"id": "edge/a.mp4", "sha256": {"a.mp4": "abc123"}, "container": {"format": "mov,mp4", "duration_s": 6.0, "bit_rate": 7000000},
            "gated": {"frame_md5": {"frames": ["x"]}}, "recipe": {"a": 1}, "expect": {"frames": 180},
            "video": {"codec": "h264", "profile": "High", "pix_fmt": "yuv420p", "width": 1920, "height": 1080, "fps": "30", "frames": 180,
                      "sample_aspect_ratio": "1:1", "color": {"space": "bt709"}, "side_data": ["Display Matrix"]},
            "audio": [{"codec": "aac", "profile": "LC", "sample_rate": 48000, "channel_layout": "stereo"}]});
        std::fs::write(format!("{}.facts.json", sample.display()), facts.to_string()).unwrap();
        let events_path = dir.join("out").join("events").join("edge").join("a.mp4.ndjson");
        std::fs::create_dir_all(events_path.parent().unwrap()).unwrap();
        let events: Vec<Value> = std::iter::once(json!({"t": "meta", "player": "libvlc 3.0.21"}))
            .chain((0..173).map(|c| frame(Some(c))))
            .chain([json!({"t": "log", "level": "error", "msg": "main error: boom tsk_ABCDEFGHIJKLMNOP"}), json!({"t": "exit", "code": 0, "wall": 7.0})]).collect();
        std::fs::write(&events_path, events.iter().map(|e| e.to_string() + "\n").collect::<String>()).unwrap();
        std::fs::write(sidecar(&events_path, "vlclog"),
                       "main debug: a\nmain debug: b\nvlcpulse error: PulseAudio server connection failure\nmain debug: c\navcodec error: broken frame\nmain debug: d\n").unwrap();
        let shots = shots_dir(&events_path);
        std::fs::create_dir_all(&shots).unwrap();
        write_png(&shots.join("000172-last.png"), &shot(9).to_pic().unwrap()).unwrap();
        write_png(&shots.join("000000-first.png"), &shot(9).to_pic().unwrap()).unwrap();
        let checks = [line("frames", "173/180 frames shown, missing 173-179"), line("log", "1 error lines, first: main error: boom")];
        let ex = json!({"frames": 180, "first_code": 0, "duration_s": 6, "fps": 30, "orientation": "none", "display_aspect": "16:9", "max_log_errors": 0});
        let trace = json!({"log": []});
        let c = Case { id: "edge/a.mp4", status: "fail", wall: 7.0, player: "libvlc", engine: Some("libvlc 3.0.21"), path: &sample, facts: &facts, ex: &ex,
                       checks: &checks, events: &events, trace: &trace, events_path: &events_path, width: 640, capture: "yuv", command: None };
        let out = write(&ctx(&dir), &c).unwrap();
        for f in ["README.md", "facts.json", "events.ndjson", "player.log", "frames/gap1-before-frame172.png"] {
            assert!(out.join(f).exists(), "{f}");
        }
        let md = std::fs::read_to_string(out.join("README.md")).unwrap();
        for want in ["Frames 173\u{2013}179 never shown", "mov,mp4, declares 6.0 s", "libvlc 3.0.21", "is not public", "for your own issue tracker",
                     "vlc --play-and-exit", "sha256: `abc123`", "Error and warning lines in the log", "Only matter for capture", "--log-verbose=2", "avcodec error: broken frame",
                     "frames/gap1-before-frame172.png", "1920x1080, 30 fps", "snapshot", "2026-11-13"] {
            assert!(md.contains(want) || md.to_lowercase().contains(&want.to_lowercase()), "{want} in\n{md}");
        }
        // the README agrees with the public cut of facts.json: nothing the API keeps behind a token, and no expected outcome details
        for gated in ["yuv420p", "High", "7.0 Mb/s", "bt709", "Display Matrix", "1:1", "frame codes", "av_tol", "max_log"] {
            assert!(!md.contains(gated), "{gated} in\n{md}");
        }
        // (the table of check results quotes the checker's own words, which can name a count: not cut)
        let expected_line = md.lines().find(|l| l.starts_with("Expected:")).unwrap();
        assert!(!expected_line.contains("180") && !expected_line.contains("40 ms"), "{expected_line}");
        let shown: Value = serde_json::from_slice(&std::fs::read(out.join("facts.json")).unwrap()).unwrap();
        assert!(shown.get("gated").is_none() && shown.get("recipe").is_none() && shown.get("sha256").is_none() && shown.get("expect").is_none());
        assert_eq!(shown["video"]["codec"], "h264");
        assert!(shown["video"].get("profile").is_none());
        // the log excerpt skips libvlc's PulseAudio noise and starts near the error that is about the file
        assert!(md.contains("main debug: c\navcodec error: broken frame"));
        assert!(!md.contains("tsk_ABCDEFGHIJKLMNOP"));
        assert!(!std::fs::read_to_string(out.join("events.ndjson")).unwrap().contains("tsk_ABCDEFGHIJKLMNOP"));
        assert!(std::fs::read_to_string(out.join("events.ndjson")).unwrap().contains("<token removed>"));
        // written again: replaced, not added to; and `remove` takes it away
        write(&ctx(&dir), &c).unwrap();
        remove(&ctx(&dir), "edge/a.mp4");
        assert!(!out.exists());
        clean(&events_path);
        assert!(!shots.exists());
    }

    #[test]
    fn a_crash_with_no_events_and_no_log_still_gets_a_readme() {
        let dir = tmp("crash");
        let sample = dir.join("gone.mp4");
        let facts = json!({"expect": {"duration_s": 6.0}});
        let checks = [line("run", "player process ended with 139: segfault")];
        let trace = json!({"log": ["segfault at 0"]});
        let ex = json!({"duration_s": 6.0});
        let ep = dir.join("e.ndjson");
        let c = Case { id: "x/gone.mp4", status: "crash", wall: 1.0, player: "mpv", engine: None, path: &sample, facts: &facts, ex: &ex,
                       checks: &checks, events: &[], trace: &trace, events_path: &ep, width: 640, capture: "yuv", command: None };
        let out = write(&ctx(&dir), &c).unwrap();
        assert!(out.join("facts.json").exists());
        assert!(!out.join("events.ndjson").exists() && !out.join("player.log").exists() && !out.join("frames").exists());
        let md = std::fs::read_to_string(out.join("README.md")).unwrap();
        assert!(md.contains("segfault at 0") && md.contains("no `player.log`") && md.contains("None: no picture"), "{md}");
        assert!(md.contains("mpv --no-config"));
    }

    #[test]
    fn every_engine_has_a_way_to_reproduce_and_hangs_say_so() {
        let facts = json!({});
        let ex = json!({"frames": 3, "first_code": 0, "codes": [[0, 1]], "orientation": "mirrored"});
        let ep = Path::new("e.ndjson");
        for player in ["gstreamer", "ffmpeg", "cmd", "mpv", "libvlc"] {
            let checks = [line("run", "player stopped responding"), line("duration", "player reports 1 s, expected 6")];
            let trace = Value::Null;
            let c = Case { id: "a/b.mp4", status: "hang", wall: 70.0, player, engine: None, path: Path::new("/cache/b.mp4"), facts: &facts, ex: &ex,
                           checks: &checks, events: &[], trace: &trace, events_path: ep, width: 640, capture: "rgb", command: Some("myplayer {file}") };
            let md = readme(&c, &ctx(Path::new("/o")), &[], None, false);
            assert!(md.contains("killed after 70.0 s") && md.contains("--player") && md.contains("/cache/b.mp4"), "{player}: {md}");
            assert!(md.contains("duration: player reports 1 s"), "{md}");
        }
        assert!(expected_words(&json!({"duration_s": 9.0}), &facts, &[]).contains("plays the audio (9.0 s)"));
        assert!(en_dash("1-3, 7").contains('\u{2013}'));
        assert_eq!(text_of(&json!(30)), Some("30".into()));
        assert!(log_near_problem("only\nlines").0.contains("lines"));
        let log = "x\nmkv warning: EOF\nmain error: Failed to create video converter\nmkv warning: EOF\navcodec error: bad\n";
        assert_eq!(problem_lines(log), [("mkv warning: EOF".to_string(), 2), ("avcodec error: bad".to_string(), 1)]);
        assert_eq!(player_log("ffmpeg", ep), None);
    }

    #[test]
    fn expected_words_follow_the_checker_for_damaged_silent_and_may_refuse_cases() {
        let facts = json!({});
        let base = json!({"frames": 100, "first_code": 0, "fps": 30, "duration_s": 3.3, "av_tol_ms": 40, "orientation": "none", "max_log_errors": 2,
                          "display_aspect": "16:9", "colour": {"matrix": "bt709", "range": "tv"}});
        let plain = expected_words(&base, &facts, &[]);
        assert!(plain.contains("each once and in order") && plain.contains("exits with code 0") && plain.contains("time grid") && plain.contains("in sync"), "{plain}");
        assert!(plain.contains("display aspect") && plain.contains("matrix and range") && plain.contains("picture the way the file says") && plain.contains("than the case allows"), "{plain}");
        // nothing the API keeps behind a token
        for gated in ["40", "bt709", "16:9", "frame codes", "100", "tv"] {
            assert!(!plain.contains(gated), "{gated}: {plain}");
        }
        let mut damaged = base.clone();
        damaged["damaged"] = json!(true);
        let d = expected_words(&damaged, &facts, &[]);
        assert!(d.contains("concealed, unreadable or repeated") && d.contains("an error exit code is allowed") && !d.contains("each once"), "{d}");
        assert!(!d.contains("time grid") && !d.contains("in sync"), "timestamps and a/v sync are not judged for a damaged file: {d}");
        let mut silent = json!({"silence": true, "duration_s": 5.0});
        assert!(expected_words(&silent, &facts, &[]).contains("digital silence (no beep)"));
        silent["silence"] = json!(false);
        assert!(expected_words(&silent, &facts, &[]).contains("a beep at the start of every second"));
        let refuse = expected_words(&json!({"outcome": "may-refuse", "frames": 10}), &facts, &["frames"]);
        assert!(refuse.contains("may refuse this file") && refuse.contains("without crashing or hanging") && !refuse.contains("each once"), "{refuse}");
        // only the failing parts, when they are named
        assert_eq!(expected_words(&base, &facts, &["run"]), "a correct player exits with code 0.");
    }

    #[test]
    fn the_home_folder_is_a_tilde_and_paths_in_commands_are_quoted() {
        assert_eq!(scrub_with("open /home/ann/.cache/x/a b.mp4 and /home/anna", Some("/home/ann")), "open ~/.cache/x/a b.mp4 and ~a");
        assert_eq!(scrub_with("/home/ann", None), "/home/ann");
        if !cfg!(windows) {
            assert_eq!(sh_path("/home/ann/.cache/a b.mp4", Some("/home/ann")), "\"$HOME\"'/.cache/a b.mp4'");
            assert_eq!(sh_path("/srv/it's.mp4", Some("/home/ann")), "'/srv/it'\\''s.mp4'");
            assert_eq!(sh_path("/home/annex/a.mp4", Some("/home/ann")), "'/home/annex/a.mp4'");
            // the quoted form has no home folder left for scrub to turn into a tilde
            assert_eq!(scrub_with(&sh_path("/home/ann/a.mp4", Some("/home/ann")), Some("/home/ann")), "\"$HOME\"'/a.mp4'");
        }
        let facts = json!({});
        let ex = json!({});
        let trace = Value::Null;
        let ep = Path::new("e.ndjson");
        for (player, want) in [("gstreamer", "gst-play-1.0 'Q'"), ("mpv", "mpv --no-config --hwdec=no 'Q'"), ("ffmpeg", "ffmpeg -i 'Q'"), ("libvlc", "vlc --play-and-exit 'Q'")] {
            let c = Case { id: "a/b.mp4", status: "fail", wall: 1.0, player, engine: None, path: Path::new("Q"), facts: &facts, ex: &ex, checks: &[], events: &[],
                           trace: &trace, events_path: ep, width: 640, capture: "rgb", command: None };
            let md = reproduce(&c, "'Q'", "s", false);
            assert!(md.contains(want) && !md.contains("file://") && !md.contains("gst-launch"), "{player}: {md}");
        }
        let c = Case { id: "a/b.mp4", status: "fail", wall: 1.0, player: "cmd", engine: None, path: Path::new("Q"), facts: &facts, ex: &ex, checks: &[], events: &[],
                       trace: &trace, events_path: ep, width: 640, capture: "rgb", command: Some("my player --in {file}") };
        let md = reproduce(&c, "'Q'", "s", true);
        if !cfg!(windows) {
            assert!(md.contains("--player cmd --command 'my player --in {file}' --snapshot s --evidence a/b.mp4"), "{md}");
        }
    }

    #[test]
    fn a_windows_command_names_the_home_folder_as_userprofile() {
        let home = Some(r"C:\Users\Ann");
        let p = sh_path_for(r"C:\Users\Ann\.cache\testsrc\a b.mp4", home, true);
        assert_eq!(p, r#""%USERPROFILE%\.cache\testsrc\a b.mp4""#);
        assert_eq!(scrub_with(&p, home), p, "nothing left for scrub to turn into a tilde");
        assert_eq!(sh_path_for(r"D:\media\a.mp4", home, true), r#""D:\media\a.mp4""#);
        assert_eq!(sh_path_for(r"C:\Users\Annabel\a.mp4", home, true), r#""C:\Users\Annabel\a.mp4""#, "only the folder itself");
    }

    #[test]
    fn a_fence_is_longer_than_any_backtick_run_in_the_text() {
        assert_eq!(block("text", "a"), "```text\na\n```\n");
        assert_eq!(block("text", "x ``` y"), "````text\nx ``` y\n````\n");
        assert_eq!(block("", "`````"), "``````\n`````\n``````\n");
    }

    #[test]
    fn a_long_log_keeps_its_first_and_last_part_and_says_so() {
        let log: String = (0..100).map(|i| format!("line {i:03}\n")).collect();
        assert_eq!(cap_log(log.as_bytes(), 600), log, "short enough: whole");
        let cut = cap_log(log.as_bytes(), 100);
        assert!(cut.starts_with("line 000\n") && cut.ends_with("line 099\n") && cut.contains(LOG_CUT), "{cut}");
        assert!(cut.len() < log.len() / 2 && cut.lines().all(|l| l.starts_with("line ") || l.starts_with(LOG_CUT)), "only whole lines: {cut}");
        // a log with no line breaks at all still ends up short
        let blob = "x".repeat(1000);
        let cut = cap_log(blob.as_bytes(), 100);
        assert!(cut.len() < 400 && cut.contains(LOG_CUT), "{}", cut.len());
    }

    #[test]
    fn an_id_that_could_leave_the_evidence_folder_is_refused() {
        for bad in ["", "..", "a/../../b", "/etc", "a\\b", "C:/x"] {
            assert!(!safe_id(bad), "{bad}");
        }
        assert!(safe_id("edge/a name with spaces nº été.m3u8") && safe_id("baseline/a.mp4"));
        let dir = tmp("guard");
        let keep = dir.join("keep");
        std::fs::create_dir_all(&keep).unwrap();
        let ctx = ctx(&dir);
        std::fs::create_dir_all(&ctx.dir).unwrap();
        remove(&ctx, "../keep");
        assert!(keep.exists());
        let (facts, ex, trace) = (json!({}), json!({}), Value::Null);
        let c = Case { id: "../keep", status: "fail", wall: 1.0, player: "mpv", engine: None, path: Path::new("x"), facts: &facts, ex: &ex, checks: &[], events: &[],
                       trace: &trace, events_path: Path::new("e"), width: 640, capture: "rgb", command: None };
        assert!(write(&ctx, &c).is_err() && keep.exists());
    }

    #[test]
    fn a_backtick_in_a_log_line_does_not_end_the_fence_and_a_long_log_is_noted() {
        let facts = json!({});
        let ex = json!({});
        let trace = json!({"log": ["boom ``` then **bold**"]});
        let c = Case { id: "a/b.mp4", status: "crash", wall: 1.0, player: "mpv", engine: None, path: Path::new("/cache/b.mp4"), facts: &facts, ex: &ex, checks: &[], events: &[],
                       trace: &trace, events_path: Path::new("e"), width: 640, capture: "rgb", command: None };
        let md = readme(&c, &ctx(Path::new("/o")), &[], Some(&format!("a\n{LOG_CUT} 5 bytes, 1 lines]\nb\n")), false);
        assert!(md.contains("````text\nboom ``` then **bold**\n````"), "{md}");
        assert!(md.contains("cut to its first and last 2 MB"), "{md}");
    }
}
