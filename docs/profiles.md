# Profile format (schema 1)

A profile is one JSON file that tells the phone page how to show and operate one kind of IBIS.
Put your own in `OMSI 2\plugins\ibis-profiles\`. Refresh the phone page to see changes; no OMSI restart is
needed for the page itself. A file named like a built-in profile (`man-ibis.json`) replaces it.

```json
{
  "schema": 1,
  "id": "man-ibis",                       // unique, no spaces
  "name": "MAN IBIS (OMSI 2 default buses)",
  "detect": { "present": ["IBIS", "IBIS_mode"] },
  "names": { "vars": [], "strings": [], "sysvars": [], "triggers": [] },
  "widgets": [ ]
}
```

- **detect.present**: names that must exist on the current bus. With several matches the profile with
  the most names wins. A name exists when OMSI delivers it (strings count even when empty).
- **names**: everything the profile reads or presses. OMSI only delivers names listed in the plugin's
  `.opl` file, so these must also be in `omsi_ibis_mirror.opl` (a tool to generate that file is planned).
- **widgets**: shown top to bottom.

## Widgets

`dotmatrix`: a 5x7 dot-matrix display.
`{ "type": "dotmatrix", "string": "IBIS", "separator": "@", "rows": 2, "minCols": 16 }`
The string is split into lines at `separator`. Width follows the longest line (at least `minCols`).

`info`: small labelled values.
```json
{ "type": "info", "items": [
  { "label": "Mode", "var": "IBIS_mode", "map": { "0": "Idle", "8": "Destination shown" } },
  { "label": "Delay", "template": "{IBIS_Delay_state}{IBIS_Delay_min}:{IBIS_Delay_sec}", "trim": true },
  { "label": "Interior display", "template": "{IBIS_cabindisplay}", "wide": true }
] }
```
An item shows a `var` or `string` (optionally translated through `map`) or a `template` with `{name}`
placeholders. `trim` trims each substituted value. `wide` spans the full width.

`keys`: buttons that press OMSI triggers.
`{ "type": "keys", "rows": [ [ { "label": "OK", "trigger": "IBIS_eingabe", "style": "ok" } ] ] }`
`style` is optional: `mode`, `ok`, `clear` or `stop`. A key is disabled when the bus has no such trigger.

## Developing a profile
1. Run the replay simulator on a log from the bus, or play OMSI with the page open.
2. Choose **Raw values** in the picker to see every name the bus delivers and its current value.
3. Write the profile, save it in `ibis-profiles`, refresh the page.
A profile that is not valid JSON is reported at the bottom of the page.
