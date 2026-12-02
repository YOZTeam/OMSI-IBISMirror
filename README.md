# omsi-ibis-mirror

Mirror the IBIS of an OMSI 2 bus to a phone: the classic MAN IBIS and custom units
(INEO, Almex, ...), driven by per-unit profiles. GPL-3.0-or-later.

**Status: milestone 1 (uncompiled scaffold).** The plugin only logs the variables
listed in its `.opl` to `omsi_ibis_mirror.log` next to the DLL. Use it to find out
which variables each IBIS really exposes.

## Build with GitHub Actions
Push to `main`: the **build** workflow tests, builds the 32-bit DLL, fails if the exports are decorated, and uploads `omsi-ibis-mirror-x86` as a downloadable artifact. Push a tag like `v0.1.0` to also get a GitHub release zip. The artifact's `plugins/` folder goes straight into `OMSI 2\`.

## Build locally (Windows)
```
rustup target add i686-pc-windows-msvc
cargo build --release          # .cargo/config.toml selects the 32-bit target
dumpbin /exports target\i686-pc-windows-msvc\release\omsi_ibis_mirror.dll
```
`dumpbin` must list the six names *undecorated* (`PluginStart`, not `_PluginStart@4`).
If it shows decorated names, `exports.def` was not applied; fix that before anything else.
Run the unit tests on the host target: `cargo test --target x86_64-pc-windows-msvc`.

## Install
Copy `omsi_ibis_mirror.dll` and `plugin/omsi_ibis_mirror.opl` into `OMSI 2\plugins\`,
start OMSI, drive a bus, then read `omsi_ibis_mirror.log`.

## Design rules (from research)
- OMSI calls each `Access*` function every frame, per listed variable, on its main thread.
  Keep them to "copy a value, return". All I/O happens on another thread.
- String buffers are sized to the current text (per openOMSI's docs): read only; never write longer text.
- `panic = "abort"`: a panic must never unwind into OMSI.
- Reference plugin in Rust: github.com/thatzok/Omsi2Komsi (GPL-3.0).

## Roadmap
1. Log candidate variables for MAN IBIS and one custom IBIS (this milestone).
2. WebSocket server + diffing; test page.
3. MAN IBIS profile with display and keypad (triggers).
4. Profile format (TOML + SVG), hot reload.
5. INEO, then Almex profiles.
