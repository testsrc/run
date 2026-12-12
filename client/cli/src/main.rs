//! testsrc runner: fetch test media through the API and check how a player plays it.
//!
//!   export TESTSRC_TOKEN=tsk_...
//!   testsrc list   [--player libvlc] [CASE or PREFIX | starter ...]
//!   testsrc fetch  [--player libvlc] [CASE or PREFIX | starter ...]
//!   testsrc run    --player libvlc [CASE or PREFIX | starter ...] [--exclude duration/] [--junit report.xml]
//!                  [--lock testsrc.lock]
//!
//! Files are cached by snapshot and checked against their SHA-256; facts come from /v1/cases/{id}/facts.
//! Each case plays in its own process, so a player crash or hang is a result, not the end of the run.
//! When the API stops answering mid-run (an evaluation token's case limit, the daily quota), the run stops fetching
//! and still writes its results, with the cases left marked skipped, then exits 2.
//! --time-limit stops a run the same way, before the CI job's own limit kills it and its report with it.
//! results.json says what was tested: the commit and branch, the engine's version as the adapter read it, the
//! player's version when given (--player-version), the runner, OS and architecture.
//! The lock file's `expected` list (testsrc.lock, read when it exists) names cases expected to fail: they run and are
//! reported, and only an unexpected failure makes the exit code 1.
//! The player never sees TESTSRC_TOKEN: it is the code under test, and its logs may end up in public artifacts.
//! Without TESTSRC_TOKEN, `fetch` and `run` on a person's own machine use a try token (try_token.rs): the starter
//! cases for 24 hours, no sign-in. Never in CI.

mod adapters;
mod api;
mod evidence;
mod lock;
mod matrix;
mod merge;
mod report;
mod shard;
mod try_token;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::Value;
use testsrc_core::{check, Line, Matrix, Range, Status};

use adapters::libvlc::Capture;
use report::CaseResult;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The first "player couldn't start" error of the run (an engine not installed), said once rather than per case
static SETUP: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Ten cases that cover the classic breakages in about two minutes of playback.
const STARTER: [&str; 10] = [
    "codec/h264-aac.mp4", "codec/hevc-aac.mp4", "codec/av1-opus.webm", "pixel/h264-full-range.mp4", "hdr/hevc-pq-hdr10.mp4",
    "resolution/portrait-1080x1920.mp4", "fps/60.mp4", "hls/fmp4.m3u8", "hls/ts.m3u8", "audio-only/opus.opus",
];

/// How many cases ahead the runner fetches by default, and the most threads that fetch them
const DEFAULT_PREFETCH: u32 = 3;
const MAX_FETCHERS: usize = 4;

/// What fetching found for a case, before it plays
enum Prepared {
    /// Its source is longer than api::LONG_SECS: held back, nothing downloaded
    Held(f64),
    /// Facts and files are in the cache: the main file's path, and the facts
    Ready(PathBuf, Value),
    /// The API refused (quota, a case limit, ...): the run stops here
    Refused(String),
    /// A 404 for this case's facts or one of its files: only this case isn't run (a snapshot short of one file, or a
    /// name the API couldn't serve, shouldn't throw away the thousands of cases after it)
    Missing(String),
    /// The run had stopped (or its time was up) already: nothing was fetched
    NotRun,
}

/// A lock that a panicking thread didn't poison for the others: the data behind it is only ever replaced whole
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why the run stopped, and from which case on (an index in the catalog's order): cases before it that were fetched
/// already still play, as they would one at a time. The reason of the earliest case wins, and it is said once.
#[derive(Default)]
struct Stop(Mutex<Option<(String, usize)>>);

impl Stop {
    fn get(&self) -> Option<String> {
        lock(&self.0).as_ref().map(|(why, _)| why.clone())
    }

    /// The reason, when case `i` is not to be fetched or played
    fn for_case(&self, i: usize) -> Option<String> {
        lock(&self.0).as_ref().filter(|(_, from)| i >= *from).map(|(why, _)| why.clone())
    }

    fn set(&self, why: &str, from: usize) {
        let mut s = lock(&self.0);
        match s.as_mut() {
            Some((w, f)) if from < *f => {
                *w = why.to_string();
                *f = from;
            }
            Some(_) => {}
            None => {
                eprintln!("testsrc: {}. Stopping here: the results so far are kept, the cases left are skipped.", why.trim_end_matches('.'));
                *s = Some((why.to_string(), from));
            }
        }
    }
}

/// Where the run's cases are: how many have been handed to a player (`playing`) and to a fetch thread (`fetching`),
/// and what the fetch threads have found, by case index
#[derive(Default)]
struct Lanes {
    state: Mutex<LaneState>,
    changed: Condvar,
}

#[derive(Default)]
struct LaneState {
    playing: usize,
    fetching: usize,
    ready: HashMap<usize, Prepared>,
    /// Cases a player stopped waiting for at the time limit: what a fetch thread still brings for them is dropped
    given_up: std::collections::HashSet<usize>,
}

/// A case that wasn't run, in the progress output
fn skipped_line(i: usize, n: usize, r: CaseResult) -> CaseResult {
    println!("[{:3}/{n}] {:7} {:44} {:6.1} s  not run", i + 1, "SKIPPED", r.id, 0.0);
    r
}

pub fn die(msg: &str) -> ! {
    eprintln!("testsrc: {msg}");
    std::process::exit(2)
}

#[derive(Parser)]
#[command(name = "testsrc", version, about = "Fetch test media through the testsrc API and check how a player plays it")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Player {
    Libvlc,
    Ffmpeg,
    Gstreamer,
    Mpv,
    Cmd,
}

impl Player {
    fn name(self) -> &'static str {
        match self {
            Player::Libvlc => "libvlc",
            Player::Ffmpeg => "ffmpeg",
            Player::Gstreamer => "gstreamer",
            Player::Mpv => "mpv",
            Player::Cmd => "cmd",
        }
    }
}

