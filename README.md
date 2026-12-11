# bitchord

BitChord in your terminal: a music player TUI built with
[Ratatui](https://ratatui.rs/) and [Symphonia](https://github.com/pdeljanov/Symphonia).
Sibling of [BitChord](https://github.com/kushagrasinghx/BitChord) (Android YouTube
Music client) — same idea, keyboard-driven.

- **Local library**: scan a directory, browse, and play mp3/flac/m4a/aac/ogg/wav/…
- **YouTube Music** (no login): search songs, stream audio, downloads cached
  under `~/.cache/bitchord/yt/` for offline replay.
- Gapless-ish queue with shuffle + repeat off/all/one, seek, volume, search filter.

## Install

Requires Rust 1.75+ and ALSA dev headers on Linux (`libasound2-dev` on
Debian/Ubuntu) for audio output.

```sh
cargo build --release
./target/release/bitchord ~/Music
```

Without an audio device the player runs in silent mode (position still
advances) so the UI stays usable anywhere.

## Usage

```sh
bitchord [PATH] [--shuffle] [--volume 0.8] [--repeat off|all|one]
```

`PATH` is a music directory or a single audio file (default: `~/Music` if it
exists, else `.`).

Keys:

| Key | Action |
| --- | ------ |
| `1` / `2` | local library / YouTube Music |
| `j/k`, `↑/↓` | move (`Shift` = ×10), `g`/`G` top/bottom |
| `Enter` | play (downloads first on YouTube when uncached) |
| `Space` | pause / resume |
| `n` / `p` | next / previous (restarts track past 3s) |
| `←` / `→` | seek ∓5s (`Shift` = ∓30s) |
| `-` / `=` | volume down / up |
| `s` / `r` | shuffle / cycle repeat off → all → one |
| `/` | search (on YouTube, `Enter` searches online) |
| `R` | rescan library / reload cached downloads |
| `?` | help, `q` | quit |

## Notes

- YouTube Music works without an account: `/`, type a query, `Enter`.
  Songs download to `~/.cache/bitchord/yt/` and replay offline.
- Audio is fetched with the native client first, then `yt-dlp` if installed —
  only m4a/mp4 audio is kept (Symphonia cannot decode Opus).
- On throttled networks (some datacenters/VPNs) YouTube answers media
  requests with 403; search still works, playback needs a clean path.
- Unauthenticated search is rate-limited by Google; cached downloads keep
  working offline.

## Addons (pluggable sources)

Like upstream BitChord's module sources, extra music sources are external
executables. Drop one into `~/.config/bitchord/addons/` (or set
`BITCHORD_ADDONS` to a colon-separated list of directories), make it
executable, and it appears as a new tab (`3`–`9`; `R` re-discovers).

Protocol (`<addon> …`):

- `info` → `{"name": "...", "version": "..."}` (health check)
- `search "<query>"` → JSON array of
  `{"id", "title", "artist", "album", "duration", "detail"}`
  (only `id`/`title` required; `duration` is a `m:ss` label)
- `fetch <id> <dest>` → download audio to `dest`, exit 0 on success
  (any Symphonia-readable container; cached under
  `~/.cache/bitchord/addons/<name>/`)

Searches and fetches time out after 20s / 180s and report errors in the
footer instead of hanging. An example addon using `yt-dlp` lives in
[`examples/ytsearch-addon.sh`](examples/ytsearch-addon.sh).

## License

AGPL-3.0-or-later, same as the main BitChord project.
