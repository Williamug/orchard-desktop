//! Orchard's update and upgrade pull requests that the projects don't have yet.
//!
//! Orchard knows them from its branches in each repository, but only compares with what was pulled. Whether one is
//! still open is GitHub's to say, so the GitHub CLI is asked, as Orchard does to open them.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use serde_json::Value;

use crate::command;

#[derive(Clone, Debug, PartialEq)]
pub struct PullRequest {
    pub project: String,
    pub path: String,
    pub url: String,
    /// Updates everything or the vulnerable packages, rather than upgrading one package's constraint
    pub is_update: bool,
    pub state: State,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Open(Checks),
    /// Merged on GitHub, but not pulled into the project
    Merged,
    Closed,
    /// GitHub could not be asked: no network, or no GitHub CLI
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Checks {
    None,
    Running,
    Passed,
    Failed,
}

impl PullRequest {
    /// "#12", from the end of its address
    pub fn number(&self) -> String {
        match self.url.rsplit('/').next() {
            Some(number) if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) => format!("#{number}"),
            _ => "pull request".to_string(),
        }
    }

    pub fn status(&self) -> Option<&'static str> {
        match self.state {
            State::Open(Checks::None) => Some("open"),
            State::Open(Checks::Running) => Some("checks running"),
            State::Open(Checks::Passed) => Some("checks passed"),
            State::Open(Checks::Failed) => Some("checks failed"),
            State::Merged => Some("merged, not pulled yet"),
            State::Closed => Some("closed"),
            State::Unknown => None,
        }
    }

    /// Whether another update would do the same work again
    pub fn replaces_fix(&self) -> bool {
        self.is_update && matches!(self.state, State::Open(_) | State::Unknown)
    }
}

/// The pull requests in `orchard scan --json`, before asking GitHub about them.
pub fn parse(scan: &Value) -> Vec<PullRequest> {
    let mut found = Vec::new();
    for project in scan.as_array().into_iter().flatten() {
        for update in project["pending_updates"].as_array().into_iter().flatten() {
            let (Some(path), Some(url)) = (project["path"].as_str(), update["pull_request"].as_str()) else { continue };
            // It comes from the repository's configuration, and is given to gh and the browser
            if !url.starts_with("https://") {
                continue;
            }
            found.push(PullRequest {
                project: project["name"].as_str().unwrap_or_default().to_string(),
                path: path.to_string(),
                url: url.to_string(),
                is_update: ends_with_date(update["branch"].as_str().unwrap_or_default()),
                state: State::Unknown,
            });
        }
    }
    found
}

/// Update branches end with their date, as in "chore/orchard-update-2026-12-16". Upgrades add the package.
fn ends_with_date(branch: &str) -> bool {
    let bytes = branch.as_bytes();
    bytes.len() > 10
        && bytes[bytes.len() - 10..].iter().enumerate().all(|(i, b)| if i == 4 || i == 7 { *b == b'-' } else { b.is_ascii_digit() })
}

/// Ask GitHub about each one, and leave out those closed without merging, or merged and pulled already.
pub fn ask_github(mut pull_requests: Vec<PullRequest>, path: &str) -> Vec<PullRequest> {
    // Projects in one repository can share a pull request
    let mut states: BTreeMap<String, (State, Option<String>)> = BTreeMap::new();
    pull_requests.retain_mut(|pull_request| {
        let (state, merge) = states.entry(pull_request.url.clone()).or_insert_with(|| view(&pull_request.url, path));
        pull_request.state = *state;
        match state {
            State::Closed => false,
            // Orchard compares lock files, which differ again after later updates
            State::Merged => !merge.as_ref().is_some_and(|commit| has_commit(&pull_request.path, commit, path)),
            _ => true,
        }
    });
    pull_requests
}

/// Whether a commit is in the project's checked out branch. False if it was not fetched.
fn has_commit(project: &str, commit: &str, path: &str) -> bool {
    command(Path::new("git"))
        .args(["merge-base", "--is-ancestor", commit, "HEAD"])
        .current_dir(project)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Its state, and the commit that merged it
fn view(url: &str, path: &str) -> (State, Option<String>) {
    command(Path::new("gh"))
        .args(["pr", "view", url, "--json", "state,statusCheckRollup,mergeCommit"])
        .env("PATH", path)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok())
        .map(|json| (parse_state(&json), json["mergeCommit"]["oid"].as_str().map(String::from)))
        .unwrap_or((State::Unknown, None))
}