#[derive(clap::Args)]
struct Common {
    /// Case ids or prefixes (hls/, audio-only/aac), or "starter"; default: every case
    cases: Vec<String>,
    /// Leave out cases whose id starts with this (repeatable)
    #[arg(long)]
    exclude: Vec<String>,
    #[arg(long, env = "TESTSRC_API", default_value = "https://testsrc.com/v1")]
    api: String,
    /// Pin a snapshot (2026-10-29); default: the latest
    #[arg(long, env = "TESTSRC_SNAPSHOT")]
    snapshot: Option<String>,
    /// Where files are cached, per snapshot
    #[arg(long, env = "TESTSRC_CACHE")]
    cache: Option<PathBuf>,
    /// Play only this share of the selected cases, i/n (2/10: the second of ten shards): each case is in the shard
    /// int(sha256(id), 16) % n + 1, so n jobs together play every case once. `testsrc merge` joins their results
    #[arg(long, env = "TESTSRC_SHARD", value_name = "I/N")]
    shard: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List cases
    List {
        #[command(flatten)]
        common: Common,
        /// With "starter": also the cases testsrc's own matrix found this engine getting wrong, as run would play
        #[arg(long, value_enum)]
        player: Option<Player>,
    },
    /// Download cases into the cache
    Fetch {
        #[command(flatten)]
        common: Common,
        /// With "starter": also the cases testsrc's own matrix found this engine getting wrong, as run would play
        #[arg(long, value_enum)]
        player: Option<Player>,
    },
    /// Play cases through a player and check them
    Run {
        #[command(flatten)]
        common: Common,
        #[arg(long, value_enum, default_value = "libvlc")]
        player: Player,
        /// For --player cmd: the command line, with {file} for the case's path
        #[arg(long)]
        command: Option<String>,
        #[arg(long, default_value = "testsrc-results")]
        out: PathBuf,
        /// Write a JUnit XML report here
        #[arg(long)]
        junit: Option<PathBuf>,
        /// Capture width (the player scales to it)
        #[arg(long, default_value_t = 640)]
        width: u32,
        /// libvlc: the decoder's YUV (default), or RGB converted by libvlc, as callback apps get it
        #[arg(long, value_parser = ["yuv", "rgb"], default_value = "yuv")]
        capture: String,
        /// Play a failing case again up to N times; a pass on a retry counts, with the first failure kept as INFO
        #[arg(long, default_value_t = 0)]
        retries: u32,
        /// Delete each case's files from the cache once it has played (facts stay): for runs larger than the disk
        #[arg(long)]
        discard: bool,
        /// Stop after this many minutes, keeping what ran: the results so far, the cases left marked skipped, exit 2.
        /// Set it below the CI job's own limit, which ends the job without a report
        #[arg(long, env = "TESTSRC_TIME_LIMIT", value_name = "MINUTES")]
        time_limit: Option<f64>,
        /// The version of the player under test, as you name it (1.4.2, a build number): kept in results.json.
        /// The engine's own version (libvlc, FFmpeg, GStreamer, mpv) is read by the runner
        #[arg(long, env = "TESTSRC_PLAYER_VERSION")]
        player_version: Option<String>,
        /// The lock file whose `expected` list names cases expected to fail: they run and are reported, but their
        /// failure doesn't fail the run. Read when it exists
        #[arg(long, env = "TESTSRC_LOCK", default_value = "testsrc.lock")]
        lock: PathBuf,
        /// Also play the long cases: a default run holds back those whose source lasts longer than 120 s (the 5-hour
        /// file and the files in duration/), so no job waits hours on one case. A case named by its full id always plays
        #[arg(long, env = "TESTSRC_LONG")]
        long: bool,
        /// Play this many cases at once (default 1). Players that run in real time spend most of their time waiting
        /// for the clock, so a few at once finish sooner; too many drop frames and fail on timing. Results stay in
        /// catalog order. mpv needs about 40 MB of /dev/shm for each one (Docker's default is 64 MB in all)
        #[arg(long, env = "TESTSRC_PARALLEL", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=64))]
        parallel: u32,
        /// Fetch the facts and files of this many cases ahead while the current ones play (default 3; 0: fetch
        /// each case just before it plays). Never more than this many cases are held ahead, so the disk stays small
        #[arg(long, env = "TESTSRC_PREFETCH", default_value_t = DEFAULT_PREFETCH, value_parser = clap::value_parser!(u32).range(0..=32))]
        prefetch: u32,
        /// Play faster than real time the cases that have no timing check (damaged files, short clips without beeps):
        /// the player isn't held to the clock for them, so they take a fraction of the time. Cases judged on
        /// timestamps, audio against video or beeps still play in real time. libvlc always plays in real time
        #[arg(long, env = "TESTSRC_FAST")]
        fast: bool,
        /// For every case that doesn't pass, write out/evidence/<case id>/ with what a bug report on the player needs:
        /// README.md (a report to paste), facts.json, events.ndjson, the player's full log (libvlc at debug level,
        /// GStreamer at GST_DEBUG=3, mpv's log), and up to 8 PNGs of the pictures that show the problem. The sample isn't copied
        #[arg(long, env = "TESTSRC_EVIDENCE", action = clap::ArgAction::SetTrue, value_parser = clap::builder::BoolishValueParser::new())]
        evidence: bool,
    },
    /// Turn several engines' results.json into the player-matrix dashboard (Markdown)
    Matrix {
        /// results.json files, one per engine
        results: Vec<PathBuf>,
        #[arg(long, default_value = "https://testsrc.com")]
        site: String,
        /// Case page URL with {id}, to link each case
        #[arg(long)]
        case_url: Option<String>,
        /// Write here instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Join the results.json of a run split with --shard into one: results.json, JUnit and the job summary, as a run writes them
    Merge {
        /// the shards' results.json files
        #[arg(required = true)]
        results: Vec<PathBuf>,
        #[arg(long, default_value = "testsrc-results")]
        out: PathBuf,
        /// Write a JUnit XML report here
        #[arg(long)]
        junit: Option<PathBuf>,
    },
    /// One case in this process (the runner starts it once per case)
    #[command(name = "_play", hide = true)]
    Play {
        player: Player,
        path: String,
        out: PathBuf,
        #[arg(long)]
        timeout: f64,
        #[arg(long, default_value_t = 640)]
        width: u32,
        #[arg(long, default_value = "yuv")]
        capture: String,
        #[arg(long, default_value = "bt709")]
        matrix: String,
        #[arg(long, default_value = "limited")]
        range: String,
        /// The picture size from the fact sheet (WxH), for when the player can't tell it before playing
        #[arg(long)]
        size: Option<String>,
        #[arg(long)]
        command: Option<String>,
        /// Not in real time: this case has no timing check
        #[arg(long)]
        unsynced: bool,
        /// Keep what a bug report needs (the player's debug log, a few pictures) next to the events
        #[arg(long)]
        evidence: bool,
    },
}

fn default_cache() -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_else(|| ".".into());
    home.join(".cache").join("testsrc")
}

fn main() {
    match Cli::parse().cmd {
        Cmd::Play { player, path, out, timeout, width, capture, matrix, range, size, command, unsynced, evidence } => {
            let hint = size.as_deref().and_then(|s| s.split_once('x')).and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
            let shots = evidence.then(|| evidence::shots_dir(&out));
            let events = match player {
                Player::Libvlc => adapters::libvlc::play(&path, &evidence::sidecar(&out, "vlclog").display().to_string(), &adapters::libvlc::Options {
                    timeout, width, hint,
                    verbose: if evidence { adapters::libvlc::EVIDENCE_VERBOSE } else { 0 },
                    shots: shots.clone(),
                    capture: if capture == "rgb" { Capture::Rgb } else { Capture::Yuv },
                    matrix: Matrix::from_name(&matrix).unwrap_or(Matrix::Bt709),
                    range: Range::from_name(&range).unwrap_or(Range::Limited),
                }),
                Player::Ffmpeg => adapters::ffmpeg::play(&path, width, shots.clone()),
                Player::Gstreamer => adapters::gstreamer::play(&path, &adapters::gstreamer::Options {
                    timeout, width, hint,
                    matrix: Matrix::from_name(&matrix).unwrap_or(Matrix::Bt709),
                    range: Range::from_name(&range).unwrap_or(Range::Limited),
                    unsynced,
                    shots: shots.clone(),
                }),
                Player::Mpv => adapters::mpv::play(&path, &adapters::mpv::Options { timeout, width, unsynced, shots: shots.clone(),
                    log: evidence.then(|| evidence::sidecar(&out, "mpvlog").display().to_string()) }),
                Player::Cmd => adapters::cmd::play(command.as_deref().unwrap_or_else(|| die("--player cmd needs --command")), &path, timeout),
            };
            let mut events = events;
            adapters::tidy(player.name(), &mut events);
            let text: String = events.iter().map(|e| e.to_string() + "\n").collect();
            std::fs::write(&out, text).unwrap_or_else(|e| die(&format!("{}: {e}", out.display())));
        }
        Cmd::List { common: c, player } => {
            let (api, catalog, cases, _) = open(&c, player.map(Player::name), false);
            let snapshot = catalog["snapshot"].as_str().unwrap_or("");
            for c in &cases {
                println!("{:44} layer {}  {:8.1} MB  {}", c["id"].as_str().unwrap_or(""), c["layer"],
                         c["size_bytes"].as_f64().unwrap_or(0.0) / 1e6, c["outcome"].as_str().unwrap_or(""));
            }
            println!("{} cases in snapshot {snapshot}", cases.len());
            drop(api);
        }
        Cmd::Fetch { common: c, player } => {
            let (api, catalog, cases, _) = open(&c, player.map(Player::name), true);
            let cache = cache_dir(&c, &catalog);
            for (i, case) in cases.iter().enumerate() {
                api::fetch(&api, case, &cache, &|| false).unwrap_or_else(|e| die(&e.to_string()));
                print!("\r{}/{} {:60}", i + 1, cases.len(), case["id"].as_str().unwrap_or(""));
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
            println!("\n{} cases in {}", cases.len(), cache.display());
        }
        Cmd::Run { common, player, command, out, junit, width, capture, retries, discard, time_limit, player_version, lock, long, parallel, prefetch, fast, evidence } => {
            let limit = time_limit.map(|m| {
                if !(m > 0.0 && m.is_finite()) {
                    die(&format!("--time-limit is in minutes and must be more than 0, not {m}"));
                }
                m
            });
            let player_version = player_version.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
            let expected = match std::fs::read_to_string(&lock) {
                Ok(t) => lock::expected(&t).unwrap_or_else(|e| die(&format!("{}, {e}", lock.display()))),
                Err(_) => vec![],
            };
            run(&common, player, command, &out, junit, width, &capture, retries, discard, limit, player_version, &expected, long, parallel as usize, prefetch as usize, fast, evidence)
        }
        Cmd::Merge { results, out, junit } => {
            let names: Vec<String> = results.iter().map(|p| p.display().to_string()).collect();
            let docs: Vec<Value> = results.iter().map(|p| {
                serde_json::from_slice(&std::fs::read(p).unwrap_or_else(|e| die(&format!("{}: {e}", p.display()))))
                    .unwrap_or_else(|e| die(&format!("{}: {e}", p.display())))
            }).collect();
            let m = merge::merge(&names, &docs).unwrap_or_else(|e| die(&e));
            for w in &m.warnings {
                eprintln!("testsrc: {w}");
            }
            std::fs::create_dir_all(&out).unwrap_or_else(|e| die(&format!("{}: {e}", out.display())));
            let player = m.doc["player"].as_str().unwrap_or("").to_string();
            let snapshot = m.doc["snapshot"].as_str().unwrap_or("").to_string();
            println!("testsrc runner {VERSION}: merged {} results.json, {} cases from snapshot {snapshot}, player {player}", docs.len(), m.results.len());
            let note = format!("\nMerged from {} shards.\n", docs.len());
            let setup = m.doc["setup_error"].as_str().map(String::from);
            conclude(&out, junit, &m.doc, &m.results, &player, &snapshot, setup.as_deref(), &note)
        }
        Cmd::Matrix { results, site, case_url, out } => {
            let docs: Vec<Value> = results.iter().map(|p| {
                serde_json::from_slice(&std::fs::read(p).unwrap_or_else(|e| die(&format!("{}: {e}", p.display()))))
                    .unwrap_or_else(|e| die(&format!("{}: {e}", p.display())))
            }).collect();
            let md = matrix::render(&docs, &matrix::Options { site, case_url });
            match out {
                Some(p) => std::fs::write(&p, md).unwrap_or_else(|e| die(&format!("{}: {e}", p.display()))),
                None => print!("{md}"),
            }
        }
    }
}

/// What "starter" means: the catalog's sets.starter (the general cases, plus the ones our matrix run found this
/// engine getting wrong), or the built-in general list from an API that doesn't send sets; and a line saying which
fn starter(catalog: &Value, engine: Option<&str>) -> (Vec<String>, String) {
    let ids = |v: &Value| -> Option<Vec<String>> { v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()) };
    let set = &catalog["sets"]["starter"];
    let Some(mut list) = ids(&set["general"]) else {
        return (STARTER.iter().map(|s| s.to_string()).collect(), format!("starter: {} general cases", STARTER.len()));
    };
    let general = list.len();
    let extra = engine.and_then(|e| ids(&set["engines"][e])).unwrap_or_default();
    // the ones customers' runs often fail (pooled counts, also in engines), said apart from the matrix's
    let pooled = engine.and_then(|e| ids(&set["pooled"][e]["cases"])).unwrap_or_default();
    let pooled: Vec<&String> = extra.iter().filter(|id| pooled.contains(id)).collect();
    let matrix = extra.len() - pooled.len();
    let mut note = format!("starter: {general} general cases");
    if let (Some(e), true) = (engine, matrix > 0) {
        let from = &set["from"][e];
        let who = from["player"].as_str().unwrap_or(e).to_string();
        let when = from["date"].as_str().map(|d| format!(" of {d}")).unwrap_or_default();
        note += &format!(" and {matrix} that {who} got wrong in testsrc's own matrix run{when}");
    }
    if let (Some(e), false) = (engine, pooled.is_empty()) {
        note += &format!(" and {} that customers' runs of {e} often fail", pooled.len());
    }
    for id in extra {
        if !list.contains(&id) {
            list.push(id);
        }
    }
    (list, note)
}

