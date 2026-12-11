//! Results: one line per case on the console, results.json, JUnit XML, and a table in the GitHub Actions
//! run summary when $GITHUB_STEP_SUMMARY is set.

use serde_json::{json, Value};
use testsrc_core::Line;

pub struct CaseResult {
    pub id: String,
    pub status: &'static str,
    pub wall: f64,
    pub player: Option<String>,
    pub checks: Vec<Line>,
    /// For a case that didn't pass: the tail of the player's log and what else it reported (`trace`), so the
    /// failure can be read without the events folder. Null otherwise.
    pub trace: Value,
    /// On the lock file's list of expected failures: reported, but a failure doesn't fail the run
    pub expected: bool,
    /// Played off the clock (`--fast`: the case has no timing check). Absent in real time.
    pub unsynced: bool,
}

impl CaseResult {
    /// The first failing check, or for a pass the first warning ("warning: ..."): what the console line shows.
    pub fn first_failure(&self) -> String {
        self.checks.iter().find(|l| l.status.name() == "FAIL").map(|l| format!("{}: {}", l.what, l.detail))
            .or_else(|| self.warnings().first().map(|w| format!("warning: {w}")))
            .unwrap_or_default()
    }

    /// The checks that warn ("what: detail"): a case passes with them, and the reports name it (partial playback of
    /// a file a player may refuse, error lines in the log).
    pub fn warnings(&self) -> Vec<String> {
        self.checks.iter().filter(|l| l.status.name() == "WARN").map(|l| format!("{}: {}", l.what, l.detail)).collect()
    }

    pub fn to_json(&self) -> Value {
        let checks: Vec<Value> = self.checks.iter().map(|l| json!([l.status.name(), l.what, l.detail])).collect();
        let mut v = json!({"id": self.id, "status": self.status, "wall": self.wall, "checks": checks});
        if let Some(p) = &self.player {
            v["player"] = p.clone().into();
        }
        let w = self.warnings();
        if !w.is_empty() {
            v["warnings"] = w.into();
        }
        if self.expected {
            v["expected"] = true.into();
        }
        if self.unsynced {
            v["realtime"] = false.into();
        }
        if let Some(t) = self.trace.as_object() {
            for (k, x) in t {
                v[k] = x.clone();
            }
        }
        v
    }
}

impl CaseResult {
    /// A result as to_json wrote it (results.json), for `testsrc merge`. The warnings are derived from the checks, and
    /// `log` and `events` are the trace of a case that didn't pass.
    pub fn from_json(v: &Value) -> Result<CaseResult, String> {
        let id = v["id"].as_str().ok_or("a result without an id")?.to_string();
        let status = v["status"].as_str().and_then(|s| STATUSES.iter().find(|k| **k == s)).ok_or_else(|| format!("{id}: unknown status {}", v["status"]))?;
        let mut checks = vec![];
        for c in v["checks"].as_array().into_iter().flatten() {
            let s = match c[0].as_str() {
                Some("PASS") => testsrc_core::Status::Pass,
                Some("WARN") => testsrc_core::Status::Warn,
                Some("FAIL") => testsrc_core::Status::Fail,
                Some("INFO") => testsrc_core::Status::Info,
                _ => return Err(format!("{id}: a check with status {}", c[0])),
            };
            checks.push(Line { status: s, what: c[1].as_str().unwrap_or("").into(), detail: c[2].as_str().unwrap_or("").into() });
        }
        let mut trace = serde_json::Map::new();
        for k in ["log", "events"] {
            if !v[k].is_null() {
                trace.insert(k.into(), v[k].clone());
            }
        }
        Ok(CaseResult { id, status, wall: v["wall"].as_f64().unwrap_or(0.0), player: v["player"].as_str().map(String::from), checks,
                        trace: if trace.is_empty() { Value::Null } else { Value::Object(trace) }, expected: v["expected"] == true, unsynced: v["realtime"] == false })
    }
}

/// How many of the player's last log lines a failed case keeps, and how long each may be.
pub const LOG_LINES: usize = 20;
const LOG_CHARS: usize = 300;

