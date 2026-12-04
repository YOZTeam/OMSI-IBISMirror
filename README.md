# omsi-ibis-mirror

Mirror the IBIS of an OMSI 2 bus to a phone: the classic MAN IBIS and custom units
(INEO, Almex, ...), driven by per-unit profiles. GPL-3.0-or-later.

**Status: milestone 2 (not yet tested in OMSI).** Milestone 1 ran in OMSI on the MAN NL/NG. The plugin
mirrors the variables listed in its `.opl` to phones through a built-in web server, and presses IBIS keys
sent from the phone's keypad. It also still logs everything to `omsi_ibis_mirror.log` next to the DLL.

## Use it on a phone
Start OMSI with the plugin installed. The log gets a line `open http://<PC-IP>:8765/ on your phone`.
Open that address on a phone on the same Wi-Fi. Allow OMSI through the Windows firewall (private network)
when Windows asks. Anyone on your network can open the page and press IBIS keys, so use a trusted network.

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

## Press IBIS keys (test channel)
The bus needs power (battery/ignition on): the next/previous stop keys check it. Create a text file
`omsi_ibis_mirror.cmd` next to the DLL while OMSI runs, with trigger names separated by spaces or lines:
```
IBIS_setmode_linie_kurs IBIS_7 IBIS_6 IBIS_0 IBIS_0 IBIS_eingabe
```
The plugin presses them one by one (150 ms apart), logs each press and deletes the file.
Expected: the `IBIS` string goes `LINIE/KURS ...` then shows line `076` on its second line.
Unknown names are logged. At exit the log lists every name that never delivered a value.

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