/// The API with the run's token, the catalog and the cases asked for. `may_try`: without TESTSRC_TOKEN, off CI, a
/// try token, and then "starter" when no case is named (a try token fetches nothing else).
fn open(c: &Common, engine: Option<&str>, may_try: bool) -> (api::Api, Value, Vec<Value>, Option<Split>) {
    let env_token = std::env::var("TESTSRC_TOKEN").ok().filter(|t| !t.is_empty());
    let ci = try_token::in_ci(|k| std::env::var(k).ok());
    let root = c.cache.clone().unwrap_or_else(default_cache);
    let (token, trying, saved) = match try_token::choose(env_token, may_try, ci) {
        Some(t) => (t, false, false),
        None => {
            let (t, new) = try_token::get(&c.api, &root, engine);
            try_token::announce(&root, new);
            (Some(t), true, !new)
        }
    };
    let mut api = api::Api::new(&c.api, token, c.snapshot.clone());
    let catalog = match api.json("/catalog", false) {
        // A saved try token the API refuses (revoked, or given by another --api): forget it and ask for a new one
        Err(e) if saved && e.to_string().starts_with("401 ") => {
            try_token::forget(&root);
            let (t, _) = try_token::get(&c.api, &root, engine);
            try_token::announce(&root, true);
            api = api::Api::new(&c.api, Some(t), c.snapshot.clone());
            api.json("/catalog", false)
        }
        r => r,
    }
    .unwrap_or_else(|e| die(&e.to_string()));
    let named = if trying && c.cases.is_empty() { vec!["starter".to_string()] } else { c.cases.clone() };
    let patterns: Vec<String> = named.iter().flat_map(|p| {
        if p != "starter" { return vec![p.clone()]; }
        let (list, note) = starter(&catalog, engine);
        eprintln!("testsrc: {note}");
        list
    }).collect();
    let all = catalog["cases"].as_array().cloned().unwrap_or_default();
    let selected = api::select(&all, &patterns, &c.exclude);
    if selected.is_empty() {
        die("no case matches");
    }
    let Some(shard) = c.shard.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return (api, catalog, selected.into_iter().cloned().collect(), None);
    };
    let shard = shard::parse(shard).unwrap_or_else(|e| die(&e));
    // the cases this shard plays, and where each stood in the whole selection: merge puts them back in that order
    let (positions, cases): (Vec<usize>, Vec<Value>) = selected.iter().enumerate()
        .filter(|(_, case)| shard.owns(case["id"].as_str().unwrap_or(""))).map(|(k, case)| (k, (*case).clone())).unzip();
    (api, catalog, cases, Some(Split { shard, positions, selected: selected.len() }))
}

/// A run that plays one share of its selection (--shard)
struct Split {
    shard: shard::Shard,
    /// each case's place in the whole selection
    positions: Vec<usize>,
    selected: usize,
}

fn cache_dir(c: &Common, catalog: &Value) -> PathBuf {
    c.cache.clone().unwrap_or_else(default_cache).join(catalog["snapshot"].as_str().unwrap_or("latest"))
}

