//! The testsrc API: catalog (public), facts and files (token), and the local cache, keyed by snapshot.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{die, VERSION};

/// What the API (or the network) said when a request failed. A run that meets one mid-way stops fetching but keeps
/// the results it has (main.rs), so a quota or an evaluation token's case limit doesn't throw away the run.
#[derive(Debug)]
pub struct ApiError {
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Without a token in CI (no try token there, try.rs), or when the API refuses one
pub const NO_TOKEN: &str = "TESTSRC_TOKEN is not set. Sign in at https://testsrc.com/account for a token, and in CI save it as the TESTSRC_TOKEN secret";

/// The proxy to reach the API at `base` through, from the environment as curl reads it: https_proxy or HTTPS_PROXY
/// (http_proxy or HTTP_PROXY for an http:// API), then all_proxy or ALL_PROXY. None when no_proxy or NO_PROXY names the
/// host, a domain it's in, or `*`, and for loopback (a local API, and the tests' servers). ureq reads the proxy
/// variables but not NO_PROXY, so the runner picks; the setup eval of 4 December 2026 found it ignoring both, so
/// behind a proxy every request failed with "Temporary failure in name resolution".
fn proxy_for(base: &str, var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let get = |names: &[&str]| names.iter().find_map(|n| var(n).filter(|v| !v.trim().is_empty()));
    let (scheme, rest) = base.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match hostport.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => hostport.split(':').next().unwrap_or(""),
    }
    .to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") || host == "::1" || host.starts_with("127.") {
        return None;
    }
    if let Some(list) = get(&["no_proxy", "NO_PROXY"]) {
        for entry in list.split(',').map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase()) {
            if entry == "*" || (!entry.is_empty() && (host == entry || host.ends_with(&format!(".{entry}")))) {
                return None;
            }
        }
    }
    let scheme_vars: &[&str] = if scheme.eq_ignore_ascii_case("http") { &["http_proxy", "HTTP_PROXY"] } else { &["https_proxy", "HTTPS_PROXY"] };
    get(scheme_vars).or_else(|| get(&["all_proxy", "ALL_PROXY"]))
}

/// How many times a request is tried again after a 429 rate_limited, and after a network error.
const RATE_RETRIES: u32 = 3;
const NET_RETRIES: u32 = 2;

pub struct Api {
    base: String,
    token: Option<String>,
    snapshot: Option<String>,
    agent: ureq::Agent,
}

impl Api {
    pub fn new(base: &str, token: Option<String>, snapshot: Option<String>) -> Self {
        let mut agent = ureq::AgentBuilder::new().user_agent(&format!("testsrc-runner/{VERSION}"));
        if let Some(p) = proxy_for(base, |k| std::env::var(k).ok()) {
            match ureq::Proxy::new(&p) {
                Ok(proxy) => agent = agent.proxy(proxy),
                Err(e) => eprintln!("testsrc: ignoring the proxy {p}: {e} (an http:// or socks5:// URL, host and port)"),
            }
        }
        Api { base: base.trim_end_matches('/').to_string(), token, snapshot, agent: agent.build() }
    }

    fn get(&self, path: &str, auth: bool) -> Result<Box<dyn Read + Send + Sync>, ApiError> {
        let mut url = format!("{}{path}", self.base);
        if let Some(s) = &self.snapshot {
            url += &format!("{}snapshot={s}", if url.contains('?') { '&' } else { '?' });
        }
        let mut req = self.agent.get(&url);
        // The token goes on every request when there is one: the catalog lists every case only with a token
        // (without, just the baseline files and the edge cases public on testsrc.com/cases)
        match &self.token {
            Some(t) => req = req.set("authorization", &format!("Bearer {t}")),
            None if auth => die(NO_TOKEN),
            None => {}
        }
        // Transient refusals are retried: the per-minute limit (429 rate_limited) after its Retry-After, a dropped
        // connection after a moment. The quota, an evaluation token's case limit and everything else end the run.
        let mut tries = 0;
        loop {
            tries += 1;
            match req.clone().call() {
                Ok(r) => return Ok(r.into_reader()),
                Err(ureq::Error::Status(code, r)) => {
                    let wait = r.header("retry-after").and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(60).min(120);
                    let body = r.into_string().unwrap_or_default();
                    let j = serde_json::from_str::<Value>(&body).ok();
                    let msg = j.as_ref().and_then(|j| j["error"].as_str()).unwrap_or_default();
                    let err = ApiError { message: format!("{code} from {path}: {msg}") };
                    if code != 429 || j.as_ref().and_then(|j| j["code"].as_str()) != Some("rate_limited") || tries > RATE_RETRIES {
                        return Err(err);
                    }
                    eprintln!("testsrc: rate limited on {path}, waiting {wait} s (retry {tries} of {RATE_RETRIES})");
                    std::thread::sleep(std::time::Duration::from_secs(wait));
                }
                Err(e) => {
                    if tries > NET_RETRIES {
                        return Err(ApiError { message: format!("{path}: {e}") });
                    }
                    eprintln!("testsrc: {path}: {e}; retrying");
                    std::thread::sleep(std::time::Duration::from_secs(tries as u64));
                }
            }
        }
    }

