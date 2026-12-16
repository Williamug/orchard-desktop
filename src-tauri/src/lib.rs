//! Orchard in the menu bar. The app runs the `orchard` command and shows what it found:
//! all checking, updating and upgrading stays in Orchard itself.

mod editors;
mod pull_requests;
mod settings;
mod updates;

use std::collections::BTreeMap;
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::Local;
use serde::Deserialize;
use serde_json::Value;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use editors::Editor;
use pull_requests::{PullRequest, State};
use settings::{Settings, INTERVALS};

const TRAY_ID: &str = "orchard";
const DASHBOARD_PORT: u16 = 8484;
/// How often to look at the pull requests, which are merged more often than new vulnerabilities are found
const PULL_REQUESTS_EVERY: Duration = Duration::from_secs(30 * 60);
const RELEASE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// After failing to ask, often because the network isn't up yet after login
const RELEASE_RETRY: Duration = Duration::from_secs(60 * 60);
/// Before a weekly summary, a check older than this is repeated
const SUMMARY_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Named in the weekly summary
const SUMMARY_PROJECTS: usize = 3;
const TICK: Duration = Duration::from_secs(60);
const MAX_PROJECTS: usize = 15;
const NEEDS_ORCHARD: &str = "This needs Orchard 2.9 or newer. Run \"orchard self-update\", or \"composer global update williamug/orchard\".";
/// Listed in the question before fixing all, and in what could not be fixed
const LISTED_PROJECTS: usize = 10;
const MAX_PROBLEMS: usize = 8;
const NOTIFIED_PROJECTS: usize = 2;
/// Named after a snooze
const MISSED_PROJECTS: usize = 4;
const INSTALL_URL: &str = "https://github.com/Williamug/orchard/blob/main/docs/installation.md";
const SEVERITIES: [&str; 5] = ["critical", "high", "medium", "low", "unknown"];
/// Run when no checks are configured and the project has a tests folder
const DEFAULT_CHECK: &str = "php artisan test";

/// What the app knows, shared between the menu and the background checks.
#[derive(Default)]
struct AppState {
    /// PATH as in a terminal. Apps started from the Dock or Start menu don't get it.
    path: String,
    orchard: Option<PathBuf>,
    checking: bool,
    last_error: Option<String>,
    projects: Vec<ProjectProblems>,
    checked: Option<SystemTime>,
    dashboard: Option<Child>,
    settings: Settings,
    /// The "Checked … ago" line, updated every minute without rebuilding the menu
    status_item: Option<MenuItem<Wry>>,
    /// The project being updated. One at a time.
    updating: Option<String>,
    /// While fixing all projects: what it is doing, such as "Updating shop (2 of 5)…"
    progress: Option<String>,
    /// Fix no more projects after the current one
    stop: bool,
    /// Orchard's pull requests that the projects don't have yet
    pull_requests: Vec<PullRequest>,
    pull_requests_read: Option<Instant>,
    /// A newer version of this app
    new_version: Option<String>,
    /// When to look for a new version again
    look_for_version: Option<Instant>,
    installing: bool,
    editors: Vec<Editor>,
}

/// A copy of what the menu shows. The tray is updated on the main thread, so the state's lock must not be
/// held meanwhile: a menu click, which also runs there, would wait for it forever.
struct View {
    has_orchard: bool,
    checking: bool,
    last_error: Option<String>,
    projects: Vec<ProjectProblems>,
    checked: Option<SystemTime>,
    settings: Settings,
    updating: Option<String>,
    progress: Option<String>,
    stop: bool,
    pull_requests: Vec<PullRequest>,
    new_version: Option<String>,
    installing: bool,
    editors: Vec<Editor>,
}

impl AppState {
    fn view(&self) -> View {
        View {
            has_orchard: self.orchard.is_some(),
            checking: self.checking,
            last_error: self.last_error.clone(),
            projects: self.projects.clone(),
            checked: self.checked,
            settings: self.settings.clone(),
            updating: self.updating.clone(),
            progress: self.progress.clone(),
            stop: self.stop,
            pull_requests: self.pull_requests.clone(),
            new_version: self.new_version.clone(),
            installing: self.installing,
            editors: self.editors.clone(),
        }
    }
}

#[derive(Clone)]
struct ProjectProblems {
    name: String,
    path: String,
    /// One line per vulnerable package, such as "laravel/framework — 1 critical, 3 high", then the others,
    /// such as support ending. Most severe first.
    problems: Vec<Problem>,
    vulnerabilities: BTreeMap<u8, usize>,
}

#[derive(Clone)]
struct Problem {
    label: String,
    /// The most severe: 0 is critical, 9 for problems without a severity
    worst: u8,
}

/// A problem as Orchard reports it
struct Found {
    text: String,
    severity: Option<String>,
    /// For vulnerabilities: "composer" or "npm"
    manager: Option<String>,
    package: Option<String>,
}

impl ProjectProblems {
    fn new(name: String, path: String, found: Vec<Found>) -> Self {
        let mut vulnerabilities = BTreeMap::new();
        let mut packages: BTreeMap<String, BTreeMap<u8, usize>> = BTreeMap::new();
        let mut problems = Vec::new();

        for problem in found {
            match (&problem.manager, &problem.package, &problem.severity) {
                (Some(manager), Some(package), Some(severity)) => {
                    let rank = rank(severity);
                    *vulnerabilities.entry(rank).or_insert(0) += 1;
                    let name = if manager == "npm" { format!("{package} (npm)") } else { package.clone() };
                    *packages.entry(name).or_default().entry(rank).or_insert(0) += 1;
                }
                _ => problems.push(Problem { label: problem.text, worst: 9 }),
            }
        }
        for (package, counts) in packages {
            let worst = counts.keys().next().copied().unwrap_or(4);
            problems.push(Problem { label: format!("{package} — {}", count_severities(&counts)), worst });
        }
        problems.sort_by(|a, b| a.worst.cmp(&b.worst).then(a.label.cmp(&b.label)));

        ProjectProblems { name, path, problems, vulnerabilities }
    }

    /// 0 is critical. Problems without a severity, such as support ending, come last.
    fn worst(&self) -> u8 {
        self.vulnerabilities.keys().next().copied().unwrap_or(9)
    }

    fn summary(&self) -> String {
        if self.vulnerabilities.is_empty() {
            return self.problems.first().map(|p| p.label.clone()).unwrap_or_default();
        }
        count_severities(&self.vulnerabilities)
    }
}

fn rank(severity: &str) -> u8 {
    SEVERITIES.iter().position(|s| *s == severity).unwrap_or(4) as u8
}

/// "1 critical, 3 high"
fn count_severities(counts: &BTreeMap<u8, usize>) -> String {
    counts.iter().map(|(rank, count)| format!("{count} {}", SEVERITIES[*rank as usize])).collect::<Vec<_>>().join(", ")
}

#[derive(Clone, Copy, PartialEq)]
enum Health {
    Ok,
    Warning,
    Problem,
    Unknown,
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .manage(Mutex::new(AppState::default()))
        .setup(|app| {
            // A menu bar app: no Dock icon
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle().clone();
            {
                let state = handle.state::<Mutex<AppState>>();
                let mut state = state.lock().unwrap();
                state.settings = Settings::load(&handle);
                state.path = terminal_path();
                state.orchard = find_orchard(&state.path);
                state.editors = editors::find(&state.path, home().as_deref());
            }
            load_last(&handle);

            TrayIconBuilder::with_id(TRAY_ID)
                .icon(icon(Health::Unknown))
                .tooltip("Orchard")
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
                .build(app)?;
            refresh(&handle);

            // A click on a notification opens the dashboard
            let clicked = handle.clone();
            let _ = handle.notification().on_action(move |_| open_dashboard(&clicked, None));

            // Check when the last check is old, and keep "Checked … ago" up to date
            thread::spawn(move || loop {
                end_snooze_when_due(&handle);
                let (age, check_every) = {
                    let state = handle.state::<Mutex<AppState>>();
                    let state = state.lock().unwrap();
                    (state.checked.and_then(|t| t.elapsed().ok()), state.settings.check_every())
                };
                if age.is_none_or(|age| age >= check_every) {
                    check(&handle);
                }
                let read = handle.state::<Mutex<AppState>>().lock().unwrap().pull_requests_read;
                if read.is_none_or(|read| read.elapsed() >= PULL_REQUESTS_EVERY) {
                    read_pull_requests(&handle);
                }
                show_summary_when_due(&handle);
                look_for_version(&handle);
                thread::sleep(TICK);
                update_status(&handle);
            });

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("could not start Orchard")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                // Stop the dashboard that the app started, never one that was already running
                if let Some(mut child) = app.state::<Mutex<AppState>>().lock().unwrap().dashboard.take() {
                    let _ = child.kill();
                }
            }
        });
}

fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "check" => {
            let app = app.clone();
            thread::spawn(move || check(&app));
        }
        "dashboard" => open_dashboard(app, None),
        "install" => {
            let _ = app.opener().open_url(INSTALL_URL, None::<&str>);
        }
        "notifications" => change_settings(app, |settings| {
            settings.notifications = !settings.notifications;
            // Turned off, rather than postponed
            settings.end_snooze();
        }),
        "summary" => change_settings(app, |settings| settings.toggle_summary(Local::now())),
        "snooze:day" => change_settings(app, |settings| settings.snooze(Local::now(), 1)),
        "snooze:week" => change_settings(app, |settings| settings.snooze(Local::now(), 7)),
        "snooze:end" => end_snooze(app),
        "login" => {
            let autolaunch = app.autolaunch();
            let _ = if autolaunch.is_enabled().unwrap_or(false) { autolaunch.disable() } else { autolaunch.enable() };
            refresh(app);
        }
        "fix-all" => {
            let app = app.clone();
            thread::spawn(move || fix_all(&app));
        }
        "stop" => {
            app.state::<Mutex<AppState>>().lock().unwrap().stop = true;
            refresh(app);
        }
        "update" => {
            let app = app.clone();
            thread::spawn(move || install_version(&app));
        }
        "quit" => app.exit(0),
        _ => {
            if let Some(path) = id.strip_prefix("open:") {
                open_dashboard(app, Some(path.to_string()));
            } else if let Some(path) = id.strip_prefix("fix:") {
                let (app, path) = (app.clone(), path.to_string());
                // Dialogs wait for an answer, which must not happen on the main thread
                thread::spawn(move || fix(&app, &path));
            } else if let Some(url) = id.strip_prefix("pr:") {
                let _ = app.opener().open_url(url, None::<&str>);
            } else if let Some(hours) = id.strip_prefix("every:").and_then(|hours| hours.parse().ok()) {
                change_settings(app, |settings| settings.check_hours = hours);
            } else if let Some(name) = id.strip_prefix("editor:") {
                change_settings(app, |settings| settings.editor = Some(name.to_string()));
            } else if let Some(project) = id.strip_prefix("edit:") {
                let (app, project) = (app.clone(), project.to_string());
                thread::spawn(move || edit(&app, &project));
            } else if let Some(path) = id.strip_prefix("reveal:") {
                let _ = app.opener().reveal_item_in_dir(path);
            }
        }
    }
}

/// Change the settings, save them and show them in the menu.
fn change_settings<T>(app: &AppHandle, change: impl FnOnce(&mut Settings) -> T) -> T {
    let result = {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        let result = change(&mut state.settings);
        state.settings.save(app);
        result
    };
    refresh(app);
    result
}

/// Run `orchard` with the terminal's PATH. Returns its JSON output, or why it failed.
fn orchard(app: &AppHandle, arguments: &[&str]) -> Result<Value, String> {
    let (orchard, path) = {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().unwrap();
        (state.orchard.clone().ok_or("The orchard command was not found")?, state.path.clone())
    };
    let output = command(&orchard)
        .args(arguments)
        .args(["--json", "--no-interaction"])
        .env("PATH", path)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json = serde_json::from_str::<Value>(&stdout).ok();

    // check exits with 1 when it found something new, which is not an error
    match (output.status.code(), json) {
        (_, Some(json)) if json.get("error").is_some() => Err(json["error"].as_str().unwrap_or("Orchard failed").to_string()),
        (Some(0 | 1), Some(json)) => Ok(json),
        _ => Err(String::from_utf8_lossy(&output.stderr)
            .lines()
            .chain(stdout.lines())
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Orchard failed")
            .trim()
            .to_string()),
    }
}

/// What the last check found, without checking again.
fn load_last(app: &AppHandle) {
    match orchard(app, &["check", "--last"]) {
        Ok(json) if json.get("format").is_some() => apply(app, &json),
        // Orchard 2.6 and older have no --last: read their file
        _ => load_last_check_file(app),
    }
}

/// Run `orchard check`, which also saves what it found, then show and announce the result.
fn check(app: &AppHandle) {
    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        if state.checking || state.orchard.is_none() {
            return;
        }
        state.checking = true;
    }
    refresh(app);

    // The app announces new problems itself, so Orchard's notification is not needed
    let result = orchard(app, &["check", "--no-notify"]);

    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        state.checking = false;
        state.last_error = result.as_ref().err().cloned();
    }

    if let Ok(json) = &result {
        if json.get("problems").is_some() {
            apply(app, json);
        } else {
            load_last_check_file(app);
        }
        notify(app, json);
    }
    refresh(app);
    read_pull_requests(app);
}

/// Find Orchard's pull requests that wait to be merged or pulled. Changes nothing.
fn read_pull_requests(app: &AppHandle) {
    let path = {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        if state.orchard.is_none() {
            return;
        }
        state.pull_requests_read = Some(Instant::now());
        state.path.clone()
    };
    // On failure, keep showing the ones found before
    let Ok(scan) = orchard(app, &["scan"]) else { return };
    let found = pull_requests::ask_github(pull_requests::parse(&scan), &path);
    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        if state.pull_requests == found {
            return;
        }
        state.pull_requests = found;
    }
    refresh(app);
}

/// Show a check's result, from `orchard check --json` or `orchard check --last --json`.
fn apply(app: &AppHandle, json: &Value) {
    set_projects(app, parse_problems(json), parse_checked_at(json));
}