/// "25", "1.5", "0.05": minutes as the user wrote them
fn minutes(m: f64) -> String {
    let s = format!("{m:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// A command's first line of output, when it ran and succeeded
fn output_of(program: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(program).args(args).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())?;
    String::from_utf8_lossy(&o.stdout).lines().next().map(|l| l.trim().to_string()).filter(|l| !l.is_empty())
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The commit under test: TESTSRC_COMMIT (the action passes a pull request's head, as GITHUB_SHA is then a merge
/// commit GitHub made), GITHUB_SHA, or the checkout's HEAD
fn commit() -> Option<String> {
    env_nonempty("TESTSRC_COMMIT").or_else(|| env_nonempty("GITHUB_SHA")).or_else(|| output_of("git", &["rev-parse", "HEAD"]))
}

/// The branch: a pull request's head branch, the pushed branch, or the checkout's (none when detached)
fn branch() -> Option<String> {
    env_nonempty("GITHUB_HEAD_REF").or_else(|| env_nonempty("GITHUB_REF_NAME"))
        .or_else(|| output_of("git", &["rev-parse", "--abbrev-ref", "HEAD"]).filter(|b| b != "HEAD"))
}

/// The engine's version as its adapter read it ("libvlc 3.0.21", "ffmpeg 7.1.5"): from the first case that got as
/// far, as the adapter names the bare engine when it couldn't load it. None for cmd players: they bring their own.
fn engine(player: Player, results: &[CaseResult]) -> Option<String> {
    if player == Player::Cmd {
        return None;
    }
    results.iter().filter_map(|r| r.player.clone()).find(|p| p != player.name())
}

/// One line on what was tested, for the console and the job summary
fn tested_line(doc: &Value) -> String {
    let mut parts = vec![];
    if let Some(c) = doc["commit"].as_str() {
        let short = &c[..c.len().min(12)];
        parts.push(match doc["branch"].as_str() { Some(b) => format!("commit {short} ({b})"), None => format!("commit {short}") });
    }
    if let Some(e) = doc["engine"].as_str() {
        parts.push(e.to_string());
    }
    if let Some(v) = doc["player_version"].as_str() {
        parts.push(format!("player version {v}"));
    }
    parts.push(format!("runner {} on {} {}", doc["runner"].as_str().unwrap_or(""), doc["os"].as_str().unwrap_or(""), doc["arch"].as_str().unwrap_or("")));
    format!("Tested: {}", parts.join(", "))
}

#[allow(clippy::too_many_arguments)]
fn run(c: &Common, player: Player, command: Option<String>, out: &Path, junit: Option<PathBuf>, width: u32, capture: &str, retries: u32, discard: bool,
       time_limit: Option<f64>, player_version: Option<String>, expected: &[String], long: bool, parallel: usize, prefetch: usize, fast: bool, evidence: bool) {
    if player == Player::Cmd && command.is_none() {
        die("--player cmd needs --command \"yourplayer --headless {file}\"");
    }
    let t_start = Instant::now();
    let deadline = time_limit.map(|m| t_start + Duration::from_secs_f64(m * 60.0));
    let over = |d: Option<Instant>| d.is_some_and(|d| Instant::now() >= d);
    let limit_reached = time_limit.map(|m| format!("the time limit of {} minutes was reached", minutes(m))).unwrap_or_default();
    let (api, catalog, cases, split) = open(c, Some(player.name()), true);
    let snapshot = catalog["snapshot"].as_str().unwrap_or("").to_string();
    let cache = cache_dir(c, &catalog);
    // a line of the list that names no case of this snapshot: a typo, or a case renamed since
    let ids: Vec<&str> = catalog["cases"].as_array().into_iter().flatten().filter_map(|c| c["id"].as_str()).collect();
    for e in expected.iter().filter(|e| !ids.iter().any(|id| id.starts_with(e.as_str()))) {
        eprintln!("testsrc: {e}, on the lock file's expected list, is no case of snapshot {snapshot}");
    }
    std::fs::create_dir_all(out).unwrap_or_else(|e| die(&format!("{}: {e}", out.display())));
    let started = report::utc_now();
    let evidence = evidence.then(|| evidence::Ctx { dir: out.join("evidence"), snapshot: snapshot.clone(), runner: VERSION.into(), started: started.clone() });
    let name = player.name();
    match &split {
        Some(sp) => println!("testsrc runner {VERSION}: shard {}: {} of {} cases from snapshot {snapshot}, player {name}", sp.shard, cases.len(), sp.selected),
        None => println!("testsrc runner {VERSION}: {} cases from snapshot {snapshot}, player {name}", cases.len()),
    }
    let stop = Stop::default();
    let n = cases.len();
    let slots: Mutex<Vec<Option<CaseResult>>> = Mutex::new((0..n).map(|_| None).collect());
    let lanes = Lanes::default();
    // cases the API had no file for (catalog index, id): they are left out, and the run ends with exit 2
    let missing_cases: Mutex<Vec<(usize, String)>> = Mutex::new(vec![]);
    let not_run = |id: &str, why: &str| CaseResult { id: id.into(), status: "skipped", wall: 0.0, player: None, trace: Value::Null, expected: false, unsynced: false,
                                                     checks: vec![Line { status: Status::Info, what: "run".into(), detail: format!("not run: {why}") }] };
    // Long cases are held back before anything is downloaded: the facts (a small request, kept for the fetch) say how
    // long the source lasts. A case named by its full id plays whatever its length. Nothing is requested once the run
    // is to stop at this case, or its time is up.
    let prepare = |i: usize, case: &Value| -> Prepared {
        if stop.for_case(i).is_some() || over(deadline) {
            return Prepared::NotRun;
        }
        let id = case["id"].as_str().unwrap_or("");
        let facts = match api::facts(&api, case, &cache) {
            Ok(f) => f,
            Err(e) if e.missing() => return Prepared::Missing(e.to_string()),
            Err(e) => return Prepared::Refused(e.to_string()),
        };
        if !long && !c.cases.iter().any(|x| x == id) {
            if let Some(d) = api::duration_of(&facts).filter(|d| *d > api::LONG_SECS) {
                return Prepared::Held(d);
            }
        }
        let cancel = || stop.for_case(i).is_some() || over(deadline);
        match api::fetch(&api, case, &cache, &cancel) {
            Ok(p) => Prepared::Ready(p, facts),
            // the run's time ran out (or it stopped) during the download: nothing was kept of it
            Err(_) if cancel() => Prepared::NotRun,
            Err(e) if e.missing() => Prepared::Missing(e.to_string()),
            Err(e) => Prepared::Refused(e.to_string()),
        }
    };
    // --discard: a file goes once no case that needs it is left (two cases can list the same file, a playlist's
    // segments for one), whether that case has played, was held back or was not run; never while one still queued,
    // fetched ahead or playing needs it
    let needed: Mutex<HashMap<PathBuf, usize>> = Mutex::new(HashMap::new());
    if discard {
        for case in &cases {
            for f in api::files_of(case, &cache) {
                *lock(&needed).entry(f).or_default() += 1;
            }
        }
    }
    let release = |case: &Value| {
        if !discard {
            return;
        }
        let mut m = lock(&needed);
        for f in api::files_of(case, &cache) {
            let last = match m.get_mut(&f) {
                Some(k) if *k > 1 => {
                    *k -= 1;
                    false
                }
                _ => {
                    m.remove(&f);
                    true
                }
            };
            if last {
                let _ = std::fs::remove_file(f);
            }
        }
    };
    // A case's files fetched for a player that no longer waits (the time limit): with --discard, those no other case
    // still needs go at once, as release() would have done
    let purge = |case: &Value| {
        if !discard {
            return;
        }
        let m = lock(&needed);
        for f in api::files_of(case, &cache) {
            if !m.contains_key(&f) {
                let _ = std::fs::remove_file(f);
            }
        }
    };
    // One case: held back, not run, or played (with its retries), checked and printed. Its place in the results is
    // its place in the catalog, whichever order cases finish in.
    let process_one = |i: usize, prepared: Prepared| -> CaseResult {
        let case = &cases[i];
        let id = case["id"].as_str().unwrap_or("").to_string();
        if over(deadline) {
            stop.set(&limit_reached, 0);
        }
        let prepared = if stop.for_case(i).is_some() { Prepared::NotRun } else { prepared };
        let (path, facts) = match prepared {
            Prepared::Held(d) => {
                println!("[{:3}/{n}] {:7} {:44} {:6.1} s  held back: {} long", i + 1, "SKIPPED", id, 0.0, report::length(d));
                return report::held_back_result(&id, d);
            }
            Prepared::Ready(p, f) => (p, f),
            Prepared::Refused(why) => {
                stop.set(&why, i);
                return skipped_line(i, n, not_run(&id, &why));
            }
            Prepared::Missing(why) => {
                eprintln!("testsrc: {id} not run: {why}");
                lock(&missing_cases).push((i, id.clone()));
                return skipped_line(i, n, not_run(&id, &why));
            }
            Prepared::NotRun => return skipped_line(i, n, not_run(&id, &stop.for_case(i).or_else(|| stop.get()).unwrap_or_default())),
        };
        let r = if facts["video"].is_null() && facts["audio"].is_null() {
            CaseResult { id: id.clone(), status: "skipped", wall: 0.0, player: None, trace: Value::Null, expected: false, unsynced: false,
                         checks: vec![Line { status: Status::Info, what: "run".into(), detail: "subtitle sidecar: not played on its own".into() }] }
        } else {
            let play = || run_case(player, command.as_deref(), &id, &path, &facts, out, width, capture, deadline, fast, evidence.as_ref());
            let Some(mut r) = play() else {
                // cut by the time limit while it played: not a hang of the player's
                stop.set(&limit_reached, 0);
                let why = format!("{limit_reached} while it played");
                println!("[{:3}/{n}] {:7} {:44} {:6.1} s  not run: stopped at the time limit", i + 1, "SKIPPED", id, 0.0);
                return not_run(&id, &why);
            };
            for attempt in 1..=retries {
                if r.status == "pass" || over(deadline) {
                    break;
                }
                // a retry cut by the time limit leaves the first run's result
                let Some(again) = play() else { break };
                if again.status == "pass" {
                    // flaky, not fixed: keep what the first run saw
                    let first = r.first_failure();
                    r = again;
                    r.checks.push(Line { status: Status::Info, what: "retry".into(),
                                         detail: format!("passed on retry {attempt}; the first run failed: {first}") });
                    break;
                }
            }
            r
        };
        let mut r = r;
        r.expected = r.status != "skipped" && lock::matches(expected, &r.id);
        let mut first = r.first_failure();
        if r.expected {
            first = if r.status == "pass" { "passes, though expected to fail".into() } else { format!("(expected) {first}") };
        }
        println!("[{:3}/{n}] {:7} {:44} {:6.1} s  {}", i + 1, r.status.to_uppercase(), r.id, r.wall, testsrc_core::pyfmt::prefix(&first, 90));
        r
    };
    // `parallel` players, and fetch threads that get the facts and files of the cases ahead of them while those play:
    // a case is fetched once fewer than `prefetch` cases are waiting for a player
    let fetchers = prefetch.min(MAX_FETCHERS);
    std::thread::scope(|s| {
        for _ in 0..fetchers {
            s.spawn(|| loop {
                let j = {
                    let mut st = lock(&lanes.state);
                    while st.fetching < n && st.fetching >= st.playing + prefetch {
                        st = lanes.changed.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    if st.fetching >= n {
                        return;
                    }
                    st.fetching += 1;
                    st.fetching - 1
                };
                // whatever happens, the case gets an answer: a player waits for it
                let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(j, &cases[j])))
                    .unwrap_or_else(|_| Prepared::Refused(format!("fetching {} failed unexpectedly", cases[j]["id"].as_str().unwrap_or(""))));
                if let Prepared::Refused(why) = &found {
                    // at once: the other fetch threads stop asking, and no case after this one starts
                    stop.set(why, j);
                }
                let mut st = lock(&lanes.state);
                if st.given_up.contains(&j) {
                    drop(st);
                    purge(&cases[j]);
                } else {
                    st.ready.insert(j, found);
                    drop(st);
                }
                lanes.changed.notify_all();
            });
        }
        for _ in 0..parallel {
            s.spawn(|| loop {
                let (i, ahead) = {
                    let mut st = lock(&lanes.state);
                    if st.playing >= n {
                        return;
                    }
                    st.playing += 1;
                    let i = st.playing - 1;
                    lanes.changed.notify_all();
                    // waiting for the fetch threads, but not past the time limit
                    while fetchers > 0 && !st.ready.contains_key(&i) && !over(deadline) {
                        st = lanes.changed.wait_timeout(st, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
                    }
                    let ahead = st.ready.remove(&i);
                    if ahead.is_none() && fetchers > 0 {
                        st.given_up.insert(i);
                    }
                    (i, ahead)
                };
                let id = cases[i]["id"].as_str().unwrap_or("").to_string();
                // no prefetching: this thread gets the case's files itself (prepare() declines once the run has stopped);
                // as on the fetch threads, whatever happens the case gets an answer
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let prepared = ahead.unwrap_or_else(|| prepare(i, &cases[i]));
                    process_one(i, prepared)
                }))
                .unwrap_or_else(|_| not_run(&id, "internal error while fetching or playing it"));
                release(&cases[i]);
                lock(&slots)[i] = Some(r);
            });
        }
    });
    let stopped = stop.get();
    let mut missing = missing_cases.into_inner().unwrap_or_else(|e| e.into_inner());
    missing.sort();
    let missing: Vec<String> = missing.into_iter().map(|(_, id)| id).collect();
    let results: Vec<CaseResult> = slots.into_inner().unwrap_or_else(|e| e.into_inner()).into_iter().enumerate()
        .map(|(i, r)| r.unwrap_or_else(|| not_run(cases[i]["id"].as_str().unwrap_or(""), "internal error: no result was recorded"))).collect();
    let counts = report::counts(&results);
    let mut player_name = results.iter().find_map(|r| r.player.clone()).unwrap_or_else(|| name.into());
    if player == Player::Libvlc {
        player_name += if capture == "rgb" { " (RGB callbacks)" } else { " (YUV callbacks)" };
    }
    let mut doc = serde_json::json!({
        "runner": VERSION, "snapshot": snapshot, "player": player_name, "started": started, "finished": report::utc_now(),
        "stopped": stopped, "missing": missing, "time_limit_min": time_limit,
        // --long, and the cases a default run left out for lasting longer than api::LONG_SECS
        "long": long, "fast": fast, "unsynced": results.iter().filter(|r| r.unsynced).count(), "held_back": report::held_back(&results).iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), "setup_error": SETUP.get(),
        "engine": engine(player, &results), "player_version": player_version,
        "set": if c.cases.is_empty() { vec!["all".to_string()] } else { c.cases.clone() },
        // the choices kept in the repository (the workflow's exclude, the lock file's expected list), for the dashboard
        "exclude": c.exclude, "expected": expected,
        "commit": commit(), "branch": branch(), "repository": env_nonempty("GITHUB_REPOSITORY"),
        "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
        "counts": counts.iter().map(|(s, n)| (s.to_string(), Value::from(*n))).collect::<serde_json::Map<_, _>>(),
        "results": results.iter().map(CaseResult::to_json).collect::<Vec<_>>(),
    });
    if let Some(sp) = &split {
        // what `testsrc merge` needs to put the shards back together: which shard, how many cases the run selected in
        // all, and where each of this shard's results stood among them
        doc["shard"] = sp.shard.to_string().into();
        doc["selected"] = sp.selected.into();
        doc["positions"] = sp.positions.clone().into();
    }
    conclude(out, junit, &doc, &results, &player_name, &snapshot, SETUP.get().map(String::as_str), "")
}

