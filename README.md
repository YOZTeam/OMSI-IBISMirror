# omsi-ibis-mirror

Mirror the IBIS of an OMSI 2 bus to a phone: the classic MAN IBIS and custom units
(INEO, Almex, ...), driven by per-unit profiles. GPL-3.0-or-later.

**Status: milestone 2 and Phase A work in OMSI on the MAN NL/NG. Phase B (profiles) is written, not yet built in CI.** Milestone 1 ran in OMSI on the MAN NL/NG. The plugin
mirrors the variables listed in its `.opl` to phones through a built-in web server, and presses IBIS keys
sent from the phone's keypad. It also still logs everything to `omsi_ibis_mirror.log` next to the DLL.

## Use it on a phone
Start OMSI with the plugin installed, then open `http://localhost:8765/connect` on the PC. It shows the address
to open on the phone, with a copy button. The same address is written to the log. The phone and the PC must be
on the same Wi-Fi. Allow OMSI through the Windows firewall (private network) when Windows asks.

## Profiles
What the phone shows is described by profile files (JSON), not hard-coded. The MAN IBIS profile is built in.
The page picks the profile that matches the bus automatically; the picker in the header can override it, and
**Raw values** lists everything the bus delivers. See `docs/profiles.md` for the format. Your own profiles go
in `plugins\ibis-profiles\` next to the DLL.

## Settings (optional)
Copy `omsi_ibis_mirror.ini` next to the DLL and restart OMSI after changing it.
- `port`: the page's port (default 8765).
- `pin`: letters and digits. Phones open the page once with `?pin=YOURPIN` and the browser remembers it.
  It keeps casual visitors out; it is not strong security.
- `lan_only`: `true` (default) accepts only this PC and private networks. Set `false` for a VPN such as Tailscale.

## Develop without OMSI: the replay simulator
CI builds `simulator.exe` (artifact `ibis-simulator-x64`). It replays a log written by the plugin through the
real server, so you can work on the phone page or a profile without starting the game:
```
simulator omsi_ibis_mirror.log --loop --speed 2
```
It uses `omsi_ibis_mirror.opl` next to the log (or `plugin/omsi_ibis_mirror.opl`). Keys pressed on the phone
are printed in the console. The simulator does not emulate the bus: pressing keys changes nothing on screen.

## Checks to run in OMSI (Phase A)
1. Frame rate with and without the plugin (same bus, same place).
2. Switch to another bus and back: does the display keep working?
3. Two phones at once; lock and unlock a phone; restart OMSI with the phone page open.
4. Drive a timetabled route and note what the delay strings show (`IBIS_Delay_min`, `_sec`, `_state`).

## Build with GitHub Actions
Push to `main`: the **build** workflow tests, builds the 32-bit DLL, fails if the exports are decorated, and uploads `omsi-ibis-mirror-x86` as a downloadable artifact. Push a tag like `v0.1.0` to also get a GitHub release zip. The artifact's `plugins/` folder goes straight into `OMSI 2\`.

## Build locally (Windows)
```
rustup target add i686-pc-windows-msvc
cargo build --release --lib    # .cargo/config.toml selects the 32-bit target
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
