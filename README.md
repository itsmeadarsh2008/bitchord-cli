# bitchord

BitChord in your terminal: a music player TUI built with
[Ratatui](https://ratatui.rs/) and [Symphonia](https://github.com/pdeljanov/Symphonia).
Sibling of [BitChord](https://github.com/kushagrasinghx/BitChord) (Android YouTube
Music client) — same idea, keyboard-driven.

- **Local library**: scan a directory, browse, and play mp3/flac/m4a/aac/ogg/wav/…
- **YouTube Music** (no login): search songs, stream instantly through mpv,
  downloads cached under `~/.cache/bitchord/yt/` for offline replay.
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
bitchord [PATH] [--shuffle] [--volume 1.0] [--repeat off|all|one]
```

`PATH` is a music directory or a single audio file (default: `~/Music` if it
exists, else `.`).

Keys:

| Key | Action |
| --- | ------ |
| `1` / `2` | local library / YouTube Music |
| `j/k`, `↑/↓` | move (`Shift` = ×10), `g`/`G` top/bottom, `PgUp`/`PgDn` ±10 |
| `Enter` | play highlighted track, or pause/resume when it's already playing (downloads first on YouTube when uncached) |
| `o` / `O` | cycle library sort (source → title → artist → album → time) / reverse it |
| `v` | group library rows: flat → by artist → by album |
| `l` / `L` | favorite/unfavorite the highlighted track (persisted in `~/.config/bitchord/favorites.txt`) / show favorites only |
| `t` | jump the highlight to the playing track |
| `c` | library view: tracks → albums → artists catalogs (each entry shows its cover art; `Enter` opens, `Esc` backs out) |
| mouse | click a library row to select, double-click to play, wheel to scroll, click/drag on the player-bar progress track to seek |
| `Space` | pause / resume |
| `n` / `p` | next / previous (restarts track past 3s) |
| `←` / `→` | seek ∓5s (`Shift` = ∓30s) |
| `-` / `=` | volume down / up |
| `s` / `r` | shuffle / cycle repeat off → all → one |
| `b` | audio pipeline info popup |
| `/` | search (on YouTube, `Enter` searches online) |
| `R` | rescan library / reload cached downloads |
| `?` | help, `q` | quit |

## Notes

- YouTube Music works without an account: `/`, type a query, `Enter`.
  Launched without a path argument, the player opens on the YouTube Music
  view (cached downloads); give it a path to start in your local library.
  Songs stream instantly through **mpv** (required for YouTube playback)
  while the audio also downloads to `~/.cache/bitchord/yt/` for offline
  replay. Without mpv, playback falls back to download-then-play.
- Cached audio is fetched with the native client first, then `yt-dlp`
  (m4a/mp4 preferred). Whatever else plays — usually opus — is transcoded
  to m4a with ffmpeg when available, since Symphonia cannot decode Opus.
  Downloads carry no title/artist tags, so each cached track gets a small
  `<video_id>.json` sidecar with its display metadata (written when the
  download finishes, and backfilled in the background for older cache
  entries). Errors land in the footer and in full in
  `~/.cache/bitchord/errors.log`.
- On throttled networks (some datacenters/VPNs) YouTube answers media
  requests with 403; search still works, playback needs a clean path.
  The footer shows the video id and the underlying error in that case.
- Two escape hatches when anonymous playback is blocked, matching what the
  main BitChord app does with sign-in: `BITCHORD_COOKIES` (path to a
  Netscape-format cookies file exported from a logged-in browser) and
  `BITCHORD_PO_TOKEN` (comma-separated `client.context+token` values, the
  yt-dlp `--extractor-args youtube:po_token=…` format). When cookies are
  set they are used first — YouTube caps anonymous stream URLs at roughly
  a minute of media on throttled networks, while a signed-in session gets
  the full track. A refused session (stale export, login/age wall) falls
  back to one anonymous attempt, so a bad export never strands a public
  video. Both paths also pass a JavaScript runtime plus yt-dlp's EJS
  challenge solver (`BITCHORD_JS_RUNTIME` overrides the runtime), which
  current YouTube player pages require. Keep `yt-dlp` at 2026.11.23 or
  newer; older versions cannot solve the current player's challenges.
  Failures that smell like a login or age gate say so and point at
  `BITCHORD_COOKIES`.
- Album art shows in the side panel: embedded covers for local files and
  thumbnails for YouTube tracks, decoded in the background. Where the
  terminal supports it (Kitty graphics, Sixel, iTerm2 — detected at
  startup; WezTerm uses Sixel) the cover renders as a real image;
  everywhere else it falls back to aspect-corrected half-blocks using the
  terminal's real cell size. Force a protocol with
  `BITCHORD_ART_PROTOCOL=kitty|sixel|iterm2|halfblocks`. Tracks without
  art get a placeholder tile.
- Icons are [Nerd Font](https://www.nerdfonts.com) glyphs (the Font
  Awesome set every Nerd Font patch ships), so use a Nerd Font in your
  terminal (JetBrainsMono Nerd Font, FiraCode Nerd Font, …); without one
  they render as boxes. Volume starts at 100% and adjusts with `-`/`=`
  (or `--volume`).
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

HTTP addons speaking the upstream BitChord addon protocol
(`GET /manifest.json`, `/search?q=`, `/stream/{id}` — see
<https://bitchord.kushagrasingh.in/docs>) install by URL: drop a
`name.url` file containing the addon's root (or manifest) URL into the
addons directory, or list URLs in `BITCHORD_ADDONS_URLS`
(comma-separated). They appear as tabs like executable addons; playback
streams directly through mpv and fills the cache behind it unless the
manifest sets `allowDownloads: 0`. One limit: addons that declare
`bitchordAuth` require the official Android app's hardware-backed proof,
which this client cannot produce — those report a clear error instead of
search results (addons without the flag work normally).

## License

AGPL-3.0-or-later, same as the main BitChord project.