/// The summary line for cases the API had no file for (the ids are listed up to 20)
fn missing_line(ids: &[&str]) -> String {
    let n = ids.len();
    let shown = ids.iter().take(20).copied().collect::<Vec<_>>().join(", ");
    let more = if n > 20 { format!(" and {} more (all in results.json)", n - 20) } else { String::new() };
    format!("{n} {} the API had no file for {}: {shown}{more}", if n == 1 { "case wasn't run:" } else { "cases weren't run:" }, if n == 1 { "it" } else { "them" })
}

/// The end of a run, and of a merge: results.json, the JUnit report and the job summary written, what was tested and what
/// broke said on the console, and the exit code: 2 when the run stopped early or the API had no file for a case, 1 when a case failed that wasn't expected to,
/// else 0. `note` is a line for the summary after the counts.
#[allow(clippy::too_many_arguments)]
fn conclude(out: &Path, junit: Option<PathBuf>, doc: &Value, results: &[CaseResult], player_name: &str, snapshot: &str,
            setup: Option<&str>, note: &str) -> ! {
    let counts = report::counts(results);
    let stopped = doc["stopped"].as_str().map(String::from);
    let missing: Vec<&str> = doc["missing"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    std::fs::write(out.join("results.json"), serde_json::to_string_pretty(doc).unwrap()).unwrap_or_else(|e| die(&e.to_string()));
    if let Some(j) = junit {
        std::fs::write(&j, report::junit(results, &format!("testsrc {player_name}"))).unwrap_or_else(|e| die(&e.to_string()));
    }
    if let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(summary) {
            let mut md = report::github_summary(results, player_name, snapshot, &tested_line(doc));
            if doc["fast"] == true {
                let n = results.iter().filter(|r| r.unsynced).count();
                // a merge of fast and real-time shards: say how many were fast
                let shards = doc["fast_shards"].as_str().map(|s| format!(" in {s} shards")).unwrap_or_default();
                md += &format!("\n**Fast mode{shards}:** {n} cases with no timing check played faster than real time; the others, and every case of a player that can't, in real time.\n");
            }
            md += note;
            if let Some(m) = setup {
                md += &format!("\n**The player didn't start:** {}\n", m.replace('|', "\\|"));
            }
            if !missing.is_empty() {
                md += &format!("\n**Not run:** {}\n", missing_line(&missing).replace('|', "\\|"));
            }
            if let Some(why) = &stopped {
                let left = results.iter().filter(|r| r.checks.first().is_some_and(|l| l.detail.starts_with("not run: "))).count();
                md += &format!("\n**Stopped early:** {}. {left} cases weren't run.\n", why.replace('|', "\\|"));
            }
            let _ = f.write_all(md.as_bytes());
        }
    }
    let line: Vec<String> = counts.iter().filter(|(_, n)| *n > 0).map(|(s, n)| format!("{n} {s}")).collect();
    println!("\n{player_name}, snapshot {snapshot}: {}", line.join(", "));
    println!("{}", tested_line(doc));
    let held = report::held_back(results);
    if !held.is_empty() {
        println!("{}: {}. {}", report::held_back_line(held.len()), held.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", "),
                 report::HOW_TO_INCLUDE);
    }
    if let Some(m) = setup {
        eprintln!("testsrc: the player didn't start: {m}");
    }
    if !missing.is_empty() {
        println!("{}", missing_line(&missing));
    }
    if let Some(why) = &stopped {
        eprintln!("testsrc: stopped early: {why}");
        std::process::exit(2);
    }
    if !missing.is_empty() {
        // not a pass: a snapshot short of files (or an API that lost a route) must not turn a CI job green
        eprintln!("testsrc: {}", missing_line(&missing));
        std::process::exit(2);
    }
    let now_passing = report::now_passing(results);
    if !now_passing.is_empty() {
        eprintln!("testsrc: {} on the lock file's expected list now pass{}: {}", now_passing.len(), if now_passing.len() == 1 { "es" } else { "" },
                  now_passing.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", "));
    }
    std::process::exit(if report::broke(results).next().is_some() { 1 } else { 0 });
}

