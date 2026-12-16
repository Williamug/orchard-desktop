//! The code editors on this computer, to open a project in.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::command;

/// Name in the menu, application on macOS, and commands elsewhere
const KNOWN: [(&str, &str, &[&str]); 6] = [
    ("PhpStorm", "PhpStorm.app", &["phpstorm", "phpstorm64"]),
    ("VS Code", "Visual Studio Code.app", &["code"]),
    ("Cursor", "Cursor.app", &["cursor"]),
    ("Zed", "Zed.app", &["zed", "zeditor"]),
    ("Sublime Text", "Sublime Text.app", &["subl"]),
    ("VSCodium", "VSCodium.app", &["codium"]),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Editor {
    pub name: &'static str,
    program: PathBuf,
}

/// The editors found, looking in the PATH, or on macOS in the Applications folders.
pub fn find(path: &str, home: Option<&Path>) -> Vec<Editor> {
    if cfg!(target_os = "macos") {
        let mut folders = vec![PathBuf::from("/Applications")];
        folders.extend(home.map(|home| home.join("Applications")));
        find_apps(&folders)
    } else {
        let folders: Vec<PathBuf> = std::env::split_paths(path).collect();
        find_commands(&folders, if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] })
    }
}

fn find_apps(folders: &[PathBuf]) -> Vec<Editor> {
    KNOWN
        .iter()
        .filter_map(|(name, app, _)| folders.iter().map(|f| f.join(app)).find(|p| p.is_dir()).map(|program| Editor { name, program }))
        .collect()
}

fn find_commands(folders: &[PathBuf], extensions: &[&str]) -> Vec<Editor> {
    KNOWN
        .iter()
        .filter_map(|(name, _, commands)| {
            folders
                .iter()
                .flat_map(|folder| commands.iter().flat_map(move |c| extensions.iter().map(move |e| folder.join(format!("{c}{e}")))))
                .find(|file| file.is_file())
                .map(|program| Editor { name, program })
        })
        .collect()
}

/// The chosen one, or the first if none was chosen or it is gone.
pub fn preferred<'a>(editors: &'a [Editor], chosen: Option<&str>) -> Option<&'a Editor> {
    editors.iter().find(|editor| Some(editor.name) == chosen).or(editors.first())
}

impl Editor {
    /// Waits for the command, which some editors keep running, so not for the main thread.
    pub fn open(&self, project: &str, path: &str) -> bool {
        let mut open = if cfg!(target_os = "macos") {
            let mut open = command(Path::new("/usr/bin/open"));
            open.arg("-a").arg(&self.program);
            open
        } else {
            command(&self.program)
        };
        open.arg(project)
            .env("PATH", path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_editors_and_prefers_the_chosen_one() {
        let folder = std::env::temp_dir().join(format!("orchard-desktop-editors-{}", std::process::id()));
        let (apps, bin) = (folder.join("apps"), folder.join("bin"));
        std::fs::create_dir_all(apps.join("Visual Studio Code.app")).unwrap();
        std::fs::create_dir_all(apps.join("Zed.app")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("zeditor"), "").unwrap();
        std::fs::write(bin.join("code.cmd"), "").unwrap();

        let names = |editors: &[Editor]| editors.iter().map(|e| e.name).collect::<Vec<_>>();
        let found = find_apps(&[folder.join("missing"), apps]);
        assert_eq!(names(&found), vec!["VS Code", "Zed"]);
        assert_eq!(names(&find_commands(std::slice::from_ref(&bin), &[""])), vec!["Zed"]);
        assert_eq!(names(&find_commands(&[bin], &[".exe", ".cmd", ".bat"])), vec!["VS Code"]);

        assert_eq!(preferred(&found, None).unwrap().name, "VS Code");
        assert_eq!(preferred(&found, Some("Zed")).unwrap().name, "Zed");
        assert_eq!(preferred(&found, Some("PhpStorm")).unwrap().name, "VS Code");
        assert!(preferred(&[], Some("Zed")).is_none());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
