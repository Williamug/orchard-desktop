//! New versions of this app. Installing one is the work of `orchard menubar install`, which verifies the download
//! against its published checksum, replaces the app and starts it again.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use crate::{command, home};

pub const RELEASE_PAGE: &str = "https://github.com/Williamug/orchard-desktop/releases/latest";
const LATEST_RELEASE: &str = "https://api.github.com/repos/Williamug/orchard-desktop/releases/latest";

/// The latest release's version, such as "0.3.0". An error if GitHub could not be asked.
pub fn latest() -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build().into();
    let release: Value = agent
        .get(LATEST_RELEASE)
        .header("User-Agent", "orchard-desktop")
        .header("Accept", "application/vnd.github+json")
        .call()
        .and_then(|mut response| response.body_mut().read_json())
        .map_err(|error| error.to_string())?;
    let tag = release["tag_name"].as_str().unwrap_or_default();
    let version = tag.strip_prefix('v').unwrap_or(tag);
    numbers(version).map(|_| version.to_string()).ok_or_else(|| "GitHub returned no version".to_string())
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    matches!((numbers(latest), numbers(current)), (Some(latest), Some(current)) if latest > current)
}

/// Only plain versions: a "0.4.0-beta" is not offered.
fn numbers(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<u32> = version.split('.').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

/// Whether `orchard menubar install` would replace this very copy. Another one, such as a .deb package or a build
/// of one's own, would stay as it is next to the new one.
pub fn can_install() -> bool {
    let (Ok(executable), Some(home)) = (std::env::current_exe(), home()) else { return false };
    if cfg!(target_os = "macos") {
        let writable = command(Path::new("/bin/test")).args(["-w", "/Applications"]).status().is_ok_and(|s| s.success());
        executable.starts_with(mac_app(&home, writable))
    } else if cfg!(windows) {
        home.join(".orchard").join("menubar-version").is_file()
    } else {
        // Set by the AppImage: the executable itself is in a temporary folder
        std::env::var_os("APPIMAGE").is_some_and(|file| Path::new(&file) == home.join(".local/bin/orchard-menubar.AppImage"))
    }
}

/// Where Orchard installs the app on macOS
fn mac_app(home: &Path, applications_writable: bool) -> PathBuf {
    let folder = if applications_writable { PathBuf::from("/Applications") } else { home.join("Applications") };
    folder.join("Orchard.app")
}

/// Run `orchard menubar install`, which normally quits this app before it returns. Returns why it failed otherwise.
///
/// Its output goes to a file rather than to this app, which is gone by the time the installer is done.
pub fn install(orchard: &Path, path: &str, log: &Path) -> Result<(), String> {
    let _ = log.parent().map(std::fs::create_dir_all);
    let output = File::create(log).map_err(|error| error.to_string())?;
    let errors = output.try_clone().map_err(|error| error.to_string())?;
    let mut installer = command(orchard);
    installer
        .args(["menubar", "install", "--no-interaction", "--no-ansi"])
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors);
    if let Some(home) = home() {
        installer.current_dir(home);
    }
    // When an app that was started at login quits, macOS also ends the other processes in its group. That would stop
    // the installer between removing the old app and copying the new one.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        installer.process_group(0);
    }

    let status = installer.status().map_err(|error| error.to_string())?;
    if status.success() {
        return Ok(());
    }
    let said = std::fs::read_to_string(log).unwrap_or_default();
    Err(said.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("Orchard did not say why.").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_by_number() {
        assert!(is_newer("0.3.0", "0.2.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(!is_newer("0.3.0", "0.3.0"));
        assert!(!is_newer("0.2.9", "0.3.0"));
        assert!(!is_newer("0.4.0-beta", "0.3.0"));
        assert!(!is_newer("", "0.3.0"));
    }

    #[test]
    fn knows_where_orchard_installs_it() {
        let home = Path::new("/Users/me");
        assert_eq!(mac_app(home, true), Path::new("/Applications/Orchard.app"));
        assert_eq!(mac_app(home, false), Path::new("/Users/me/Applications/Orchard.app"));
        // Tests run from the build folder
        #[cfg(target_os = "macos")]
        assert!(!can_install());
    }

    #[cfg(unix)]
    #[test]
    fn installer_runs_in_its_own_process_group_and_reports_failure() {
        use std::os::unix::fs::PermissionsExt;

        let folder = std::env::temp_dir().join(format!("orchard-desktop-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (orchard, log) = (folder.join("orchard"), folder.join("logs").join("update.log"));
        let script = |body: &str| {
            std::fs::write(&orchard, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&orchard, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path = std::env::var("PATH").unwrap();

        script("echo \"$@\"; echo $$ $(ps -o pgid= -p $$)");
        install(&orchard, &path, &log).unwrap();
        let said = std::fs::read_to_string(&log).unwrap();
        let mut lines = said.lines();
        assert_eq!(lines.next(), Some("menubar install --no-interaction --no-ansi"));
        let ids: Vec<&str> = lines.next().unwrap().split_whitespace().collect();
        assert_eq!(ids[0], ids[1], "the installer leads its own group");

        script("echo Downloading; echo 'the download does not match its published checksum'; echo; exit 1");
        assert_eq!(install(&orchard, &path, &log), Err("the download does not match its published checksum".to_string()));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
