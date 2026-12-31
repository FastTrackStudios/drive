#!/bin/sh
# Run on macOS. Start with neither the package nor the volume available.
set -eu
launcher=$(cat "$(dirname "$0")/../mac-start.sh")
root=$(mktemp -d)
pid=
trap 'if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; fi; rm -rf "$root"' EXIT
export HOME="$root/home"
mkdir "$HOME"
log="$HOME/Library/Logs/drive-agent.log"
ln -s "$root/data disk" "$root/state"
unset DRIVE_AGENT_DIR XDG_DATA_HOME
/bin/sh -c "$launcher" drive-start "$log" "$root/program" drive drive --dir "$root/state" serve &
pid=$!
sleep 1
kill -0 "$pid"
ln -s /bin/echo "$root/program"
sleep 6
kill -0 "$pid"
test ! -e "$log"
mkdir "$root/data disk"
for n in 1 2 3 4 5 6 7; do
    if [ -s "$log" ]; then break; fi
    sleep 1
done
test -s "$log"
wait "$pid"
pid=
test "$(cat "$log")" = "drive drive --dir $root/state serve"
/bin/sh -c "$launcher" drive-start "$log" /bin/echo first
test "$(tail -1 "$log")" = first
