# ByteFlow

See `README.md` (build, release, installer) and `docs/SPEC.md`.

## Rust standards
Cached from the `rust-project-standards` skill. Follow these; don't reload the skill except where marked (full skill).
- Builds: dev `debug = "line-tables-only"`, `[profile.dev.package."*"]` and `build-override` `debug = false`, `[lib] doctest = false` without doc tests, `rust-lld` on Windows MSVC. Never keep both profiles: `cargo clean --profile dev` before release, `cargo clean --release` before debug/test. (This project is release-only: `bf-core/build.rs` refuses the debug profile; use `cargo rb` / `cargo rt`.)
- Version: single source `[workspace.package] version`; bump before every release build (patch default; minor = features; major = breaking); installer reads it from Cargo.
- Layout: workspace with `crates/<app>-core` (no UI deps, testable alone) + `crates/<app>-gui`/`-cli`; split big or unrelated parts into their own crate.
- egui window: starts normal (not min/max/fullscreen), first launch centered at 70% width × 80% height; later launches restore last size and position if still on a connected monitor (else centered default); only record while normal; `persist_window: false`; font: Inter (approved exception to Plus Jakarta Sans for ByteFlow); release GUI uses `windows_subsystem = "windows"`. (code: full skill §4)
- Installer for GUI apps / multi-feature CLIs: `cargo-packager` NSIS in `[package.metadata.packager]`; flow bump → clean dev → release build → package → report path + version. (setup: full skill §5)
- Icon: `assets/icons/icon.svg` + PNGs 16–512 + `icon.ico`; used for window, exe (`winresource`), installer. (full skill §6)
- UI design: don't load `ui-ux-pro-max`; it's only for the first UI draft of an empty/new project.
