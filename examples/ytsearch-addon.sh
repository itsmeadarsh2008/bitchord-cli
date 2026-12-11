#!/bin/sh
# Example BitChord addon: YouTube search + audio via yt-dlp.
#
# Install:
#   chmod +x ytsearch-addon.sh
#   mkdir -p ~/.config/bitchord/addons
#   cp ytsearch-addon.sh ~/.config/bitchord/addons/
# Then press 3 in bitchord (R re-discovers) and search with / + Enter.
#
# Protocol: `info` prints JSON metadata, `search <query>` prints a JSON
# array of songs, `fetch <id> <dest>` downloads audio to dest (exit 0).

cmd="$1"
if [ "$cmd" = "info" ]; then
  echo '{"name": "ytsearch", "version": "0.1"}'
  exit 0
fi

if [ "$cmd" = "search" ]; then
  q="$2"
  yt-dlp --no-playlist --flat-playlist --no-warnings \
    --print "%(id)s\t%(title)s\t%(uploader)s\t%(duration_string)s" \
    "ytsearch10:$q" 2>/dev/null | python3 -c '
import json, sys
songs = []
for line in sys.stdin:
    # yt-dlp --print emits a literal backslash-t between fields.
    parts = line.rstrip("\n").split(chr(92) + "t")
    if len(parts) < 2 or not parts[0]:
        continue
    vid, title = parts[0], parts[1]
    uploader = parts[2] if len(parts) > 2 and parts[2] != "None" else ""
    dur = parts[3] if len(parts) > 3 and parts[3] != "None" else ""
    songs.append({"id": vid, "title": title, "artist": uploader,
                  "album": "", "duration": dur, "detail": "yt-dlp"})
print(json.dumps(songs))
'
  exit 0
fi

if [ "$cmd" = "fetch" ]; then
  id="$2"
  dest="$3"
  tmp="$dest.dl.%(ext)s"
  yt-dlp --no-playlist --no-progress --no-warnings \
    -f "bestaudio[ext=m4a]/bestaudio[ext=mp4]/bestaudio" \
    --socket-timeout 15 --retries 2 \
    -o "$tmp" -- "https://www.youtube.com/watch?v=$id" || exit 1
  got=$(ls "$dest".dl.* 2>/dev/null | head -n 1)
  [ -n "$got" ] || exit 1
  mv "$got" "$dest"
  exit 0
fi

echo "usage: $0 {info|search <query>|fetch <id> <dest>}" >&2
exit 2
