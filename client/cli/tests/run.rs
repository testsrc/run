//! `testsrc run` end to end against a fake API on localhost (plain std, no extra crates), with the cmd player.
//! Covers what a run does when the API stops it mid-way, that the player never sees the token, and --discard.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

const TOKEN: &str = "tsk_TESTTESTTESTTESTTESTTESTTESTTESTTESTTESTTEST";

/// How the fake API fails: request number `at` (1-based, counting every request), or every request from it on when
/// `repeat`, gets `status` with the JSON error `code` and `msg` (and `retry-after: 1` on a 429); status 0 closes the
/// connection without an answer, like a network blip; status 1 sends the headers with the full content-length and
/// half the body, then closes (a connection lost mid-download); status 2 sends the body with its bytes changed.
#[derive(Clone, Copy)]
struct Fail {
    at: usize,
    status: u16,
    code: &'static str,
    msg: &'static str,
    repeat: bool,
}

const fn fail(at: usize, status: u16, code: &'static str, msg: &'static str) -> Option<Fail> {
    Some(Fail { at, status, code, msg, repeat: false })
}

/// The catalog, facts and files of `cases` (ids like "codec/a.mp4"), failing as `fail_at` says. Returns the base URL
/// and the request log.
fn api(cases: &[&str], fail_at: Option<Fail>) -> (String, Arc<Mutex<Vec<String>>>) {
    api_with(cases, fail_at, serde_json::Value::Null)
}

/// The same API with the catalog's sets (null: an API that doesn't send them)
fn api_with(cases: &[&str], fail_at: Option<Fail>, sets: serde_json::Value) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let mut routes: HashMap<String, Vec<u8>> = HashMap::new();
    let mut entries = vec![];
    for id in cases {
        let name = id.rsplit('/').next().unwrap();
        let body = format!("media of {id}").into_bytes();
        let sha = Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let mut names = vec![name];
        let mut shas = serde_json::json!({ name: sha });
        if id.contains("shared") {
            // a file the cases of the folder have in common (a playlist's segments)
            let (dir, seg) = (id.rsplit_once('/').unwrap().0, b"one segment, listed by every case".to_vec());
            routes.insert(format!("/v1/files/{dir}/seg.ts"), seg.clone());
            shas["seg.ts"] = Sha256::digest(&seg).iter().map(|b| format!("{b:02x}")).collect::<String>().into();
            names.push("seg.ts");
        }
        let mut facts = serde_json::json!({
            "id": id, "files": names, "sha256": shas, "video": {"codec": "h264", "width": 64, "height": 36},
            // an id with "long" in it lasts 5 minutes: the cases a default run holds back
            "expect": {"duration_s": if id.contains("long") { 300.0 } else if id.contains("late") { 3601.0 } else { 1.0 }},
            // the content's length; "late" is 1 s of content that starts at 1 h, so its last timestamp says 3601 s
            "recipe": {"duration_s": if id.contains("long") { 300 } else { 1 }},
            "container": {"duration_s": if id.contains("late") { 3601.0 } else { 1.0 }},
        });
        // "untimed": no timing check, so --fast may play it off the clock
        if id.contains("untimed") {
            facts["expect"]["outcome"] = "may-refuse".into();
        }
        // "gone": the catalog lists it, but its file (or with "nofacts", its fact sheet) answers 404
        if !id.contains("nofacts") {
            routes.insert(format!("/v1/cases/{id}/facts"), facts.to_string().into_bytes());
        }
        if !id.contains("gone") {
            routes.insert(format!("/v1/files/{id}"), body);
        }
        entries.push(serde_json::json!({"id": id, "layer": 1, "outcome": "must play", "size_bytes": 10, "files": names}));
    }
    // a try token (POST /v1/try, try_token.rs): the test token, for a day
    routes.insert("/v1/try".into(), serde_json::json!({"token": TOKEN, "plan": "try", "expires_in_s": 86400}).to_string().into_bytes());
    routes.insert("/v1/catalog".into(), serde_json::json!({"snapshot": "2026-11-06", "cases": entries, "sets": sets}).to_string().into_bytes());
    let log = Arc::new(Mutex::new(vec![]));
    let seen = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut auth = String::new();
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap() == 0 || h == "\r\n" {
                    break;
                }
                if h.to_ascii_lowercase().starts_with("authorization:") {
                    auth = h[14..].trim().to_string();
                }
            }
            let target = line.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap().to_string();
            // as a proxy (HTTP_PROXY): the request line has the whole URL, which the log keeps
            let path = match target.strip_prefix("http://") {
                Some(r) => r.find('/').map_or("/".to_string(), |i| r[i..].to_string()),
                None => target.clone(),
            };
            let n = {
                let mut l = seen.lock().unwrap();
                l.push(target);
                l.len()
            };
            let failing = fail_at.filter(|f| f.at == n || (f.repeat && n > f.at));
            if failing.is_some_and(|f| f.status == 0) {
                continue; // dropped without an answer
            }
            if let (Some(f), Some(b)) = (failing, routes.get(&path)) {
                if f.status == 1 || f.status == 2 {
                    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", b.len());
                    let _ = stream.write_all(head.as_bytes());
                    if f.status == 1 {
                        let _ = stream.write_all(&b[..b.len() / 2]); // then the connection drops
                    } else {
                        let _ = stream.write_all(&b.iter().map(|x| x ^ 1).collect::<Vec<u8>>());
                    }
                    continue;
                }
            }
            let retry = if failing.is_some_and(|f| f.status == 429) { "retry-after: 1\r\n" } else { "" };
            let (status, body) = match (failing, routes.get(&path)) {
                (Some(f), _) => (f.status, format!(r#"{{"error": "{}", "code": "{}"}}"#, f.msg, f.code).into_bytes()),
                // as the API: a token it doesn't know is refused, on the catalog too
                (_, Some(_)) if !auth.is_empty() && auth != format!("Bearer {TOKEN}") => (401, br#"{"error": "This token is unknown or has been revoked.", "code": "bad_token"}"#.to_vec()),
                (_, Some(b)) if path == "/v1/catalog" || path == "/v1/try" || auth == format!("Bearer {TOKEN}") => (200, b.clone()),
                (_, Some(_)) => (401, br#"{"error": "no token"}"#.to_vec()),
                (_, None) => (404, br#"{"error": "No such thing."}"#.to_vec()),
            };
            let head = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\n{retry}connection: close\r\n\r\n", body.len());
            // a file of a "slow" case arrives a byte every 400 ms, from its own thread (the others are not held up)
            if status == 200 && path.starts_with("/v1/files/") && path.contains("slow") {
                std::thread::spawn(move || {
                    let _ = stream.write_all(head.as_bytes());
                    for b in body {
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        if stream.write_all(&[b]).is_err() {
                            return;
                        }
                    }
                });
                continue;
            }
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    (base, log)
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("testsrc-run-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A run with the tests' usual settings: fetch each case just before it plays (`--prefetch 0`, as before the runner
/// fetched ahead), which keeps the order of requests the older tests count on
fn run(base: &str, dir: &Path, command: &str, extra: &[&str]) -> Output {
    run_with(base, dir, command, &["--prefetch", "0"], extra)
}

/// A run as it is by default: the next cases fetched while one plays
fn run_ahead(base: &str, dir: &Path, command: &str, extra: &[&str]) -> Output {
    run_with(base, dir, command, &[], extra)
}

fn run_with(base: &str, dir: &Path, command: &str, defaults: &[&str], extra: &[&str]) -> Output {
    run_env(base, dir, command, defaults, extra, &[])
}

fn run_env(base: &str, dir: &Path, command: &str, defaults: &[&str], extra: &[&str], envs: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_testsrc"))
        .envs(envs.iter().copied())
        .args(["run", "--player", "cmd", "--command", command, "--out"])
        .arg(dir.join("out"))
        .arg("--junit").arg(dir.join("report.xml"))
        .args(defaults)
        .args(extra)
        .env("TESTSRC_API", base).env("TESTSRC_TOKEN", TOKEN).env("TESTSRC_CACHE", dir.join("cache"))
        .env("GITHUB_STEP_SUMMARY", dir.join("summary.md"))
        .env_remove("TESTSRC_SNAPSHOT")
        .output().unwrap()
}

/// Temporary download files left in the cache
fn part_files(dir: &Path) -> Vec<String> {
    let mut found = vec![];
    let mut todo = vec![dir.join("cache")];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                todo.push(p);
            } else if p.to_string_lossy().ends_with(".part") {
                found.push(p.display().to_string());
            }
        }
    }
    found
}

fn results(dir: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(dir.join("out").join("results.json")).expect("results.json written")).unwrap()
}

const CASES: [&str; 3] = ["codec/a.mp4", "codec/b.mp4", "codec/c.mp4"];

/// A libmpv whose every function returns -1, so mpv_initialize fails and nothing has to be installed.
fn stub_libmpv(dir: &Path) -> PathBuf {
    let c: String = ["create", "initialize", "set_option_string", "set_property_string", "command", "wait_event", "get_property",
                     "get_property_string", "request_log_messages", "error_string", "free", "terminate_destroy",
                     "render_context_create", "render_context_set_update_callback", "render_context_update",
                     "render_context_render", "render_context_report_swap", "render_context_free"]
        .iter().map(|f| format!("int mpv_{f}(void) {{ return -1; }}\n")).collect();
    std::fs::write(dir.join("stub.c"), c).unwrap();
    let lib = dir.join("libmpv-stub.so");
    assert!(Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(&lib).arg(dir.join("stub.c")).status().unwrap().success());
    lib
}

/// `--fast` in results.json: the run says so, and the case that played off the clock says `realtime: false`.
#[test]
fn fast_marks_the_cases_played_off_the_clock() {
    let (base, _) = api(&["codec/untimed-a.mp4"], None);
    for (fast, name) in [(true, "fast"), (false, "not-fast")] {
        let dir = tmp(name);
        let lib = stub_libmpv(&dir);
        let extra: &[&str] = if fast { &["--fast"] } else { &[] };
        let out = dir.join("out");
        testsrc(&[&["run", "--player", "mpv", "--cache", dir.join("cache").to_str().unwrap(), "--out", out.to_str().unwrap()], extra].concat(),
                &base, &[("TESTSRC_TOKEN", TOKEN), ("LIBMPV", lib.to_str().unwrap())]);
        let r = results(&dir);
        assert_eq!(r["fast"], fast, "{r}");
        assert_eq!(r["results"][0]["realtime"] == false, fast, "{r}");
    }
}

#[test]
fn all_pass() {
    let (base, _) = api(&CASES, None);
    let dir = tmp("pass");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["counts"]["pass"], 3);
    assert_eq!(r["stopped"], serde_json::Value::Null);
}

// #118: a default run holds back the cases whose source lasts over 120 s, before any download, and says so
#[test]
fn long_cases_are_held_back_unless_asked_for() {
    let ids = ["codec/a.mp4", "duration/long-30m.mp4", "duration/long-5m.mp4", "codec/b.mp4"];
    let (base, log) = api(&ids, None);
    let dir = tmp("held");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["counts"]["pass"], 2);
    assert_eq!(r["counts"]["held back"], 2);
    assert_eq!(r["counts"]["skipped"], 2);
    assert_eq!(r["long"], false);
    assert_eq!(r["held_back"], serde_json::json!(["duration/long-30m.mp4", "duration/long-5m.mp4"]));
    assert_eq!(r["results"][1]["status"], "skipped");
    assert!(r["results"][1]["checks"][0][2].as_str().unwrap().starts_with("held back: the source lasts 5 min, longer than 120 s"));
    // no file of a held-back case was requested
    let seen = log.lock().unwrap().join("\n");
    assert!(!seen.contains("/files/duration/"), "{seen}");
    assert!(seen.contains("/files/codec/a.mp4"));
    // the terminal, the JUnit report and the GitHub summary say it
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("2 held back (longer than 120 s): duration/long-30m.mp4, duration/long-5m.mp4. Include them with --long"), "{stdout}");
    assert!(std::fs::read_to_string(dir.join("report.xml")).unwrap().contains("<skipped message=\"held back: "));
    let md = std::fs::read_to_string(dir.join("summary.md")).unwrap();
    assert!(md.contains("**2 held back (longer than 120 s), not played:** `duration/long-30m.mp4`, `duration/long-5m.mp4`"), "{md}");
}

