# AGENTS

Instructions for AI coding agents working in this repository.

## Build Policy (Linux Only)
- **Target Linux only — do not package or build for other platforms (只构建 Linux，不打包和构建其他平台).**
- Only build, test, and verify on Linux (`cargo run`, `cargo build`, `cargo build --release`, `cargo test`, `cargo clippy`).
- **Do not package:** never run `./packager/*` scripts, `cargo packager`, `.deb`, `.AppImage`, NSIS, MSI, or DMG builds unless the user explicitly overrides this rule.
- **Do not build or cross-check other platforms:** never run Windows/macOS builds or `--target` cross-compilation checks. Existing `#[cfg(...)]` boundaries stay intact in source code, but CI/agent verification stays strictly Linux-only.

## Quick Start
- Dev run: `cargo run`
- Native release build: `cargo release --locked`
- Runtime smoke check: `./target/release/sealmusic --check-runtime`
- Unit tests: `cargo test`
- MPRIS live D-Bus test: `dbus-run-session -- cargo test mpris_dbus_roundtrip -- --ignored`
- Library benchmark: `SEALMUSIC_BENCH_DIR=<dir> cargo test --release measure_library -- --ignored --nocapture`
- Format (requires nightly): `cargo +nightly fmt`
- Lint: `cargo clippy --all-targets --all-features -- -D warnings`
- Pre-commit check: `cargo +nightly fmt --check && cargo clippy --all-targets --all-features -- -D warnings`

## Project Map
- `src/main.rs`: `APP_ID = "sealmusic"`, `--check-runtime` fast exit, `single-instance` lock, logger init.
- `src/app.rs`: Slint UI setup (`set_xdg_app_id`), callbacks, tray actions, theme/progress timers, state projection.
- `src/player/`: `command.rs` (`PlayerCommand`, `Controls`), `state.rs` (`PlaybackState`, `PlaybackEvent`, `Queue`), `local.rs` (`decode`), `mod.rs` (`PlayerCore` + Rodio worker).
- `src/library/`: `mod.rs` (`Track`, `TrackId`, `TrackOrigin`), `scan.rs` (`scan`, `sort`, `search`), `metadata.rs` (`read_meta_info`, `read_details`), `lyrics.rs` (`read_lyrics`, `parse_lyrics`).
- `src/integrations/mpris.rs`: `#[cfg(target_os = "linux")]` MPRIS2 D-Bus server (`org.mpris.MediaPlayer2.sealmusic`), cover cache (`cache_cover`).
- `src/config.rs` & `src/logger.rs`: TOML persistence (with legacy migration) and file/stdout logging.
- `ui/` & `src/slint_types.rs`: Slint UI components (`ui/app.slint`, `ui/theme.slint`, etc.) and generated bindings.

## Architecture Rules
- **Single source of truth:** `PlayerCore` owns Rodio, queue, history, and `PlaybackState`. UI, tray, and MPRIS only send `PlayerCommand` through `Controls` and project `PlaybackEvent` / `SharedState`.
- **Distinct playback commands:** `Play`, `Pause`, `TogglePlayPause`, and `Stop` have separate semantics (never alias `Pause` to toggle). `LoopMode` (`None`, `Track`, `Playlist`) and `shuffle` (`bool`) are independent.
- **Stable track identity:** Use `TrackId` (`/dev/sealmusic/track/local_<hex>`) for track selection and `SeekTo` / MPRIS `SetPosition` validation — never list indices.
- **GUI thread safety:** Update Slint properties only via `slint::invoke_from_event_loop`. Keep queue/history in Rust.
- **Linux Wayland-only backend:** Linux builds enable `slint`'s `backend-winit-wayland` (no `backend-winit-x11`, no `unstable-winit-030`, no X11 window positioning or unminimize calls). File dialogs attach via `raw-window-handle-06` (`xdg-foreign` on Wayland), and `set_xdg_app_id(APP_ID)` provides native Wayland app identification.
- **Platform isolation:** General features (online playback / LX custom sources, collections, metadata probing, system theme following) are cross-platform and must not be gated as Linux-only. Only isolate genuinely platform-specific integrations behind `#[cfg(...)]` — such as Linux MPRIS (`mpris-server`, `futures-channel`, `futures-lite` under `[target.'cfg(target_os = "linux")'.dependencies]`), Linux audio backend fallback (`cpal`), Wayland-specific hooks, and Windows resources. Startup must still succeed when no D-Bus session bus is available (MPRIS disables itself and sets `can_run_hidden = false`).
- **Scope guardrails:** Metadata and library scanning are strictly read-only — no tag editing, no file deletion, no spectrum/FFT, and no pinyin sorting (plain deterministic string order).
- **Navigation pages** are Gallery (`0`), Search (`1`), and Settings (`3`). The playback cover opens Lyrics and the Play queue over the current page.

