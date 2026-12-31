# Embedded in launchd's /bin/sh -c arguments. Launchd may start before
# /nix or an external volume holding the agent directory is mounted.
set -eu
log=$1
shift
state=${DRIVE_AGENT_DIR:-${XDG_DATA_HOME:-"$HOME/.local/share"}/drive-agent}
next=false
for arg do
    if "$next"; then state=$arg; break; fi
    if [ "$arg" = --dir ]; then next=true; fi
done

ready() {
    [ -x "$1" ] && [ -d "$HOME" ] || return 1
    # A fresh local install can create its own directory. Never create
    # replacement state at a dangling link or on an absent external disk.
    [ -d "$state" ] && return 0
    [ ! -L "$state" ] || return 1
    case "$state" in
        "$HOME"/.local/share/drive-agent)
            for path in "$HOME/.local" "$HOME/.local/share"; do
                if [ -L "$path" ] && [ ! -d "$path" ]; then return 1; fi
            done
            return 0 ;;
        *) return 1 ;;
    esac
}

if ! ready "$1"; then
    /usr/bin/logger -t drive "Waiting for the Drive program and its data directory" || :
    until ready "$1"; do /bin/sleep 5; done
fi
# Opening the log in launchd would make a late home directory fatal.
if (umask 077 && /bin/mkdir -p "${log%/*}" && : >>"$log"); then
    exec >>"$log" 2>&1
else
    /usr/bin/logger -t drive "Cannot open the Drive agent log" || :
fi
exec "$@"
