//! Which token a run uses: TESTSRC_TOKEN when set; otherwise, on a person's own machine, a try token (POST /v1/try,
//! 3 December 2026): the starter cases for 24 hours, no sign-in. It is kept in the cache folder (try-token.json) and
//! reused until an hour before it ends. Never in CI: a CI job needs a real token as its TESTSRC_TOKEN secret, and
//! CI machines share addresses and would ask for a new try token every job.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::api::{Api, NO_TOKEN};
use crate::die;

const FILE: &str = "try-token.json";
/// A saved try token is asked for again this long before it ends, so a run doesn't stop half way
const MARGIN_S: u64 = 3600;

/// A CI service's variable: CI (GitHub, GitLab, CircleCI, Travis, Buildkite, Bitbucket and most others), and the
/// ones that don't set it
pub fn in_ci(var: impl Fn(&str) -> Option<String>) -> bool {
    let set = |k: &str| var(k).is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    ["CI", "GITHUB_ACTIONS", "GITLAB_CI", "TF_BUILD", "JENKINS_URL", "TEAMCITY_VERSION", "BUILDKITE", "CIRCLECI"].iter().any(|k| set(k))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The saved try token, while it has more than MARGIN_S left
pub fn saved(root: &Path) -> Option<String> {
    let v: Value = serde_json::from_slice(&std::fs::read(root.join(FILE)).ok()?).ok()?;
    let ends = v["ends_unix"].as_u64()?;
    let token = v["token"].as_str()?;
    (ends > now() + MARGIN_S && token.starts_with("tsk_")).then(|| token.to_string())
}

/// TESTSRC_TOKEN, or None when it isn't set and a try token isn't for this run (`list`, or CI)
pub fn choose(env_token: Option<String>, may_try: bool, ci: bool) -> Option<Option<String>> {
    match env_token {
        Some(t) => Some(Some(t)),
        None if !may_try || ci => Some(None),
        None => None,  // ask for a try token
    }
}

/// A try token for this run: the saved one, or a new one from the API, saved under `root`. True when it is new.
pub fn get(base: &str, root: &Path, player: Option<&str>) -> (String, bool) {
    if let Some(t) = saved(root) {
        return (t, false);
    }
    let v = Api::new(base, None, None).try_token(player).unwrap_or_else(|e| die(&refused(&e.to_string())));
    let token = v["token"].as_str().filter(|t| t.starts_with("tsk_")).unwrap_or_else(|| die("/try: no token in the answer")).to_string();
    let ends = now() + v["expires_in_s"].as_u64().unwrap_or(86400);
    let _ = std::fs::create_dir_all(root);
    let doc = json!({ "token": token, "ends_unix": ends, "expires": v["expires"], "next": v["next"] });
    if let Err(e) = write_private(&root.join(FILE), &serde_json::to_vec_pretty(&doc).unwrap()) {
        eprintln!("testsrc: couldn't save the try token in {}: {e}", root.display());
    }
    (token, true)
}

/// Why there's no try token, and what to do. The setup eval (4 December 2026): behind a proxy the request failed and
/// the run ended on "TESTSRC_TOKEN is not set", which was true but not the problem.
fn refused(e: &str) -> String {
    let net = if e.contains("couldn't reach") { " If this machine reaches the internet through a proxy, set HTTPS_PROXY." } else { "" };
    format!("couldn't get a try token, which a run without TESTSRC_TOKEN uses: {e}.{net}\n{NO_TOKEN}")
}

/// The token file, readable by its owner only on Unix (a token, even a try token, is a credential)
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    std::io::Write::write_all(&mut o.open(path)?, bytes)
}

/// Forget the saved try token: the API refused it (revoked, or another --api gave it)
pub fn forget(root: &Path) {
    let _ = std::fs::remove_file(root.join(FILE));
}

/// What the run says about its try token
pub fn announce(root: &Path, new: bool) {
    eprintln!("testsrc: TESTSRC_TOKEN isn't set, so this run uses {} try token ({}): the starter cases, for 24 hours. \
               For every case and for CI, sign in at https://testsrc.com/account for an evaluation token and set TESTSRC_TOKEN.",
              if new { "a new" } else { "your" }, root.join(FILE).display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_is_any_ci_variable_that_isnt_false() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        assert!(!in_ci(env(&[])));
        assert!(in_ci(env(&[("CI", "true")])));
        assert!(in_ci(env(&[("CI", "1")])));
        assert!(!in_ci(env(&[("CI", "false")])));
        assert!(!in_ci(env(&[("CI", "0")])));
        assert!(!in_ci(env(&[("CI", "")])));
        assert!(in_ci(env(&[("TF_BUILD", "True")])));
        assert!(in_ci(env(&[("JENKINS_URL", "http://ci")])));
    }

    #[test]
    fn the_env_token_wins_and_ci_or_list_never_tries() {
        assert_eq!(choose(Some("tsk_x".into()), true, true), Some(Some("tsk_x".into())));
        assert_eq!(choose(None, true, true), Some(None));
        assert_eq!(choose(None, false, false), Some(None));
        assert_eq!(choose(None, true, false), None);
    }

    #[test]
    fn a_saved_token_is_used_until_an_hour_before_it_ends() {
        let dir = std::env::temp_dir().join(format!("testsrc-try-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(saved(&dir), None);
        let put = |ends: u64, token: &str| std::fs::write(dir.join(FILE), json!({ "token": token, "ends_unix": ends }).to_string()).unwrap();
        put(now() + 7200, "tsk_live");
        assert_eq!(saved(&dir).as_deref(), Some("tsk_live"));
        put(now() + 600, "tsk_ending");
        assert_eq!(saved(&dir), None);
        put(now() + 7200, "not a token");
        assert_eq!(saved(&dir), None);
        std::fs::write(dir.join(FILE), "{").unwrap();
        assert_eq!(saved(&dir), None);
        forget(&dir);
        assert!(!dir.join(FILE).exists());
        forget(&dir); // nothing to forget: no error
        let _ = std::fs::remove_dir_all(&dir);
    }
}