#[test]
fn long_plays_them_and_a_full_id_always_does() {
    let ids = ["codec/a.mp4", "duration/long-30m.mp4", "duration/long-5m.mp4"];
    let (base, _) = api(&ids, None);
    let dir = tmp("long");
    let out = run(&base, &dir, "true {file}", &["--long"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!((r["counts"]["pass"].clone(), r["counts"]["held back"].clone(), r["long"].clone()), (3.into(), 0.into(), true.into()));
    assert_eq!(r["held_back"], serde_json::json!([]));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("held back (longer"));

    // by its full id, a long case plays without --long; a prefix that reaches it still holds it back
    let (base, _) = api(&ids, None);
    let dir = tmp("named");
    run(&base, &dir, "true {file}", &["duration/long-30m.mp4", "duration/long-5m.mp4"]);
    let r = results(&dir);
    assert_eq!((r["counts"]["pass"].clone(), r["counts"]["held back"].clone()), (2.into(), 0.into()));
    let (base, _) = api(&ids, None);
    let dir = tmp("prefix");
    run(&base, &dir, "true {file}", &["duration/", "duration/long-30m.mp4"]);
    let r = results(&dir);
    assert_eq!(r["held_back"], serde_json::json!(["duration/long-5m.mp4"]));
    assert_eq!(r["counts"]["pass"], 1);
}

// Review of 11 November (#17, should fix 2): an API error mid-run (429 quota, 403 trial limit) made the runner exit
// at once, before results.json, the JUnit report or the summary existed: every result so far was lost.
#[test]
fn quota_mid_run_keeps_the_results() {
    // requests: catalog, a facts, a file, b facts, b file, c facts <- 429
    let (base, log) = api(&CASES, fail(6, 429, "quota", "Daily quota used up. It resets at 00:00 UTC."));
    let dir = tmp("quota");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(2));
    let r = results(&dir);
    assert_eq!(r["counts"]["pass"], 2);
    assert_eq!(r["counts"]["skipped"], 1);
    assert_eq!(r["results"][2]["id"], "codec/c.mp4");
    assert_eq!(r["results"][2]["status"], "skipped");
    assert!(r["results"][2]["checks"][0][2].as_str().unwrap().starts_with("not run: 429 from /cases/codec/c.mp4/facts: Daily quota"));
    assert!(r["stopped"].as_str().unwrap().contains("429"));
    let junit = std::fs::read_to_string(dir.join("report.xml")).unwrap();
    assert!(junit.contains(r#"<skipped message="not run: 429 from /cases/codec/c.mp4/facts"#));
    let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
    assert!(summary.contains("**Stopped early:** 429 from /cases/codec/c.mp4/facts") && summary.contains("1 cases weren't run"));
    assert_eq!(log.lock().unwrap().len(), 6, "nothing fetched after the 429");
}

#[test]
fn trial_limit_on_a_file_stops_the_rest() {
    // catalog, a facts, a file <- 403: nothing played
    let (base, log) = api(&CASES, fail(3, 403, "trial_limit", "Evaluation tokens can fetch 30 different cases."));
    let dir = tmp("trial");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(2));
    let r = results(&dir);
    assert_eq!(r["counts"]["skipped"], 3);
    assert!(String::from_utf8_lossy(&out.stderr).contains("403 from /files/codec/a.mp4: Evaluation tokens"));
    assert_eq!(log.lock().unwrap().len(), 3);
    // no half-downloaded file left behind
    assert!(!dir.join("cache/2026-11-06/codec/a.mp4").exists());
    assert_eq!(part_files(&dir), Vec::<String>::new());
}

#[test]
fn a_missing_file_leaves_out_only_its_case_and_the_run_ends_with_exit_2() {
    // a 404 for one case's file, or its fact sheet, isn't the end of the run (10 December 2026: a file name the API
    // couldn't serve stopped a full libvlc run with 978 cases still to play); but a run that left a case out isn't a
    // pass: exit 2, the ids in results.json, on stdout and in the job summary
    for (gone, ahead) in [("codec/gone.mp4", false), ("codec/nofacts.mp4", false), ("codec/gone.mp4", true)] {
        let (base, log) = api(&["codec/a.mp4", gone, "codec/c.mp4"], None);
        let dir = tmp(&format!("gone-{}-{ahead}", gone.len()));
        let out = if ahead { run_ahead(&base, &dir, "true {file}", &["--parallel", "2"]) } else { run(&base, &dir, "true {file}", &[]) };
        assert_eq!(out.status.code(), Some(2), "{gone}: {}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(r["counts"]["pass"], 2, "{gone}");
        assert_eq!(r["counts"]["skipped"], 1);
        assert!(r["stopped"].is_null());
        assert_eq!(r["missing"], serde_json::json!([gone]));
        assert_eq!(r["results"][1]["status"], "skipped");
        assert!(r["results"][1]["checks"][0][2].as_str().unwrap().starts_with("not run: 404 from /"), "{}", r["results"][1]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("testsrc: {gone} not run: 404 from /")));
        let line = format!("1 case wasn't run: the API had no file for it: {gone}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(&line) && err.contains(&line), "{err}");
        assert!(std::fs::read_to_string(dir.join("summary.md")).unwrap().contains(&format!("**Not run:** {line}")));
        assert!(log.lock().unwrap().iter().any(|l| l.starts_with("/v1/files/codec/c.mp4")), "the case after it is fetched");
    }
}

#[test]
fn a_run_where_every_case_is_missing_is_exit_2_and_nothing_passes() {
    let (base, _) = api(&["codec/gone1.mp4", "codec/gone2.mp4", "codec/gone3.mp4"], None);
    let dir = tmp("all-gone");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["counts"]["pass"], 0);
    assert_eq!(r["counts"]["skipped"], 3);
    assert_eq!(r["missing"], serde_json::json!(["codec/gone1.mp4", "codec/gone2.mp4", "codec/gone3.mp4"]));
    assert!(String::from_utf8_lossy(&out.stdout).contains("3 cases weren't run: the API had no file for them: codec/gone1.mp4, codec/gone2.mp4, codec/gone3.mp4"));
}

#[test]
fn an_error_before_any_case_is_still_exit_2_without_results() {
    let (base, _) = api(&CASES, fail(1, 503, "internal", "down"));
    let dir = tmp("catalog");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("503 from /catalog: down"));
    assert!(!dir.join("out/results.json").exists());
}

