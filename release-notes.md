# nemesis8 v0.29.9 — Build image modal in the TUI, remembered build choices, scrolling build picker 🛠️

You can now configure and run image builds straight from the home screen (`b` or Config ▸ Build image), your layer and agent CLI choices are remembered across builds, and the `n8 build` picker scrolls in short terminals. Get it: `n8 update`. This is a host-only change: no container rebuild needed unless you want to change what's in your image, and running containers aren't affected.

## What changed

- **Build image lives inside the home screen** (#190). Press `b` or pick Config ▸ Build image to open the Build modal in place instead of exiting the TUI into a separate `n8 build` process. Toggle image layers, per-build cache options, and agent CLIs, press `s` to save defaults without building, or press Enter on `[ Start build ]` (`Ctrl+Enter` anywhere) to build and return to the home screen. Pressing `Esc` or clicking outside closes the modal immediately without tearing down the TUI.
- **Your last build is remembered** (#190). Both the TUI Build modal and `n8 build` now save your chosen layers (`lume`, `native`, `rust`, `gpu`, `ffmpeg`, `glint`) and `providers` list in `~/.nemesis8/config.toml` (preserving comments and other settings) instead of resetting to hardcoded defaults every time. One-off cache flags (`--update-providers`, `--no-cache`) stay per-build so a full rebuild never sticks permanently, and CLI flag runs (`n8 build --gpu`, `n8 build --no-cache`) layer on top of your saved defaults without overwriting them.
- **`n8 build` and the Build modal scroll and take mouse input** (#190). In short terminals, `n8 build` previously cut off the agent list after the first few entries with no way to see the rest. Both pickers now scroll with `▲` and `▼` markers, support `PgUp`/`PgDn`/`Home`/`End`, mouse wheel, and row clicks, list opt-in `opencode2` (auto-unchecking `opencode` when toggled on, and vice versa), and block saving or starting a build with zero agent CLIs checked.

Coming from further back? [v0.29.8](https://github.com/DeepBlueDynamics/nemesis8/releases/tag/v0.29.8) was the previous published build (keyboard menus and New session lists that scroll).
