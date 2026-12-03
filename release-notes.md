# nemesis8 v0.29.10 — Per-project Lume & session search, Amazon Ergo in OpenCode, published reasoning summaries, and fast telemetry 🧭

Each project now gets its own `.nemesis8` Lume index and searchable session history (including published model reasoning summaries), OpenCode 1.x and 2.x gain Amazon Ergo (`Ergo-1.0`) + full Ollama Cloud discovery, and the host gateway's telemetry refresh stays snappy as `.monitor` logs grow. Get it via `n8 update`, then run `n8 build` when convenient so newly launched containers pick up the updated in-container `nemesis8-entry` binary — running containers stay detached and aren't affected.

## Per-project Lume search & compaction-safe session history (#193, #194)

Previously every container across every project wrote into one shared `/opt/nemesis8/lume/.lume-index`, clobbering search results whenever two projects ran side by side. `lume serve` now runs per project inside `<project>/.nemesis8/` with cross-process index locking, backfills recent workspace conversations on startup, and continuously exports active turns into segmented Markdown under `<project>/.nemesis8/sessions/<provider>/<session_id>/part-NNNN.md` so `lume_search` keeps finding earlier decisions even after context compaction.

- **Published reasoning summaries included** (#194). Session exports now capture redacted (`sk-`, `sk_`, `hyp_`, `gh*_`, `AIza`, `AKIA`, `xox*-`, `Bearer`, JWTs), `4 KiB`-bounded `**[Reasoning summary]**:` turns for Grok (`summary_text`), Codex (`summary_text`, enabled automatically via `model_reasoning_summary = "auto"`), and Antigravity (`PLANNER_RESPONSE.thinking` thought summaries) while omitting raw chain-of-thought, signatures, and ciphertexts. Set `export_reasoning_summaries = false` in `.nemesis8.toml` or `~/.nemesis8/config.toml` (or `NEMESIS8_SESSION_REASONING_SUMMARIES=0`) to opt out.
- **Interactive `.gitignore` consent** (#193). Interactive launches ask once (`[Y/n]`) before adding `.nemesis8/` and `.lumeignore` to `<project>/.gitignore`; declining or running non-interactively masks them via `.git/info/exclude` instead so `git status` stays clean.

## Amazon Ergo (`Ergo-1.0`) & OpenCode 1.x / 2.x parity (#192, #194)

- **Amazon Ergo (`Ergo-1.0`) on Bedrock & Boundless** (#194). When `AWS_BEARER_TOKEN_BEDROCK` or `BOUNDLESS_API_KEY` is configured (keychain, host env, or `.nemesis8.toml` `[env]`), both `opencode` (1.x) and `opencode2` (2.x) surface `bedrock-runtime/global.amazon.ergo-1.0`, US-scoped `bedrock-runtime/us.amazon.ergo-1.0`, and `boundless/amazon/ergo` in the host `New session` picker (even when local Ollama is offline) and deliver them per session via `OPENCODE_CONFIG_CONTENT` using `{env:KEY}` references — never writing secrets or session model picks into shared `opencode.json`.
- **Full OpenCode 2.x parity & signed Ollama Cloud discovery** (#192). `n8 sessions`, `n8 resume`, tool telemetry, and model delivery now support both OpenCode 1.x (`session`/`part`) and 2.x (`session_v2`/`session_part`), and host Ollama Cloud model discovery authenticates with `~/.ollama/id_ed25519` or `OLLAMA_API_KEY` to list subscription `:cloud` models cleanly.

## Also

- **Incremental gateway telemetry refresh** (#194). `TelemetryState::refresh()` now tracks per-file `FileCursor` offsets and uses `VecDeque` O(1) ring eviction so steady appends read only newly grown bytes instead of rebuilding the full `.monitor` ring on every tick.
- **Lume `:5863/health` readiness gate & re-attach session binding** (#192). Container startup waits for `lume serve` health before launching the agent CLI (preventing boot-time `ECONNREFUSED` on large stores) and emits `OSC 777` session metadata on `n8 attach` so re-attached Hyperia panes keep their session binding.

Coming from further back? [v0.29.9](https://github.com/DeepBlueDynamics/nemesis8/releases/tag/v0.29.9) was the previous published build (in-TUI Build image modal, remembered build prefs, and scrolling build pickers).

# nemesis8 v0.29.9 — Build image modal in the TUI, remembered build choices, scrolling build picker 🛠️

You can now configure and run image builds straight from the home screen (`b` or Config ▸ Build image), your layer and agent CLI choices are remembered across builds, and the `n8 build` picker scrolls in short terminals. Get it: `n8 update`. This is a host-only change: no container rebuild needed unless you want to change what's in your image, and running containers aren't affected.

## What changed

- **Build image lives inside the home screen** (#190). Press `b` or pick Config ▸ Build image to open the Build modal in place instead of exiting the TUI into a separate `n8 build` process. Toggle image layers, per-build cache options, and agent CLIs, press `s` to save defaults without building, or press Enter on `[ Start build ]` (`Ctrl+Enter` anywhere) to build and return to the home screen. Pressing `Esc` or clicking outside closes the modal immediately without tearing down the TUI.
- **Your last build is remembered** (#190). Both the TUI Build modal and `n8 build` now save your chosen layers (`lume`, `native`, `rust`, `gpu`, `ffmpeg`, `glint`) and `providers` list in `~/.nemesis8/config.toml` (preserving comments and other settings) instead of resetting to hardcoded defaults every time. One-off cache flags (`--update-providers`, `--no-cache`) stay per-build so a full rebuild never sticks permanently, and CLI flag runs (`n8 build --gpu`, `n8 build --no-cache`) layer on top of your saved defaults without overwriting them.
- **`n8 build` and the Build modal scroll and take mouse input** (#190). In short terminals, `n8 build` previously cut off the agent list after the first few entries with no way to see the rest. Both pickers now scroll with `▲` and `▼` markers, support `PgUp`/`PgDn`/`Home`/`End`, mouse wheel, and row clicks, list opt-in `opencode2` (auto-unchecking `opencode` when toggled on, and vice versa), and block saving or starting a build with zero agent CLIs checked.

Coming from further back? [v0.29.8](https://github.com/DeepBlueDynamics/nemesis8/releases/tag/v0.29.8) was the previous published build (keyboard menus and New session lists that scroll).
