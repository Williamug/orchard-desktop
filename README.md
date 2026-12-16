# Orchard for the menu bar

See at a glance which of your Laravel projects need attention, from the menu bar on macOS or the system tray on Windows and Linux.

The app is a small companion to the [`orchard`](https://github.com/Williamug/orchard) command, which must be installed. It runs `orchard check` every six hours, shows the result as a leaf, and lists the projects with problems:

- 🟢 no known problems
- 🟠 Laravel or PHP support ends soon, or has ended
- 🔴 known vulnerabilities
- ⚪ checking, or `orchard` was not found

All checking, updating and upgrading stays in Orchard itself.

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