fn parse_problems(json: &Value) -> Vec<ProjectProblems> {
    json["problems"]
        .as_array()
        .map(|projects| {
            projects
                .iter()
                .map(|project| {
                    let found = project["problems"]
                        .as_array()
                        .map(|problems| {
                            problems
                                .iter()
                                .map(|p| Found {
                                    text: p["text"].as_str().unwrap_or_default().to_string(),
                                    severity: p["severity"].as_str().map(String::from),
                                    manager: p["manager"].as_str().map(String::from),
                                    package: p["package"].as_str().map(String::from),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    ProjectProblems::new(
                        project["name"].as_str().unwrap_or_default().to_string(),
                        project["path"].as_str().unwrap_or_default().to_string(),
                        found,
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_checked_at(json: &Value) -> Option<SystemTime> {
    json["checked_at"]
        .as_str()
        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
        .map(|time| SystemTime::UNIX_EPOCH + Duration::from_secs(time.timestamp().max(0) as u64))
}

/// Most severe first, then most problems
fn sort_projects(projects: &mut [ProjectProblems]) {
    projects.sort_by(|a, b| a.worst().cmp(&b.worst()).then(b.problems.len().cmp(&a.problems.len())).then(a.name.cmp(&b.name)));
}

fn set_projects(app: &AppHandle, mut projects: Vec<ProjectProblems>, checked: Option<SystemTime>) {
    sort_projects(&mut projects);

    let state = app.state::<Mutex<AppState>>();
    let mut state = state.lock().unwrap();
    state.projects = projects;
    state.checked = checked;
}

/// Orchard 2.6 and older: ~/.orchard/last-check.json, which is internal to Orchard
fn load_last_check_file(app: &AppHandle) {
    #[derive(Deserialize)]
    struct LastCheck {
        projects: BTreeMap<String, LastCheckProject>,
    }
    #[derive(Deserialize)]
    struct LastCheckProject {
        name: String,
        #[serde(default)]
        problems: BTreeMap<String, LastCheckProblem>,
    }
    #[derive(Deserialize)]
    struct LastCheckProblem {
        text: String,
        severity: Option<String>,
    }

    let Some(file) = home().map(|home| home.join(".orchard").join("last-check.json")) else { return };
    let checked = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
    let Ok(contents) = std::fs::read_to_string(&file) else { return };
    let Ok(last) = serde_json::from_str::<LastCheck>(&contents) else { return };

    let projects = last
        .projects
        .into_iter()
        .filter(|(path, p)| !p.problems.is_empty() && Path::new(path).is_dir())
        .map(|(path, p)| {
            let found = p
                .problems
                .into_iter()
                .map(|(key, problem)| {
                    // Keys are "composer:package:advisory", "npm:package:advisory" or "support:…"
                    let mut parts = key.splitn(3, ':');
                    let (kind, package) = (parts.next().unwrap_or_default(), parts.next());
                    let vulnerable = kind == "composer" || kind == "npm";
                    Found {
                        text: problem.text,
                        severity: problem.severity,
                        manager: vulnerable.then(|| kind.to_string()),
                        package: if vulnerable { package.map(String::from) } else { None },
                    }
                })
                .collect();
            ProjectProblems::new(p.name, path, found)
        })
        .collect();

    set_projects(app, projects, checked);
}

/// Announce what a check found that is new, as `orchard check` itself would.
fn notify(app: &AppHandle, json: &Value) {
    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        if !state.settings.notifications {
            return;
        }
        if state.settings.snoozed_until.is_some() {
            let missed = with_new_problems(json);
            if !missed.is_empty() {
                state.settings.missed.extend(missed);
                state.settings.save(app);
            }
            return;
        }
    }

    let (title, body) = if json["first_check"].as_bool() == Some(true) {
        let (projects, affected) = (json["projects"].as_u64().unwrap_or(0), json["with_problems"].as_u64().unwrap_or(0));
        if projects == 0 {
            return;
        }
        let summary = if affected == 0 {
            format!("None of your {projects} projects has a known problem")
        } else {
            format!("{affected} of {projects} projects need attention")
        };
        ("Orchard is checking your projects".to_string(), format!("{summary}. From now on, you will hear about new problems only."))
    } else {
        let alerts = json["alerts"].as_array().cloned().unwrap_or_default();
        if alerts.is_empty() {
            return;
        }
        let mut lines: Vec<String> = alerts
            .iter()
            .take(NOTIFIED_PROJECTS)
            .map(|alert| {
                let problems: Vec<&str> = alert["problems"].as_array().map(|p| p.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                let more = if problems.len() > 1 { format!(" and {} more", problems.len() - 1) } else { String::new() };
                format!("{}: {}{more}", alert["project"].as_str().unwrap_or_default(), problems.first().unwrap_or(&""))
            })
            .collect();
        if alerts.len() > NOTIFIED_PROJECTS {
            lines.push(format!("and {} more projects", alerts.len() - NOTIFIED_PROJECTS));
        }
        let title = if alerts.len() == 1 { "Orchard: new problem".to_string() } else { format!("Orchard: {} projects have new problems", alerts.len()) };
        (title, lines.join("\n"))
    };

    let _ = app.notification().builder().title(title).body(body).show();
}

/// The projects that a check found new problems in: path and name
fn with_new_problems(json: &Value) -> Vec<(String, String)> {
    json["alerts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|alert| Some((alert["path"].as_str()?.to_string(), alert["project"].as_str()?.to_string())))
        .collect()
}

fn end_snooze_when_due(app: &AppHandle) {
    let until = app.state::<Mutex<AppState>>().lock().unwrap().settings.snoozed_until;
    if until.is_some_and(|until| Local::now().timestamp() >= until) {
        end_snooze(app);
    }
}

/// Announce what was found during the snooze, unless it was solved since.
fn end_snooze(app: &AppHandle) {
    let missed = change_settings(app, Settings::end_snooze);
    let names: Vec<String> = {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().unwrap();
        missed.into_iter().filter(|(path, _)| state.projects.iter().any(|p| p.path == *path)).map(|(_, name)| name).collect()
    };
    if let Some((title, body)) = missed_notification(&names) {
        let _ = app.notification().builder().title(title).body(body).show();
    }
}

fn missed_notification(names: &[String]) -> Option<(String, String)> {
    let title = match names.len() {
        0 => return None,
        1 => "Orchard: new problems in 1 project".to_string(),
        n => format!("Orchard: new problems in {n} projects"),
    };
    let shown = names.iter().take(MISSED_PROJECTS).cloned().collect::<Vec<_>>().join(", ");
    let more = if names.len() > MISSED_PROJECTS { format!(" and {} more", names.len() - MISSED_PROJECTS) } else { String::new() };
    Some((title, format!("Found while notifications were snoozed: {shown}{more}")))
}

/// On Monday morning, if chosen: how the projects are doing, whether or not something changed.
fn show_summary_when_due(app: &AppHandle) {
    let (due, age) = {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().unwrap();
        (state.orchard.is_some() && state.settings.summary_due(Local::now()), state.checked.and_then(|t| t.elapsed().ok()))
    };
    if !due {
        return;
    }
    if age.is_none_or(|age| age >= SUMMARY_AGE) {
        check(app);
    }
    let view = app.state::<Mutex<AppState>>().lock().unwrap().view();
    // Nothing to tell if it never worked
    if view.checked.is_some() {
        let _ = app.notification().builder().title("Orchard: your week").body(summary(&view.projects, &view.pull_requests)).show();
    }
    change_settings(app, |settings| settings.last_summary = Some(Local::now().timestamp()));
}

/// "5 projects need attention, 4 with known vulnerabilities. Start with shop, api, blog. 2 pull requests are waiting."
fn summary(projects: &[ProjectProblems], pull_requests: &[PullRequest]) -> String {
    let mut text = match projects.len() {
        0 => "No known problems in your projects.".to_string(),
        1 => "1 project needs attention".to_string(),
        n => format!("{n} projects need attention"),
    };
    if !projects.is_empty() {
        match projects.iter().filter(|p| !p.vulnerabilities.is_empty()).count() {
            0 => text.push('.'),
            n => text.push_str(&format!(", {n} with known vulnerabilities.")),
        }
        // Most severe first
        let names: Vec<&str> = projects.iter().take(SUMMARY_PROJECTS).map(|p| p.name.as_str()).collect();
        text.push_str(&format!(" Start with {}.", names.join(", ")));
    }
    match pull_requests.iter().filter(|p| p.state != State::Merged).count() {
        0 => {}
        1 => text.push_str(" 1 pull request is waiting."),
        n => text.push_str(&format!(" {n} pull requests are waiting.")),
    }
    text
}

/// Open a project in the chosen editor.
fn edit(app: &AppHandle, project: &str) {
    let (editor, path) = {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().unwrap();
        (editors::preferred(&state.editors, state.settings.editor.as_deref()).cloned(), state.path.clone())
    };
    let Some(editor) = editor else { return };
    if !editor.open(project, &path) {
        app.dialog().message(format!("{} could not open {project}.", editor.name)).title("Orchard").kind(MessageDialogKind::Warning).blocking_show();
    }
}

/// Once a day, see whether there is a newer version of this app. The menu then offers it.
fn look_for_version(app: &AppHandle) {
    let due = app.state::<Mutex<AppState>>().lock().unwrap().look_for_version.is_none_or(|time| Instant::now() >= time);
    if !due {
        return;
    }
    let latest = updates::latest();
    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        state.look_for_version = Some(Instant::now() + if latest.is_ok() { RELEASE_EVERY } else { RELEASE_RETRY });
        let Ok(latest) = latest else { return };
        let newer = updates::is_newer(&latest, &app.package_info().version.to_string()).then_some(latest);
        if state.new_version == newer {
            return;
        }
        state.new_version = newer;
    }
    refresh(app);
}

/// Replace this app with its latest version, or show where to download it if Orchard didn't install this copy.
fn install_version(app: &AppHandle) {
    if !updates::can_install() {
        let _ = app.opener().open_url(updates::RELEASE_PAGE, None::<&str>);
        return;
    }
    let (orchard, path) = {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        let Some(orchard) = state.orchard.clone() else { return };
        // The installer quits this app, which must not happen in the middle of a project's update
        if state.installing || state.updating.is_some() {
            return;
        }
        state.installing = true;
        (orchard, state.path.clone())
    };
    refresh(app);

    let log = app.path().app_log_dir().unwrap_or_else(|_| std::env::temp_dir()).join("update.log");
    let result = updates::install(&orchard, &path, &log);

    // Still here, so this copy was not replaced while it ran
    app.state::<Mutex<AppState>>().lock().unwrap().installing = false;
    refresh(app);
    let (title, message) = match result {
        Ok(()) => ("Orchard is up to date", "The latest version is installed. Quit Orchard and open it again to use it.".to_string()),
        Err(error) => (
            "Orchard was not updated",
            format!("{}\n\nYou can try \"orchard menubar install\" in a terminal. It needs Orchard 2.8 or newer.", truncate(&error, 300)),
        ),
    };
    app.dialog().message(message).title(title).kind(MessageDialogKind::Info).blocking_show();
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn health(state: &View) -> Health {
    if !state.has_orchard || state.checking || state.checked.is_none() {
        Health::Unknown
    } else if state.projects.iter().any(|p| !p.vulnerabilities.is_empty()) {
        Health::Problem
    } else if !state.projects.is_empty() {
        Health::Warning
    } else {
        Health::Ok
    }
}

fn icon(health: Health) -> Image<'static> {
    let bytes: &'static [u8] = match health {
        Health::Ok => include_bytes!("../icons/tray-ok.png"),
        Health::Warning => include_bytes!("../icons/tray-warning.png"),
        Health::Problem => include_bytes!("../icons/tray-problem.png"),
        Health::Unknown => include_bytes!("../icons/tray-unknown.png"),
    };
    Image::from_bytes(bytes).expect("tray icons are valid PNG files")
}

/// Rebuild the icon, tooltip and menu from the state.
fn refresh(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let start_at_login = app.autolaunch().is_enabled().unwrap_or(false);
    let state = app.state::<Mutex<AppState>>().lock().unwrap().view();
    let health = health(&state);

    let _ = tray.set_icon(Some(icon(health)));
    let _ = tray.set_tooltip(Some(match state.projects.len() {
        0 => "Orchard".to_string(),
        1 => "Orchard: 1 project needs attention".to_string(),
        n => format!("Orchard: {n} projects need attention"),
    }));
    if let Ok((menu, status_item)) = build_menu(app, &state, start_at_login) {
        let _ = tray.set_menu(Some(menu));
        app.state::<Mutex<AppState>>().lock().unwrap().status_item = status_item;
    }

    if std::env::var_os("ORCHARD_DESKTOP_DEBUG").is_some() {
        debug(&state, health, start_at_login);
    }
}

fn update_status(app: &AppHandle) {
    let (item, text) = {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().unwrap();
        (state.status_item.clone(), status(&state.view()))
    };
    if let Some(item) = item {
        let _ = item.set_text(text);
    }
}

fn status(state: &View) -> String {
    if let Some(progress) = &state.progress {
        progress.clone()
    } else if let Some(name) = &state.updating {
        format!("Updating {name}…")
    } else if state.checking {
        "Checking…".to_string()
    } else if let Some(error) = &state.last_error {
        format!("Last check failed: {}", truncate(error, 60))
    } else if let Some(checked) = state.checked {
        format!("Checked {}", ago(checked))
    } else {
        "Not checked yet".to_string()
    }
}

fn build_menu(app: &AppHandle, state: &View, start_at_login: bool) -> tauri::Result<(Menu<Wry>, Option<MenuItem<Wry>>)> {
    let mut items: Vec<Box<dyn IsMenuItem<Wry>>> = Vec::new();
    let text = |label: &str| MenuItem::new(app, label, false, None::<&str>);
    let action = |id: &str, label: &str| MenuItem::with_id(app, id, label, true, None::<&str>);
    let menu = |items: &[Box<dyn IsMenuItem<Wry>>]| Menu::with_items(app, &items.iter().map(|i| i.as_ref()).collect::<Vec<_>>());

    if !state.has_orchard {
        items.push(Box::new(text("The orchard command was not found")?));
        items.push(Box::new(action("install", "How to install Orchard…")?));
        items.push(Box::new(PredefinedMenuItem::separator(app)?));
        items.push(Box::new(action("quit", "Quit Orchard")?));
        return Ok((menu(&items)?, None));
    }

    let headline = match (state.checked, state.projects.len()) {
        (None, _) => "Orchard".to_string(),
        (Some(_), 0) => "No known problems".to_string(),
        (Some(_), 1) => "1 project needs attention".to_string(),
        (Some(_), n) => format!("{n} projects need attention"),
    };
    items.push(Box::new(text(&headline)?));
    let status_item = text(&status(state))?;
    items.push(Box::new(status_item.clone()));

    if !state.projects.is_empty() {
        items.push(Box::new(PredefinedMenuItem::separator(app)?));
    }

    for project in state.projects.iter().take(MAX_PROJECTS) {
        let dot = if project.vulnerabilities.is_empty() { "🟠" } else { "🔴" };
        let mut entries: Vec<Box<dyn IsMenuItem<Wry>>> = Vec::new();
        for problem in project.problems.iter().take(MAX_PROBLEMS) {
            entries.push(Box::new(text(&problem.label)?));
        }
        if project.problems.len() > MAX_PROBLEMS {
            entries.push(Box::new(text(&format!("and {} more", project.problems.len() - MAX_PROBLEMS))?));
        }
        entries.push(Box::new(PredefinedMenuItem::separator(app)?));
        let pull_requests: Vec<&PullRequest> = state.pull_requests.iter().filter(|p| p.path == project.path).collect();
        for pull_request in &pull_requests {
            let status = pull_request.status().map(|s| format!(" ({s})")).unwrap_or_default();
            entries.push(Box::new(action(&format!("pr:{}", pull_request.url), &format!("Open {}{status}", pull_request.number()))?));
        }
        if needs_fix(state, project) {
            let label = if state.updating.as_deref() == Some(project.name.as_str()) {
                "Updating…"
            } else {
                "Fix vulnerabilities in a pull request…"
            };
            let id = format!("fix:{}", project.path);
            // Not while checking either: the check reads the projects that the update changes
            let enabled = state.updating.is_none() && !state.checking && !state.installing;
            entries.push(Box::new(MenuItem::with_id(app, id, label, enabled, None::<&str>)?));
        }
        entries.push(Box::new(action(&format!("open:{}", project.path), "Open in dashboard")?));
        if let Some(editor) = editors::preferred(&state.editors, state.settings.editor.as_deref()) {
            entries.push(Box::new(action(&format!("edit:{}", project.path), &format!("Open in {}", editor.name))?));
        }
        entries.push(Box::new(action(&format!("reveal:{}", project.path), reveal_label())?));

        let refs: Vec<&dyn IsMenuItem<Wry>> = entries.iter().map(|i| i.as_ref()).collect();
        let label = format!("{dot} {} — {}", project.name, truncate(&project.summary(), 50));
        items.push(Box::new(Submenu::with_items(app, label, true, &refs)?));
    }
    if state.projects.len() > MAX_PROJECTS {
        let more = state.projects.len() - MAX_PROJECTS;
        items.push(Box::new(action("dashboard", &format!("and {more} more in the dashboard…"))?));
    }

    if !state.pull_requests.is_empty() {
        items.push(Box::new(PredefinedMenuItem::separator(app)?));
        let mut entries: Vec<Box<dyn IsMenuItem<Wry>>> = Vec::new();
        for pull_request in &state.pull_requests {
            entries.push(Box::new(action(&format!("pr:{}", pull_request.url), &pull_request_label(pull_request))?));
        }
        let refs: Vec<&dyn IsMenuItem<Wry>> = entries.iter().map(|i| i.as_ref()).collect();
        items.push(Box::new(Submenu::with_items(app, format!("Orchard's pull requests ({})", state.pull_requests.len()), true, &refs)?));
    }

    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    if state.progress.is_some() {
        let label = if state.stop { "Stopping after this project…" } else { "Stop after this project" };
        items.push(Box::new(MenuItem::with_id(app, "stop", label, !state.stop, None::<&str>)?));
    } else if state.projects.iter().filter(|p| needs_fix(state, p)).count() > 1 {
        let enabled = state.updating.is_none() && !state.checking && !state.installing;
        items.push(Box::new(MenuItem::with_id(app, "fix-all", "Fix all projects in pull requests…", enabled, None::<&str>)?));
    }
    items.push(Box::new(MenuItem::with_id(app, "check", "Check now", !state.checking, None::<&str>)?));
    items.push(Box::new(action("dashboard", "Open dashboard")?));
    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    items.push(Box::new(notifications_menu(app, &state.settings)?));
    items.push(Box::new(interval_menu(app, &state.settings)?));
    if state.editors.len() > 1 {
        items.push(Box::new(editor_menu(app, state)?));
    }
    items.push(Box::new(CheckMenuItem::with_id(app, "login", "Start at login", true, start_at_login, None::<&str>)?));
    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    if let Some(version) = &state.new_version {
        let enabled = !state.installing && state.updating.is_none();
        items.push(Box::new(MenuItem::with_id(app, "update", update_label(version, state.installing), enabled, None::<&str>)?));
    }
    items.push(Box::new(action("quit", "Quit Orchard")?));

    Ok((menu(&items)?, Some(status_item)))
}

/// Vulnerable, without an open pull request that updates it
fn needs_fix(state: &View, project: &ProjectProblems) -> bool {
    !project.vulnerabilities.is_empty() && !state.pull_requests.iter().any(|p| p.path == project.path && p.replaces_fix())
}

fn notifications_menu(app: &AppHandle, settings: &Settings) -> tauri::Result<Submenu<Wry>> {
    let menu = Submenu::new(app, if settings.snoozed_until.is_some() { "Notifications (snoozed)" } else { "Notifications" }, true)?;
    menu.append(&CheckMenuItem::with_id(app, "notifications", "Notify me about new problems", true, settings.notifications, None::<&str>)?)?;
    menu.append(&CheckMenuItem::with_id(app, "summary", "Weekly summary on Mondays", settings.notifications, settings.weekly_summary, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    if let Some(label) = settings.snooze_label() {
        menu.append(&MenuItem::new(app, label, false, None::<&str>)?)?;
        menu.append(&MenuItem::with_id(app, "snooze:end", "Stop snoozing", true, None::<&str>)?)?;
    } else {
        menu.append(&MenuItem::with_id(app, "snooze:day", "Snooze until tomorrow", settings.notifications, None::<&str>)?)?;
        menu.append(&MenuItem::with_id(app, "snooze:week", "Snooze for a week", settings.notifications, None::<&str>)?)?;
    }
    Ok(menu)
}

fn interval_menu(app: &AppHandle, settings: &Settings) -> tauri::Result<Submenu<Wry>> {
    let menu = Submenu::new(app, "Check projects", true)?;
    for (hours, label) in INTERVALS {
        menu.append(&CheckMenuItem::with_id(app, format!("every:{hours}"), label, true, settings.check_hours == hours, None::<&str>)?)?;
    }
    Ok(menu)
}

fn editor_menu(app: &AppHandle, state: &View) -> tauri::Result<Submenu<Wry>> {
    let menu = Submenu::new(app, "Open projects in", true)?;
    let current = editors::preferred(&state.editors, state.settings.editor.as_deref()).map(|editor| editor.name);
    for editor in &state.editors {
        let chosen = Some(editor.name) == current;
        menu.append(&CheckMenuItem::with_id(app, format!("editor:{}", editor.name), editor.name, true, chosen, None::<&str>)?)?;
    }
    Ok(menu)
}

fn update_label(version: &str, installing: bool) -> String {
    if installing { format!("Installing Orchard {version}…") } else { format!("Update to Orchard {version}") }
}

/// "billing-api #12 — checks passed"
fn pull_request_label(pull_request: &PullRequest) -> String {
    let status = pull_request.status().map(|s| format!(" — {s}")).unwrap_or_default();
    format!("{} {}{status}", pull_request.project, pull_request.number())
}

/// Update one project's vulnerable packages in a pull request, after showing what will happen.
///
/// All git and Composer work is Orchard's: the update runs in a separate copy of the repository, on a new branch, so
/// the project's folder and its checked out branch stay as they are. Nothing is merged.
fn fix(app: &AppHandle, path: &str) {
    let name = Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string());
    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        if state.updating.is_some() || state.checking || state.installing {
            return;
        }
        state.updating = Some(name.clone());
    }
    refresh(app);

    let result = fix_project(app, path, &name);

    app.state::<Mutex<AppState>>().lock().unwrap().updating = None;
    match result {
        Ok(Some(Opened { url, warning })) => {
            add_pull_request(app, &name, path, url);
            let body = "Review it and merge it when you're ready. It's in the menu too.";
            let _ = app
                .notification()
                .builder()
                .title(format!("Pull request opened for {name}"))
                .body(warning.map_or(body.to_string(), |warning| format!("{}. {body}", truncate(&warning, 80))))
                .show();
            refresh(app);
            check(app);
        }
        Ok(None) => refresh(app),
        Err(message) => {
            refresh(app);
            app.dialog()
                .message(message)
                .title(format!("{name} was not updated"))
                .kind(MessageDialogKind::Warning)
                .blocking_show();
        }
    }
}

/// A pull request that an update opened
struct Opened {
    url: String,
    /// What the update could not fix, such as "Still vulnerable: laravel/framework"
    warning: Option<String>,
}

/// Returns the pull request, None if the update was cancelled, or why it failed.
fn fix_project(app: &AppHandle, path: &str, name: &str) -> Result<Option<Opened>, String> {
    let update = ["update", "--path", path, "--security", "--pull-request"];

    // First ask Orchard what it would do, which changes nothing
    let plan = orchard(app, &[&update[..], &["--dry-run"]].concat())?;
    // Without knowing the configured checks, the default one could replace them
    if plan.get("checks").is_none() {
        return Err(NEEDS_ORCHARD.to_string());
    }
    let project = plan["projects"].get(0).ok_or("Orchard did not find the project.")?;
    if project["reason"].as_str() != Some("DRY_RUN") {
        return Err(explain(project));
    }

    let mut checks = strings(&plan["checks"]);
    let add_check = needs_default_check(&checks, path);
    if add_check {
        checks.push(DEFAULT_CHECK.to_string());
    }
    let (title, message) = confirmation(name, &strings(&project["packages"]), &checks, project["base"].as_str());
    let confirmed = app
        .dialog()
        .message(message)
        .title(title)
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom("Update".to_string(), "Cancel".to_string()))
        .blocking_show();
    if !confirmed {
        return Ok(None);
    }

    open_pull_request(app, path, add_check).map(Some)
}

/// Whether to run Laravel's tests, because no checks are configured and the project has a tests folder
fn needs_default_check(checks: &[String], path: &str) -> bool {
    checks.is_empty() && Path::new(path).join("tests").is_dir()
}

/// The update itself, after it was confirmed.
fn open_pull_request(app: &AppHandle, path: &str, add_check: bool) -> Result<Opened, String> {
    let mut arguments = vec!["update", "--path", path, "--security", "--pull-request"];
    if add_check {
        arguments.extend(["--check", DEFAULT_CHECK]);
    }
    let result = orchard(app, &arguments)?;
    let project = result["projects"].get(0).ok_or("Orchard did not report on the project.")?;
    match (project["status"].as_str(), project["pull_request"].as_str()) {
        (Some("success"), Some(url)) => Ok(Opened { url: url.to_string(), warning: project["warning"].as_str().map(String::from) }),
        _ => Err(explain(project)),
    }
}

/// List a pull request that was just opened, until GitHub is asked about it.
fn add_pull_request(app: &AppHandle, name: &str, path: &str, url: String) {
    let state = app.state::<Mutex<AppState>>();
    let mut state = state.lock().unwrap();
    state.pull_requests.retain(|p| p.url != url);
    let opened = PullRequest { project: name.to_string(), path: path.to_string(), url, is_update: true, state: State::Unknown };
    state.pull_requests.insert(0, opened);
}

/// A project that can be fixed
struct Ready {
    name: String,
    path: String,
    packages: usize,
    add_check: bool,
}

/// Fix every vulnerable project, one after the other, each in its own pull request. One question is asked first,
/// naming them all. A project that fails is left as it was, and the others go on.
fn fix_all(app: &AppHandle) {
    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        if state.updating.is_some() || state.checking || state.installing {
            return;
        }
        state.updating = Some("all projects".to_string());
        state.progress = Some("Seeing what can be fixed…".to_string());
        state.stop = false;
    }
    refresh(app);

    let result = fix_projects(app);

    let stopped = {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        state.updating = None;
        state.progress = None;
        std::mem::take(&mut state.stop)
    };
    refresh(app);
    match result {
        Ok(None) => {}
        Ok(Some(report)) => {
            let opened = report.opened;
            if opened > 0 {
                let title = if opened == 1 { "1 pull request opened".to_string() } else { format!("{opened} pull requests opened") };
                let body = "Review them and merge them when you're ready. They're in the menu under Orchard's pull requests.";
                let _ = app.notification().builder().title(title).body(body).show();
                let app = app.clone();
                thread::spawn(move || check(&app));
            }
            if !report.failed.is_empty() || (stopped && report.left > 0) {
                app.dialog()
                    .message(report_message(&report))
                    .title("Not every project was fixed")
                    .kind(MessageDialogKind::Warning)
                    .blocking_show();
            }
        }
        Err(message) => {
            app.dialog().message(message).title("No project was updated").kind(MessageDialogKind::Warning).blocking_show();
        }
    }
}

struct Report {
    opened: usize,
    /// Name, and why
    failed: Vec<(String, String)>,
    /// Not started, because the user stopped
    left: usize,
}

/// Returns None if it was cancelled.
fn fix_projects(app: &AppHandle) -> Result<Option<Report>, String> {
    // Changes nothing
    let plan = orchard(app, &["update", "--security", "--pull-request", "--dry-run"])?;
    if plan.get("checks").is_none() {
        return Err(NEEDS_ORCHARD.to_string());
    }
    let waiting: Vec<String> = {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().unwrap();
        state.pull_requests.iter().filter(|p| p.replaces_fix()).map(|p| p.path.clone()).collect()
    };
    let checks = strings(&plan["checks"]);
    let (ready, left_out) = sort_plan(&plan, &waiting, &checks);
    if ready.is_empty() {
        return Err(format!("None of them can be fixed this way now.{}", listed(&left_out)));
    }

    let confirmed = app
        .dialog()
        .message(confirmation_for_all(&ready, &left_out, &checks))
        .title(if ready.len() == 1 { "Fix 1 project?".to_string() } else { format!("Fix {} projects?", ready.len()) })
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom("Update".to_string(), "Cancel".to_string()))
        .blocking_show();
    if !confirmed {
        return Ok(None);
    }

    let mut report = Report { opened: 0, failed: Vec::new(), left: 0 };
    for (index, project) in ready.iter().enumerate() {
        {
            let state = app.state::<Mutex<AppState>>();
            let mut state = state.lock().unwrap();
            if state.stop {
                report.left = ready.len() - index;
                break;
            }
            state.updating = Some(project.name.clone());
            state.progress = Some(format!("Updating {} ({} of {})…", project.name, index + 1, ready.len()));
        }
        refresh(app);
        match open_pull_request(app, &project.path, project.add_check) {
            Ok(opened) => {
                report.opened += 1;
                add_pull_request(app, &project.name, &project.path, opened.url);
            }
            Err(message) => report.failed.push((project.name.clone(), message)),
        }
    }
    Ok(Some(report))
}

/// The projects that an update would change, and the vulnerable ones it can't, with a short reason.
fn sort_plan(plan: &Value, waiting: &[String], checks: &[String]) -> (Vec<Ready>, Vec<(String, String)>) {
    let (mut ready, mut left_out) = (Vec::new(), Vec::new());
    for project in plan["projects"].as_array().into_iter().flatten() {
        let (Some(name), Some(path)) = (project["name"].as_str(), project["path"].as_str()) else { continue };
        let reason = match project["reason"].as_str().unwrap_or_default() {
            "NOT_VULNERABLE" => continue,
            // Its pull request is already open
            _ if waiting.iter().any(|p| p == path) => continue,
            "DRY_RUN" => {
                let (name, path, packages) = (name.to_string(), path.to_string(), strings(&project["packages"]).len());
                ready.push(Ready { add_check: needs_default_check(checks, &path), name, path, packages });
                continue;
            }
            "UNPUSHED_BASE" => "its branch isn't on GitHub",
            "NOT_GIT_REPO" => "not in a git repository",
            "BRANCH_EXISTS" => "today's update branch already exists",
            "AUDIT_FAILED" => "its packages couldn't be checked",
            other => other,
        };
        left_out.push((name.to_string(), reason.to_string()));
    }
    (ready, left_out)
}

/// "\n\nLeft out:\n• blog: its branch isn't on GitHub"
fn listed(left_out: &[(String, String)]) -> String {
    if left_out.is_empty() {
        return String::new();
    }
    format!("\n\nLeft out:\n{}", list(left_out.iter().map(|(name, reason)| format!("{name}: {reason}"))))
}

fn list(lines: impl ExactSizeIterator<Item = String>) -> String {
    let more = lines.len().saturating_sub(LISTED_PROJECTS);
    let mut shown: Vec<String> = lines.take(LISTED_PROJECTS).map(|line| format!("• {line}")).collect();
    if more > 0 {
        shown.push(format!("and {more} more"));
    }
    shown.join("\n")
}

fn confirmation_for_all(ready: &[Ready], left_out: &[(String, String)], checks: &[String]) -> String {
    let projects = list(ready.iter().map(|p| {
        let packages = if p.packages == 1 { "1 package".to_string() } else { format!("{} packages", p.packages) };
        let untested = if checks.is_empty() && !p.add_check { ", no tests will run" } else { "" };
        format!("{}: {packages}{untested}", p.name)
    }));
    let tests = if checks.is_empty() { format!("\"{DEFAULT_CHECK}\"") } else { checks.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(" and ") };
    let tested = if checks.is_empty() && !ready.iter().any(|p| p.add_check) {
        String::new()
    } else {
        format!("{tests} then runs{}. If it fails, nothing is committed for that project, and the others go on. ", if checks.is_empty() { " where there are tests" } else { "" })
    };
    format!(
        "Orchard will update the vulnerable packages of these projects, one after the other:\n{projects}\n\n\
         Each is updated in a separate copy, on a new branch. Your folders and the branches they are on stay exactly as they are. \
         {tested}Each gets its own pull request for you to review. Orchard never merges them.{}",
        listed(left_out)
    )
}

fn report_message(report: &Report) -> String {
    let mut parts = Vec::new();
    if report.opened > 0 {
        parts.push(format!("Pull requests opened: {}.", report.opened));
    }
    if !report.failed.is_empty() {
        // The first line says what happened, the rest is output
        let failed = report.failed.iter().map(|(name, why)| format!("{name}: {}", truncate(why.lines().next().unwrap_or_default(), 200)));
        parts.push(format!("Not updated:\n{}", list(failed)));
    }
    if report.left > 0 {
        parts.push(format!("You stopped before {} more.", report.left));
    }
    parts.join("\n\n")
}

fn strings(json: &Value) -> Vec<String> {
    json.as_array().map(|items| items.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default()
}

/// The question asked before an update: what will happen, and what won't.
fn confirmation(name: &str, packages: &[String], checks: &[String], base: Option<&str>) -> (String, String) {
    let what = match packages.len() {
        0 => "the vulnerable packages".to_string(),
        1..=4 => packages.join(", "),
        n => format!("{n} vulnerable packages"),
    };
    let tests = if checks.is_empty() {
        "No tests will run: none are configured, and the project has no tests folder. ".to_string()
    } else {
        format!("Then it runs {}. If that fails, nothing is committed. Otherwise it ", checks.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(" and "))
    };
    let open = if checks.is_empty() { "It then " } else { "" };
    let into = base.map(|b| format!(" into {b}")).unwrap_or_default();

    (
        format!("Fix vulnerabilities in {name}?"),
        format!(
            "Orchard will update {what} in a separate copy of the project, on a new branch. Your folder and the branch it is on stay exactly as they are.\n\n\
             {tests}{open}pushes the new branch and opens a pull request{into} for you to review. Orchard never merges it."
        ),
    )
}

/// Why Orchard skipped a project, or why its update failed, in words for the menu's user.
fn explain(project: &Value) -> String {
    let reason = project["reason"].as_str().unwrap_or_default();
    // Updated, but composer.json allows no version with a fix
    if project["status"].as_str() == Some("success") && project["changes"].as_array().is_some_and(Vec::is_empty) {
        let warning = project["warning"].as_str().map(|w| format!("\n\n{w}")).unwrap_or_default();
        return format!(
            "The versions that composer.json allows have no fix, so there was nothing to change and no pull request was opened. \
             Fixing it needs a newer version there, for which \"orchard upgrade\" can help.{warning}"
        );
    }

    let error = project["error"].as_str().map(|e| truncate(e.trim(), 300)).filter(|e| !e.is_empty());
    let text = match reason {
        "UNPUSHED_BASE" => "Its current branch isn't on GitHub, so a pull request has nothing to go into. Push the branch, then try again.".to_string(),
        "BRANCH_EXISTS" => "A branch with the name Orchard uses for today's update already exists, and Orchard didn't create it, so Orchard leaves it alone.".to_string(),
        "NOT_GIT_REPO" => "It isn't in a git repository.".to_string(),
        "NOT_VULNERABLE" => "Orchard found no vulnerable Composer packages to update. They may be fixed already: check again. npm packages are included only when \"npm\" is on in ~/.orchard.json.".to_string(),
        "AUDIT_FAILED" => "Orchard couldn't check its packages for vulnerabilities. Is the network available?".to_string(),
        "BRANCH_FAILED" => "Git couldn't create the separate copy for the update. Often this is the network.".to_string(),
        r if r.starts_with("Check failed") => format!("{r}. The update was not committed or pushed, and the project is as it was."),
        "" => "Orchard did not say why.".to_string(),
        r => format!("{r}."),
    };
    match error {
        Some(error) if !reason.starts_with("Check failed") => format!("{text}\n\n{error}"),
        _ => text,
    }
}

fn debug(state: &View, health: Health, start_at_login: bool) {
    eprintln!(
        "[menu] icon={} orchard={:?} status={:?} projects={} notifications={} snoozed={:?} every={}h editors={:?} login={}",
        match health {
            Health::Ok => "ok",
            Health::Warning => "warning",
            Health::Problem => "problem",
            Health::Unknown => "unknown",
        },
        state.has_orchard,
        status(state),
        state.projects.len(),
        state.settings.notifications,
        state.settings.snooze_label(),
        state.settings.check_hours,
        state.editors.iter().map(|e| e.name).collect::<Vec<_>>(),
        start_at_login,
    );
    for project in state.projects.iter().take(MAX_PROJECTS) {
        eprintln!("[menu]   {} — {}", project.name, project.summary());
        for problem in project.problems.iter().take(MAX_PROBLEMS) {
            eprintln!("[menu]       {}", problem.label);
        }
    }
    for pull_request in &state.pull_requests {
        eprintln!("[menu]   pull request: {}", pull_request_label(pull_request));
    }
    if let Some(version) = &state.new_version {
        eprintln!("[menu]   {}", update_label(version, state.installing));
    }
}

fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Show in Finder"
    } else if cfg!(windows) {
        "Show in Explorer"
    } else {
        "Show in file manager"
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>())
    }
}

fn ago(time: SystemTime) -> String {
    let seconds = time.elapsed().map(|d| d.as_secs()).unwrap_or(0);
    match seconds {
        0..=59 => "just now".to_string(),
        60..=119 => "a minute ago".to_string(),
        120..=3599 => format!("{} minutes ago", seconds / 60),
        3600..=7199 => "an hour ago".to_string(),
        7200..=86399 => format!("{} hours ago", seconds / 3600),
        86400..=172799 => "yesterday".to_string(),
        _ => format!("{} days ago", seconds / 86400),
    }
}

/// Open the dashboard, at a project's page if given. Uses a dashboard that is already running,
/// such as one started with `orchard serve`, or starts one in the background.
fn open_dashboard(app: &AppHandle, project: Option<String>) {
    let app = app.clone();
    thread::spawn(move || {
        let address = SocketAddr::from(([127, 0, 0, 1], DASHBOARD_PORT));
        let running = |timeout| TcpStream::connect_timeout(&address, timeout).is_ok();

        if !running(Duration::from_millis(300)) {
            let started = {
                let state = app.state::<Mutex<AppState>>();
                let mut state = state.lock().unwrap();
                match state.orchard.clone() {
                    Some(orchard) => command(&orchard)
                        .args(["serve", "--port", &DASHBOARD_PORT.to_string(), "--no-interaction"])
                        .env("PATH", &state.path)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .map(|child| state.dashboard = Some(child))
                        .is_ok(),
                    None => false,
                }
            };
            let deadline = Instant::now() + Duration::from_secs(15);
            while started && !running(Duration::from_millis(200)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(200));
            }
        }

        let mut url = format!("http://127.0.0.1:{DASHBOARD_PORT}/");
        if let Some(path) = project {
            url.push('#');
            url.push_str(&encode(&path));
        }
        let _ = app.opener().open_url(url, None::<&str>);
    });
}

/// As JavaScript's encodeURIComponent, which the dashboard uses for a project's address.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A command that, on Windows, opens no console window: the app has none, so each run would flash one.
fn command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// The PATH of a terminal. On macOS and Linux, apps started from the Dock or a menu get a short one,
/// without Herd's PHP, Homebrew or Composer's tools, so ask the login shell. Its own files, such as
/// .zshrc, often add to PATH, so the shell runs as an interactive one too.
fn terminal_path() -> String {
    let inherited = std::env::var("PATH").unwrap_or_default();
    if cfg!(windows) {
        return inherited;
    }

    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let child = Command::new(&shell)
        .args(["-ilc", "printf '\\n__ORCHARD_PATH__%s__ORCHARD_PATH__\\n' \"$PATH\""])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return inherited };

    // A shell that waits for input would block the app
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        return inherited;
    }

    let mut output = String::new();
    let _ = child.stdout.take().map(|mut out| out.read_to_string(&mut output));
    output
        .split("__ORCHARD_PATH__")
        .nth(1)
        .filter(|path| !path.is_empty())
        .map(|path| format!("{path}:{inherited}"))
        .unwrap_or(inherited)
}

/// Where `orchard` is: on the PATH, or where its installation guide puts it.
fn find_orchard(path: &str) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) { &["orchard.bat", "orchard.cmd", "orchard.exe"] } else { &["orchard"] };
    let mut folders: Vec<PathBuf> = std::env::split_paths(path).collect();
    if let Some(home) = home() {
        folders.push(home.join(".local/bin"));
        folders.push(home.join(".composer/vendor/bin"));
        folders.push(home.join(".config/composer/vendor/bin"));
    }
    // "composer global require" on Windows
    if let Some(app_data) = std::env::var_os("APPDATA") {
        folders.push(PathBuf::from(app_data).join("Composer").join("vendor").join("bin"));
    }

    folders.iter().flat_map(|folder| names.iter().map(move |name| folder.join(name))).find(|file| is_executable(file))
}

