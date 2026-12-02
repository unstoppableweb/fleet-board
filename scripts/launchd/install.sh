#!/bin/sh
# Install a macOS user agent. The plist contains no session credentials.
set -eu

usage() {
    printf '%s\n' 'Usage: install.sh [--label LABEL] [--home DIR] [--boardd PATH] [--path SEARCH_PATH] [--no-load] [--dry-run]'
}
fail() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

label=com.unstoppabledomains.fleet-board.boardd
board_home=$HOME/.fleet-board
boardd=
# A fixed, minimal search path: the caller's PATH can hold session shims.
search_path=
load=true
dry_run=false
while [ "$#" -gt 0 ]; do
    case $1 in
        --label|--home|--boardd|--path)
            [ "$#" -ge 2 ] || fail "Missing value for $1."
            case $1 in
                --label) label=$2 ;;
                --home) board_home=$2 ;;
                --boardd) boardd=$2 ;;
                --path) search_path=$2 ;;
            esac
            shift 2 ;;
        --no-load) load=false; shift ;;
        --dry-run) dry_run=true; shift ;;
        --help|-h) usage; exit 0 ;;
        *) usage >&2; fail "Unknown option: $1" ;;
    esac
done
[ "$(uname -s)" = Darwin ] || fail 'This script requires macOS.'
case $label in ''|*[!a-zA-Z0-9._-]*) fail 'Use only letters, numbers, dots, underscores and hyphens in the label.' ;; esac
case $HOME in /*) ;; *) fail 'HOME must be an absolute path.' ;; esac
case $board_home in /*) ;; *) fail '--home must be an absolute path.' ;; esac
if [ -z "$boardd" ]; then
    boardd=$(command -v boardd) || fail 'Cannot find boardd. Supply --boardd PATH.'
fi
case $boardd in /*) ;; *) fail '--boardd must be an absolute path.' ;; esac
[ -n "$search_path" ] || search_path=$HOME/.local/bin:$HOME/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin

uid=$(id -u)
plist=$HOME/Library/LaunchAgents/$label.plist
marker=$board_home/launchd.json
# Pass values as data. awk must not interpret paths as source or replacements.
LAUNCHD_LABEL=$label LAUNCHD_BOARDD=$boardd LAUNCHD_HOME=$board_home
LAUNCHD_PLIST=$plist LAUNCHD_DOMAIN=gui/$uid LAUNCHD_PATH=$search_path
export LAUNCHD_LABEL LAUNCHD_BOARDD LAUNCHD_HOME LAUNCHD_PLIST LAUNCHD_DOMAIN LAUNCHD_PATH
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
render() {
    awk -v format="$1" '
    function xml(s,    out,i,c) {
        out=""
        for (i=1; i<=length(s); i++) {
            c=substr(s,i,1)
            if (c=="&") c="&amp;"
            else if (c=="<") c="&lt;"
            else if (c==">") c="&gt;"
            else if (c=="\"") c="&quot;"
            out=out c
        }
        return out
    }
    function json(s,    out,i,c,n) {
        out="\""
        for (i=1; i<=length(s); i++) {
            c=substr(s,i,1)
            if (c=="\\" || c=="\"") c="\\" c
            else {
                for (n=1; n<32; n++) {
                    if (c==sprintf("%c",n)) {
                        c=sprintf("\\u%04x",n)
                        break
                    }
                }
            }
            out=out c
        }
        return out "\""
    }
    BEGIN {
        if (format=="marker") {
            printf "{\"manager\":\"launchd\",\"label\":%s,\"domain\":%s,\"plist\":%s}\n", \
                json(ENVIRON["LAUNCHD_LABEL"]), json(ENVIRON["LAUNCHD_DOMAIN"]), json(ENVIRON["LAUNCHD_PLIST"])
            exit
        }
        value["LABEL"]=ENVIRON["LAUNCHD_LABEL"]
        value["BOARDD"]=ENVIRON["LAUNCHD_BOARDD"]
        value["BOARD_HOME"]=ENVIRON["LAUNCHD_HOME"]
        value["HOME"]=ENVIRON["HOME"]
        value["PATH"]=ENVIRON["LAUNCHD_PATH"]
        value["LOG"]=ENVIRON["LAUNCHD_HOME"] "/logs/boardd.log"
    }
    {
        line=$0
        out=""
        while (match(line, /@[A-Z_]+@/)) {
            key=substr(line,RSTART+1,RLENGTH-2)
            out=out substr(line,1,RSTART-1) xml(value[key])
            line=substr(line,RSTART+RLENGTH)
        }
        print out line
    }' "$script_dir/boardd.plist.template"
}

if [ "$dry_run" = true ]; then
    render plist
    render marker
else
    [ -x "$boardd" ] && [ -f "$boardd" ] || fail 'boardd must be an executable file.'
    [ "$load" = true ] && . "$script_dir/checks.sh"
    mkdir -p "$HOME/Library/LaunchAgents" "$board_home/logs"
    plist_tmp=
    marker_tmp=
    trap 'rm -f -- "$plist_tmp" "$marker_tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    plist_tmp=$(mktemp "$plist.XXXXXX")
    marker_tmp=$(mktemp "$marker.XXXXXX")
    render plist > "$plist_tmp"
    render marker > "$marker_tmp"
    plutil -lint "$plist_tmp" >/dev/null
    chmod 0644 "$plist_tmp" "$marker_tmp"
    # Publish the guard first: from now on no board command starts boardd for
    # this home, so the check below cannot race a new auto-start.
    marker_existed=false
    [ -e "$marker" ] && marker_existed=true
    mv -f -- "$marker_tmp" "$marker"
    if [ "$load" = true ] && ! launchd_check_home "$board_home" "gui/$uid/$label"; then
        # Leave the home as it was: remove a marker that this run added.
        [ "$marker_existed" = true ] || rm -f -- "$marker"
        exit 1
    fi
    mv -f -- "$plist_tmp" "$plist"
    if [ "$load" = true ]; then
        if launchctl print "gui/$uid/$label" >/dev/null 2>&1; then
            old_pid=$(launchd_job_pid "gui/$uid/$label")
            launchctl bootout "gui/$uid/$label"
            launchd_wait_exit "$old_pid" || exit 1
        fi
        launchctl bootstrap "gui/$uid" "$plist"
        launchd_wait_ready "$board_home" "gui/$uid/$label" || exit 1
    fi
    printf 'Wrote %s\nWrote %s\n' "$plist" "$marker"
fi
printf 'Start or restart: launchctl kickstart -k gui/%s/%s\n' "$uid" "$label"