    /// POST /v1/try: a try token for this machine (try.rs), with the player it is for
    pub fn try_token(&self, player: Option<&str>) -> Result<Value, ApiError> {
        let body = serde_json::json!({ "player": player }).to_string();
        let mut tries = 0;
        loop {
            tries += 1;
            match self.agent.post(&format!("{}/try", self.base)).set("content-type", "application/json").send_string(&body) {
                Ok(r) => return serde_json::from_reader(r.into_reader()).map_err(|e| ApiError { message: format!("/try: bad JSON: {e}") }),
                Err(ureq::Error::Status(code, r)) => {
                    let msg = serde_json::from_str::<Value>(&r.into_string().unwrap_or_default()).ok()
                        .and_then(|j| j["error"].as_str().map(String::from)).unwrap_or_default();
                    return Err(ApiError { message: format!("{code} from /try: {msg}") });
                }
                Err(e) if tries > NET_RETRIES => return Err(ApiError { message: format!("/try: couldn't reach {}: {e}", self.base) }),
                Err(e) => {
                    eprintln!("testsrc: /try: {e}; retrying");
                    std::thread::sleep(std::time::Duration::from_secs(tries as u64));
                }
            }
        }
    }

    pub fn json(&self, path: &str, auth: bool) -> Result<Value, ApiError> {
        serde_json::from_reader(self.get(path, auth)?).map_err(|e| ApiError { message: format!("{path}: bad JSON: {e}") })
    }

    /// Download into `dest` through a `.part` file, returning the SHA-256 of what arrived. A body cut off while it
    /// is read is Retry (fetch() tries the whole download again); an answer get() refused, after its own retries, is
    /// Final.
    fn download(&self, path: &str, dest: &Path) -> Result<String, Download> {
        let mut part = dest.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        let mut r = self.get(path, true).map_err(Download::Final)?;
        let mut w = fs::File::create(&part).unwrap_or_else(|e| die(&format!("{}: {e}", part.display())));
        let (mut h, mut buf) = (Sha256::new(), vec![0u8; 1 << 20]);
        loop {
            let n = match r.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    drop(w);
                    let _ = fs::remove_file(&part);
                    return Err(Download::Retry(ApiError { message: format!("{path}: {e}") }));
                }
            };
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            w.write_all(&buf[..n]).unwrap_or_else(|e| die(&format!("{}: {e}", part.display())));
        }
        drop(w);
        let got = hex(&h.finalize());
        fs::rename(&part, dest).unwrap_or_else(|e| die(&format!("{}: {e}", dest.display())));
        Ok(got)
    }
}

enum Download {
    Retry(ApiError),
    Final(ApiError),
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn sha256_file(p: &Path) -> Option<String> {
    let mut f = fs::File::open(p).ok()?;
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 1 << 20]);
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            return Some(hex(&h.finalize()));
        }
        h.update(&buf[..n]);
    }
}

/// A case id or a prefix (`hls/`, `audio-only/aac`); no pattern means every case.
pub fn select<'a>(cases: &'a [Value], patterns: &[String], exclude: &[String]) -> Vec<&'a Value> {
    cases.iter()
        .filter(|c| {
            let id = c["id"].as_str().unwrap_or("");
            (patterns.is_empty() || patterns.iter().any(|p| id == p || id.starts_with(p.as_str())))
                && !exclude.iter().any(|x| id.starts_with(x.as_str()))
        })
        .collect()
}

/// The case's facts, then its files unless the cached copies match. Returns the main file's path.
pub fn fetch(api: &Api, case: &Value, cache: &Path) -> Result<PathBuf, ApiError> {
    let id = case["id"].as_str().unwrap_or_default();
    let facts_path = cache.join(format!("{id}.facts.json"));
    if !facts_path.exists() {
        let facts = api.json(&format!("/cases/{id}/facts"), true)?;
        fs::create_dir_all(facts_path.parent().unwrap()).unwrap_or_else(|e| die(&e.to_string()));
        fs::write(&facts_path, facts.to_string()).unwrap_or_else(|e| die(&e.to_string()));
    }
    let facts: Value = serde_json::from_slice(&fs::read(&facts_path).unwrap()).unwrap_or_default();
    let dir = id.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    for name in case["files"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let rel = if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") };
        let dest = cache.join(&rel);
        let want = facts["sha256"][name].as_str().unwrap_or("");
        if dest.exists() && sha256_file(&dest).as_deref() == Some(want) {
            continue;
        }
        fs::create_dir_all(dest.parent().unwrap()).unwrap_or_else(|e| die(&e.to_string()));
        // A body cut off mid-download, or bytes that don't match the facts, are fetched again, as often as get()
        // retries a network error; what get() itself refused (the quota, a 404, ...) ends here.
        let mut tries = 0;
        loop {
            tries += 1;
            let problem = match api.download(&format!("/files/{rel}"), &dest) {
                Ok(got) if got == want => break,
                Ok(got) => {
                    let _ = fs::remove_file(&dest);
                    ApiError { message: format!("checksum mismatch for {rel}: got {got}") }
                }
                Err(Download::Retry(e)) => e,
                Err(Download::Final(e)) => return Err(e),
            };
            if tries > NET_RETRIES {
                return Err(problem);
            }
            eprintln!("testsrc: {problem}; downloading it again");
            std::thread::sleep(std::time::Duration::from_secs(tries as u64));
        }
    }
    Ok(cache.join(id))
}