#[test]
fn checksum_mismatch_stops_the_run() {
    let (base, _) = api(&["codec/a.mp4"], None);
    let dir = tmp("sha");
    // a cached facts file that names other bytes: the download can't match it
    let facts = dir.join("cache/2026-11-06/codec/a.mp4.facts.json");
    std::fs::create_dir_all(facts.parent().unwrap()).unwrap();
    std::fs::write(&facts, r#"{"files": ["a.mp4"], "sha256": {"a.mp4": "00"}, "video": {}}"#).unwrap();
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(results(&dir)["stopped"].as_str().unwrap().starts_with("checksum mismatch for codec/a.mp4"));
}

// Review of 11 November (#17, nit 6): the player under test inherited TESTSRC_TOKEN.
#[test]
fn the_player_never_sees_the_token() {
    let (base, _) = api(&["codec/a.mp4"], None);
    let dir = tmp("env");
    let seen = dir.join("seen.txt");
    let cmd = format!("env > '{}'; true {{file}}", seen.display());
    let out = run(&base, &dir, &cmd, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let env = std::fs::read_to_string(&seen).unwrap();
    assert!(env.contains("TESTSRC_CACHE="), "the player's environment was captured");
    assert!(!env.contains("TESTSRC_TOKEN") && !env.contains(TOKEN));
}

#[test]
fn discard_deletes_each_case_s_files_after_it_played() {
    let (base, _) = api(&CASES, None);
    let kept = tmp("keep");
    assert_eq!(run(&base, &kept, "true {file}", &[]).status.code(), Some(0));
    assert!(kept.join("cache/2026-11-06/codec/a.mp4").exists());
    let dir = tmp("discard");
    let out = run(&base, &dir, "test -s {file}", &["--discard"]);
    assert_eq!(out.status.code(), Some(0), "the file was there while the case played");
    for id in CASES {
        assert!(!dir.join("cache/2026-11-06").join(id).exists(), "{id} deleted");
        assert!(dir.join("cache/2026-11-06").join(format!("{id}.facts.json")).exists(), "{id}'s facts kept");
    }
}

fn testsrc(args: &[&str], base: &str, envs: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_testsrc"));
    c.args(args).env("TESTSRC_API", base).env("TESTSRC_TOKEN", TOKEN).env_remove("TESTSRC_SNAPSHOT").env_remove("TESTSRC_CACHE");
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().unwrap()
}

/// The runner with only the proxy variables given, none from the environment it runs in
fn behind_proxy(args: &[&str], base: &str, envs: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_testsrc"));
    c.args(args).env("TESTSRC_API", base).env("TESTSRC_TOKEN", TOKEN).env_remove("TESTSRC_SNAPSHOT").env_remove("TESTSRC_CACHE");
    for v in ["http_proxy", "https_proxy", "all_proxy", "no_proxy"] {
        c.env_remove(v).env_remove(v.to_ascii_uppercase());
    }
    c.envs(envs.iter().copied()).output().unwrap()
}

// The setup eval (4 December 2026): behind a proxy the runner went straight to the network, "Temporary failure in
// name resolution". It now goes through HTTP_PROXY and the others, except for hosts NO_PROXY names.
#[test]
fn requests_go_through_the_proxy_the_environment_names() {
    let (base, log) = api(&CASES, None);
    let proxy = base.trim_end_matches("/v1");
    let far = "http://api.testsrc.invalid/v1";
    let out = behind_proxy(&["list", "codec/"], far, &[("HTTP_PROXY", proxy), ("NO_PROXY", "example.org")]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("3 cases in snapshot 2026-11-06"));
    assert_eq!(log.lock().unwrap().as_slice(), ["http://api.testsrc.invalid/v1/catalog"]);
    // NO_PROXY names the API's domain: straight there, which doesn't resolve, and the proxy sees nothing
    let out = behind_proxy(&["list"], far, &[("http_proxy", proxy), ("no_proxy", ".testsrc.invalid")]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(log.lock().unwrap().len(), 1);
    // a proxy URL ureq can't use is said, then ignored
    let out = behind_proxy(&["list"], far, &[("ALL_PROXY", "ftp://p:21")]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("testsrc: ignoring the proxy ftp://p:21:"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[test]
fn list_and_fetch() {
    let (base, _) = api(&CASES, None);
    let dir = tmp("list");
    let out = testsrc(&["list", "codec/"], &base, &[]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("codec/b.mp4") && text.contains("3 cases in snapshot 2026-11-06"), "{text}");
    let cache = dir.join("cache");
    let out = testsrc(&["fetch", "codec/a.mp4", "--cache", cache.to_str().unwrap()], &base, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(cache.join("2026-11-06/codec/a.mp4").exists());
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 cases in"));
    // the default cache is ~/.cache/testsrc
    let home = dir.join("home");
    let out = testsrc(&["fetch", "codec/b.mp4"], &base, &[("HOME", home.to_str().unwrap())]);
    assert_eq!(out.status.code(), Some(0));
    assert!(home.join(".cache/testsrc/2026-11-06/codec/b.mp4").exists());
}

#[test]
fn fetch_stops_at_an_api_error() {
    let (base, _) = api(&CASES, fail(2, 429, "quota", "Daily quota used up."));
    let dir = tmp("fetch429");
    let out = testsrc(&["fetch", "--cache", dir.to_str().unwrap()], &base, &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("429 from /cases/codec/a.mp4/facts: Daily quota used up."));
}

#[test]
fn case_selection() {
    let (base, _) = api(&["codec/h264-aac.mp4", "fps/60.mp4", "edge/x.mp4"], None);
    let out = testsrc(&["list", "starter"], &base, &[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("2 cases in snapshot"), "starter names the starter cases there are: {text}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("testsrc: starter: 10 general cases\n"), "an API without sets: the built-in list");
    let out = testsrc(&["list", "nothing/"], &base, &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no case matches"));
    let out = testsrc(&["list", "--exclude", "edge/"], &base, &[]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("2 cases in snapshot"));
}

#[test]
fn starter_per_player() {
    // list and fetch count starter as run plays it: the general cases, plus the engine's with --player
    let sets = serde_json::json!({"starter": {"general": ["codec/a.mp4"], "engines": {"libvlc": ["edge/x.mp4"]}}});
    let (base, _) = api_with(&["codec/a.mp4", "edge/x.mp4", "fps/60.mp4"], None, sets);
    let out = testsrc(&["list", "starter"], &base, &[]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 cases in snapshot"), "no player: the general cases");
    let out = testsrc(&["list", "starter", "--player", "libvlc"], &base, &[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("edge/x.mp4") && text.contains("2 cases in snapshot"), "{text}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("1 general cases and 1 that libvlc got wrong"));
    let out = testsrc(&["list", "starter", "--player", "ffmpeg"], &base, &[]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 cases in snapshot"), "an engine with nothing extra");
    let cache = tmp("fetch-player");
    let out = testsrc(&["fetch", "starter", "--player", "libvlc", "--cache", cache.to_str().unwrap()], &base, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(cache.join("2026-11-06/edge/x.mp4").exists());
}

#[test]
fn cmd_needs_a_command() {
    let out = testsrc(&["run", "--player", "cmd"], "http://127.0.0.1:9/v1", &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--player cmd needs --command"));
}

#[test]
fn a_flaky_player_passes_on_a_retry_and_keeps_the_first_failure() {
    let (base, _) = api(&["codec/a.mp4"], None);
    let dir = tmp("retry");
    let flag = dir.join("played-once");
    // fails the first time, passes after
    let cmd = format!("test -e '{f}' || {{ touch '{f}'; exit 3; }} # {{file}}", f = flag.display());
    let out = run(&base, &dir, &cmd, &["--retries", "2"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    let r = results(&dir);
    assert_eq!(r["results"][0]["status"], "pass");
    let retry = r["results"][0]["checks"].as_array().unwrap().iter().find(|c| c[1] == "retry").expect("a retry line");
    assert!(retry[2].as_str().unwrap().starts_with("passed on retry 1; the first run failed: run: exit code 3"));
    // always failing: every retry used, the failure stays
    let dir = tmp("retry-fail");
    let out = run(&base, &dir, "echo opening >&2; echo 'bad header' >&2; exit 3 # {file}", &["--retries", "1"]);
    assert_eq!(out.status.code(), Some(1));
    let r = results(&dir);
    assert_eq!(r["counts"]["fail"], 1);
    // a failed case keeps the tail of what the player wrote, and its events without the frames
    let c = &r["results"][0];
    assert_eq!(c["log"], serde_json::json!(["opening", "bad header"]));
    let ev = c["events"].as_array().unwrap();
    assert!(ev.iter().any(|e| e["t"] == "exit" && e["code"] == 3), "{ev:?}");
    assert!(ev.iter().any(|e| e["t"] == "frames" && e["count"] == 0), "{ev:?}");
    assert!(c["checks"].as_array().unwrap().iter().any(|l| l[1] == "log" && l[2].as_str().unwrap().starts_with("1 error lines")),
            "only the last line counts as an error: {c}");
}

// Launch plan item 16: the lock file's expected failures run and are reported, but don't fail the run
#[test]
fn expected_failures_in_the_lock_file_dont_fail_the_run() {
    let (base, _) = api(&CASES, None);
    let dir = tmp("expected");
    let lock = dir.join("testsrc.lock");
    // a and b fail, c passes
    let cmd = "echo {file} | grep -q c.mp4 && exit 0; exit 3";
    std::fs::write(&lock, "snapshot = \"2026-11-06\"\nexpected = [\n  \"codec/a.mp4\",  # known\n  \"codec/c\",\n  \"nothing/\",\n]\n").unwrap();
    let out = run(&base, &dir, cmd, &["--lock", lock.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "b isn't on the list: {err}");
    assert!(err.contains("testsrc: nothing/, on the lock file's expected list, is no case of snapshot"), "{err}");
    assert!(err.contains("testsrc: 1 on the lock file's expected list now passes: codec/c.mp4"), "{err}");
    let r = results(&dir);
    assert_eq!(r["counts"]["fail"], 2);
    assert_eq!(r["counts"]["expected failures"], 1);
    assert_eq!(r["counts"]["expected but passed"], 1);
    let ids = |k: &str| r["results"].as_array().unwrap().iter().filter(|c| c.get(k).is_some()).map(|c| c["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(ids("expected"), ["codec/a.mp4", "codec/c.mp4"]);
    assert_eq!(r["expected"], serde_json::json!(["codec/a.mp4", "codec/c", "nothing/"]), "the list as written");
    assert_eq!(r["exclude"], serde_json::json!([]));
    assert!(String::from_utf8_lossy(&out.stdout).contains("(expected) run: exit code 3"));
    let junit = std::fs::read_to_string(dir.join("report.xml")).unwrap();
    assert!(junit.contains("failures=\"1\""), "{junit}");
    let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
    assert!(summary.contains("now passes, though on the lock file's expected failures:** `codec/c.mp4`"), "{summary}");

    // b on the list too (a prefix): the run passes
    std::fs::write(&lock, "expected = [\"codec/a\", \"codec/b.mp4\"]\n").unwrap();
    let out = run(&base, &dir, cmd, &["--lock", lock.to_str().unwrap(), "--exclude", "codec/c"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(results(&dir)["exclude"], serde_json::json!(["codec/c"]));

    // no lock file: no list; a malformed one stops before any case runs
    let out = run(&base, &dir, cmd, &["--lock", dir.join("none.lock").to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    std::fs::write(&lock, "expected = \"codec/a.mp4\"\n").unwrap();
    let out = run(&base, &dir, cmd, &["--lock", lock.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("testsrc.lock, line 1: expected must be a list"));
}

#[test]
fn a_subtitle_sidecar_is_skipped_not_played() {
    let (base, _) = api(&["subs/a.srt"], None);
    let dir = tmp("sidecar");
    // the fake API gives every case video facts: a cached facts file without video or audio stands for a sidecar
    let name = "subs/a.srt";
    let body = format!("media of {name}");
    let sha = Sha256::digest(body.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let facts = dir.join("cache/2026-11-06/subs/a.srt.facts.json");
    std::fs::create_dir_all(facts.parent().unwrap()).unwrap();
    std::fs::write(&facts, serde_json::json!({"files": ["a.srt"], "sha256": {"a.srt": sha}}).to_string()).unwrap();
    let out = run(&base, &dir, "exit 3 # {file}", &[]);
    assert_eq!(out.status.code(), Some(0));
    let r = results(&dir);
    assert_eq!(r["results"][0]["status"], "skipped");
    assert!(r["results"][0]["checks"][0][2].as_str().unwrap().contains("subtitle sidecar"));
}

#[test]
fn a_player_that_cant_load_is_a_result_and_the_run_goes_on() {
    let (base, _) = api(&["codec/a.mp4", "codec/b.mp4"], None);
    for player in ["libvlc", "gstreamer", "mpv", "ffmpeg"] {
        let dir = tmp(&format!("noplayer-{player}"));
        let out = testsrc(&["run", "--player", player, "--capture", "rgb", "--out", dir.join("out").to_str().unwrap(),
                            "--cache", dir.join("cache").to_str().unwrap()], &base,
                          &[("LIBVLC", "/nonexistent/libvlc.so.5"), ("LIBMPV", "/nonexistent/libmpv.so.2"), ("PATH", "/nonexistent"),
                            ("LD_LIBRARY_PATH", "/nonexistent")]);
        assert_eq!(out.status.code(), Some(1), "{player}: {}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(r["results"].as_array().unwrap().len(), 2, "{player}: both cases have a result");
        for c in r["results"].as_array().unwrap() {
            assert!(matches!(c["status"].as_str().unwrap(), "fail" | "crash"), "{player}: {}", c["status"]);
        }
        assert_eq!(r["engine"], serde_json::Value::Null, "{player}: no version read, none made up");
        // what to do, said at the first case and at the end, in results.json and the summary (not per case)
        let err = String::from_utf8_lossy(&out.stderr);
        let hint = if player == "ffmpeg" { "Put ffmpeg and ffprobe 5.1 or later on PATH" } else { "sudo apt-get install -y" };
        assert_eq!(err.matches(hint).count(), 2, "{player}: {err}");
        assert!(r["setup_error"].as_str().unwrap().contains(hint), "{player}");
        if player == "libvlc" {
            assert!(r["player"].as_str().unwrap().ends_with("(RGB callbacks)"));
        }
    }
}

#[test]
fn matrix_from_results_files() {
    let (base, _) = api(&CASES, None);
    let dir = tmp("matrix");
    assert_eq!(run(&base, &dir, "true {file}", &[]).status.code(), Some(0));
    let results = dir.join("out/results.json");
    let md = dir.join("README.md");
    let out = testsrc(&["matrix", results.to_str().unwrap(), "--out", md.to_str().unwrap(), "--case-url", "https://testsrc.com/cases/{id}"], &base, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let text = std::fs::read_to_string(&md).unwrap();
    assert!(text.contains("Snapshot 2026-11-06") && text.contains("| codec (3) |") && text.contains("✅ 3/3"), "{text}");
    let out = testsrc(&["matrix", results.to_str().unwrap()], &base, &[]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("Snapshot 2026-11-06"));
    let out = testsrc(&["matrix", "/nonexistent.json"], &base, &[]);
    assert_eq!(out.status.code(), Some(2));
}

// Review round 2, 12 November (#17 should fix 1): the per-minute limit (429 rate_limited, retry-after) and network
// blips are transient, but they ended the run like the quota does. They are retried now; the quota isn't.
#[test]
fn a_rate_limit_is_waited_out_not_the_end_of_the_run() {
    // catalog, a facts, a file, b facts <- 429 rate_limited once, retried after its retry-after (1 s)
    let (base, log) = api(&CASES, fail(4, 429, "rate_limited", "Too many requests this minute. Slow down and retry."));
    let dir = tmp("ratelimit");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(results(&dir)["counts"]["pass"], 3);
    assert_eq!(log.lock().unwrap().len(), 8, "one request more: the retry");
    assert!(String::from_utf8_lossy(&out.stderr).contains("rate limited"), "it says why it waits");
}

#[test]
fn a_rate_limit_that_doesnt_end_stops_after_three_retries() {
    let (base, log) = api(&CASES, Some(Fail { at: 4, status: 429, code: "rate_limited", msg: "Too many requests this minute.", repeat: true }));
    let dir = tmp("ratelimit-forever");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(2));
    let r = results(&dir);
    assert_eq!(r["counts"]["pass"], 1);
    assert_eq!(r["counts"]["skipped"], 2);
    assert_eq!(log.lock().unwrap().len(), 7, "the request and three retries, then nothing");
}

#[test]
fn a_dropped_connection_is_retried() {
    let (base, log) = api(&CASES, fail(3, 0, "", ""));
    let dir = tmp("blip");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(results(&dir)["counts"]["pass"], 3);
    assert_eq!(log.lock().unwrap().len(), 8);
}

// Review round 2, nit 7: "See GET /v1/usage.. Stopping here", a doubled full stop.
#[test]
fn the_stop_message_has_one_full_stop() {
    let (base, _) = api(&CASES, fail(2, 429, "quota", "Daily quota used up. See GET /v1/usage."));
    let dir = tmp("fullstop");
    let out = run(&base, &dir, "true {file}", &[]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("See GET /v1/usage. Stopping here"), "{err}");
    assert!(!err.contains(".."), "{err}");
}

// Review round 3, 12 November (R3-1): the retry was around the request only, so a connection lost while the body was
// being read still ended the run. The whole download is retried now, and a download whose checksum doesn't match.
fn gets_of(log: &Arc<Mutex<Vec<String>>>, path: &str) -> usize {
    log.lock().unwrap().iter().filter(|p| p.as_str() == path).count()
}

#[test]
fn a_connection_lost_mid_download_is_retried() {
    // catalog, a facts, a file <- half the body, then the connection drops
    let (base, log) = api(&CASES, fail(3, 1, "", ""));
    let dir = tmp("midbody");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(results(&dir)["counts"]["pass"], 3);
    assert_eq!(gets_of(&log, "/v1/files/codec/a.mp4"), 2, "the file is fetched again");
    assert_eq!(part_files(&dir), Vec::<String>::new());
}

#[test]
fn a_corrupt_download_is_fetched_again() {
    let (base, log) = api(&CASES, fail(3, 2, "", ""));
    let dir = tmp("corrupt");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(results(&dir)["counts"]["pass"], 3);
    assert_eq!(gets_of(&log, "/v1/files/codec/a.mp4"), 2);
}

#[test]
fn a_download_that_never_matches_stops_after_two_retries() {
    let (base, log) = api(&CASES, Some(Fail { at: 3, status: 2, code: "", msg: "", repeat: true }));
    let dir = tmp("corrupt-forever");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(gets_of(&log, "/v1/files/codec/a.mp4"), 3, "the download and two retries, as get() retries a network error");
    let r = results(&dir);
    assert_eq!(r["counts"]["skipped"], 3);
    assert!(r["stopped"].as_str().unwrap().starts_with("checksum mismatch for codec/a.mp4"));
    assert!(!dir.join("cache/2026-11-06/codec/a.mp4").exists(), "no bad file left in the cache");
}

// Launch plan item 14: --time-limit stops the run like the API does (exit 2, results so far, the rest not run), so the
// report outlives the CI job's own limit.
#[test]
fn the_time_limit_stops_the_run_and_keeps_the_report() {
    let (base, log) = api(&CASES, None);
    let dir = tmp("timelimit");
    // 0.03 min = 1.8 s: a plays (1 s), b is cut while it plays, c is never fetched
    let out = run(&base, &dir, "sleep 1 # {file}", &["--time-limit", "0.03"]);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["counts"]["pass"], 1);
    assert_eq!(r["counts"]["skipped"], 2);
    assert_eq!(r["counts"]["hang"], 0, "a case cut by the limit isn't the player's hang");
    assert_eq!(r["time_limit_min"], 0.03);
    assert_eq!(r["stopped"], "the time limit of 0.03 minutes was reached");
    assert_eq!(r["results"][1]["checks"][0][2], "not run: the time limit of 0.03 minutes was reached while it played");
    assert_eq!(r["results"][2]["checks"][0][2], "not run: the time limit of 0.03 minutes was reached");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("testsrc: the time limit of 0.03 minutes was reached. Stopping here"), "{err}");
    let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
    assert!(summary.contains("**Stopped early:** the time limit of 0.03 minutes was reached. 2 cases weren't run."), "{summary}");
    assert!(std::fs::read_to_string(dir.join("report.xml")).unwrap().contains("<skipped message=\"not run: the time limit"));
    assert_eq!(gets_of(&log, "/v1/cases/codec/c.mp4/facts"), 0, "nothing fetched past the limit");
}

#[test]
fn a_retry_never_runs_past_the_time_limit() {
    let (base, _) = api(&["codec/a.mp4", "codec/b.mp4"], None);
    let dir = tmp("timelimit-retry");
    // a fails after 1.2 s; its retry is cut at 1.8 s, so a keeps its failure, and b isn't run
    let out = run(&base, &dir, "sleep 1.2; exit 3 # {file}", &["--time-limit", "0.03", "--retries", "3"]);
    assert_eq!(out.status.code(), Some(2));
    let r = results(&dir);
    assert_eq!(r["results"][0]["status"], "fail");
    assert_eq!(r["results"][1]["status"], "skipped");
}

#[test]
fn a_time_limit_of_zero_is_refused() {
    let out = testsrc(&["run", "--player", "cmd", "--command", "true {file}", "--time-limit", "0"], "http://127.0.0.1:9/v1", &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--time-limit is in minutes and must be more than 0, not 0"));
}

// Launch plan item 15: results.json says what was tested.
#[test]
fn results_say_what_was_tested() {
    let (base, _) = api(&["codec/a.mp4"], None);
    let dir = tmp("versions");
    let mut c = Command::new(env!("CARGO_BIN_EXE_testsrc"));
    c.args(["run", "--player", "cmd", "--command", "true {file}", "--player-version", " 1.4.2-rc1 ", "--out"]).arg(dir.join("out"))
        .env("TESTSRC_API", &base).env("TESTSRC_TOKEN", TOKEN).env("TESTSRC_CACHE", dir.join("cache"))
        .env("GITHUB_STEP_SUMMARY", dir.join("summary.md")).env_remove("TESTSRC_SNAPSHOT")
        .env("TESTSRC_COMMIT", "0123456789abcdef0123456789abcdef01234567").env("GITHUB_SHA", "ffff")
        .env("GITHUB_HEAD_REF", "feature/x").env("GITHUB_REF_NAME", "7/merge").env("GITHUB_REPOSITORY", "acme/player");
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["commit"], "0123456789abcdef0123456789abcdef01234567", "TESTSRC_COMMIT (a pull request's head) first");
    assert_eq!(r["branch"], "feature/x", "a pull request's head branch, not 7/merge");
    assert_eq!(r["repository"], "acme/player");
    assert_eq!(r["set"], serde_json::json!(["all"]), "no cases named: every case");
    assert_eq!(r["player_version"], "1.4.2-rc1");
    assert_eq!(r["engine"], serde_json::Value::Null, "a cmd player has no engine the runner knows");
    assert_eq!(r["time_limit_min"], serde_json::Value::Null);
    assert!(r["finished"].as_str().unwrap().ends_with('Z'));
    let line = "Tested: commit 0123456789ab (feature/x), player version 1.4.2-rc1, runner ";
    assert!(String::from_utf8_lossy(&out.stdout).contains(line));
    assert!(std::fs::read_to_string(dir.join("summary.md")).unwrap().contains(line));
}

// A stub git on PATH (CI's image has none): what `git rev-parse` would print in a checkout of branch $STUB_BRANCH.
#[test]
fn outside_actions_the_commit_and_branch_come_from_git() {
    let (base, _) = api(&["codec/a.mp4"], None);
    let dir = tmp("versions-git");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("git");
    // written by a child sh: a write handle held by this process can leak into a child another test forks at that
    // moment, and running the stub then fails with "text file busy" (ETXTBSY)
    let mut sh = Command::new("sh").args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"]).arg(&stub)
        .stdin(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut sh.stdin.take().unwrap(),
        b"#!/bin/sh\ncase \"$*\" in\n  'rev-parse HEAD') echo 0123abcd ;;\n  'rev-parse --abbrev-ref HEAD') echo \"$STUB_BRANCH\" ;;\n  *) exit 1 ;;\nesac\n").unwrap();
    assert!(sh.wait().unwrap().success());
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let run_in = |envs: &[(&str, &str)]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_testsrc"));
        c.args(["run", "--player", "cmd", "--command", "true {file}", "--out"]).arg(dir.join("out"))
            .env("PATH", &path).env("STUB_BRANCH", "dev")
            .env("TESTSRC_API", &base).env("TESTSRC_TOKEN", TOKEN).env("TESTSRC_CACHE", dir.join("cache"))
            .env_remove("TESTSRC_SNAPSHOT").env_remove("TESTSRC_COMMIT").env_remove("GITHUB_SHA").env_remove("GITHUB_HEAD_REF")
            .env_remove("GITHUB_REF_NAME").env_remove("GITHUB_REPOSITORY").env_remove("GITHUB_STEP_SUMMARY").env_remove("TESTSRC_PLAYER_VERSION");
        for (k, v) in envs {
            c.env(k, v);
        }
        assert_eq!(c.output().unwrap().status.code(), Some(0));
        results(&dir)
    };
    let r = run_in(&[]);
    assert_eq!(r["commit"], "0123abcd");
    assert_eq!(r["branch"], "dev");
    assert_eq!(r["repository"], serde_json::Value::Null);
    assert_eq!(r["player_version"], serde_json::Value::Null);
    // a detached checkout ("HEAD") has no branch; GITHUB_SHA and GITHUB_REF_NAME win over git
    assert_eq!(run_in(&[("STUB_BRANCH", "HEAD")])["branch"], serde_json::Value::Null);
    let r = run_in(&[("GITHUB_SHA", "abc"), ("GITHUB_REF_NAME", "main"), ("TESTSRC_PLAYER_VERSION", "  ")]);
    assert_eq!((r["commit"].as_str(), r["branch"].as_str()), (Some("abc"), Some("main")));
    assert_eq!(r["player_version"], serde_json::Value::Null, "a blank version is no version");
    // no git at all, or not a checkout: nothing
    let r = run_in(&[("PATH", "/usr/bin:/bin"), ("GIT_DIR", "/nonexistent")]);
    assert_eq!((r["commit"].clone(), r["branch"].clone()), (serde_json::Value::Null, serde_json::Value::Null));
}

/// `testsrc run` with no TESTSRC_TOKEN, as on a laptop (no CI variable) or in CI (`ci`)
fn run_untokened(base: &str, dir: &Path, args: &[&str], ci: bool) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_testsrc"));
    c.args(["run", "--player", "cmd", "--command", "true {file}", "--out"]).arg(dir.join("out")).args(args)
        .env("TESTSRC_API", base).env("TESTSRC_CACHE", dir.join("cache")).env("GITHUB_STEP_SUMMARY", dir.join("summary.md"))
        .env_remove("TESTSRC_TOKEN").env_remove("TESTSRC_SNAPSHOT");
    for k in ["CI", "GITHUB_ACTIONS", "GITLAB_CI", "TF_BUILD", "JENKINS_URL", "TEAMCITY_VERSION", "BUILDKITE", "CIRCLECI"] {
        c.env_remove(k);
    }
    if ci {
        c.env("CI", "true");
    }
    c.output().unwrap()
}

const SETS: fn() -> serde_json::Value = || serde_json::json!({"starter": {"general": ["codec/a.mp4", "codec/b.mp4"], "engines": {}}});

#[test]
fn no_token_on_a_laptop_takes_a_try_token_once_and_plays_the_starter_cases() {
    let (base, log) = api_with(&CASES, None, SETS());
    let dir = tmp("try");
    let out = run_untokened(&base, &dir, &[], false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("TESTSRC_TOKEN isn't set, so this run uses a new try token"), "{err}");
    assert!(err.contains("sign in at https://testsrc.com/account"), "{err}");
    // no case named: the starter cases, not the whole catalog
    assert_eq!(results(&dir)["counts"]["pass"], 2);
    assert!(dir.join("cache").join("try-token.json").exists());
    assert_eq!(log.lock().unwrap().iter().filter(|p| *p == "/v1/try").count(), 1);
    // the next run reuses it
    let out = run_untokened(&base, &dir, &["codec/c.mp4"], false);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("uses your try token"));
    assert_eq!(log.lock().unwrap().iter().filter(|p| *p == "/v1/try").count(), 1);
    assert_eq!(results(&dir)["counts"]["pass"], 1, "a case named is played as named");
}

#[test]
fn a_saved_try_token_the_api_refuses_is_replaced() {
    // revoked, or saved from another --api: the run asks for a new one instead of failing until it ends
    let (base, log) = api_with(&CASES, None, SETS());
    let dir = tmp("try-stale");
    std::fs::create_dir_all(dir.join("cache")).unwrap();
    let ends = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 7200;
    std::fs::write(dir.join("cache").join("try-token.json"), serde_json::json!({"token": "tsk_revoked", "ends_unix": ends}).to_string()).unwrap();
    let out = run_untokened(&base, &dir, &[], false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("uses your try token") && err.contains("uses a new try token"), "{err}");
    assert_eq!(log.lock().unwrap().iter().filter(|p| *p == "/v1/try").count(), 1);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("cache").join("try-token.json")).unwrap()).unwrap();
    assert_eq!(saved["token"], TOKEN);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("cache").join("try-token.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the token file is its owner's only");
    }
    assert_eq!(results(&dir)["counts"]["pass"], 2);
}

#[test]
fn no_token_in_ci_never_asks_for_a_try_token() {
    let (base, log) = api_with(&CASES, None, SETS());
    let dir = tmp("try-ci");
    let out = run_untokened(&base, &dir, &[], true);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("TESTSRC_TOKEN is not set. Sign in at https://testsrc.com/account"));
    assert!(!log.lock().unwrap().iter().any(|p| p == "/v1/try"));
    assert!(!dir.join("cache").join("try-token.json").exists());
}

#[test]
fn a_refused_try_token_says_why_and_what_to_do() {
    let (base, _) = api_with(&CASES, fail(1, 429, "try_cap", "No more try tokens today."), SETS());
    let dir = tmp("try-cap");
    let out = run_untokened(&base, &dir, &[], false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2));
    assert!(err.contains("couldn't get a try token, which a run without TESTSRC_TOKEN uses: 429 from /try: No more try tokens today."), "{err}");
    assert!(err.contains("Sign in at https://testsrc.com/account"), "{err}");
    assert!(!err.contains("proxy"), "{err}");
}

// The setup eval (4 December 2026): a /try the network stopped ended on "TESTSRC_TOKEN is not set" alone
#[test]
fn a_try_token_the_network_stops_says_so_and_names_the_proxy() {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", closed.local_addr().unwrap());
    drop(closed);
    let dir = tmp("try-net");
    let out = run_untokened(&base, &dir, &[], false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2));
    assert!(err.contains(&format!("couldn't get a try token, which a run without TESTSRC_TOKEN uses: /try: couldn't reach {base}: ")), "{err}");
    assert!(err.contains("If this machine reaches the internet through a proxy, set HTTPS_PROXY.\nTESTSRC_TOKEN is not set. Sign in at https://testsrc.com/account"), "{err}");
}

#[test]
fn list_without_a_token_asks_for_none() {
    let (base, log) = api_with(&CASES, None, SETS());
    let mut c = Command::new(env!("CARGO_BIN_EXE_testsrc"));
    let out = c.args(["list"]).env("TESTSRC_API", &base).env_remove("TESTSRC_TOKEN").env_remove("CI").env_remove("GITHUB_ACTIONS").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!log.lock().unwrap().iter().any(|p| p == "/v1/try"));
}

// #120: --shard i/n and testsrc merge
const SHARD_CMD: &str = "case {file} in *bad*) exit 1;; esac";

fn shard_ids() -> Vec<String> {
    let mut ids: Vec<String> = (1..=24).map(|i| format!("group/case-{i:02}.mp4")).collect();
    ids.push("group/bad-case.mp4".into());
    ids.push("duration/long-5m.mp4".into());
    ids
}

fn id_list(r: &serde_json::Value) -> Vec<String> {
    r["results"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string()).collect()
}

fn merge_cmd(files: &[PathBuf], out: &Path) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_testsrc"));
    c.arg("merge").args(files).arg("--out").arg(out).arg("--junit").arg(out.join("report.xml"))
        .env("GITHUB_STEP_SUMMARY", out.join("summary.md")).env_remove("TESTSRC_TOKEN").env_remove("TESTSRC_API");
    c.output().unwrap()
}

/// Run every shard of n against the same API, each in its own directory; (the directories, the exit codes)
fn run_shards(base: &str, name: &str, n: u32, command: &str) -> (Vec<PathBuf>, Vec<i32>) {
    let dirs: Vec<PathBuf> = (1..=n).map(|i| tmp(&format!("{name}-{i}"))).collect();
    let mut codes = vec![];
    for (k, dir) in dirs.iter().enumerate() {
        let shard = format!("{}/{n}", k + 1);
        codes.push(run(base, dir, command, &["--shard", shard.as_str()]).status.code().unwrap());
    }
    (dirs, codes)
}

#[test]
fn shards_together_play_every_case_once_and_the_long_file_stays_held_back() {
    let ids = shard_ids();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (base, log) = api(&refs, None);
    let (dirs, codes) = run_shards(&base, "split", 3, SHARD_CMD);
    let mut seen: Vec<String> = vec![];
    for (k, d) in dirs.iter().enumerate() {
        let r = results(d);
        assert_eq!(r["shard"], format!("{}/3", k + 1));
        assert_eq!(r["selected"], ids.len());
        assert_eq!(r["positions"].as_array().unwrap().len(), r["results"].as_array().unwrap().len());
        // each case is where the hash puts it: int(sha256(id), 16) % 3 + 1
        for id in id_list(&r) {
            let h = Sha256::digest(id.as_bytes());
            let rem = h.iter().fold(0u32, |a, &b| (a * 256 + b as u32) % 3);
            assert_eq!(rem as usize + 1, k + 1, "{id}");
        }
        seen.extend(id_list(&r));
    }
    seen.sort();
    let mut want = ids.clone();
    want.sort();
    assert_eq!(seen, want, "every case once");
    // the one case that fails fails its shard only; the long one is held back in its own
    assert_eq!(codes.iter().filter(|&&c| c == 1).count(), 1, "{codes:?}");
    assert!(codes.iter().all(|&c| c == 0 || c == 1));
    let held: Vec<serde_json::Value> = dirs.iter().flat_map(|d| results(d)["held_back"].as_array().unwrap().clone()).collect();
    assert_eq!(held, [serde_json::json!("duration/long-5m.mp4")]);
    // every file but the held-back case's was requested once in all: no shard fetched another's
    let requested = log.lock().unwrap().iter().filter(|p| p.starts_with("/v1/files/")).count();
    assert_eq!(requested, ids.len() - 1);
}

#[test]
fn merging_the_shards_gives_the_run_an_unsharded_one_gives() {
    let ids = shard_ids();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (base, _) = api(&refs, None);
    let whole_dir = tmp("whole");
    assert_eq!(run(&base, &whole_dir, SHARD_CMD, &[]).status.code(), Some(1));
    let whole = results(&whole_dir);

    let (dirs, _) = run_shards(&base, "merge", 4, SHARD_CMD);
    let files: Vec<PathBuf> = dirs.iter().map(|d| d.join("out").join("results.json")).collect();
    let out_dir = tmp("merged").join("o");
    let m = merge_cmd(&files, &out_dir);
    assert_eq!(m.status.code(), Some(1), "a failure in a shard fails the merge: {}", String::from_utf8_lossy(&m.stderr));
    let merged: serde_json::Value = serde_json::from_slice(&std::fs::read(out_dir.join("results.json")).unwrap()).unwrap();
    // same cases in the same order, the same verdicts and counts
    assert_eq!(id_list(&merged), id_list(&whole));
    assert_eq!(merged["counts"], whole["counts"]);
    for (a, b) in merged["results"].as_array().unwrap().iter().zip(whole["results"].as_array().unwrap()) {
        // the checks, without the seconds the run line measures ("exit code 0, 0.05 s"), which differ between two runs
        let checks = |r: &serde_json::Value| -> Vec<String> {
            r["checks"].as_array().unwrap().iter().map(|l| {
                let d = l[2].as_str().unwrap_or_default();
                let d = if l[1] == "run" { d.split(", ").next().unwrap_or(d) } else { d };
                format!("{} {} {d}", l[0], l[1])
            }).collect()
        };
        assert_eq!((&a["id"], &a["status"], checks(a)), (&b["id"], &b["status"], checks(b)));
    }
    for k in ["runner", "snapshot", "player", "engine", "held_back", "set", "long", "stopped"] {
        assert_eq!(merged[k], whole[k], "{k}");
    }
    assert_eq!(merged["merged_from"], 4);
    // JUnit and the job summary come from the merged results
    let junit = std::fs::read_to_string(out_dir.join("report.xml")).unwrap();
    assert!(junit.starts_with(&format!("<testsuite name=\"testsrc {}\" tests=\"{}\" failures=\"1\">", merged["player"].as_str().unwrap(), ids.len())), "{junit}");
    let summary = std::fs::read_to_string(out_dir.join("summary.md")).unwrap();
    assert!(summary.contains("| `group/bad-case.mp4` | fail |") && summary.contains("Merged from 4 shards."), "{summary}");
    assert!(summary.contains("1 held back (longer than 120 s), not played:** `duration/long-5m.mp4`"), "{summary}");
    let stdout = String::from_utf8_lossy(&m.stdout);
    assert!(stdout.contains("merged 4 results.json") && stdout.contains("1 held back"), "{stdout}");
}

// #250 with #253: shards that each play with --parallel 3 --prefetch 3 merge to what a serial unsharded run gives, and
// positions stay the catalog's, since the results are stored by index
#[test]
fn parallel_prefetching_shards_merge_to_the_serial_unsharded_run() {
    let ids = shard_ids();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (base, _) = api(&refs, None);
    let whole_dir = tmp("pp-whole");
    assert_eq!(run(&base, &whole_dir, SHARD_CMD, &[]).status.code(), Some(1));
    let whole = results(&whole_dir);

    let dirs: Vec<PathBuf> = (1..=3).map(|i| tmp(&format!("pp-{i}"))).collect();
    for (k, dir) in dirs.iter().enumerate() {
        let shard = format!("{}/3", k + 1);
        run_ahead(&base, dir, SHARD_CMD, &["--shard", shard.as_str(), "--parallel", "3", "--prefetch", "3"]);
        let r = results(dir);
        let positions: Vec<usize> = r["positions"].as_array().unwrap().iter().map(|p| p.as_u64().unwrap() as usize).collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
        for (p, id) in positions.iter().zip(id_list(&r)) {
            assert_eq!(whole["results"][*p]["id"], id.as_str());
        }
    }
    let files: Vec<PathBuf> = dirs.iter().map(|d| d.join("out").join("results.json")).collect();
    let out_dir = tmp("pp-merged").join("o");
    let m = merge_cmd(&files, &out_dir);
    assert_eq!(m.status.code(), Some(1), "{}", String::from_utf8_lossy(&m.stderr));
    let merged: serde_json::Value = serde_json::from_slice(&std::fs::read(out_dir.join("results.json")).unwrap()).unwrap();
    assert_eq!(id_list(&merged), id_list(&whole));
    assert_eq!(merged["counts"], whole["counts"]);
    assert_eq!(merged["held_back"], whole["held_back"]);
    for (a, b) in merged["results"].as_array().unwrap().iter().zip(whole["results"].as_array().unwrap()) {
        assert_eq!((&a["id"], &a["status"]), (&b["id"], &b["status"]));
    }
}

#[test]
fn a_merge_of_passing_shards_exits_0_and_a_stopped_shard_makes_it_2() {
    let ids = ["g/a.mp4", "g/b.mp4", "g/c.mp4", "g/d.mp4", "g/e.mp4", "g/f.mp4"];
    let (base, _) = api(&ids, None);
    let (dirs, codes) = run_shards(&base, "pass", 2, "true {file}");
    assert_eq!(codes, [0, 0]);
    let files: Vec<PathBuf> = dirs.iter().map(|d| d.join("out").join("results.json")).collect();
    let ok = merge_cmd(&files, &tmp("m-pass"));
    assert_eq!(ok.status.code(), Some(0), "{}", String::from_utf8_lossy(&ok.stderr));
    // shard 1 stops at the API's quota, on its second request after the catalog
    let (base, _) = api(&ids, fail(3, 429, "quota", "Daily quota used up. It resets at 00:00 UTC."));
    let d1 = tmp("stop-1");
    assert_eq!(run(&base, &d1, "true {file}", &["--shard", "1/2"]).status.code(), Some(2));
    let m = merge_cmd(&[d1.join("out/results.json"), dirs[1].join("out/results.json")], &tmp("m-stop"));
    assert_eq!(m.status.code(), Some(2), "{}", String::from_utf8_lossy(&m.stderr));
    assert!(String::from_utf8_lossy(&m.stderr).contains("stopped early: 429"));
}

#[test]
fn a_merge_refuses_what_isnt_one_run() {
    let ids = ["g/a.mp4", "g/b.mp4", "g/c.mp4", "g/d.mp4", "g/e.mp4", "g/f.mp4"];
    let (base, _) = api(&ids, None);
    let (dirs, _) = run_shards(&base, "refuse", 3, "true {file}");
    let files: Vec<PathBuf> = dirs.iter().map(|d| d.join("out").join("results.json")).collect();
    let refused = |files: &[PathBuf], name: &str| {
        let out = tmp(name);
        let m = merge_cmd(files, &out);
        assert_eq!(m.status.code(), Some(2), "{name}");
        assert!(!out.join("results.json").exists(), "{name}: nothing written");
        String::from_utf8_lossy(&m.stderr).to_string()
    };
    assert!(refused(&files[..2], "r-missing").contains("shard 3/3 missing: merge needs all 3"));
    assert!(refused(&[files[0].clone(), files[0].clone(), files[2].clone()], "r-twice").contains("shard 1/3 is in two files"));
    // another snapshot
    let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[1]).unwrap()).unwrap();
    doc["snapshot"] = "2026-01-01".into();
    let other = tmp("r-other").join("results.json");
    std::fs::write(&other, doc.to_string()).unwrap();
    let e = refused(&[files[0].clone(), other, files[2].clone()], "r-snapshot");
    assert!(e.contains("the results differ in snapshot: 2026-11-06 in") && e.contains("2026-01-01"), "{e}");
    assert!(refused(&[tmp("r-none").join("nothing.json")], "r-nofile").contains("nothing.json"));
}

#[test]
fn a_bad_shard_is_refused_before_anything_runs() {
    let (base, log) = api(&CASES, None);
    for bad in ["0/3", "4/3", "2", "x/y", "1/0"] {
        let dir = tmp("badshard");
        let out = run(&base, &dir, "true {file}", &["--shard", bad]);
        assert_eq!(out.status.code(), Some(2), "{bad}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("--shard"), "{bad}");
        assert!(!dir.join("out/results.json").exists());
    }
    assert!(!log.lock().unwrap().iter().any(|p| p.contains("/files/")));
}

#[test]
fn the_shard_can_come_from_the_environment_and_list_honours_it() {
    let ids = shard_ids();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (base, _) = api(&refs, None);
    let cache = tmp("shard-env");
    let mut listed = vec![];
    for i in 1..=2 {
        let shard = format!("{i}/2");
        let out = testsrc(&["list"], &base, &[("TESTSRC_SHARD", shard.as_str()), ("TESTSRC_CACHE", cache.to_str().unwrap())]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        listed.extend(text.lines().filter(|l| !l.contains(" cases in snapshot")).map(|l| l.split_whitespace().next().unwrap().to_string()));
    }
    listed.sort();
    let mut want = ids.clone();
    want.sort();
    assert_eq!(listed, want, "the two shards list every case once");
    // an empty value means no shard
    let out = testsrc(&["list"], &base, &[("TESTSRC_SHARD", "")]);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("{} cases in snapshot", ids.len())));
}

#[test]
fn a_shard_with_no_case_still_writes_results_that_merge() {
    let ids = ["g/a.mp4", "g/b.mp4"];
    let (base, _) = api(&ids, None);
    let (dirs, codes) = run_shards(&base, "sparse", 40, "true {file}");
    assert!(codes.iter().all(|&c| c == 0));
    let empty = dirs.iter().filter(|d| results(d)["results"].as_array().unwrap().is_empty()).count();
    assert!(empty >= 38, "{empty}");
    let files: Vec<PathBuf> = dirs.iter().map(|d| d.join("out").join("results.json")).collect();
    let out = tmp("m-sparse");
    let m = merge_cmd(&files, &out);
    assert_eq!(m.status.code(), Some(0), "{}", String::from_utf8_lossy(&m.stderr));
    let merged: serde_json::Value = serde_json::from_slice(&std::fs::read(out.join("results.json")).unwrap()).unwrap();
    assert_eq!(id_list(&merged), ids);
    assert_eq!(merged["counts"]["pass"], 2);
}

// ---------------------------------------------------------------- fetching ahead and --parallel (#119, #131, #246)

const FOUR: [&str; 4] = ["codec/a.mp4", "codec/b.mp4", "codec/c.mp4", "codec/d.mp4"];

/// A command that lists the case's folder in the cache after half a second, into `seen/<name>`: which files were there
/// while the case played
fn listing_command(seen: &Path) -> String {
    std::fs::create_dir_all(seen).unwrap();
    format!("sleep 0.5; ls $(dirname {{file}}) > '{}'/$(basename {{file}}) # ", seen.display())
}

fn media_seen(seen: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(seen.join(name)).unwrap().lines().filter(|l| l.ends_with(".mp4")).map(String::from).collect()
}

fn ids_of(r: &serde_json::Value) -> Vec<String> {
    r["results"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn the_next_cases_are_fetched_while_a_case_plays_and_no_further_than_asked() {
    for (prefetch, want) in [("0", vec!["a.mp4"]), ("1", vec!["a.mp4", "b.mp4"]), ("2", vec!["a.mp4", "b.mp4", "c.mp4"])] {
        let (base, _) = api(&FOUR, None);
        let dir = tmp(&format!("ahead-{prefetch}"));
        let seen = dir.join("seen");
        let out = run_ahead(&base, &dir, &listing_command(&seen), &["--prefetch", prefetch]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(media_seen(&seen, "a.mp4"), want, "--prefetch {prefetch}: the files there while a played");
        assert_eq!(results(&dir)["counts"]["pass"], 4);
    }
}

#[test]
fn a_default_run_fetches_ahead_and_still_holds_long_cases_back_before_downloading() {
    let ids = ["codec/a.mp4", "duration/long-5m.mp4", "codec/b.mp4", "codec/c.mp4"];
    let (base, log) = api(&ids, None);
    let dir = tmp("ahead-held");
    let out = run_ahead(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!((r["counts"]["pass"].clone(), r["counts"]["held back"].clone()), (3.into(), 1.into()));
    assert_eq!(r["held_back"], serde_json::json!(["duration/long-5m.mp4"]));
    assert_eq!(gets_of(&log, "/v1/files/duration/long-5m.mp4"), 0);
    assert_eq!(ids_of(&r), ids);
}

#[test]
fn discard_waits_for_the_case_to_play_while_the_next_files_are_already_there() {
    let (base, _) = api(&FOUR, None);
    let dir = tmp("ahead-discard");
    let seen = dir.join("seen");
    let out = run_ahead(&base, &dir, &listing_command(&seen), &["--prefetch", "2", "--discard"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(media_seen(&seen, "a.mp4"), ["a.mp4", "b.mp4", "c.mp4"], "a's own file was there when it played");
    assert_eq!(media_seen(&seen, "b.mp4"), ["b.mp4", "c.mp4", "d.mp4"], "a's was deleted once it had played, not before");
    for id in FOUR {
        assert!(!dir.join("cache/2026-11-06").join(id).exists(), "{id} deleted");
        assert!(dir.join("cache/2026-11-06").join(format!("{id}.facts.json")).exists(), "{id}'s facts kept");
    }
}

#[test]
fn a_second_run_on_the_same_cache_downloads_no_file() {
    let (base, log) = api(&FOUR, None);
    let dir = tmp("warm");
    assert_eq!(run_ahead(&base, &dir, "true {file}", &[]).status.code(), Some(0));
    let fetched = |l: &Arc<Mutex<Vec<String>>>| l.lock().unwrap().iter().filter(|p| p.contains("/files/") || p.ends_with("/facts")).count();
    assert_eq!(fetched(&log), 8, "facts and file of each case");
    assert_eq!(run_ahead(&base, &dir, "true {file}", &["--parallel", "2"]).status.code(), Some(0));
    assert_eq!(fetched(&log), 8, "the second run fetched nothing");
    assert_eq!(results(&dir)["counts"]["pass"], 4);
}

#[test]
fn parallel_plays_cases_at_once_and_keeps_the_catalog_order() {
    let ids = ["codec/a.mp4", "codec/b.mp4", "codec/c.mp4"];
    // each case marks that it started, waits a second, and passes only if all three had started by then; the first
    // case is the slowest, so it ends last
    let command = |marks: &Path| {
        std::fs::create_dir_all(marks).unwrap();
        format!("touch '{m}'/$(basename {{file}}); case {{file}} in *a.mp4*) sleep 1.5;; *) sleep 1;; esac; test $(ls '{m}' | wc -l) -eq 3 # ",
                m = marks.display())
    };
    for prefetch in ["0", "3"] {
        let (base, _) = api(&ids, None);
        let dir = tmp(&format!("parallel-{prefetch}"));
        let out = run_ahead(&base, &dir, &command(&dir.join("marks")), &["--parallel", "3", "--prefetch", prefetch]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(r["counts"]["pass"], 3, "all three played at once");
        assert_eq!(ids_of(&r), ids, "results in catalog order");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let at = |id: &str| stdout.find(&format!("PASS    {id}")).unwrap_or_else(|| panic!("{id} not in {stdout}"));
        assert!(at("codec/b.mp4") < at("codec/a.mp4"), "progress is printed as cases finish: {stdout}");
        assert!(stdout.contains("[  1/3] PASS    codec/a.mp4"), "with its place in the catalog: {stdout}");
        let junit = std::fs::read_to_string(dir.join("report.xml")).unwrap();
        assert!(junit.find("codec/a.mp4").unwrap() < junit.find("codec/c.mp4").unwrap(), "JUnit in catalog order");
    }
    // the same command one at a time: the first two cases can't see the others started
    let (base, _) = api(&ids, None);
    let dir = tmp("parallel-1");
    run_ahead(&base, &dir, &command(&dir.join("marks")), &[]);
    assert_eq!(results(&dir)["counts"]["pass"], 1, "only the last one passes");
}

#[test]
fn parallel_stops_at_the_apis_refusal_and_keeps_every_result_in_order() {
    for prefetch in ["0", "3"] {
        // from the 4th request on, every one gets the quota's 429
        let (base, _) = api(&FOUR, Some(Fail { at: 4, status: 429, code: "quota", msg: "Daily quota used up.", repeat: true }));
        let dir = tmp(&format!("parallel-quota-{prefetch}"));
        let out = run_ahead(&base, &dir, "true {file}", &["--parallel", "2", "--prefetch", prefetch]);
        assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(ids_of(&r), FOUR);
        assert!(r["stopped"].as_str().unwrap().contains("429"));
        let left = r["counts"]["skipped"].as_u64().unwrap();
        assert!(left >= 1 && r["counts"]["pass"].as_u64().unwrap() + left == 4, "{r}");
        for x in r["results"].as_array().unwrap().iter().filter(|x| x["status"] == "skipped") {
            assert!(x["checks"][0][2].as_str().unwrap().starts_with("not run: "), "{x}");
        }
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(err.matches("Stopping here").count(), 1, "said once: {err}");
    }
}

#[test]
fn parallel_and_prefetch_are_checked() {
    for bad in [["--parallel", "0"], ["--parallel", "x"], ["--prefetch", "33"], ["--parallel", "65"]] {
        let out = testsrc(&["run", "--player", "cmd", "--command", "true {file}", bad[0], bad[1]], "http://127.0.0.1:9/v1", &[]);
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(bad[0]), "{bad:?}");
    }
}

#[test]
fn the_environment_sets_parallel() {
    let (base, _) = api(&["codec/a.mp4", "codec/b.mp4"], None);
    let dir = tmp("parallel-env");
    let marks = dir.join("marks");
    std::fs::create_dir_all(&marks).unwrap();
    let cmd = format!("touch '{m}'/$(basename {{file}}); sleep 1; test $(ls '{m}' | wc -l) -eq 2 # ", m = marks.display());
    let out = Command::new(env!("CARGO_BIN_EXE_testsrc"))
        .args(["run", "--player", "cmd", "--command", &cmd, "--out"]).arg(dir.join("out"))
        .env("TESTSRC_API", &base).env("TESTSRC_TOKEN", TOKEN).env("TESTSRC_CACHE", dir.join("cache"))
        .env("TESTSRC_PARALLEL", "2").env_remove("TESTSRC_SNAPSHOT").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(results(&dir)["counts"]["pass"], 2);
}

// ---------------------------------------------------------------- review fixes on #250

const SHARED: [&str; 4] = ["hls/shared-a.m3u8", "hls/shared-b.m3u8", "hls/shared-c.m3u8", "hls/shared-d.m3u8"];

#[test]
fn discard_keeps_a_file_until_no_case_needs_it() {
    // every case lists seg.ts: with --discard it is there for each case, and gone when the last one is done
    for (prefetch, parallel) in [("0", "1"), ("3", "1"), ("3", "2"), ("3", "4")] {
        let (base, _) = api(&SHARED, None);
        let dir = tmp(&format!("shared-{prefetch}-{parallel}"));
        let out = run_ahead(&base, &dir, "sleep 0.3; test -s $(dirname {file})/seg.ts && test -s {file}", &["--discard", "--prefetch", prefetch, "--parallel", parallel]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(results(&dir)["counts"]["pass"], 4, "--prefetch {prefetch} --parallel {parallel}: the shared file was there for every case");
        let hls = dir.join("cache/2026-11-06/hls");
        assert!(!hls.join("seg.ts").exists(), "deleted with the last case that needed it");
        for id in SHARED {
            assert!(!dir.join("cache/2026-11-06").join(id).exists(), "{id} deleted");
        }
    }
}

#[test]
fn a_refusal_in_a_fetch_thread_stops_the_rest_and_nothing_after_it_plays() {
    for (prefetch, parallel) in [("3", "1"), ("3", "2"), ("0", "2")] {
        // from the 4th request on, every one gets the quota's 429
        let (base, log) = api(&FOUR, Some(Fail { at: 4, status: 429, code: "quota", msg: "Daily quota used up.", repeat: true }));
        let dir = tmp(&format!("refused-{prefetch}-{parallel}"));
        let out = run_ahead(&base, &dir, "true {file}", &["--prefetch", prefetch, "--parallel", parallel]);
        assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(ids_of(&r), FOUR);
        let statuses: Vec<&str> = r["results"].as_array().unwrap().iter().map(|x| x["status"].as_str().unwrap()).collect();
        let first_skipped = statuses.iter().position(|s| *s == "skipped").expect("a case was not run");
        assert!(statuses[first_skipped..].iter().all(|s| *s == "skipped"), "nothing plays after the refused case: {statuses:?}");
        assert_eq!(r["counts"]["pass"].as_u64().unwrap() + r["counts"]["skipped"].as_u64().unwrap(), 4);
        assert!(r["stopped"].as_str().unwrap().contains("429"));
        for x in r["results"].as_array().unwrap().iter().filter(|x| x["status"] == "skipped") {
            assert!(x["checks"][0][2].as_str().unwrap().starts_with("not run: 429 from "), "{x}");
        }
        // the others stopped asking: no more requests than the threads that were already waiting for an answer
        assert!(log.lock().unwrap().len() <= 3 + 4 + 4, "{} requests", log.lock().unwrap().len());
    }
}

#[test]
fn the_time_limit_under_parallel_stops_cases_that_play_and_those_waiting() {
    for prefetch in ["0", "3"] {
        let (base, _) = api(&FOUR, None);
        let dir = tmp(&format!("limit-parallel-{prefetch}"));
        // 1.8 s: a and b play for 1 s, c and d are cut while they play
        let out = run_ahead(&base, &dir, "sleep 1 # {file}", &["--parallel", "2", "--prefetch", prefetch, "--time-limit", "0.03"]);
        assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(ids_of(&r), FOUR);
        assert_eq!((r["counts"]["pass"].clone(), r["counts"]["skipped"].clone(), r["counts"]["hang"].clone()), (2.into(), 2.into(), 0.into()), "prefetch {prefetch}");
        assert_eq!(r["stopped"], "the time limit of 0.03 minutes was reached");
        assert!(String::from_utf8_lossy(&out.stderr).matches("Stopping here").count() == 1);
    }
}

#[test]
fn retries_under_parallel() {
    let ids = ["codec/a.mp4", "codec/b.mp4", "codec/c.mp4"];
    let (base, _) = api(&ids, None);
    let dir = tmp("retries-parallel");
    let marks = dir.join("marks");
    std::fs::create_dir_all(&marks).unwrap();
    // every case fails the first time it is played and passes the second
    let cmd = format!("m='{}'/$(basename {{file}}); if test -e $m; then exit 0; else touch $m; exit 3; fi # ", marks.display());
    let out = run_ahead(&base, &dir, &cmd, &["--parallel", "3", "--retries", "1"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["counts"]["pass"], 3);
    assert_eq!(ids_of(&r), ids);
    for x in r["results"].as_array().unwrap() {
        assert!(x["checks"].as_array().unwrap().iter().any(|c| c[1] == "retry"), "{x}");
    }
}

#[test]
fn a_cached_fact_sheet_that_doesnt_parse_is_fetched_again_not_read_as_empty() {
    let ids = ["codec/a.mp4", "duration/long-5m.mp4"];
    let (base, log) = api(&ids, None);
    let dir = tmp("badfacts");
    for id in ids {
        let f = dir.join("cache/2026-11-06").join(format!("{id}.facts.json"));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "").unwrap(); // a sheet cut off to nothing
    }
    let out = run_ahead(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["held_back"], serde_json::json!(["duration/long-5m.mp4"]), "the long case is still held back");
    assert_eq!(gets_of(&log, "/v1/files/duration/long-5m.mp4"), 0);
}

#[test]
fn two_runs_on_one_cache_at_once_both_succeed() {
    let (base, _) = api(&FOUR, None);
    let dir = tmp("shared-cache");
    let spawn = |tag: &str| {
        Command::new(env!("CARGO_BIN_EXE_testsrc"))
            .args(["fetch"]).args(FOUR)
            .env("TESTSRC_API", &base).env("TESTSRC_TOKEN", TOKEN).env("TESTSRC_CACHE", dir.join("cache")).env_remove("TESTSRC_SNAPSHOT")
            .env("TAG", tag).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().unwrap()
    };
    let (a, b) = (spawn("a"), spawn("b"));
    for c in [a, b] {
        let out = c.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    }
    assert_eq!(part_files(&dir), Vec::<String>::new());
    for id in FOUR {
        let body = std::fs::read(dir.join("cache/2026-11-06").join(id)).unwrap();
        assert_eq!(body, format!("media of {id}").into_bytes());
    }
}

#[test]
fn fast_with_parallel_gives_the_statuses_fast_gives_alone() {
    // b fails, the others pass; the cmd player is never taken off the clock, so nothing is unsynced, but the flag
    // reaches the run, its results.json and its summary
    let command = "case {file} in *b.mp4*) false;; *) true;; esac # ";
    let statuses = |r: &serde_json::Value| r["results"].as_array().unwrap().iter()
        .map(|c| (c["id"].as_str().unwrap().to_string(), c["status"].as_str().unwrap().to_string())).collect::<Vec<_>>();
    let mut seen = vec![];
    for (name, extra) in [("fast-1", vec!["--fast"]), ("fast-2", vec!["--fast", "--parallel", "2"]),
                          ("fast-3", vec!["--fast", "--parallel", "3", "--prefetch", "2", "--retries", "1"])] {
        let (base, _) = api(&CASES, None);
        let dir = tmp(name);
        let out = run_ahead(&base, &dir, command, &extra);
        assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(r["fast"], true);
        assert_eq!(r["unsynced"], 0);
        assert!(std::fs::read_to_string(dir.join("summary.md")).unwrap().contains("Fast mode:"));
        seen.push(statuses(&r));
    }
    assert_eq!(seen[0], vec![("codec/a.mp4".into(), "pass".into()), ("codec/b.mp4".into(), "fail".into()), ("codec/c.mp4".into(), "pass".into())]);
    assert_eq!(seen[0], seen[1], "--parallel changes no status");
    assert_eq!(seen[0], seen[2], "nor do retries and prefetch");
    // off by default
    let (base, _) = api(&CASES, None);
    let dir = tmp("fast-off");
    run_ahead(&base, &dir, command, &["--parallel", "2"]);
    assert_eq!(results(&dir)["fast"], false);
}

// --evidence: a folder for each case that doesn't pass, and none for one that does
const FAILS_B: &str = "echo decode failed >&2; echo token tsk_ABCDEFGHIJKLMNOPQRSTUV >&2; test \"$(basename {file})\" != b.mp4";

#[test]
fn evidence_is_written_for_a_failing_case_only_and_never_holds_the_token() {
    let (base, _) = api(&CASES, None);
    let dir = tmp("evidence");
    let out = run(&base, &dir, FAILS_B, &["--evidence"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let bundle = dir.join("out/evidence/codec/b.mp4");
    for f in ["README.md", "facts.json", "events.ndjson", "player.log"] {
        assert!(bundle.join(f).is_file(), "{f}");
    }
    assert!(!dir.join("out/evidence/codec/a.mp4").exists() && !dir.join("out/evidence/codec/c.mp4").exists(), "the cases that passed have none");
    assert!(!bundle.join("frames").exists(), "no player, no pictures");
    let md = std::fs::read_to_string(bundle.join("README.md")).unwrap();
    assert!(md.contains("# codec/b.mp4") && md.contains("decode failed") && md.contains("Snapshot: 2026-11-06"), "{md}");
    assert!(md.contains("cache/2026-11-06/codec/b.mp4") && md.contains("sha256: `"), "{md}");
    // the facts as cached
    let facts: serde_json::Value = serde_json::from_slice(&std::fs::read(bundle.join("facts.json")).unwrap()).unwrap();
    assert_eq!(facts["id"], "codec/b.mp4");
    // nothing in the bundle has the token, the one the run used or one in the player's output
    for f in ["README.md", "facts.json", "events.ndjson", "player.log"] {
        let t = std::fs::read_to_string(bundle.join(f)).unwrap();
        assert!(!t.contains(TOKEN) && !t.contains("tsk_ABCDEFGHIJKLMNOPQRSTUV"), "{f}: {t}");
    }
    assert!(std::fs::read_to_string(bundle.join("player.log")).unwrap().contains("<token removed>"));
    // the results say the same as without evidence
    assert_eq!(results(&dir)["counts"]["fail"], 1);
    assert_eq!(results(&dir)["counts"]["pass"], 2);
    assert!(!dir.join("out/events/codec/b.mp4.ndjson.shots").exists(), "the player process's leftovers are gone");
}

#[test]
fn without_evidence_nothing_is_written_and_the_environment_variable_turns_it_on() {
    let (base, _) = api(&CASES, None);
    let dir = tmp("noevidence");
    run(&base, &dir, FAILS_B, &[]);
    assert!(!dir.join("out/evidence").exists());
    let dir = tmp("evidence-env");
    let o = run_env(&base, &dir, FAILS_B, &["--prefetch", "0"], &[], &[("TESTSRC_EVIDENCE", "1")]);
    assert!(dir.join("out/evidence/codec/b.mp4/README.md").is_file(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_case_that_passes_on_a_retry_leaves_no_bundle() {
    let (base, _) = api(&["codec/a.mp4"], None);
    let dir = tmp("evidence-retry");
    let mark = dir.join("mark");
    let cmd = format!("if test -f '{0}'; then exit 0; else touch '{0}'; echo first try failed >&2; exit 3; fi", mark.display());
    let out = run(&base, &dir, &cmd, &["--evidence", "--retries", "1"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(results(&dir)["counts"]["pass"], 1);
    assert!(!dir.join("out/evidence/codec/a.mp4").exists());
}

#[test]
fn a_failing_case_that_keeps_failing_on_retries_has_one_bundle_of_the_last_run() {
    let (base, _) = api(&["codec/b.mp4"], None);
    let dir = tmp("evidence-retries");
    let out = run(&base, &dir, "echo again >&2; exit 4", &["--evidence", "--retries", "2"]);
    assert_eq!(out.status.code(), Some(1));
    let md = std::fs::read_to_string(dir.join("out/evidence/codec/b.mp4/README.md")).unwrap();
    assert!(md.contains("exit code 4"), "{md}");
}

#[test]
fn the_time_limit_doesnt_wait_for_a_download_in_progress_and_leaves_no_file_under_discard() {
    // b's file takes ~10 s to arrive: the run ends at its time limit (1.8 s) while the fetch thread is mid-download
    let ids = ["codec/a.mp4", "codec/slow-b.mp4", "codec/c.mp4"];
    for parallel in ["1", "2"] {
        let (base, _) = api(&ids, None);
        let dir = tmp(&format!("limit-slow-{parallel}"));
        let t = std::time::Instant::now();
        let out = run_ahead(&base, &dir, "true {file}", &["--discard", "--parallel", parallel, "--time-limit", "0.03"]);
        assert!(t.elapsed() < std::time::Duration::from_secs(6), "parallel {parallel}: ended after {:?}", t.elapsed());
        assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
        let r = results(&dir);
        assert_eq!(ids_of(&r), ids);
        assert_eq!(r["results"][0]["status"], "pass");
        assert_eq!(r["results"][1]["status"], "skipped", "b was never downloaded: not run");
        assert_eq!(r["stopped"], "the time limit of 0.03 minutes was reached");
        let cache = dir.join("cache/2026-11-06");
        for id in ids {
            assert!(!cache.join(id).exists(), "{id}: nothing is left of it");
        }
        assert_eq!(part_files(&dir), Vec::<String>::new(), "no partial file");
    }
}

#[test]
fn a_short_file_that_starts_late_is_not_held_back_though_its_last_timestamp_is_an_hour_out() {
    let ids = ["codec/a.mp4", "edge/late-first-frame.mp4", "duration/long-5m.mp4"];
    let (base, _) = api(&ids, None);
    let dir = tmp("late");
    let out = run(&base, &dir, "true {file}", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r = results(&dir);
    assert_eq!(r["held_back"], serde_json::json!(["duration/long-5m.mp4"]), "only the long one");
    assert_eq!(r["counts"]["pass"], 2);
}
