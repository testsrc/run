//! `testsrc merge`: the results.json of a run split with `--shard i/n`, joined into the one a whole run would have
//! written. The results go back in the order the run had (each shard records where its cases stood in the selection),
//! the counts are recounted from them, `started` is the earliest and `finished` the latest, and `stopped` is set when
//! any part stopped. Parts that don't belong together are refused: another runner, snapshot, engine or player version,
//! a case in two parts, a shard missing, or cases missing from the selection.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::report::{self, CaseResult};

pub struct Merged {
    pub doc: Value,
    pub results: Vec<CaseResult>,
    /// Said, not refused: parts of other commits, say
    pub warnings: Vec<String>,
}

/// What a doc says about a field, as text for a message
fn show(v: &Value) -> String {
    v.as_str().map(String::from).unwrap_or_else(|| v.to_string())
}

/// The parts (`names[k]` is where `docs[k]` was read from) as one run, or why they can't be one.
pub fn merge(names: &[String], docs: &[Value]) -> Result<Merged, String> {
    if docs.is_empty() {
        return Err("merge needs at least one results.json".into());
    }
    let mut parts: Vec<Vec<CaseResult>> = vec![];
    for (name, d) in names.iter().zip(docs) {
        let list = d["results"].as_array().ok_or_else(|| format!("{name}: no results list: is it a results.json?"))?;
        parts.push(list.iter().map(|r| CaseResult::from_json(r).map_err(|e| format!("{name}: {e}"))).collect::<Result<_, _>>()?);
    }

    // what must agree. The engine and the player's name are only judged between parts where a case reached the player:
    // a part that played nothing (an empty shard) has the bare name
    let same = |field: &str, only: &dyn Fn(usize) -> bool| -> Result<(), String> {
        let mut first: Option<(usize, &Value)> = None;
        for (k, d) in docs.iter().enumerate().filter(|(k, _)| only(*k)) {
            match first {
                None => first = Some((k, &d[field])),
                Some((j, v)) if *v != d[field] => {
                    return Err(format!("the results differ in {field}: {} in {}, {} in {}", show(v), names[j], show(&d[field]), names[k]));
                }
                _ => {}
            }
        }
        Ok(())
    };
    let played: Vec<bool> = parts.iter().map(|p| p.iter().any(|r| r.player.is_some())).collect();
    same("runner", &|_| true)?;
    same("snapshot", &|_| true)?;
    same("player_version", &|_| true)?;
    for field in ["set", "exclude", "long", "expected"] {
        same(field, &|_| true)?;
    }
    same("engine", &|k| played[k])?;
    same("player", &|k| played[k])?;

    // shards: all of them, once each, from one selection
    let sharded: Vec<bool> = docs.iter().map(|d| d["shard"].is_string()).collect();
    if sharded.iter().any(|s| *s) {
        if let Some(k) = sharded.iter().position(|s| !s) {
            return Err(format!("{} is not a shard of a run, though others are", names[k]));
        }
        let mut seen: HashMap<u32, &str> = HashMap::new();
        let mut n = 0;
        let mut first_file = "";
        for (name, d) in names.iter().zip(docs) {
            let s = crate::shard::parse(d["shard"].as_str().unwrap_or("")).map_err(|e| format!("{name}: {e}"))?;
            if n != 0 && n != s.n {
                return Err(format!("the shards are of different splits: {first_file} is of {n} and {name} of {}", s.n));
            }
            if n == 0 {
                first_file = name;
            }
            n = s.n;
            if let Some(other) = seen.insert(s.i, name) {
                return Err(format!("shard {}/{n} is in two files: {other} and {name}", s.i));
            }
        }
        let missing: Vec<String> = (1..=n).filter(|i| !seen.contains_key(i)).map(|i| format!("{i}/{n}")).collect();
        if !missing.is_empty() {
            return Err(format!("shard{} {} missing: merge needs all {n}", if missing.len() == 1 { "" } else { "s" }, missing.join(", ")));
        }
        same("selected", &|_| true)?;
        let selected = docs[0]["selected"].as_u64();
        let total: usize = parts.iter().map(Vec::len).sum();
        if let Some(sel) = selected.filter(|s| *s as usize != total) {
            return Err(format!("the shards hold {total} cases, but the run selected {sel}"));
        }
    }

    // a case in two parts
    let mut owner: HashMap<&str, &str> = HashMap::new();
    for (name, part) in names.iter().zip(&parts) {
        for r in part {
            if let Some(other) = owner.insert(&r.id, name) {
                return Err(if other == name { format!("{} is twice in {name}", r.id) } else { format!("{} is in two files: {other} and {name}", r.id) });
            }
        }
    }

    // the run's order: by each case's place in the selection when every part says it, else part after part
    let places: Option<Vec<Vec<u64>>> = docs.iter().zip(&parts).map(|(d, p)| {
        let v: Vec<u64> = d["positions"].as_array()?.iter().filter_map(Value::as_u64).collect();
        (v.len() == p.len() && d["positions"].as_array()?.len() == p.len()).then_some(v)
    }).collect();
    if places.is_none() && sharded.iter().any(|s| *s) {
        return Err("a shard's results.json lacks the places of its cases (positions): it was not written by this runner's --shard".into());
    }
    let mut all: Vec<(u64, CaseResult)> = vec![];
    let mut next = 0;
    for (k, part) in parts.into_iter().enumerate() {
        for (j, r) in part.into_iter().enumerate() {
            all.push((places.as_ref().map_or(next, |p| p[k][j]), r));
            next += 1;
        }
    }
    if places.is_some() {
        all.sort_by_key(|(at, _)| *at);
        let ats: HashSet<u64> = all.iter().map(|(at, _)| *at).collect();
        if ats.len() != all.len() {
            return Err("two cases hold the same place in the selection: the shards are of different runs".into());
        }
    }
    let results: Vec<CaseResult> = all.into_iter().map(|(_, r)| r).collect();

    let first = |field: &str| docs.iter().map(|d| &d[field]).find(|v| !v.is_null()).cloned().unwrap_or(Value::Null);
    let time = |field: &str, latest: bool| {
        let t = docs.iter().filter_map(|d| d[field].as_str());
        if latest { t.max() } else { t.min() }.map(String::from)
    };
    let mut stops: Vec<&str> = vec![];
    for why in docs.iter().filter_map(|d| d["stopped"].as_str()) {
        if !stops.contains(&why) {
            stops.push(why);
        }
    }
    // the cases a shard had no file for: all of them, in the order of the parts
    let mut missing: Vec<&str> = vec![];
    for id in docs.iter().filter_map(|d| d["missing"].as_array()).flatten().filter_map(Value::as_str) {
        if !missing.contains(&id) {
            missing.push(id);
        }
    }
    let mut warnings = vec![];
    let commits: HashSet<&str> = docs.iter().filter_map(|d| d["commit"].as_str()).collect();
    if commits.len() > 1 {
        warnings.push(format!("the results are of {} different commits", commits.len()));
    }
    let counts: Map<String, Value> = report::counts(&results).iter().map(|(s, n)| (s.to_string(), Value::from(*n))).collect();
    let mut doc = json!({
        "runner": first("runner"), "snapshot": first("snapshot"), "player": Value::Null, "started": time("started", false), "finished": time("finished", true),
        "stopped": if stops.is_empty() { Value::Null } else { Value::from(stops.join("; ")) }, "missing": missing, "time_limit_min": first("time_limit_min"),
        "long": docs.iter().any(|d| d["long"] == true), "fast": docs.iter().any(|d| d["fast"] == true), "unsynced": results.iter().filter(|r| r.unsynced).count(), "held_back": report::held_back(&results).iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        "setup_error": first("setup_error"), "engine": Value::Null, "player_version": first("player_version"),
        "set": first("set"), "exclude": first("exclude"), "expected": first("expected"),
        "commit": first("commit"), "branch": first("branch"), "repository": first("repository"), "os": first("os"), "arch": first("arch"),
        "merged_from": docs.len(), "counts": counts,
        "results": results.iter().map(CaseResult::to_json).collect::<Vec<_>>(),
    });
    // fast and real-time shards together: the summary says in how many it was on
    let fast = docs.iter().filter(|d| d["fast"] == true).count();
    if fast > 0 && fast < docs.len() {
        doc["fast_shards"] = format!("{fast} of {}", docs.len()).into();
    }
    // the engine and the player's name, from a part where a case played
    let from_played = |field: &str| (0..docs.len()).filter(|k| played[*k]).map(|k| &docs[k][field]).find(|v| !v.is_null()).cloned();
    doc["engine"] = from_played("engine").unwrap_or(Value::Null);
    doc["player"] = from_played("player").or_else(|| Some(first("player"))).unwrap_or(Value::Null);
    Ok(Merged { doc, results, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(id: &str, status: &str) -> Value {
        let held = id.contains("long");
        let (status, checks) = if held {
            ("skipped", json!([["INFO", "run", "held back: the source lasts 5 min, longer than 120 s. x"]]))
        } else { (status, json!([[if status == "pass" { "PASS" } else { "FAIL" }, "run", "exit code 0"]])) };
        let mut r = json!({"id": id, "status": status, "wall": 1.0, "checks": checks});
        if !held {
            r["player"] = "libvlc 3.0.24".into();
        }
        r
    }

    /// A shard's results.json; `ids` with their place in the selection
    fn part(i: u32, n: u32, cases: &[(u64, &str, &str)], selected: u64) -> Value {
        let results: Vec<Value> = cases.iter().map(|(_, id, s)| result(id, s)).collect();
        json!({"runner": "0.5.0", "snapshot": "2026-12-01", "player": "libvlc 3.0.24 (YUV callbacks)", "engine": "libvlc 3.0.24",
               "player_version": null, "started": format!("2026-12-10T10:0{i}:00Z"), "finished": format!("2026-12-10T10:1{i}:00Z"),
               "stopped": null, "shard": format!("{i}/{n}"), "selected": selected, "positions": cases.iter().map(|c| c.0).collect::<Vec<_>>(),
               "commit": "abc", "results": results})
    }

    fn names(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("shard-{i}.json")).collect()
    }

    fn three() -> Vec<Value> {
        vec![
            part(1, 3, &[(0, "a/1", "pass"), (3, "a/4", "fail")], 6),
            part(2, 3, &[(1, "a/2", "pass"), (4, "a/long-5", "pass")], 6),
            part(3, 3, &[(2, "a/3", "pass"), (5, "a/6", "pass")], 6),
        ]
    }

    fn ids(m: &Merged) -> Vec<&str> {
        m.results.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn fast_is_kept_and_a_mix_says_in_how_many_shards() {
        let mut docs = three();
        let m = merge(&names(3), &docs).unwrap();
        assert_eq!((&m.doc["fast"], &m.doc["fast_shards"]), (&json!(false), &Value::Null));
        docs[1]["fast"] = true.into();
        let m = merge(&names(3), &docs).unwrap();
        assert_eq!((&m.doc["fast"], &m.doc["fast_shards"]), (&json!(true), &json!("1 of 3")));
        docs[0]["fast"] = true.into();
        docs[2]["fast"] = true.into();
        let m = merge(&names(3), &docs).unwrap();
        assert_eq!((&m.doc["fast"], &m.doc["fast_shards"]), (&json!(true), &Value::Null));
    }

    #[test]
    fn the_parts_become_the_run_in_its_order_with_counts_and_times() {
        let m = merge(&names(3), &three()).unwrap();
        assert_eq!(ids(&m), ["a/1", "a/2", "a/3", "a/4", "a/long-5", "a/6"]);
        assert_eq!(m.doc["counts"]["pass"], 4);
        assert_eq!(m.doc["counts"]["fail"], 1);
        assert_eq!(m.doc["counts"]["skipped"], 1);
        assert_eq!(m.doc["counts"]["held back"], 1, "held back cases stay held back");
        assert_eq!(m.doc["held_back"], json!(["a/long-5"]));
        assert_eq!(m.doc["started"], "2026-12-10T10:01:00Z");
        assert_eq!(m.doc["finished"], "2026-12-10T10:13:00Z");
        assert_eq!(m.doc["stopped"], Value::Null);
        assert_eq!(m.doc["player"], "libvlc 3.0.24 (YUV callbacks)");
        assert_eq!(m.doc["engine"], "libvlc 3.0.24");
        assert_eq!(m.doc["merged_from"], 3);
        assert!(m.doc.get("shard").is_none() && m.doc.get("positions").is_none());
        assert_eq!(m.doc["results"].as_array().unwrap().len(), 6);
        // the order the files are given in doesn't matter
        let mut docs = three();
        docs.reverse();
        assert_eq!(ids(&merge(&names(3), &docs).unwrap()), ids(&m));
    }

    #[test]
    fn the_cases_a_shard_had_no_file_for_are_listed_in_the_merged_run() {
        let mut docs = three();
        docs[0]["missing"] = json!(["a/4"]);
        docs[2]["missing"] = json!(["a/6", "a/4"]);
        let m = merge(&names(3), &docs).unwrap();
        assert_eq!(m.doc["missing"], json!(["a/4", "a/6"]), "each once");
        // parts from before the field existed: none
        assert_eq!(merge(&names(3), &three()).unwrap().doc["missing"], json!([]));
    }

    #[test]
    fn one_part_stopped_stops_the_run() {
        let mut docs = three();
        docs[1]["stopped"] = "the daily quota is used up".into();
        docs[2]["stopped"] = "the daily quota is used up".into();
        docs[0]["stopped"] = "the time limit of 5 minutes was reached".into();
        let m = merge(&names(3), &docs).unwrap();
        assert_eq!(m.doc["stopped"], "the time limit of 5 minutes was reached; the daily quota is used up");
    }

    #[test]
    fn parts_that_dont_belong_together_are_refused() {
        let err = |docs: Vec<Value>| merge(&names(docs.len()), &docs).err().unwrap();
        for (field, v) in [("runner", "0.4.0"), ("snapshot", "2026-11-01"), ("engine", "libvlc 3.0.21"), ("player", "libvlc 3.0.21 (YUV callbacks)"),
                           ("player_version", "2.0")] {
            let mut docs = three();
            docs[1][field] = v.into();
            let e = err(docs);
            assert!(e.starts_with(&format!("the results differ in {field}: ")) && e.contains("shard-1.json") && e.contains("shard-2.json"), "{e}");
        }
        // a case in two parts
        let mut docs = three();
        docs[2]["results"].as_array_mut().unwrap()[0] = result("a/1", "pass");
        assert_eq!(err(docs), "a/1 is in two files: shard-1.json and shard-3.json");
        let mut docs = three();
        docs[0]["results"].as_array_mut().unwrap().push(result("a/1", "pass"));
        docs[0]["positions"].as_array_mut().unwrap().push(9.into());
        docs[0]["selected"] = 7.into();
        docs[1]["selected"] = 7.into();
        docs[2]["selected"] = 7.into();
        assert_eq!(err(docs), "a/1 is twice in shard-1.json");
        // a shard missing, or twice, or of another split, or a cut-short part
        let two = three()[..2].to_vec();
        assert_eq!(err(two), "shard 3/3 missing: merge needs all 3");
        let mut docs = three();
        docs[2]["shard"] = "2/3".into();
        assert_eq!(err(docs), "shard 2/3 is in two files: shard-2.json and shard-3.json");
        let mut docs = three();
        docs[2]["shard"] = "3/4".into();
        assert!(err(docs).contains("different splits"));
        let mut docs = three();
        docs[1]["results"].as_array_mut().unwrap().pop();
        docs[1]["positions"].as_array_mut().unwrap().pop();
        assert_eq!(err(docs), "the shards hold 5 cases, but the run selected 6");
        // a part that isn't a shard among shards, an empty list, something that isn't a results.json
        let mut docs = three();
        docs[1].as_object_mut().unwrap().remove("shard");
        assert_eq!(err(docs), "shard-2.json is not a shard of a run, though others are");
        assert_eq!(merge(&[], &[]).err().unwrap(), "merge needs at least one results.json");
        assert!(err(vec![json!({"runner": "x"})]).contains("no results list"));
        let mut docs = three();
        docs[0]["results"][0]["status"] = "weird".into();
        assert!(err(docs).starts_with("shard-1.json: a/1: unknown status"));
    }

    #[test]
    fn an_empty_shard_and_parts_that_played_nothing_merge() {
        // 2 cases over 3 shards: shard 3 has none; shard 2 only held-back cases (it has the bare player name)
        let mut docs = vec![
            part(1, 3, &[(0, "a/1", "pass")], 2),
            part(2, 3, &[(1, "a/long-2", "pass")], 2),
            part(3, 3, &[], 2),
        ];
        docs[1]["player"] = "libvlc (YUV callbacks)".into();
        docs[1]["engine"] = Value::Null;
        docs[2]["player"] = "libvlc (YUV callbacks)".into();
        docs[2]["engine"] = Value::Null;
        let m = merge(&names(3), &docs).unwrap();
        assert_eq!(ids(&m), ["a/1", "a/long-2"]);
        assert_eq!(m.doc["player"], "libvlc 3.0.24 (YUV callbacks)");
        assert_eq!(m.doc["engine"], "libvlc 3.0.24");
        // one part is a merge too
        assert_eq!(ids(&merge(&names(1), &[part(1, 1, &[(0, "a/1", "pass"), (1, "a/2", "pass")], 2)]).unwrap()), ["a/1", "a/2"]);
    }

    #[test]
    fn parts_without_places_follow_each_other() {
        // results.json of plain runs, say one per group: concatenated in the order given
        let plain = |ids: &[&str]| json!({"runner": "0.5.0", "snapshot": "s", "engine": "e", "player": "p", "results": ids.iter().map(|i| result(i, "pass")).collect::<Vec<_>>()});
        let m = merge(&names(2), &[plain(&["b/1", "b/2"]), plain(&["a/1"])]).unwrap();
        assert_eq!(ids(&m), ["b/1", "b/2", "a/1"]);
        assert_eq!(m.doc["counts"]["pass"], 3);
    }

    #[test]
    fn review_fixes_shards_need_places_and_one_selection() {
        let err = |docs: Vec<Value>| merge(&names(docs.len()), &docs).err().unwrap();
        let mut docs = three();
        docs[1].as_object_mut().unwrap().remove("positions");
        assert!(err(docs).contains("lacks the places"));
        for (field, v) in [("set", json!(["x/"])), ("exclude", json!(["y/"])), ("long", json!(true)), ("expected", json!(["z"]))] {
            let mut docs = three();
            docs[2][field] = v;
            assert!(err(docs).starts_with(&format!("the results differ in {field}: ")), "{field}");
        }
        let mut docs = three();
        docs[2]["shard"] = "3/4".into();
        assert!(err(docs).contains("shard-1.json is of 3 and shard-3.json of 4"));
    }

    #[test]
    fn different_commits_are_said() {
        let mut docs = three();
        docs[1]["commit"] = "def".into();
        assert_eq!(merge(&names(3), &docs).unwrap().warnings, ["the results are of 2 different commits"]);
        assert!(merge(&names(3), &three()).unwrap().warnings.is_empty());
    }
}