/// The expectation the checker judges a run against: the fact sheet's `expect`, adjusted where the file leaves a
/// player nothing but an estimate, or two reasonable answers:
/// - a file declaring no duration of its own (`container.duration_s` null: no Duration element and no index, like a
///   Matroska file written live, and ffprobe did open it: `container.format` is a string), a raw ADTS stream
///   (`container.format` `aac`: no header at all) or a VBR MP3 written without a Xing header
///   (`recipe.container.xing` false) has only a duration estimated from the bitrate, so its reported duration isn't
///   judged. What it showed (every frame, the beeps) still is.
/// - an MP4 or MOV whose timestamps start late (`recipe.container.ts_offset` above 0): the file's duration is the
///   span from its first timestamp (what FFmpeg reports and the sheet expects), but a player may report where the
///   timeline ends, start + span (libvlc, GStreamer). Both are accepted (`duration_also_s`).
/// Other durations stay judged as the sheet says.
fn expectation(facts: &Value) -> Value {
    let mut ex = facts["expect"].clone();
    let container = &facts["container"];
    // `format` null means ffprobe couldn't open the file: the null says nothing about what the file declares.
    let declares_none = container["format"].is_string() && container["duration_s"].is_null();
    let estimate_only = container["format"] == "aac" || facts["recipe"]["container"]["xing"] == false;
    if (declares_none || estimate_only) && ex.is_object() {
        ex["duration_not_judged"] = Value::Bool(true);
    }
    let start = facts["recipe"]["container"]["ts_offset"].as_f64().filter(|s| *s > 0.0);
    if let (Some(start), Some(span), true) = (start, ex["duration_s"].as_f64(), container["format"].as_str().is_some_and(|f| f.starts_with("mov,mp4"))) {
        ex["duration_also_s"] = serde_json::json!(span + start);
    }
    ex
}

/// Whether this case plays off the clock: `--fast`, a player that can (GStreamer and mpv; ffmpeg has no clock, and
/// libvlc 3.0 can't be taken off its clock without losing frames: at 16x or 32x it skips them, and stepping frame by
/// frame is slower than real time), and a case with no timing check.
fn unsynced_case(fast: bool, player: Player, ex: &Value) -> bool {
    fast && matches!(player, Player::Gstreamer | Player::Mpv) && !testsrc_core::needs_clock(ex)
}

/// One case in its own process, and with `--evidence` its bundle once it has its verdict (a case that passes has
/// none). None when the time limit came while it played.
#[allow(clippy::too_many_arguments)]
fn run_case(player: Player, command: Option<&str>, id: &str, path: &Path, facts: &Value, outdir: &Path, width: u32, capture: &str,
            deadline: Option<Instant>, fast: bool, evidence: Option<&evidence::Ctx>) -> Option<CaseResult> {
    let r = play_case(player, command, id, path, facts, outdir, width, capture, deadline, fast, evidence.is_some())?;
    if let Some(ctx) = evidence {
        let events_path = events_file(outdir, id);
        if r.status == "pass" {
            evidence::remove(ctx, id);
        } else {
            let events: Vec<Value> = std::fs::read_to_string(&events_path).unwrap_or_default().lines()
                .filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).ok()).collect();
            let engine = r.player.as_deref().filter(|p| *p != player.name());
            let ex = expectation(facts);
            let case = evidence::Case { id, status: r.status, wall: r.wall, player: player.name(), engine, path, facts, ex: &ex, checks: &r.checks,
                                        events: &events, trace: &r.trace, events_path: &events_path, width, capture, command };
            if let Err(e) = evidence::write(ctx, &case) {
                eprintln!("testsrc: evidence for {id}: {e}");
            }
        }
        evidence::clean(&events_path);
    }
    Some(r)
}

fn events_file(outdir: &Path, id: &str) -> PathBuf {
    outdir.join("events").join(format!("{id}.ndjson"))
}

/// The `_play` process of one case, before the evidence options: this program again, told how to play it.
#[allow(clippy::too_many_arguments)]
fn player_process(player: Player, command: Option<&str>, path: &Path, events_path: &Path, facts: &Value, ex: &Value, width: u32,
                  capture: &str, play_s: f64, unsynced: bool) -> Command {
    let colour = &ex["colour"];
    let exe = std::env::current_exe().unwrap_or_else(|e| die(&e.to_string()));
    let mut cmd = Command::new(exe);
    cmd.env_remove("TESTSRC_TOKEN"); // the player is the code under test: it gets the file, not the token
    cmd.arg("_play").arg(player.name())
        .arg(path).arg(events_path)
        .args(["--timeout", &play_s.to_string(), "--width", &width.to_string(), "--capture", capture])
        .args(["--matrix", colour["matrix"].as_str().unwrap_or("bt709"), "--range", colour["range"].as_str().unwrap_or("limited")]);
    if let (Some(w), Some(h)) = (facts["video"]["width"].as_u64(), facts["video"]["height"].as_u64()) {
        cmd.args(["--size", &format!("{w}x{h}")]);
    }
    if let Some(c) = command {
        cmd.args(["--command", c]);
    }
    if unsynced {
        cmd.arg("--unsynced");
    }
    cmd
}

/// One case in its own process. None when the time limit (`deadline`) came while it played: the process is killed
/// and the case counts as not run.
#[allow(clippy::too_many_arguments)]
fn play_case(player: Player, command: Option<&str>, id: &str, path: &Path, facts: &Value, outdir: &Path, width: u32, capture: &str,
             deadline: Option<Instant>, fast: bool, evidence: bool) -> Option<CaseResult> {
    let judged = expectation(facts);
    let ex = &judged;
    let events_path = events_file(outdir, id);
    std::fs::create_dir_all(events_path.parent().unwrap()).unwrap_or_else(|e| die(&e.to_string()));
    let _ = std::fs::remove_file(&events_path);
    let play_s = ex["duration_s"].as_f64().unwrap_or(10.0) * 2.0 + 20.0; // real time, with room for start-up
    let unsynced = unsynced_case(fast, player, ex);
    let mut cmd = player_process(player, command, path, &events_path, facts, ex, width, capture, play_s, unsynced);
    if evidence {
        cmd.arg("--evidence");
        if player == Player::Gstreamer {
            // GStreamer's log, at the level that shows what it complains about, goes to a file (not the pipe the runner reads
            // only when the player fails: a full pipe would stop it)
            cmd.env("GST_DEBUG", "3").env("GST_DEBUG_NO_COLOR", "1").env("GST_DEBUG_FILE", evidence::sidecar(&events_path, "gstlog"));
        }
        // an earlier attempt's files
        evidence::clean(&events_path);
        for ext in ["vlclog", "gstlog", "mpvlog"] {
            let _ = std::fs::remove_file(evidence::sidecar(&events_path, ext));
        }
    }
    let t0 = Instant::now();
    let mut child = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap_or_else(|e| die(&e.to_string()));
    let rc = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if deadline.is_some_and(|d| Instant::now() >= d) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) if t0.elapsed().as_secs_f64() > play_s + 60.0 => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break None,
        }
    };
    let wall = (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    // what the player process wrote to stderr. It has ended or been killed, but a process it started may still hold
    // the pipe: wait 2 s for the end of it at most
    let stderr_tail = |child: &mut std::process::Child| {
        let Some(mut e) = child.stderr.take() else { return vec![] };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut err = Vec::new();
            let _ = std::io::Read::read_to_end(&mut e, &mut err);
            let _ = tx.send(err);
        });
        let err = String::from_utf8_lossy(&rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default()).into_owned();
        report::tail(err.lines().map(String::from).collect::<Vec<_>>().into_iter())
    };
    let fail = |status, detail: String, log: Vec<String>| CaseResult {
        id: id.into(), status, wall, player: None, checks: vec![Line { status: Status::Fail, what: "run".into(), detail }],
        trace: serde_json::json!({"log": log}), expected: false, unsynced,
    };
    let Some(st) = rc else {
        let log = stderr_tail(&mut child);
        return Some(fail("hang", "player stopped responding".into(), log));
    };
    if !st.success() || !events_path.exists() {
        let log = stderr_tail(&mut child);
        let last = log.last().cloned().unwrap_or_default();
        let how = st.code().map(|c| c.to_string()).unwrap_or_else(|| "a signal".into());
        return Some(fail("crash", format!("player process ended with {how}: {}", testsrc_core::pyfmt::prefix(&last, 200)), log));
    }
    let events: Vec<Value> = std::fs::read_to_string(&events_path).unwrap_or_default().lines()
        .filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).ok()).collect();
    if let Some(m) = events.iter().find(|e| e["t"] == "log" && e["setup"] == true).and_then(|e| e["msg"].as_str()) {
        if SETUP.set(m.to_string()).is_ok() {
            eprintln!("testsrc: {m}");
        }
    }
    let checks = case_checks(&events, ex, player, unsynced);
    let status = if checks.iter().any(|l| l.status == Status::Fail) { "fail" } else { "pass" };
    let player_name = events.iter().find(|e| e["t"] == "meta").and_then(|m| m["player"].as_str()).map(String::from);
    let trace = if status == "pass" { Value::Null } else { report::trace(&events) };
    Some(CaseResult { id: id.into(), status, wall, player: player_name, checks, trace, expected: false, unsynced })
}

