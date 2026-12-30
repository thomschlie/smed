# Changelog

Notable changes to the daemon `smed`, from 0.2.2 on. The messages clients see are specified in
[docs/api.md](https://github.com/thomschlie/smed/blob/master/docs/api.md).

## 0.2.2 (2026-12-30)

### Changed

- smed tells short from long presses itself instead of the device (#33):
  - A long press starts after 500 ms; the device took about 1.2 s. `[keys] long_press_ms` in
    `config.toml` sets it, 200–2000.
  - Each key counts for itself: a key held while another is touched becomes long.
  - If Alt, Shift or Ctrl is released before a key pressed with it is known to be short or long,
    its `up` arrives right after that key's `down`. So Shift + 1 stays Shift + 1, whichever finger
    leaves first.

### Fixed

- Shift no longer stays down for clients when it is released together with a long-pressed key
  (#33).
- One press no longer arrives as short and as long when a second key is touched (#31).

### Dependencies

- `serde_json` 1.0.157 (RUSTSEC-2026-0649, -0650, -0659); `serde` 1.0.230 and
  `owned_ttf_parser` 0.25.3 (with `ab_glyph` 0.2.33) replace yanked versions.

An older smed refuses a `config.toml` with the new `[keys]` section and starts with its defaults.
