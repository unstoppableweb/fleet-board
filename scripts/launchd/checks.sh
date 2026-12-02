#!/bin/sh
# Source these read-only checks from install.sh. Scratch tests replace job info.

launchd_job_info() {
    launchctl print "$1"
}

# A pid to probe: digits only, from 2 to pid_t's maximum.
# Never 0, 1, a negative value or a group: `kill -0 0` or `-1` would probe a
# whole process group or every process.
launchd_signal_pid() {
    case $1 in ''|*[!0-9]*) return 1 ;; esac
    [ "${#1}" -le 10 ] && [ "$1" -ge 2 ] && [ "$1" -le 2147483647 ]
} 2>/dev/null

launchd_live_pid() {
    launchd_signal_pid "$1" && kill -0 "$1" 2>/dev/null
}

launchd_job_pid() {
    launchd_job_info "$1" 2>/dev/null |
        awk '$1 == "pid" && $2 == "=" && $3 ~ /^[0-9]+$/ { print $3; exit }'
}

# Waits up to 10 s until a booted-out job's process has exited, so the new
# daemon does not find the old one still holding the lock (it would exit 3).
launchd_wait_exit() {
    launchd_exit_deadline=$(($(date +%s) + 10))
    while launchd_live_pid "$1"; do
        if [ "$(date +%s)" -ge "$launchd_exit_deadline" ]; then
            printf 'install.sh: The old daemon pid %s did not exit in 10 s.\n' "$1" >&2
            return 1
        fi
        sleep 0.05
    done
}

launchd_discovery_pid() {
    plutil -extract pid raw -o - "$1/run/daemon.json" 2>/dev/null
}

launchd_check_home() {
    # A discovery record and a lock pid can identify different live processes.
    # Check both so an incomplete startup cannot escape this check.
    launchd_check_root=$1
    launchd_check_job=$(launchd_job_pid "$2")
    launchd_check_discovery=$(launchd_discovery_pid "$launchd_check_root" || true)
    launchd_check_lock=$(cat "$launchd_check_root/run/boardd.lock" 2>/dev/null || true)
    for launchd_check_pid in "$launchd_check_discovery" "$launchd_check_lock"; do
        if launchd_live_pid "$launchd_check_pid" && [ "$launchd_check_pid" != "$launchd_check_job" ]; then
            printf 'install.sh: Daemon pid %s for %s runs outside this launchd job.\n' \
                "$launchd_check_pid" "$launchd_check_root" >&2
            # Single quotes keep a home with spaces safe to copy into a shell.
            launchd_check_quoted=$(printf '%s' "$launchd_check_root" | sed "s/'/'\\\\''/g")
            printf "Stop it with BOARD_HOME='%s' board daemon stop. Then run install.sh again.\n" \
                "$launchd_check_quoted" >&2
            return 1
        fi
    done
}

# Waits up to 10 s until daemon.json names a live pid that is the pid of the
# launchd job. A daemon that a client started outside launchd does not count.
launchd_wait_ready() {
    launchd_ready_root=$1
    launchd_ready_deadline=$(($(date +%s) + 10))
    while :; do
        launchd_ready_pid=$(launchd_discovery_pid "$launchd_ready_root" || true)
        launchd_ready_job=$(launchd_job_pid "$2")
        if launchd_live_pid "$launchd_ready_pid" && [ "$launchd_ready_pid" = "$launchd_ready_job" ]; then
            return 0
        fi
        if [ "$(date +%s)" -ge "$launchd_ready_deadline" ]; then
            printf 'install.sh: The launchd job %s did not become ready in 10 s. See %s/logs/boardd.log.\n' \
                "$2" "$launchd_ready_root" >&2
            if launchd_live_pid "$launchd_ready_pid"; then
                printf 'install.sh: Daemon pid %s runs outside launchd. Stop it with board daemon stop, then run install.sh again.\n' \
                    "$launchd_ready_pid" >&2
            fi
            return 1
        fi
        sleep 0.05
    done
}