/// A played case's checks: the core's, the audio warning, and for level 0 (cmd) only what the process shows.
fn case_checks(events: &[Value], ex: &Value, player: Player, unsynced: bool) -> Vec<Line> {
    let mut checks = check(events, ex);
    checks.extend(audio_not_recorded(events, ex, unsynced));
    if player == Player::Cmd {
        // level 0 sees only the process: what it ran, not what it showed
        checks.retain(|l| l.what == "run" || l.what == "log");
    }
    checks
}

/// mpv couldn't start its JACK server (under --parallel: /dev/shm too small for N of them), so the case played with no
/// audio recorded and its beep checks didn't run. A pass that says so, as a warning, not a silent one. Not for a case
/// played unsynced (--fast), which is never judged on its beeps.
fn audio_not_recorded(events: &[Value], ex: &Value, unsynced: bool) -> Option<Line> {
    if unsynced || ex["beep_every_frames"].is_null() {
        return None;
    }
    events.iter().filter(|e| e["t"] == "log").filter_map(|e| e["msg"].as_str())
        .find(|m| m.starts_with("audio not recorded:"))
        .map(|m| Line { status: Status::Warn, what: "audio".into(), detail: format!("the audio checks did not run: {m}") })
}

#[cfg(test)]
mod audio_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_case_that_lost_its_audio_recorder_warns() {
        let log = json!({"t": "log", "level": "info", "msg": "audio not recorded: jackd didn't start (each mpv ...)"});
        let ex = json!({"beep_every_frames": 30});
        let w = audio_not_recorded(&[json!({"t": "meta"}), log.clone()], &ex, false).expect("a warning");
        assert_eq!((w.status, w.what.as_str()), (Status::Warn, "audio"));
        assert!(w.detail.starts_with("the audio checks did not run: audio not recorded: jackd"));
        assert!(audio_not_recorded(&[log.clone()], &ex, true).is_none(), "--fast: no beep checks to lose");
        assert!(audio_not_recorded(&[log], &json!({"frames": 180}), false).is_none(), "a case with no beeps");
        assert!(audio_not_recorded(&[json!({"t": "log", "msg": "other"})], &ex, false).is_none());
    }

    #[test]
    fn a_played_case_carries_the_audio_warning() {
        let events = [json!({"t": "meta", "player": "mpv"}), json!({"t": "log", "level": "info", "msg": "audio not recorded: jackd didn't start"})];
        let ex = json!({"beep_every_frames": 30});
        let checks = case_checks(&events, &ex, Player::Mpv, false);
        let lost = |l: &Line| l.status == Status::Warn && l.detail.starts_with("the audio checks did not run");
        assert!(checks.iter().any(lost), "{checks:?}");
        assert!(!case_checks(&events, &ex, Player::Mpv, true).iter().any(lost), "--fast: none");
    }
}

#[cfg(test)]
mod expectation_tests {
    use super::{expectation, player_process, unsynced_case, Cli, Cmd, Player};
    use clap::Parser;
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn unsynced_reaches_the_player_process() {
        for unsynced in [true, false] {
            let ex = json!({"colour": {}});
            let cmd = player_process(Player::Mpv, None, Path::new("a.mp4"), Path::new("a.ndjson"), &json!({}), &ex, 640, "yuv", 30.0, unsynced);
            let args = std::iter::once("testsrc".as_ref()).chain(cmd.get_args());
            let Ok(Cli { cmd: Cmd::Play { unsynced: got, .. } }) = Cli::try_parse_from(args) else { panic!("not a _play command") };
            assert_eq!(got, unsynced);
        }
    }

    #[test]
    fn only_untimed_cases_play_unsynced_and_only_with_fast() {
        let damaged = json!({"frames": 180, "first_code": 0, "fps": 30.0, "damaged": true});
        let clean = json!({"frames": 180, "first_code": 0, "fps": 30.0});
        assert!(unsynced_case(true, Player::Mpv, &damaged));
        assert!(unsynced_case(true, Player::Gstreamer, &damaged));
        assert!(!unsynced_case(false, Player::Mpv, &damaged), "off by default");
        assert!(!unsynced_case(true, Player::Mpv, &clean), "judged on timestamps: real time");
        assert!(!unsynced_case(true, Player::Libvlc, &damaged));
        assert!(!unsynced_case(true, Player::Cmd, &damaged));
    }

    #[test]
    fn a_file_without_a_declared_duration_isnt_judged_on_it() {
        let f = json!({"container": {"format": "matroska,webm", "duration_s": null}, "expect": {"duration_s": 6, "frames": 180}});
        let ex = expectation(&f);
        assert_eq!(ex["duration_not_judged"], json!(true));
        assert_eq!(ex["frames"], json!(180), "everything else stays");
    }

    #[test]
    fn a_file_ffprobe_couldnt_open_keeps_its_duration_check() {
        let f = json!({"container": {"format": null, "duration_s": null}, "expect": {"duration_s": 6}});
        assert!(expectation(&f).get("duration_not_judged").is_none());
    }

    #[test]
    fn raw_adts_and_vbr_mp3_without_xing_have_only_an_estimate() {
        let aac = json!({"container": {"format": "aac", "duration_s": 6.08}, "expect": {"duration_s": 6, "duration_tol_s": 0.15}});
        assert_eq!(expectation(&aac)["duration_not_judged"], json!(true));
        let mp3 = json!({"container": {"format": "mp3", "duration_s": 5.47}, "recipe": {"container": {"xing": false}}, "expect": {"duration_s": 6}});
        assert_eq!(expectation(&mp3)["duration_not_judged"], json!(true));
        let with_xing = json!({"container": {"format": "mp3", "duration_s": 6.0}, "recipe": {"container": {}}, "expect": {"duration_s": 6}});
        assert!(expectation(&with_xing).get("duration_not_judged").is_none());
        let mp4 = json!({"container": {"format": "mov,mp4,m4a,3gp,3g2,mj2", "duration_s": 6.0}, "expect": {"duration_s": 6}});
        assert!(expectation(&mp4).get("duration_not_judged").is_none());
    }

    #[test]
    fn a_late_start_in_mp4_accepts_start_plus_span_too() {
        let f = json!({"container": {"format": "mov,mp4,m4a,3gp,3g2,mj2", "duration_s": 6.021333}, "recipe": {"container": {"ts_offset": 3600}},
                       "expect": {"duration_s": 6.021, "duration_tol_s": 0.15}});
        let ex = expectation(&f);
        assert!((ex["duration_also_s"].as_f64().unwrap() - 3606.021).abs() < 1e-9);
        assert_eq!(ex["duration_s"], json!(6.021), "the span stays the expectation");
        assert!(ex.get("duration_not_judged").is_none());
        // Matroska declares start + span already: nothing to add; neither without a late start
        let mkv = json!({"container": {"format": "matroska,webm", "duration_s": 3606.021}, "recipe": {"container": {"ts_offset": 3600}}, "expect": {"duration_s": 3606.021}});
        assert!(expectation(&mkv).get("duration_also_s").is_none());
        let plain = json!({"container": {"format": "mov,mp4,m4a,3gp,3g2,mj2", "duration_s": 6.0}, "recipe": {"container": {"ts_offset": 0}}, "expect": {"duration_s": 6}});
        assert!(expectation(&plain).get("duration_also_s").is_none());
    }

