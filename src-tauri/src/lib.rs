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

use serde::Deserialize;
use tauri::image::Image;
use tauri::menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_opener::OpenerExt;

const TRAY_ID: &str = "orchard";
const DASHBOARD_PORT: u16 = 8484;
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_PROJECTS: usize = 15;
const MAX_PROBLEMS: usize = 8;
const INSTALL_URL: &str = "https://github.com/Williamug/orchard/blob/main/docs/installation.md";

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

/// "1 critical, 3 high"
fn count_severities(counts: &BTreeMap<u8, usize>) -> String {
    counts.iter().map(|(rank, count)| format!("{count} {}", SEVERITIES[*rank as usize])).collect::<Vec<_>>().join(", ")
}

impl ProjectProblems {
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

const SEVERITIES: [&str; 5] = ["critical", "high", "medium", "low", "unknown"];

#[derive(Clone, Copy, PartialEq)]
enum Health {
    Ok,
    Warning,
    Problem,
    Unknown,
}

// The last check, as Orchard keeps it in ~/.orchard/last-check.json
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

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(Mutex::new(AppState::default()))
        .setup(|app| {
            // A menu bar app: no Dock icon
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            {
                let state = app.state::<Mutex<AppState>>();
                let mut state = state.lock().unwrap();
                state.path = terminal_path();
                state.orchard = find_orchard(&state.path);
            }
            load_last_check(app.handle());

            TrayIconBuilder::with_id(TRAY_ID)
                .icon(icon(health(app.handle())))
                .tooltip("Orchard")
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
                .build(app)?;
            refresh(app.handle());

            // Check now if the last check is old, then regularly
            let handle = app.handle().clone();
            thread::spawn(move || loop {
                let age = handle.state::<Mutex<AppState>>().lock().unwrap().checked.and_then(|t| t.elapsed().ok());
                if age.map_or(true, |age| age >= CHECK_EVERY) {
                    check(&handle);
                }
                thread::sleep(Duration::from_secs(15 * 60));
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

/// Run `orchard check`, which also saves what it found, then show the result.
fn check(app: &AppHandle) {
    let (orchard, path) = {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        if state.checking {
            return;
        }
        match state.orchard.clone() {
            Some(orchard) => {
                state.checking = true;
                (orchard, state.path.clone())
            }
            None => return,
        }
    };
    refresh(app);

    // The app shows its own state, so Orchard's notification is not needed
    let output = Command::new(&orchard)
        .args(["check", "--json", "--no-notify", "--no-interaction"])
        .env("PATH", &path)
        .stdin(Stdio::null())
        .output();

    let error = match output {
        // 1 means "something new", which is not an error
        Ok(output) if matches!(output.status.code(), Some(0) | Some(1)) => None,
        Ok(output) => Some(first_line(&String::from_utf8_lossy(&output.stdout), &String::from_utf8_lossy(&output.stderr))),
        Err(error) => Some(error.to_string()),
    };

    {
        let state = app.state::<Mutex<AppState>>();
        let mut state = state.lock().unwrap();
        state.checking = false;
        state.last_error = error;
    }
    load_last_check(app);
    refresh(app);
}

fn first_line(stdout: &str, stderr: &str) -> String {
    // Orchard reports errors as {"error": "…"} with --json
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(stdout) {
        if let Some(error) = value.get("error").and_then(|e| e.as_str()) {
            return error.to_string();
        }
    }
    stderr.lines().chain(stdout.lines()).find(|l| !l.trim().is_empty()).unwrap_or("Orchard failed").trim().to_string()
}

fn last_check_file() -> Option<PathBuf> {
    home().map(|home| home.join(".orchard").join("last-check.json"))
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn load_last_check(app: &AppHandle) {
    let Some(file) = last_check_file() else { return };
    let checked = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
    let Ok(contents) = std::fs::read_to_string(&file) else { return };
    let Ok(last) = serde_json::from_str::<LastCheck>(&contents) else { return };

    let mut projects: Vec<ProjectProblems> = last
        .projects
        .into_iter()
        .filter(|(_, p)| !p.problems.is_empty())
        .map(|(path, p)| {
            let mut vulnerabilities = BTreeMap::new();
            let mut packages: BTreeMap<String, BTreeMap<u8, usize>> = BTreeMap::new();
            let mut problems = Vec::new();

            for (key, problem) in &p.problems {
                // Keys are "composer:package:advisory", "npm:package:advisory" or "support:…"
                let mut parts = key.splitn(3, ':');
                match (parts.next(), parts.next(), &problem.severity) {
                    (Some(manager @ ("composer" | "npm")), Some(package), Some(severity)) => {
                        let rank = SEVERITIES.iter().position(|s| s == severity).unwrap_or(4) as u8;
                        *vulnerabilities.entry(rank).or_insert(0) += 1;
                        let name = if manager == "npm" { format!("{package} (npm)") } else { package.to_string() };
                        *packages.entry(name).or_default().entry(rank).or_insert(0) += 1;
                    }
                    _ => problems.push(Problem { label: problem.text.clone(), worst: 9 }),
                }
            }
            for (package, counts) in packages {
                let worst = counts.keys().next().copied().unwrap_or(4);
                problems.push(Problem { label: format!("{package} — {}", count_severities(&counts)), worst });
            }
            problems.sort_by(|a, b| a.worst.cmp(&b.worst).then(a.label.cmp(&b.label)));

            ProjectProblems { name: p.name, path, problems, vulnerabilities }
        })
        .collect();

    // Most severe first, then most problems
    projects.sort_by(|a, b| a.worst().cmp(&b.worst()).then(b.problems.len().cmp(&a.problems.len())).then(a.name.cmp(&b.name)));

    let state = app.state::<Mutex<AppState>>();
    let mut state = state.lock().unwrap();
    state.projects = projects;
    state.checked = checked;
}

fn health(app: &AppHandle) -> Health {
    let state = app.state::<Mutex<AppState>>();
    let state = state.lock().unwrap();
    if state.orchard.is_none() || state.checking || state.checked.is_none() {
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
    let health = health(app);
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let _ = tray.set_icon(Some(icon(health)));
    if std::env::var_os("ORCHARD_DESKTOP_DEBUG").is_some() {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().unwrap();
        eprintln!(
            "[menu] icon={} orchard={:?} checking={} error={:?} projects={}",
            match health { Health::Ok => "ok", Health::Warning => "warning", Health::Problem => "problem", Health::Unknown => "unknown" },
            state.orchard, state.checking, state.last_error, state.projects.len(),
        );
        for project in state.projects.iter().take(MAX_PROJECTS) {
            eprintln!("[menu]   {} — {}", project.name, project.summary());
            for problem in project.problems.iter().take(MAX_PROBLEMS) {
                eprintln!("[menu]       {}", problem.label);
            }
        }
    }
    if let Ok(menu) = build_menu(app) {
        let _ = tray.set_menu(Some(menu));
    }
    let _ = set_tooltip(&tray, app);
}

fn set_tooltip(tray: &TrayIcon, app: &AppHandle) -> tauri::Result<()> {
    let state = app.state::<Mutex<AppState>>();
    let count = state.lock().unwrap().projects.len();
    tray.set_tooltip(Some(match count {
        0 => "Orchard".to_string(),
        1 => "Orchard: 1 project needs attention".to_string(),
        n => format!("Orchard: {n} projects need attention"),
    }))
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let state = app.state::<Mutex<AppState>>();
    let state = state.lock().unwrap();
    let mut items: Vec<Box<dyn IsMenuItem<Wry>>> = Vec::new();
    let text = |label: &str| MenuItem::new(app, label, false, None::<&str>);
    let action = |id: &str, label: &str| MenuItem::with_id(app, id, label, true, None::<&str>);

    if state.orchard.is_none() {
        items.push(Box::new(text("The orchard command was not found")?));
        items.push(Box::new(action("install", "How to install Orchard…")?));
        items.push(Box::new(PredefinedMenuItem::separator(app)?));
        items.push(Box::new(action("quit", "Quit Orchard")?));
        return Menu::with_items(app, &items.iter().map(|i| i.as_ref()).collect::<Vec<_>>());
    }

    let headline = match (state.checked, state.projects.len()) {
        (None, _) => "Not checked yet".to_string(),
        (Some(_), 0) => "No known problems".to_string(),
        (Some(_), 1) => "1 project needs attention".to_string(),
        (Some(_), n) => format!("{n} projects need attention"),
    };
    items.push(Box::new(text(&headline)?));

    let status = if state.checking {
        "Checking…".to_string()
    } else if let Some(error) = &state.last_error {
        format!("Last check failed: {}", truncate(error, 60))
    } else if let Some(checked) = state.checked {
        format!("Checked {}", ago(checked))
    } else {
        String::new()
    };
    if !status.is_empty() {
        items.push(Box::new(text(&status)?));
    }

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
    items.push(Box::new(action("quit", "Quit Orchard")?));

    Menu::with_items(app, &items.iter().map(|i| i.as_ref()).collect::<Vec<_>>())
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
                    Some(orchard) => Command::new(orchard)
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