/// The last LOG_LINES non-empty lines of a text, each cut to LOG_CHARS.
pub fn tail(lines: impl DoubleEndedIterator<Item = String>) -> Vec<String> {
    let mut t: Vec<String> = lines.rev().map(|l| l.trim_end().to_string()).filter(|l| !l.trim().is_empty())
        .take(LOG_LINES).map(|l| testsrc_core::pyfmt::prefix(&l, LOG_CHARS).to_string()).collect();
    t.reverse();
    t
}

/// What a failed case keeps of its events: `log`, the tail of the player's log lines, and `events`, everything else
/// in order with the frames folded into one `{"t": "frames", "count", "first", "last"}` where they started.
pub fn trace(events: &[Value]) -> Value {
    let log = tail(events.iter().filter(|e| e["t"] == "log").filter_map(|e| e["msg"].as_str()).map(String::from)
        .collect::<Vec<_>>().into_iter());
    let frames: Vec<&Value> = events.iter().filter(|e| e["t"] == "frame").collect();
    let mut rest = vec![];
    for e in events {
        match e["t"].as_str() {
            Some("log") => {}
            Some("frame") => {
                if std::ptr::eq(e, frames[0]) {
                    rest.push(json!({"t": "frames", "count": frames.len(), "first": frames[0]["pts"],
                                     "last": frames[frames.len() - 1]["pts"]}));
                }
            }
            _ => rest.push(e.clone()),
        }
    }
    if frames.is_empty() {
        rest.push(json!({"t": "frames", "count": 0}));
    }
    json!({"log": log, "events": rest})
}

/// The cases that passed with warnings.
pub fn warned(results: &[CaseResult]) -> Vec<&CaseResult> {
    results.iter().filter(|r| r.status == "pass" && !r.warnings().is_empty()).collect()
}

/// The cases that failed, crashed or hung and weren't expected to: what fails the run.
pub fn broke(results: &[CaseResult]) -> impl Iterator<Item = &CaseResult> {
    results.iter().filter(|r| matches!(r.status, "fail" | "crash" | "hang") && !r.expected)
}

/// The cases on the expected list that failed as expected.
pub fn expected_failures(results: &[CaseResult]) -> Vec<&CaseResult> {
    results.iter().filter(|r| r.expected && matches!(r.status, "fail" | "crash" | "hang")).collect()
}

/// The cases on the expected list that passed: to take off it.
pub fn now_passing(results: &[CaseResult]) -> Vec<&CaseResult> {
    results.iter().filter(|r| r.expected && r.status == "pass").collect()
}

/// The detail of a held-back case's one check; held_back() finds them by it
const HELD: &str = "held back: ";

/// A long case a default run left out (main.rs): skipped, with why, so no report reads it as played
pub fn held_back_result(id: &str, secs: f64) -> CaseResult {
    CaseResult { id: id.into(), status: "skipped", wall: 0.0, player: None, trace: Value::Null, expected: false, unsynced: false,
                 checks: vec![Line { status: testsrc_core::Status::Info, what: "run".into(),
                                     detail: format!("{HELD}the source lasts {}, longer than {} s. {HOW_TO_INCLUDE}", length(secs), crate::api::LONG_SECS) }] }
}

/// How to play the cases a default run holds back
pub const HOW_TO_INCLUDE: &str = "Include them with --long (long: true in the action), or name a case by its full id.";

/// "5 h", "30 min", "150 s": a length in the way people say it
pub fn length(secs: f64) -> String {
    let n = |x: f64| if (x - x.round()).abs() < 0.05 { format!("{}", x.round()) } else { format!("{x:.1}") };
    if secs >= 3600.0 { format!("{} h", n(secs / 3600.0)) } else if secs >= 600.0 || (secs >= 60.0 && secs % 60.0 == 0.0) { format!("{} min", n(secs / 60.0)) } else { format!("{} s", n(secs)) }
}

/// The cases a default run held back because their source is long
pub fn held_back(results: &[CaseResult]) -> Vec<&CaseResult> {
    results.iter().filter(|r| r.status == "skipped" && r.checks.first().is_some_and(|l| l.detail.starts_with(HELD))).collect()
}