    #[test]
    fn a_late_start_still_fails_a_wrong_duration() {
        let f = json!({"container": {"format": "mov,mp4,m4a,3gp,3g2,mj2", "duration_s": 6.021}, "recipe": {"container": {"ts_offset": 4}},
                       "expect": {"duration_s": 6.021, "duration_tol_s": 0.15}});
        let ex = expectation(&f);
        let verdict = |d: f64| testsrc_core::check(&[json!({"t": "meta", "player": "p", "duration": d})], &ex).iter()
            .find(|l| l.what == "duration").map(|l| l.status == testsrc_core::Status::Pass);
        assert_eq!(verdict(6.0), Some(true), "the span");
        assert_eq!(verdict(10.0), Some(true), "start + span");
        assert_eq!(verdict(8.0), Some(false), "neither");
        assert_eq!(verdict(6.5), Some(false), "a normal mismatch still fails");
    }

    #[test]
    fn a_declared_duration_is_judged_as_before() {
        let f = json!({"container": {"duration_s": 6.0}, "expect": {"duration_s": 6}});
        assert!(expectation(&f).get("duration_not_judged").is_none());
        // a fact sheet without a container block (older snapshots) is left as it is
        let old = json!({"expect": {"duration_s": 6}});
        assert_eq!(expectation(&old), old["expect"]);
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;
    use serde_json::json;

    fn played(player: Option<&str>) -> CaseResult {
        CaseResult { id: "a".into(), status: "pass", wall: 1.0, player: player.map(String::from), checks: vec![], trace: Value::Null, expected: false, unsynced: false }
    }

    #[test]
    fn the_engine_is_the_first_version_an_adapter_read() {
        let r = [played(None), played(Some("libvlc")), played(Some("libvlc 3.0.21")), played(Some("libvlc 3.0.20"))];
        assert_eq!(engine(Player::Libvlc, &r).as_deref(), Some("libvlc 3.0.21"));
        assert_eq!(engine(Player::Libvlc, &r[..2]), None, "the bare name: the library didn't load");
        assert_eq!(engine(Player::Cmd, &[played(Some("cmd: ./p"))]), None);
    }

    #[test]
    fn minutes_as_written() {
        assert_eq!(minutes(25.0), "25");
        assert_eq!(minutes(1.5), "1.5");
        assert_eq!(minutes(0.03), "0.03");
    }

    #[test]
    fn the_tested_line_names_what_it_has() {
        let full = json!({"commit": "0123456789abcdef", "branch": "main", "engine": "ffmpeg 7.1.5", "player_version": "2.0",
                          "runner": "0.2.2", "os": "linux", "arch": "x86_64"});
        assert_eq!(tested_line(&full), "Tested: commit 0123456789ab (main), ffmpeg 7.1.5, player version 2.0, runner 0.2.2 on linux x86_64");
        let bare = json!({"commit": "abc", "branch": null, "engine": null, "player_version": null, "runner": "0.2.2", "os": "windows", "arch": "x86_64"});
        assert_eq!(tested_line(&bare), "Tested: commit abc, runner 0.2.2 on windows x86_64");
    }
}

#[cfg(test)]
mod starter_tests {
    use super::{starter, STARTER};
    use serde_json::json;

    #[test]
    fn the_served_set_adds_what_the_engine_got_wrong() {
        let cat = json!({"sets": {"starter": {
            "general": ["codec/h264-aac.mp4", "fps/60.mp4"],
            "engines": {"libvlc": ["edge/a.mp4", "fps/60.mp4"], "ffmpeg": []},
            "from": {"libvlc": {"player": "libvlc 3.0.24 Vetinari", "date": "2026-11-03"}},
        }}});
        let (list, note) = starter(&cat, Some("libvlc"));
        assert_eq!(list, ["codec/h264-aac.mp4", "fps/60.mp4", "edge/a.mp4"], "once each");
        assert_eq!(note, "starter: 2 general cases and 2 that libvlc 3.0.24 Vetinari got wrong in testsrc's own matrix run of 2026-11-03");
        for engine in [Some("ffmpeg"), Some("cmd"), None] {
            let (list, note) = starter(&cat, engine);
            assert_eq!(list, ["codec/h264-aac.mp4", "fps/60.mp4"], "{engine:?}");
            assert_eq!(note, "starter: 2 general cases");
        }
        // an engine listed without a "from": its name
        let cat = json!({"sets": {"starter": {"general": [], "engines": {"mpv": ["edge/b.mkv"]}}}});
        assert_eq!(starter(&cat, Some("mpv")).1, "starter: 0 general cases and 1 that mpv got wrong in testsrc's own matrix run");
        // pooled counts (phase 8e): in engines too, said apart
        let cat = json!({"sets": {"starter": {"general": ["codec/a.mp4"], "engines": {"ffmpeg": ["edge/a.mp4", "edge/b.mkv"]},
            "pooled": {"ffmpeg": {"cases": ["edge/b.mkv", "edge/gone.mp4"]}}}}});
        let (list, note) = starter(&cat, Some("ffmpeg"));
        assert_eq!(list, ["codec/a.mp4", "edge/a.mp4", "edge/b.mkv"]);
        assert_eq!(note, "starter: 1 general cases and 1 that ffmpeg got wrong in testsrc's own matrix run and 1 that customers' runs of ffmpeg often fail");
        let cat = json!({"sets": {"starter": {"general": [], "engines": {"mpv": ["edge/b.mkv"]}, "pooled": {"mpv": {"cases": ["edge/b.mkv"]}}}}});
        assert_eq!(starter(&cat, Some("mpv")).1, "starter: 0 general cases and 1 that customers' runs of mpv often fail");
    }

    #[test]
    fn an_api_without_sets_gives_the_built_in_list() {
        let (list, note) = starter(&json!({"cases": []}), Some("libvlc"));
        assert_eq!(list.len(), STARTER.len());
        assert_eq!(note, format!("starter: {} general cases", STARTER.len()));
    }
}

#[cfg(test)]
mod parallel_tests {
    use super::*;

    #[test]
    fn the_summary_line_for_cases_without_a_file_names_them_and_is_cut_at_twenty() {
        assert_eq!(missing_line(&["a/x.mp4"]), "1 case wasn't run: the API had no file for it: a/x.mp4");
        assert_eq!(missing_line(&["a", "b"]), "2 cases weren't run: the API had no file for them: a, b");
        let ids: Vec<String> = (0..23).map(|i| format!("c{i}")).collect();
        let l = missing_line(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(l.starts_with("23 cases weren't run:") && l.contains("c19") && !l.contains("c20") && l.ends_with("and 3 more (all in results.json)"), "{l}");
    }

    #[test]
    fn a_run_stops_for_the_first_reason_only() {
        let stop = Stop::default();
        assert_eq!(stop.get(), None);
        stop.set("429 from /cases/a/facts: Daily quota used up.", 3);
        stop.set("a later one", 5);
        assert_eq!(stop.get().as_deref(), Some("429 from /cases/a/facts: Daily quota used up."));
        // the cases before it still play; it and the ones after don't
        assert_eq!((stop.for_case(2), stop.for_case(3).is_some(), stop.for_case(9).is_some()), (None, true, true));
        // the earliest case's reason wins, then
        stop.set("the time limit of 5 minutes was reached", 0);
        assert_eq!(stop.for_case(0).as_deref(), Some("the time limit of 5 minutes was reached"));
    }

    #[test]
    fn parallel_defaults_to_one_and_prefetch_to_three() {
        let Cmd::Run { parallel, prefetch, .. } = Cli::try_parse_from(["testsrc", "run"]).ok().unwrap().cmd else { panic!("not run") };
        assert_eq!((parallel, prefetch), (1, DEFAULT_PREFETCH));
        let Cmd::Run { parallel, prefetch, .. } = Cli::try_parse_from(["testsrc", "run", "--parallel", "4", "--prefetch", "0"]).ok().unwrap().cmd else { panic!("not run") };
        assert_eq!((parallel, prefetch), (4, 0));
        for bad in [["--parallel", "0"], ["--parallel", "65"], ["--prefetch", "33"]] {
            assert!(Cli::try_parse_from(["testsrc", "run", bad[0], bad[1]]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn evidence_is_a_flag_that_takes_no_value_and_off_by_default() {
        let get = |args: &[&str]| {
            let mut v = vec!["testsrc", "run"];
            v.extend(args);
            let Cmd::Run { evidence, common, .. } = Cli::try_parse_from(v).ok().unwrap().cmd else { panic!("not run") };
            (evidence, common.cases)
        };
        assert_eq!(get(&[]), (false, vec![]));
        assert_eq!(get(&["--evidence", "codec/a.mp4"]), (true, vec!["codec/a.mp4".to_string()]));
    }

    #[test]
    fn a_skipped_case_keeps_its_result() {
        let r = CaseResult { id: "a".into(), status: "skipped", wall: 0.0, player: None, trace: Value::Null, expected: false, unsynced: false, checks: vec![] };
        assert_eq!(skipped_line(0, 1, r).id, "a");
    }
}
