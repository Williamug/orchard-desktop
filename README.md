# <img src="docs/logo.svg" width="40" height="40" alt="" align="top"> Orchard for the menu bar

See at a glance which of your Laravel projects need attention, from the menu bar on macOS or the system tray on Windows and Linux.

The app is a small companion to the [`orchard`](https://github.com/Williamug/orchard) command, which must be installed. It runs `orchard check` regularly, shows the result as a leaf, and lists the projects with problems:

- 🟢 no known problems
- 🟠 Laravel or PHP support ends soon, or has ended
- 🔴 known vulnerabilities
- ⚪ checking, or `orchard` was not found

All checking, updating and upgrading stays in Orchard itself.

<img src="docs/menu.png" width="803" alt="Orchard's red leaf in the menu bar, and its menu with eight example projects and their vulnerabilities. The menu of acme-store lists its vulnerable packages and a pull request whose checks passed">

From the menu:

- Each project with problems, most severe first, with its vulnerable packages. Open it in Orchard's dashboard or in your editor (PhpStorm, VS Code, Cursor, Zed, Sublime Text or VSCodium), or show its folder.
- **Fix vulnerabilities in a pull request…**, for each vulnerable project. See [below](#fixing-vulnerabilities).
- **Fix all projects in pull requests…**, when more than one needs it. It asks once, naming every project, then fixes them one after the other, each in its own pull request. A project that fails stays as it was, and the others go on. "Stop after this project" ends it early.
- **Orchard's pull requests**: the ones it opened that a project doesn't have yet, with the state of their checks. One that is merged stays listed until you pull it.
- **Check now** and **Open dashboard**. The dashboard is `orchard serve` on port 8484: the app uses one that is already running, or starts one.
- **Notifications**: one when a check finds something new, as `orchard check` sends. Click it to open the dashboard. **Snooze until tomorrow** or **for a week** postpones them until 9:00 that morning. The leaf still changes, and what was found meanwhile is announced when the snooze ends. **Weekly summary on Mondays**, off at first, tells how many projects need attention and which to start with.
- **Check projects**: every 6 hours, once a day or once a week.
- **Start at login**.
- **Update to Orchard …**, when there is a new version of the app. See [below](#updating).

The app works with Orchard 2.6 and later. From Orchard 2.7, it reads the results through `orchard check --json`. The pull requests need the [GitHub CLI](https://cli.github.com), signed in, to show their state. The app looks at them every half hour, and after each check.

## Fixing vulnerabilities

The app never updates anything by itself. Choose **Fix vulnerabilities in a pull request…** and it first shows which packages will be updated, which tests will run, and the branch the pull request is for. After you confirm, it runs `orchard update --security --pull-request` for that project:

- **Your folder stays as it is**, with its branch and uncommitted work. The update happens in a separate copy, starting from the branch on GitHub.
- **The tests run first:** the `checks` in `~/.orchard.json`, or `php artisan test` if there are none and the project has a `tests` folder. If they fail, nothing is committed or pushed.
- **Only a new branch is pushed**, and Orchard never merges the pull request.

It needs Orchard 2.9, a branch on GitHub, and the [GitHub CLI](https://cli.github.com), signed in. Versions that `composer.json` doesn't allow stay out of reach: `orchard upgrade` is for those.

## Status

**Status: early.** Made and used on macOS. Windows and Linux builds are made for every change, but not tested by hand yet.

- **Windows**: Windows hides new tray icons behind the ^ arrow. Drag the leaf next to the clock to keep it in view. `orchard.bat` must be on your PATH, [as Orchard's installation guide describes](https://github.com/Williamug/orchard/blob/main/docs/installation.md#windows).
- **Linux**: the leaf appears on KDE, Cinnamon, XFCE and Ubuntu's desktop. Plain GNOME, as on Fedora, needs the [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/).

The builds aren't signed, so the first time, macOS and Windows warn that they can't check the app. On macOS, open it once, then choose "Open Anyway" in System Settings › Privacy & Security. On Windows, choose More info › Run anyway.

## Installing

Download it from the [latest release](https://github.com/Williamug/orchard-desktop/releases/latest):

| System | File |
| :--- | :--- |
| macOS (Apple Silicon and Intel) | `Orchard-macos.dmg`: open it and drag Orchard to Applications |
| Windows | `Orchard-windows-setup.exe`, or `Orchard-windows.msi` |
| Linux | `Orchard-linux.AppImage`, or `Orchard-linux.deb` for Debian and Ubuntu |

`SHA256SUMS` lists each file's checksum.

Or let Orchard do it: `orchard menubar install` (Orchard 2.8 or newer) downloads it, verifies the checksum and starts it.

## Updating

Once a day, the app asks GitHub for the latest version. If there is a newer one, its menu offers it. Nothing is installed until you choose it: then the app runs `orchard menubar install`, which verifies the download, replaces the app and starts it again.

A copy that Orchard didn't install, such as the `.deb` package, opens the download page instead.

## Releasing

Raise the version in `package.json`, `src-tauri/Cargo.toml` and `src-tauri/tauri.conf.json`, merge, then push a tag such as `v0.2.0`. The workflow builds all three systems and publishes the release. It refuses a tag that doesn't match the version.

## Building

Needs [Rust](https://rustup.rs), Node.js and, on macOS, the Xcode command line tools.

```bash
npm install
npm run dev                         # Run it
npx tauri build --bundles app       # Build Orchard.app
```

`ORCHARD_DESKTOP_DEBUG=1` prints the menu's contents to the terminal. `cargo test` and `cargo clippy` run in `src-tauri`.

Every pull request is built for macOS (Apple Silicon and Intel), Windows and Linux. The installers are attached to its run under Actions: a `.dmg`, a Windows installer (`.exe` or `.msi`), and a `.deb` or AppImage. On Linux, building needs WebKitGTK and AppIndicator: see the workflow for the packages.

The tray icons are drawn by `scripts/icons.py` (needs Pillow). After changing `src-tauri/icons/app-icon.png`, run `npm run icons`.