/// "3 held back (longer than 120 s)": the count, as the console, the summary and results.json say it
pub fn held_back_line(n: usize) -> String {
    format!("{n} held back (longer than {} s)", crate::api::LONG_SECS)
}

pub const STATUSES: [&str; 5] = ["pass", "fail", "crash", "hang", "skipped"];

/// How many cases ended each way, then how many of the passes have warnings ("with warnings"), and how many of the
/// failures were on the expected list ("expected failures") and how many on it passed ("expected but passed"):
/// the console's closing line and results.json's counts.
pub fn counts(results: &[CaseResult]) -> Vec<(&'static str, usize)> {
    let mut c: Vec<_> = STATUSES.iter().map(|&s| (s, results.iter().filter(|r| r.status == s).count())).collect();
    c.push(("with warnings", warned(results).len()));
    c.push(("expected failures", expected_failures(results).len()));
    c.push(("expected but passed", now_passing(results).len()));
    c.push(("held back", held_back(results).len()));
    c
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn junit(results: &[CaseResult], suite: &str) -> String {
    let fails = broke(results).count();
    let mut out = format!("<testsuite name=\"{}\" tests=\"{}\" failures=\"{fails}\">\n", xml(suite), results.len());
    for r in results {
        out += &format!("  <testcase classname=\"{}\" name=\"{}\" time=\"{}\">\n", xml(suite), xml(&r.id), r.wall);
        let text: String = r.checks.iter().map(|l| format!("{:4}  {:12} {}", l.status.name(), l.what, l.detail)).collect::<Vec<_>>().join("\n");
        match r.status {
            "skipped" => out += &format!("    <skipped message=\"{}\"/>\n", xml(&r.checks[0].detail)),
            // an expected failure is reported as skipped, so a JUnit reader doesn't fail the build on it
            s if r.expected && s != "pass" => {
                out += &format!("    <skipped message=\"{}\"/>\n    <system-out>{}</system-out>\n",
                                xml(&format!("expected failure: {s}: {}", r.first_failure())), xml(&text));
            }
            "pass" => out += &format!("    <system-out>{}</system-out>\n", xml(&text)),
            s => {
                let first = r.checks.iter().find(|l| l.status.name() == "FAIL").map(|l| l.detail.as_str()).unwrap_or(s);
                out += &format!("    <failure message=\"{}\">{}</failure>\n", xml(&format!("{s}: {first}")), xml(&text));
            }
        }
        out += "  </testcase>\n";
    }
    out + "</testsuite>\n"
}

/// Markdown for the GitHub Actions run summary: counts and what was tested (`tested`: the commit, the versions),
/// then what didn't pass with its first failure.
pub fn github_summary(results: &[CaseResult], player: &str, snapshot: &str, tested: &str) -> String {
    let c = counts(results);
    let line: Vec<String> = c.iter().filter(|(_, n)| *n > 0).map(|(s, n)| format!("{n} {s}")).collect();
    let mut md = format!("### testsrc: {player}, snapshot {snapshot}\n\n{}\n\n", line.join(", "));
    if !tested.is_empty() {
        md += &format!("{}\n\n", tested.replace('|', "\\|"));
    }
    let held = held_back(results);
    if !held.is_empty() {
        md += &format!("**{}, not played:** {}. {HOW_TO_INCLUDE}\n\n", held_back_line(held.len()),
                       held.iter().map(|r| format!("`{}`", r.id)).collect::<Vec<_>>().join(", "));
    }
    let w = warned(results);
    if !w.is_empty() {
        md += &format!("**{} passed with warnings**\n\n| Case | Warning |\n| --- | --- |\n", w.len());
        for r in w {
            md += &format!("| `{}` | {} |\n", r.id, r.warnings().join("; ").replace('|', "\\|"));
        }
        md += "\n";
    }
    let table = |rows: &[&CaseResult]| {
        let mut t = String::from("| Case | Result | First failure |\n| --- | --- | --- |\n");
        for r in rows {
            t += &format!("| `{}` | {} | {} |\n", r.id, r.status, r.first_failure().replace('|', "\\|"));
        }
        t + "\n"
    };
    let bad: Vec<&CaseResult> = broke(results).collect();
    if !bad.is_empty() {
        md += &table(&bad);
    }
    let now = now_passing(results);
    if !now.is_empty() {
        md += &format!("**{} now pass{}, though on the lock file's expected failures:** {}. Take {} off the list, so a new \
failure there fails the job.\n\n", now.len(), if now.len() == 1 { "es" } else { "" },
                       now.iter().map(|r| format!("`{}`", r.id)).collect::<Vec<_>>().join(", "), if now.len() == 1 { "it" } else { "them" });
    }
    let xf = expected_failures(results);
    if !xf.is_empty() {
        md += &format!("<details><summary>{} expected failures, listed in the lock file: they don't fail the job</summary>\n\n{}</details>\n\n",
                       xf.len(), table(&xf));
    }
    let passed: Vec<String> = results.iter().filter(|r| r.status == "pass").map(|r| format!("`{}`", r.id)).collect();
    if !passed.is_empty() {
        md += &format!("<details><summary>{} passed</summary>\n\n{}\n</details>\n", passed.len(), passed.join(", "));
    }
    md
}

/// UTC time as 2026-10-30T12:34:56Z, without a date library.
pub fn utc_now() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let (days, rem) = (s.div_euclid(86400), s.rem_euclid(86400));
    // civil_from_days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_case_played_off_the_clock_says_so() {
        let mut c = CaseResult { id: "a".into(), status: "pass", wall: 1.0, player: None, checks: vec![], trace: Value::Null, expected: false, unsynced: false };
        assert!(c.to_json().get("realtime").is_none(), "real time is the default and isn't written");
        c.unsynced = true;
        assert_eq!(c.to_json()["realtime"], false);
        assert!(CaseResult::from_json(&c.to_json()).unwrap().unsynced, "kept through testsrc merge");
        c.unsynced = false;
        assert!(!CaseResult::from_json(&c.to_json()).unwrap().unsynced);
    }

    use super::*;
    use testsrc_core::Status;

    fn r(id: &str, status: &'static str, checks: Vec<(Status, &str, &str)>) -> CaseResult {
        CaseResult { id: id.into(), status, wall: 6.2, player: Some("p".into()), trace: Value::Null, expected: false, unsynced: false,
                     checks: checks.into_iter().map(|(s, w, d)| Line { status: s, what: w.into(), detail: d.into() }).collect() }
    }

    fn sample() -> Vec<CaseResult> {
        vec![
            r("hls/ts.m3u8", "fail", vec![(Status::Pass, "run", "exit code 0"), (Status::Fail, "frames", "179/180 frames shown, missing 179")]),
            r("codec/h264-aac.mp4", "pass", vec![(Status::Pass, "run", "exit code 0")]),
            r("subs/sidecar.srt", "skipped", vec![(Status::Info, "run", "subtitle sidecar: not played on its own")]),
            r("x/<a&b>.mp4", "crash", vec![(Status::Fail, "run", "player process ended with a signal: |x|")]),
            r("damage/x-truncated-10.mp4", "pass", vec![(Status::Pass, "run", "exit code 0"),
              (Status::Warn, "frames", "partial playback, ended cleanly: 90/180 frames played, missing 90-179")]),
        ]
    }

    #[test]
    fn warnings_are_in_the_json_the_console_and_the_summary() {
        let s = sample();
        let j = s[4].to_json();
        assert_eq!(j["status"], "pass");
        assert_eq!(j["warnings"][0], "frames: partial playback, ended cleanly: 90/180 frames played, missing 90-179");
        assert!(s[1].to_json().get("warnings").is_none());
        // the console: the case's line shows its warning, the closing line counts them
        assert_eq!(s[4].first_failure(), "warning: frames: partial playback, ended cleanly: 90/180 frames played, missing 90-179");
        assert_eq!(s[1].first_failure(), "");
        assert!(counts(&s).contains(&("with warnings", 1)));
        assert!(counts(&s[..2]).contains(&("with warnings", 0)));
        let md = github_summary(&s, "mpv 0.41.0", "2026-11-11", "");
        assert!(md.contains("**1 passed with warnings**\n\n| Case | Warning |"));
        assert!(md.contains("| `damage/x-truncated-10.mp4` | frames: partial playback, ended cleanly: 90/180 frames played, missing 90-179 |"));
    }

    #[test]
    fn a_failed_case_keeps_the_tail_of_its_log_and_its_events_with_the_frames_folded() {
        let mut ev = vec![json!({"t": "meta", "player": "libvlc 3.0.24"})];
        ev.extend((0..30).map(|i| json!({"t": "log", "level": "error", "msg": format!("line {i}")})));
        ev.extend((0..5).map(|i| json!({"t": "frame", "pts": i as f64 / 25.0, "code": i})));
        ev.push(json!({"t": "log", "level": "error", "msg": "  "}));
        ev.push(json!({"t": "log", "level": "error", "msg": "x".repeat(400)}));
        ev.push(json!({"t": "exit", "code": 0, "wall": 1.5}));
        let t = trace(&ev);
        let log = t["log"].as_array().unwrap();
        assert_eq!(log.len(), LOG_LINES);
        assert_eq!(log[0], "line 11", "the last lines, oldest first, blank ones left out");
        assert_eq!(log[LOG_LINES - 1].as_str().unwrap().len(), 300);
        assert_eq!(t["events"], json!([{"t": "meta", "player": "libvlc 3.0.24"},
                                       {"t": "frames", "count": 5, "first": 0.0, "last": 0.16},
                                       {"t": "exit", "code": 0, "wall": 1.5}]));
        // no frame at all says so
        let none = trace(&[json!({"t": "exit", "code": 1})]);
        assert_eq!(none["events"], json!([{"t": "exit", "code": 1}, {"t": "frames", "count": 0}]));
        assert_eq!(none["log"], json!([]));
        // to_json puts them beside the checks; a pass has none
        let mut f = r("a.mp4", "fail", vec![(Status::Fail, "frames", "none")]);
        f.trace = t;
        assert_eq!(f.to_json()["log"][0], "line 11");
        assert!(f.to_json()["events"].is_array());
        assert!(sample()[1].to_json().get("log").is_none());
    }

    #[test]
    fn expected_failures_are_reported_but_dont_count_as_broken() {
        let mut s = sample();
        s[0].expected = true; // hls/ts.m3u8 fails, as expected
        s[1].expected = true; // codec/h264-aac.mp4 passes, though expected to fail
        assert_eq!(broke(&s).map(|r| r.id.as_str()).collect::<Vec<_>>(), ["x/<a&b>.mp4"]);
        assert!(counts(&s).contains(&("expected failures", 1)) && counts(&s).contains(&("expected but passed", 1)));
        assert_eq!(s[0].to_json()["expected"], true);
        assert!(s[3].to_json().get("expected").is_none());
        let x = junit(&s, "t");
        assert!(x.contains("failures=\"1\""));
        assert!(x.contains("<skipped message=\"expected failure: fail: frames: 179/180 frames shown, missing 179\"/>"));
        let md = github_summary(&s, "p", "2026-11-11", "");
        assert!(md.contains("**1 now passes, though on the lock file's expected failures:** `codec/h264-aac.mp4`. Take it off"));
        assert!(md.contains("<details><summary>1 expected failures, listed in the lock file: they don't fail the job</summary>\n\n| Case |"));
        // the table of what broke has the crash only
        let broken = md.split("<details>").next().unwrap();
        assert!(broken.contains("| `x/<a&b>.mp4` | crash |") && !broken.contains("| `hls/ts.m3u8` |"));
        s[0].expected = false;
        s[1].expected = false;
        assert!(!github_summary(&s, "p", "2026-11-11", "").contains("expected"));
    }

    #[test]
    fn junit_report() {
        let x = junit(&sample(), "testsrc libvlc");
        assert!(x.starts_with("<testsuite name=\"testsrc libvlc\" tests=\"5\" failures=\"2\">\n"));
        assert!(x.contains("<failure message=\"fail: 179/180 frames shown, missing 179\">"));
        assert!(x.contains("<skipped message=\"subtitle sidecar: not played on its own\"/>"));
        assert!(x.contains("name=\"x/&lt;a&amp;b&gt;.mp4\""));
        assert!(x.ends_with("</testsuite>\n"));
    }

    #[test]
    fn summary_lists_what_did_not_pass() {
        let md = github_summary(&sample(), "libvlc 3.0.24", "2026-10-29", "Tested: commit 0123abc (main), runner 0.2.2 on linux x86_64");
        assert!(md.starts_with("### testsrc: libvlc 3.0.24, snapshot 2026-10-29\n\n2 pass, 1 fail, 1 crash, 1 skipped, 1 with warnings\n\n\
                                Tested: commit 0123abc (main), runner 0.2.2 on linux x86_64\n\n"));
        assert!(md.contains("| `hls/ts.m3u8` | fail | frames: 179/180 frames shown, missing 179 |"));
        assert!(md.contains(r"ended with a signal: \|x\|")); // pipes escaped inside the table
        assert!(md.contains("<details><summary>2 passed</summary>"));
    }

    #[test]
    fn counts_in_order() {
        assert_eq!(counts(&sample()), vec![("pass", 2), ("fail", 1), ("crash", 1), ("hang", 0), ("skipped", 1), ("with warnings", 1),
                                           ("expected failures", 0), ("expected but passed", 0), ("held back", 0)]);
    }

    #[test]
    fn held_back_cases_are_skipped_and_counted_apart() {
        let mut s = sample();
        s.push(held_back_result("edge/long-file.flac", 18000.0));
        s.push(held_back_result("duration/x.mp4", 1800.0));
        assert!(counts(&s).contains(&("held back", 2)) && counts(&s).contains(&("skipped", 3)));
        // a plain skipped case isn't one of them
        assert_eq!(held_back(&s).iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["edge/long-file.flac", "duration/x.mp4"]);
        assert_eq!(s[5].checks[0].detail, "held back: the source lasts 5 h, longer than 120 s. Include them with --long (long: true in the action), or name a case by its full id.");
        assert_eq!(held_back_line(2), "2 held back (longer than 120 s)");
        let md = github_summary(&s, "p", "2026-11-11", "");
        assert!(md.contains("**2 held back (longer than 120 s), not played:** `edge/long-file.flac`, `duration/x.mp4`. Include them with --long"));
        assert!(!github_summary(&sample(), "p", "2026-11-11", "").contains("held back"));
        assert_eq!(junit(&s, "t").matches("<skipped message=\"held back: ").count(), 2);
        assert_eq!([length(5.0), length(150.0), length(300.0), length(1800.0), length(18000.0), length(90.0)], ["5 s", "150 s", "5 min", "30 min", "5 h", "90 s"]);
    }

    #[test]
    fn a_result_survives_results_json() {
        let mut all = sample();
        all.push(held_back_result("duration/x.mp4", 1800.0));
        all[0].expected = true;
        all[0].trace = trace(&[json!({"t": "log", "level": "error", "msg": "boom"}), json!({"t": "exit", "code": 1})]);
        for r in &all {
            let j = r.to_json();
            let back = CaseResult::from_json(&j).unwrap();
            assert_eq!(back.to_json(), j, "{}", r.id);
            assert_eq!((back.status, back.expected, back.wall), (r.status, r.expected, r.wall));
        }
        assert!(CaseResult::from_json(&json!({"id": "a", "status": "bogus"})).is_err());
        assert!(CaseResult::from_json(&json!({"status": "pass"})).is_err());
    }

    #[test]
    fn utc_format() {
        let t = utc_now();
        assert_eq!(t.len(), 20);
        assert!(t.starts_with("20") && t.ends_with('Z') && &t[10..11] == "T");
    }
}
