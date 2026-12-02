#!/bin/sh
# Remove the user agent and restore client auto-start for this home.
set -eu

usage() {
    printf '%s\n' 'Usage: uninstall.sh [--label LABEL] [--home DIR] [--dry-run]'
}
fail() { printf 'uninstall.sh: %s\n' "$*" >&2; exit 1; }

label=com.unstoppabledomains.fleet-board.boardd
board_home=$HOME/.fleet-board
dry_run=false
while [ "$#" -gt 0 ]; do
    case $1 in
        --label|--home)
            [ "$#" -ge 2 ] || fail "Missing value for $1."
            case $1 in
                --label) label=$2 ;;
                --home) board_home=$2 ;;
            esac
            shift 2 ;;
        --dry-run) dry_run=true; shift ;;
        --help|-h) usage; exit 0 ;;
        *) usage >&2; fail "Unknown option: $1" ;;
    esac
done
[ "$(uname -s)" = Darwin ] || fail 'This script requires macOS.'
case $label in ''|*[!a-zA-Z0-9._-]*) fail 'Use only letters, numbers, dots, underscores and hyphens in the label.' ;; esac
case $HOME in /*) ;; *) fail 'HOME must be an absolute path.' ;; esac
case $board_home in /*) ;; *) fail '--home must be an absolute path.' ;; esac
uid=$(id -u)
plist=$HOME/Library/LaunchAgents/$label.plist
marker=$board_home/launchd.json
if [ "$dry_run" = true ]; then
    printf 'Unload if loaded: launchctl bootout gui/%s/%s\n' "$uid" "$label"
    printf 'Remove %s\nRemove %s\n' "$plist" "$marker"
    exit 0
fi
if launchctl print "gui/$uid/$label" >/dev/null 2>&1; then
    launchctl bootout "gui/$uid/$label"
fi
rm -f -- "$plist" "$marker"
printf 'Removed %s\nRemoved %s\nClient auto-start is enabled.\n' "$plist" "$marker"
