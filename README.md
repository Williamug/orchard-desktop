# Orchard for the menu bar

See at a glance which of your Laravel projects need attention, from the menu bar on macOS or the system tray on Windows and Linux.

The app is a small companion to the [`orchard`](https://github.com/Williamug/orchard) command, which must be installed. It runs `orchard check` every six hours, shows the result as a leaf, and lists the projects with problems:

- 🟢 no known problems
- 🟠 Laravel or PHP support ends soon, or has ended
- 🔴 known vulnerabilities
- ⚪ checking, or `orchard` was not found

All checking, updating and upgrading stays in Orchard itself.

From the menu:

- Each project with problems, most severe first, with its vulnerable packages. Open it in Orchard's dashboard, or show its folder.
- **Check now** and **Open dashboard**. The dashboard is `orchard serve` on port 8484: the app uses one that is already running, or starts one.
- **Notify me about new problems**: a notification when a check finds something new, as `orchard check` sends. Click it to open the dashboard.
- **Start at login**.

The app works with Orchard 2.6 and later. From Orchard 2.7, it reads the results through `orchard check --json`.

**Status: prototype.** macOS only for now.

## Building

Needs [Rust](https://rustup.rs), Node.js and, on macOS, the Xcode command line tools.

```bash
npm install
npm run dev                         # Run it
npx tauri build --bundles app       # Build Orchard.app
```

`ORCHARD_DESKTOP_DEBUG=1` prints the menu's contents to the terminal.

The tray icons are drawn by `scripts/icons.py` (needs Pillow). After changing `src-tauri/icons/app-icon.png`, run `npm run icons`.
