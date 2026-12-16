//! Orchard in the menu bar. The app runs the `orchard` command and shows what it found:
//! all checking, updating and upgrading stays in Orchard itself.

use std::collections::BTreeMap;
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

const TRAY_ID: &str = "orchard";
const DASHBOARD_PORT: u16 = 8484;
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const TICK: Duration = Duration::from_secs(60);
const MAX_PROJECTS: usize = 15;
const MAX_PROBLEMS: usize = 8;
const NOTIFIED_PROJECTS: usize = 2;
const INSTALL_URL: &str = "https://github.com/Williamug/orchard/blob/main/docs/installation.md";
const SEVERITIES: [&str; 5] = ["critical", "high", "medium", "low", "unknown"];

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
}

/// A copy of what the menu shows. The tray is updated on the main thread, so the state's lock must not be
/// held meanwhile: a menu click, which also runs there, would wait for it forever.
struct View {
    has_orchard: bool,
    checking: bool,
    last_error: Option<String>,
    projects: Vec<ProjectProblems>,
    checked: Option<SystemTime>,
    notifications: bool,
}

impl AppState {
    fn view(&self) -> View {
        View {
            has_orchard: self.orchard.is_some(),
            checking: self.checking,
            last_error: self.last_error.clone(),
            projects: self.projects.clone(),
            checked: self.checked,
            notifications: self.settings.notifications,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    notifications: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { notifications: true }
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
                state.settings = load_settings(&handle);
                state.path = terminal_path();
                state.orchard = find_orchard(&state.path);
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
                let age = handle.state::<Mutex<AppState>>().lock().unwrap().checked.and_then(|t| t.elapsed().ok());
                if age.is_none_or(|age| age >= CHECK_EVERY) {
                    check(&handle);
                }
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
        "notifications" => {
            {
                let state = app.state::<Mutex<AppState>>();
                let mut state = state.lock().unwrap();
                state.settings.notifications = !state.settings.notifications;
                save_settings(app, &state.settings);
            }
            refresh(app);
        }
        "login" => {
            let autolaunch = app.autolaunch();
            let _ = if autolaunch.is_enabled().unwrap_or(false) { autolaunch.disable() } else { autolaunch.enable() };
            refresh(app);
        }
        "quit" => app.exit(0),
        _ => {
            if let Some(path) = id.strip_prefix("open:") {
                open_dashboard(app, Some(path.to_string()));
            } else if let Some(path) = id.strip_prefix("reveal:") {
                let _ = app.opener().reveal_item_in_dir(path);
            }
        }
    }
}

fn settings_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|dir| dir.join("settings.json"))
}

fn load_settings(app: &AppHandle) -> Settings {
    settings_file(app)
        .and_then(|file| std::fs::read_to_string(file).ok())
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_default()
}

fn save_settings(app: &AppHandle, settings: &Settings) {
    if let Some(file) = settings_file(app) {
        let _ = file.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(file, serde_json::to_string_pretty(settings).unwrap_or_default());
    }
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
    if !app.state::<Mutex<AppState>>().lock().unwrap().settings.notifications {
        return;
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
    if state.checking {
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
        entries.push(Box::new(action(&format!("open:{}", project.path), "Open in dashboard")?));
        entries.push(Box::new(action(&format!("reveal:{}", project.path), reveal_label())?));

        let refs: Vec<&dyn IsMenuItem<Wry>> = entries.iter().map(|i| i.as_ref()).collect();
        let label = format!("{dot} {} — {}", project.name, truncate(&project.summary(), 50));
        items.push(Box::new(Submenu::with_items(app, label, true, &refs)?));
    }
    if state.projects.len() > MAX_PROJECTS {
        let more = state.projects.len() - MAX_PROJECTS;
        items.push(Box::new(action("dashboard", &format!("and {more} more in the dashboard…"))?));
    }

    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    items.push(Box::new(MenuItem::with_id(app, "check", "Check now", !state.checking, None::<&str>)?));
    items.push(Box::new(action("dashboard", "Open dashboard")?));
    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    items.push(Box::new(CheckMenuItem::with_id(app, "notifications", "Notify me about new problems", true, state.notifications, None::<&str>)?));
    items.push(Box::new(CheckMenuItem::with_id(app, "login", "Start at login", true, start_at_login, None::<&str>)?));
    items.push(Box::new(PredefinedMenuItem::separator(app)?));
    items.push(Box::new(action("quit", "Quit Orchard")?));

    Ok((menu(&items)?, Some(status_item)))
}

fn debug(state: &View, health: Health, start_at_login: bool) {
    eprintln!(
        "[menu] icon={} orchard={:?} status={:?} projects={} notifications={} login={}",
        match health {
            Health::Ok => "ok",
            Health::Warning => "warning",
            Health::Problem => "problem",
            Health::Unknown => "unknown",
        },
        state.has_orchard,
        status(state),
        state.projects.len(),
        state.notifications,
        start_at_login,
    );
    for project in state.projects.iter().take(MAX_PROJECTS) {
        eprintln!("[menu]   {} — {}", project.name, project.summary());
        for problem in project.problems.iter().take(MAX_PROBLEMS) {
            eprintln!("[menu]       {}", problem.label);
        }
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
            notifications: true,
        };
        let projects = parse_problems(&check_output());

        assert!(health(&view(projects.clone())) == Health::Problem);
        assert!(health(&view(projects.into_iter().filter(|p| p.name == "blog").collect())) == Health::Warning);
        assert!(health(&view(vec![])) == Health::Ok);
        assert!(health(&View { checking: true, ..view(vec![]) }) == Health::Unknown);
        assert!(health(&View { has_orchard: false, ..view(vec![]) }) == Health::Unknown);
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
}