fn parse_state(json: &Value) -> State {
    match json["state"].as_str() {
        Some("OPEN") => State::Open(parse_checks(&json["statusCheckRollup"])),
        Some("MERGED") => State::Merged,
        Some("CLOSED") => State::Closed,
        _ => State::Unknown,
    }
}

/// GitHub Actions report a status and a conclusion, other services only a state.
fn parse_checks(rollup: &Value) -> Checks {
    let mut result = Checks::None;
    for check in rollup.as_array().into_iter().flatten() {
        let finished = check["status"].as_str().is_none_or(|status| status == "COMPLETED");
        let outcome = check["conclusion"].as_str().or(check["state"].as_str()).unwrap_or_default();
        match outcome {
            _ if !finished => result = Checks::Running,
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => return Checks::Failed,
            "PENDING" | "EXPECTED" => result = Checks::Running,
            _ if result == Checks::None => result = Checks::Passed,
            _ => {}
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scan() -> Value {
        json!([
            {"name": "shop", "path": "/sites/shop", "pending_updates": [
                {"branch": "chore/orchard-update-2026-12-16-laravel-framework-12.0", "date": "", "pull_request": "https://github.com/acme/shop/pull/13"},
                {"branch": "chore/orchard-update-2026-12-16", "date": "", "pull_request": "https://github.com/acme/shop/pull/12"},
                {"branch": "chore/orchard-update-2026-12-01", "date": "", "pull_request": null}
            ]},
            {"name": "blog", "path": "/sites/blog", "pending_updates": []},
            {"name": "odd", "path": "/sites/odd", "pending_updates": [
                {"branch": "chore/orchard-update-2026-12-16", "date": "", "pull_request": "--web"}
            ]}
        ])
    }

    #[test]
    fn finds_pull_requests_and_leaves_out_branches_without_one() {
        let found = parse(&scan());
        assert_eq!(found.iter().map(|p| (p.project.as_str(), p.number(), p.is_update)).collect::<Vec<_>>(), vec![
            ("shop", "#13".to_string(), false),
            ("shop", "#12".to_string(), true),
        ]);
        // Orchard before 2.5.1 doesn't report them
        assert!(parse(&json!([{"name": "shop", "path": "/sites/shop"}])).is_empty());
    }

    #[test]
    fn reads_the_state_from_github() {
        let run = |status: &str, conclusion: &str| json!({"__typename": "CheckRun", "status": status, "conclusion": conclusion});
        let open = |checks: Vec<Value>| parse_state(&json!({"state": "OPEN", "statusCheckRollup": checks}));

        assert_eq!(open(vec![]), State::Open(Checks::None));
        assert_eq!(open(vec![run("COMPLETED", "SUCCESS"), run("COMPLETED", "SKIPPED")]), State::Open(Checks::Passed));
        assert_eq!(open(vec![run("COMPLETED", "SUCCESS"), run("IN_PROGRESS", "")]), State::Open(Checks::Running));
        assert_eq!(open(vec![run("IN_PROGRESS", ""), run("COMPLETED", "FAILURE")]), State::Open(Checks::Failed));
        assert_eq!(open(vec![json!({"__typename": "StatusContext", "state": "PENDING"})]), State::Open(Checks::Running));
        assert_eq!(open(vec![json!({"__typename": "StatusContext", "state": "SUCCESS"})]), State::Open(Checks::Passed));
        assert_eq!(parse_state(&json!({"state": "MERGED", "statusCheckRollup": []})), State::Merged);
        assert_eq!(parse_state(&json!({"state": "CLOSED"})), State::Closed);
        assert_eq!(parse_state(&json!({})), State::Unknown);
    }

    #[test]
    fn only_an_open_update_replaces_the_fix() {
        let mut found = parse(&scan());
        assert!(!found[0].replaces_fix(), "an upgrade does not fix other packages");
        assert!(found[1].replaces_fix());
        found[1].state = State::Merged;
        assert!(!found[1].replaces_fix());
    }
}