/// The case's own files in the cache (not its facts), for --discard.
pub fn files_of(case: &Value, cache: &Path) -> Vec<PathBuf> {
    let id = case["id"].as_str().unwrap_or_default();
    let dir = id.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    case["files"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .map(|name| if dir.is_empty() { cache.join(name) } else { cache.join(dir).join(name) })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn proxy_for_reads_the_environment_as_curl_does() {
        use super::proxy_for;
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        let api = "https://testsrc.com/v1";
        assert_eq!(proxy_for(api, env(&[])), None);
        assert_eq!(proxy_for(api, env(&[("HTTPS_PROXY", "http://p:3128")])), Some("http://p:3128".into()));
        assert_eq!(proxy_for(api, env(&[("https_proxy", "http://low:1"), ("HTTPS_PROXY", "http://up:2")])), Some("http://low:1".into()));
        // an https API doesn't use HTTP_PROXY, an http:// one does; ALL_PROXY covers both; empty is unset
        assert_eq!(proxy_for(api, env(&[("HTTP_PROXY", "http://p:3128")])), None);
        assert_eq!(proxy_for("http://api.example:8787/v1", env(&[("HTTP_PROXY", "http://p:3128")])), Some("http://p:3128".into()));
        assert_eq!(proxy_for(api, env(&[("HTTPS_PROXY", " "), ("ALL_PROXY", "socks5://s:1080")])), Some("socks5://s:1080".into()));
        // NO_PROXY: the host, a domain it's in (with or without the dot), *, case and spaces ignored
        let p = |no: &'static str| proxy_for(api, move |k: &str| match k { "HTTPS_PROXY" => Some("http://p:3128".into()), "NO_PROXY" => Some(no.into()), _ => None });
        assert_eq!(p("testsrc.com"), None);
        assert_eq!(p("example.org, .TESTSRC.com"), None);
        assert_eq!(p("*"), None);
        assert_eq!(p(",notsrc.com"), Some("http://p:3128".into()));
        assert_eq!(proxy_for("https://cdn.testsrc.com", env(&[("HTTPS_PROXY", "http://p:1"), ("no_proxy", "testsrc.com")])), None);
        // loopback never goes through a proxy, whatever the port, user or IPv6 brackets
        for local in ["http://127.0.0.1:8787/v1", "http://localhost/v1", "http://u:pw@LOCALHOST:1", "http://[::1]:8787/v1", "http://a.localhost/"] {
            assert_eq!(proxy_for(local, env(&[("HTTP_PROXY", "http://p:3128"), ("ALL_PROXY", "http://p:3128")])), None, "{local}");
        }
        assert_eq!(proxy_for("http://[2001:db8::1]:80/v1", env(&[("HTTP_PROXY", "http://p:3128")])), Some("http://p:3128".into()));
        assert_eq!(proxy_for("not a url", env(&[("HTTPS_PROXY", "http://p:3128")])), None);
    }

    use super::*;

    #[test]
    fn select_by_id_prefix_and_exclude() {
        let cases: Vec<Value> = ["hls/ts.m3u8", "hls/fmp4.m3u8", "duration/30m.mp4", "codec/h264-aac.mp4"]
            .iter().map(|id| serde_json::json!({"id": id})).collect();
        let ids = |v: Vec<&Value>| v.iter().map(|c| c["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(select(&cases, &[], &[])).len(), 4);
        assert_eq!(ids(select(&cases, &["hls/".into()], &[])), ["hls/ts.m3u8", "hls/fmp4.m3u8"]);
        assert_eq!(ids(select(&cases, &["codec/h264-aac.mp4".into()], &[])), ["codec/h264-aac.mp4"]);
        assert_eq!(ids(select(&cases, &[], &["duration/".into(), "hls/f".into()])), ["hls/ts.m3u8", "codec/h264-aac.mp4"]);
    }

    #[test]
    fn sha256_of_a_file() {
        let p = std::env::temp_dir().join(format!("testsrc-sha-{}", std::process::id()));
        fs::write(&p, b"abc").unwrap();
        assert_eq!(sha256_file(&p).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        fs::remove_file(&p).unwrap();
        assert_eq!(sha256_file(Path::new("/no/such/file")), None);
    }
}
