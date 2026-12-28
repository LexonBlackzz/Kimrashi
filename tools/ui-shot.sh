#!/bin/bash
# Pictures of the interface without opening a window (see src/shots.rs):
#   tools/ui-shot.sh <folder> <size> <settings.json or -> <step>...
#   tools/ui-shot.sh target/shots 1280x760 - click:1206:23 shot:look click:Effects shot:effects
# Steps: shot:name, click:x:y, click:text, move:x:y, drag:x1:y1:x2:y2, wheel:x:y:points, key:Tab, key:ctrl+Comma, text:letters,
# time:name (prints what a frame takes), size:WxH, open:file, wait:seconds, diagnose:file, show:export (or update, downloading, failed, archive, benchmark, score). KIM_SHOTS_SCALE=1.5 for a scaled screen.
cd "$(dirname "$0")/.." || exit 1
folder=$1 size=$2 settings=$3; shift 3
exe=$(cargo test --release --locked --no-run --message-format=json 2>/dev/null | grep -o '"executable":"[^"]*deps[^"]*kimrashi-[^"]*"' | head -1 | cut -d'"' -f4 | sed 's|\\\\|/|g')
[ "$settings" = - ] && settings=
export KIM_SHOTS_DIR=$folder KIM_SHOTS_SIZE=$size KIM_SHOTS_SETTINGS=$settings KIM_SHOTS
KIM_SHOTS=$(IFS=';'; echo "$*")
out=$(timeout "${LIMIT:-90}" "$exe" --ignored --exact --nocapture shots::ui_shots 2>&1); code=$?
grep -oE "time .* ms$|panicked.*|^no .*" <<< "$out"
exit $code