## Hotkeys (`ui/app.slint` `FocusScope`)
| Key | Action |
|---|---|
| `Space` | Play/pause toggle |
| `←` | Seek backward 15s or jump to the previous timed line in Lyrics |
| `→` | Seek forward 15s or jump to the next timed line in Lyrics |
| `↑` | Previous song |
| `↓` | Next song |
| `F1`, `F2`, `F4` | Open Gallery, Search, and Settings |
| `F3` | Expand or collapse the playback view |
| `Esc` | Dismiss the expanded playback view |
| `Ctrl+Q` | Quit and save state |

## Theme & Localization
- Custom `Theme` global in [ui/theme.slint](ui/theme.slint); light/dark controlled by `Theme.is-dark` via `set_light_theme()` alongside Slint `Palette.color-scheme`.
- System theme following uses Slint's cross-platform `Palette.color-scheme` (`follow_system_palette()` in `ui/app.slint`) on all platforms.
- Only English (`""`) and Simplified Chinese (`"zh_CN"`) are bundled (`lang/sealmusic.pot`, `lang/zh_CN/LC_MESSAGES/sealmusic.po`); unsupported codes in config fall back to `""`.

## Conventions
- **Logging:** `env_logger` at `Info` (`zbus` filtered to `Warn`), writing to stdout + `~/.sealmusic.log` (auto-removed when > 10 MiB on startup).
- **Config:** `$XDG_CONFIG_HOME/sealmusic/config.toml` (fallback `~/.config/sealmusic/config.toml`), saved atomically via temp file + rename.
- **Cover cache:** MPRIS exports embedded cover art as PNG under `$XDG_CACHE_HOME/sealmusic/art` (fallback `~/.cache/sealmusic/art`) via `tempfile::NamedTempFile`, cleaned up on track change/exit.
- **Audio & tags:** Supported extensions `mp3`, `flac`, `wav`, `ogg`; `lofty` reads tags/covers; cover falls back to `ui/cover.svg`; Linux font defaults to `Noto Sans CJK SC`.

## Pitfalls
- Slint is pinned to `=1.19.1` in both `[dependencies]` and `[build-dependencies]` — keep versions aligned.
- `mpris-server` is pinned to `"0.9"` (Linux-only); check `mpris_dbus_roundtrip` after any MPRIS or `TrackId` changes.
- `build.rs` uses `slint_build::CompilerConfiguration` with style `fluent` and `with_bundled_translations("lang")`. Run `i18n-update` whenever Slint `@tr(...)` text changes.
- `single-instance` (`APP_ID = "sealmusic"`) prevents duplicate instances — do not remove.
- Rust edition is `2024` with `.rustfmt.toml` nightly rules (`use_small_heuristics = "Off"`, `imports_granularity = "Crate"`, `group_imports = "StdExternalCrate"`) — always run `cargo +nightly fmt`.
- Release profile uses `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, `incremental = false`, `strip = true`, and `panic = "abort"`. The `cargo release` alias adds `-C target-cpu=native` on Linux. Use `cargo build --release` for the default target CPU.
- Slint bindings are generated in `src/slint_types.rs` via `slint::include_modules!()`.

## Change Playbooks
- **Add a player command:** Add variant to `PlayerCommand` in `src/player/command.rs`, handle it in `PlayerCore::handle` in `src/player/mod.rs`, then wire UI (`src/app.rs`), tray, or MPRIS (`src/integrations/mpris.rs`).
- **Add audio format:** Update extension filter in `src/library/scan.rs` and verify both `rodio` decoding and `lofty` tag reading.
- **Add/edit UI text:** Update `.slint` files under `ui/`, then follow [.agents/skills/i18n-update/SKILL.md](.agents/skills/i18n-update/SKILL.md).
- **Add Slint component:** Create file in `ui/`, import in `ui/app.slint`, check `src/slint_types.rs` exports and `src/app.rs` wiring.

## Existing Docs
- [tools/lx-probe/README.md](tools/lx-probe/README.md) — LX custom source P0 probe and verification record
- [README.md](README.md) — English overview
- [README-zh.md](README-zh.md) — Chinese overview
- [.agents/skills/i18n-update/SKILL.md](.agents/skills/i18n-update/SKILL.md) — i18n workflow