fn is_executable(file: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        file.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check_output() -> Value {
        json!({
            "format": 1,
            "checked_at": "2026-12-16T04:47:56+00:00",
            "problems": [
                {"name": "api", "path": "/sites/api", "severity": "high", "problems": [
                    {"type": "vulnerability", "text": "medium vulnerability in laravel/framework", "severity": "medium", "manager": "composer", "package": "laravel/framework"},
                    {"type": "vulnerability", "text": "high vulnerability in laravel/framework", "severity": "high", "manager": "composer", "package": "laravel/framework"},
                    {"type": "vulnerability", "text": "low vulnerability in vite", "severity": "low", "manager": "npm", "package": "vite"},
                    {"type": "support", "text": "PHP 8.2: security fixes only, until 31 Dec 2026", "severity": null, "manager": null, "package": null}
                ]},
                {"name": "blog", "path": "/sites/blog", "severity": null, "problems": [
                    {"type": "support", "text": "Laravel 10: no security fixes since 4 Feb 2025", "severity": null, "manager": null, "package": null}
                ]},
                {"name": "shop", "path": "/sites/shop", "severity": "critical", "problems": [
                    {"type": "vulnerability", "text": "critical vulnerability in guzzlehttp/guzzle", "severity": "critical", "manager": "composer", "package": "guzzlehttp/guzzle"}
                ]}
            ]
        })
    }

    #[test]
    fn groups_vulnerabilities_by_package_most_severe_first() {
        let projects = parse_problems(&check_output());
        let api = &projects[0];

        assert_eq!(api.name, "api");
        assert_eq!(
            api.problems.iter().map(|p| p.label.as_str()).collect::<Vec<_>>(),
            vec!["laravel/framework — 1 high, 1 medium", "vite (npm) — 1 low", "PHP 8.2: security fixes only, until 31 Dec 2026"],
        );
        assert_eq!(api.summary(), "1 high, 1 medium, 1 low");
    }

    #[test]
    fn sorts_projects_by_their_worst_problem() {
        let mut projects = parse_problems(&check_output());
        sort_projects(&mut projects);

        assert_eq!(projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["shop", "api", "blog"]);
        assert_eq!(projects[2].summary(), "Laravel 10: no security fixes since 4 Feb 2025");
    }

    #[test]
    fn health_follows_the_worst_problem() {
        let view = |projects: Vec<ProjectProblems>| View {
            has_orchard: true,
            checking: false,
            last_error: None,
            projects,
            checked: Some(SystemTime::now()),
            settings: Settings::default(),
            updating: None,
            progress: None,
            stop: false,
            pull_requests: Vec::new(),
            new_version: None,
            installing: false,
            editors: Vec::new(),
        };
        let projects = parse_problems(&check_output());

        assert!(health(&view(projects.clone())) == Health::Problem);
        assert!(health(&view(projects.into_iter().filter(|p| p.name == "blog").collect())) == Health::Warning);
        assert!(health(&view(vec![])) == Health::Ok);
        assert!(health(&View { checking: true, ..view(vec![]) }) == Health::Unknown);
        assert!(health(&View { has_orchard: false, ..view(vec![]) }) == Health::Unknown);
    }

    #[test]
    fn names_what_was_found_during_a_snooze() {
        let check = json!({"alerts": [{"project": "shop", "path": "/sites/shop", "severity": "high", "problems": ["…"]}]});
        assert_eq!(with_new_problems(&check), vec![("/sites/shop".to_string(), "shop".to_string())]);
        assert!(with_new_problems(&json!({"first_check": true})).is_empty());

        let names = |n: usize| (1..=n).map(|i| format!("app-{i}")).collect::<Vec<_>>();
        assert_eq!(missed_notification(&names(0)), None);
        assert_eq!(missed_notification(&names(1)).unwrap().0, "Orchard: new problems in 1 project");
        assert_eq!(missed_notification(&names(6)).unwrap(), (
            "Orchard: new problems in 6 projects".to_string(),
            "Found while notifications were snoozed: app-1, app-2, app-3, app-4 and 2 more".to_string(),
        ));
    }

    #[test]
    fn summarizes_the_week() {
        let mut projects = parse_problems(&check_output());
        sort_projects(&mut projects);
        let pull_request = |state| PullRequest { project: "shop".into(), path: "/sites/shop".into(), url: "https://x/1".into(), is_update: true, state };

        assert_eq!(summary(&[], &[]), "No known problems in your projects.");
        assert_eq!(
            summary(&projects, &[pull_request(State::Unknown), pull_request(State::Merged)]),
            "3 projects need attention, 2 with known vulnerabilities. Start with shop, api, blog. 1 pull request is waiting."
        );
        assert_eq!(summary(&projects[2..], &[]), "1 project needs attention. Start with blog.");
    }

    #[test]
    fn asks_once_for_all_projects() {
        let project = |name: &str, reason: &str, packages: Value| json!({"name": name, "path": format!("/none/{name}"), "reason": reason, "packages": packages});
        let plan = json!({"projects": [
            project("shop", "DRY_RUN", json!(["laravel/framework", "guzzlehttp/guzzle"])),
            project("api", "DRY_RUN", json!(["laravel/framework"])),
            project("busy", "DRY_RUN", json!(["laravel/framework"])),
            project("blog", "UNPUSHED_BASE", json!([])),
            project("fine", "NOT_VULNERABLE", json!([]))
        ]});
        let (ready, left_out) = sort_plan(&plan, &["/none/busy".to_string()], &[]);
        assert_eq!(ready.iter().map(|p| (p.name.as_str(), p.packages)).collect::<Vec<_>>(), vec![("shop", 2), ("api", 1)]);
        assert_eq!(left_out, vec![("blog".to_string(), "its branch isn't on GitHub".to_string())]);

        let untested = confirmation_for_all(&ready, &left_out, &[]);
        assert!(untested.contains("• shop: 2 packages, no tests will run\n• api: 1 package, no tests will run"));
        assert!(!untested.contains("then runs"));
        assert!(untested.ends_with("Left out:\n• blog: its branch isn't on GitHub"));
        let tested = confirmation_for_all(&ready, &[], &["composer test".to_string()]);
        assert!(tested.contains("\"composer test\" then runs. If it fails, nothing is committed for that project"));
        assert!(tested.ends_with("Orchard never merges them."));
    }

    #[test]
    fn reports_what_was_not_fixed() {
        let report = Report { opened: 2, failed: vec![("api".into(), "Check failed: php artisan test.\n\noutput".into())], left: 3 };
        assert_eq!(report_message(&report), "Pull requests opened: 2.\n\nNot updated:\n• api: Check failed: php artisan test.\n\nYou stopped before 3 more.");
        assert!(list((0..12).map(|i| i.to_string())).ends_with("• 9\nand 2 more"));
    }

    #[test]
    fn reads_the_check_time() {
        let checked = parse_checked_at(&check_output()).unwrap();
        assert_eq!(checked.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs(), 1_797_396_476);
        assert!(parse_checked_at(&json!({"checked_at": null})).is_none());
    }

    #[test]
    fn encodes_paths_as_the_dashboard_does() {
        assert_eq!(encode("/Users/me/sites/my app"), "%2FUsers%2Fme%2Fsites%2Fmy%20app");
        assert_eq!(encode(r"C:\sites\shop"), "C%3A%5Csites%5Cshop");
    }

    #[test]
    fn short_texts() {
        assert_eq!(truncate("laravel/framework", 30), "laravel/framework");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(ago(SystemTime::now()), "just now");
        assert_eq!(ago(SystemTime::now() - Duration::from_secs(3 * 3600)), "3 hours ago");
    }

    #[test]
    fn confirmation_says_what_runs_and_what_stays() {
        let packages = vec!["laravel/framework".to_string(), "guzzlehttp/guzzle".to_string()];
        let (title, message) = confirmation("billing-api", &packages, &["php artisan test".to_string()], Some("main"));
        assert_eq!(title, "Fix vulnerabilities in billing-api?");
        assert!(message.starts_with("Orchard will update laravel/framework, guzzlehttp/guzzle in a separate copy"));
        assert!(message.contains("Then it runs \"php artisan test\". If that fails, nothing is committed. Otherwise it pushes"));
        assert!(message.contains("opens a pull request into main for you to review. Orchard never merges it."));

        let many: Vec<String> = (0..5).map(|i| format!("p/{i}")).collect();
        let (_, message) = confirmation("app", &many, &[], None);
        assert!(message.contains("update 5 vulnerable packages"));
        assert!(message.contains("No tests will run: none are configured, and the project has no tests folder. It then pushes"));
        assert!(message.contains("opens a pull request for you"));
    }

    #[test]
    fn explains_skips_and_failures() {
        let project = |reason: &str, error: Value| serde_json::json!({"reason": reason, "error": error});
        assert!(explain(&project("UNPUSHED_BASE", Value::Null)).starts_with("Its current branch isn't on GitHub"));
        assert_eq!(
            explain(&project("Check failed: php artisan test", serde_json::json!("1 test failed"))),
            "Check failed: php artisan test. The update was not committed or pushed, and the project is as it was."
        );
        let unfixable = serde_json::json!({"status": "success", "reason": null, "changes": [], "warning": "Still vulnerable: acme/bad", "error": null});
        assert!(explain(&unfixable).starts_with("The versions that composer.json allows have no fix"));
        assert!(explain(&unfixable).ends_with("\n\nStill vulnerable: acme/bad"));
        assert_eq!(explain(&project("Push failed", serde_json::json!("  denied  "))), "Push failed.\n\ndenied");
    }

}
