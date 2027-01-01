# Run boardd as a macOS user agent

fleetd checks the process that calls it. Under launchd, fleetd trusts the
`fleet` CLI child of boardd. A boardd process that an agent shell starts may
be an unverified caller. fleetd can then refuse its deliveries.

Use one launchd agent for each BOARD_HOME. The default label is
`com.unstoppabledomains.fleet-board.boardd`.

## Install

Run these commands from the repository root on macOS. Install `boardd` first.
The scripts require the standard macOS shell tools, including `awk` and `plutil`.

1. Check the files that the installer will write:

   ```sh
   scripts/launchd/install.sh --dry-run --boardd "$HOME/.cargo/bin/boardd"
   ```

2. Install and load the agent:

   ```sh
   scripts/launchd/install.sh --boardd "$HOME/.cargo/bin/boardd"
   ```

The installer uses `command -v boardd` when you omit `--boardd`.
Use absolute paths for `--boardd` and `--home`.
Use letters, numbers, dots, underscores and hyphens in labels.
Use `--label LABEL` to select another label:

```sh
scripts/launchd/install.sh \
  --label com.example.boardd \
  --home "$HOME/boards/team" \
  --boardd "$HOME/.cargo/bin/boardd"
```

The installer writes `~/Library/LaunchAgents/LABEL.plist` and
`DIR/launchd.json`. Both files have mode 0644.
It creates `DIR/logs` for the daemon log.
Before it writes files for a normal install, the installer checks both
`run/daemon.json` and the pid in `run/boardd.lock`.
It compares each live pid with the selected launchd job pid.
If another process runs for this home, the installer refuses and changes no file.

1. Stop that daemon with `BOARD_HOME=DIR board daemon stop`.
2. Run the installer again.

The error names the pid and DIR. The installer does not stop the process itself.
This check does not apply to `--no-load` or `--dry-run`.

The installer unloads an existing agent with this label before it loads the new plist.
It waits up to 10 s for the old daemon process to exit, so the new daemon can
take the lock.
After load, it waits up to 10 s for `run/daemon.json` to name a live pid.
If readiness fails, it exits 1 and prints the log path.
The marker remains in place, so client auto-start stays blocked.

The plist sets `RunAtLoad` to true, `KeepAlive` to `{ SuccessfulExit = false }`
and `ThrottleInterval` to 10 seconds (see "Restarts" below).
Its environment contains only HOME, PATH and BOARD_HOME.
HOME comes from the installer environment. BOARD_HOME comes from `--home`.
PATH is a fixed list:
`$HOME/.local/bin:$HOME/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin`.
The installer does not copy its own PATH, because an agent shell can add
session shims to it. Use `--path SEARCH_PATH` to set another list. The list
must find the `fleet` CLI.
The default data root is `$HOME/.fleet-board`.
No `FLEET_SESSION_*` variable enters the plist environment.

`--dry-run` prints the plist, the marker and the start command.
It writes no file and does not call `launchctl`.
`--no-load` writes the files but does not call `launchctl`.

## Adopt a running daemon

To put an already running launchd agent under the marker, use its label and
data root. Do not restart the daemon during adoption.

```sh
scripts/launchd/install.sh --no-load \
  --label com.unstoppabledomains.fleet-board.boardd \
  --home "$HOME/.fleet-board" \
  --boardd "$HOME/.cargo/bin/boardd"
```

This command writes the marker and the plist. The loaded agent continues to run.
The new plist takes effect when you next load it.

## Start, restart and stop

Use the UID and label from the marker. For example, start or restart the default agent:

```sh
launchctl kickstart -k "gui/$(id -u)/com.unstoppabledomains.fleet-board.boardd"
```

The general command is `launchctl kickstart -k gui/<uid>/<label>`.
The agent must already be loaded. Use the installer without `--no-load` if necessary.

Stop the daemon with:

```sh
board daemon stop
```

For a custom data root, use `board --home DIR daemon stop`.
A clean stop exits 0, so launchd does not restart the stopped daemon.
`board daemon status` continues to report its status.

## Restarts

launchd restarts boardd when it ends without success, and never after a clean
stop. It waits `ThrottleInterval` (10 s) between starts. boardd's exits:

| How boardd ends | Exit | launchd |
|---|---|---|
| `board daemon stop`, or SIGTERM or SIGINT after ready | 0 | stays down |
| A crash, an error at startup, or a kill (SIGKILL) | 1, or a signal | restarts after 10 s |
| SQLite: the writer stops | 1 | restarts after 10 s |
| SIGINT or SIGTERM before ready | 130 or 143 | restarts after 10 s |
| Another boardd holds this data root's lock (`already running`) | 3 | retries every 10 s |
| PostgreSQL: another boardd serves the schema (advisory lock) | 5 | retries every 10 s |
| PostgreSQL: the workspace lock ended | 1 | restarts after 10 s |
| PostgreSQL: the workspace refuses the start (schema, version, grants) | 4 | retries every 10 s |

SIGHUP does not stop boardd, before or after ready: boardd logs it and ignores it.

- **Keep it down for maintenance:** unload the agent with
  `launchctl bootout gui/$(id -u)/<label>`, then use `board daemon stop` if a
  daemon still runs. Do not kill boardd: a kill is a crash to launchd, which
  starts boardd again after 10 s. During an update (after backup, before
  installing the new binary), the update script may run
  `boardd --home DIR compact` (60 s budget; no agent runs it by hand on a live
  store) so deleted bytes go at the next start or update that finishes it.
- **`already running` (exit 3):** another boardd (for example, one started by
  hand) holds the lock. launchd retries every 10 s and logs `already running`
  each time. When the other boardd exits, the next retry starts the agent's
  daemon, so the board comes back without help. Exit 0 would stop the retries
  and leave the board down after the other daemon exits, which is the failure
  this rule prevents. The auto-start guard below keeps clients from starting a
  second boardd for a launchd home, so this case is rare.
- **A repeated startup failure** (for example, a migration that fails) also
  retries every 10 s, and each try writes its error to the log. Fix the cause,
  or unload the agent.

## Auto-start guard

The client reads `$BOARD_HOME/launchd.json` before it starts boardd.
A label alone does not enable the guard. The marker has this shape:

```json
{"manager":"launchd","label":"com.example.boardd","domain":"gui/501","plist":"/Users/example/Library/LaunchAgents/com.example.boardd.plist"}
```

When a marker exists, the client refuses to start boardd as a child of the caller.
Commands can still connect to a running daemon.
When the lock file names a live pid, an automatic connection waits for readiness.
The client reads the pid without taking the daemon lock.
It polls every 50 ms for up to 10 s. It connects when the daemon becomes ready.
If readiness fails, the error names the deadline, log path and kickstart command.
A missing, empty or invalid pid, or a dead process, causes immediate refusal.
`daemon start` reports a running daemon, as before. During startup, it waits as described above.
When no daemon runs, it refuses. `daemon start --foreground` always refuses.
`daemon restart` refuses before it stops the daemon.
Use the `launchctl kickstart -k` command in the error message.
Stop and status retain their previous behavior.

The refusal exits with code 1. With `--json`, stderr contains an `unavailable`
error with `retryable: false` and `details.reason: "launchd_agent"`.
A valid marker also supplies `details.label` and `details.kickstart`.
An invalid or unreadable marker also blocks start.
Its error names the marker path and this document.
Repair the marker with the installer, or uninstall the agent to restore auto-start.

Without a marker, auto-start continues to work.
If any environment variable name starts with `FLEET_SESSION_`, the client prints
one warning before it starts boardd. The warning never contains variable values.
This warning also appears with `--json`. Set `BOARD_NOTICE=0` to suppress it.

Do not start boardd from inside a fleet session. The environment of a fleet
session has the session credential.

- The client starts boardd (auto-start, `daemon start` and
  `daemon start --foreground`) without the variables whose names start with
  `FLEET_` or `CLAUDE_`. So `ps eww` does not show them for boardd.
- When boardd starts with a `FLEET_*` or `CLAUDE_*` variable anyway (for
  example, you start boardd directly from a fleet session), it restarts
  itself without them before it does anything else. The pid stays the same.
  The log then has one `daemon.fleet_env_removed` warning with the names
  only, never the values.
- boardd passes no session `FLEET_*` or `CLAUDE_*` variable to a delivery
  process (exec deliveries set `FLEET_NO_START=1`). A new exec channel that
  names one in `env` is refused (exit 64); an older one does not get it, and
  `board agent show` warns.

When fleetd refuses boardd as an unverified caller, `board agent test-delivery`
and `board agent show` give the reason `unauthorized_caller` and a hint. Run
boardd under launchd, then run `board agent test-delivery` again.

## Logs

Both daemon output streams append to `$BOARD_HOME/logs/boardd.log`.
Check this file if the daemon does not become ready.

## Uninstall

1. Check the paths and the unload command:

   ```sh
   scripts/launchd/uninstall.sh --dry-run
   ```

2. Uninstall the default agent:

   ```sh
   scripts/launchd/uninstall.sh
   ```

For a custom agent, supply the same label and data root:

```sh
scripts/launchd/uninstall.sh --label com.example.boardd --home "$HOME/boards/team"
```

The script unloads an agent that launchd currently manages.
It removes the plist and the marker. Removing the marker restores client auto-start.
It keeps the board data and logs.

## PostgreSQL

`boardd --store postgres` is an internal milestone: a boardd finds the
loss of its lock in about 14 seconds at most, sets the write fence (a COMMIT
already sent can land) and exits with code 1, which launchd restarts.
The writer is not fenced beyond this. The runbook is
[`postgres.md`](postgres.md). In the launchd agent:

- Set `BOARD_DATABASE_URL_FILE` to a file with mode `0600` in a private
  directory. Never put the URL in `EnvironmentVariables` of the plist:
  the plist is readable, and `ps eww` shows the environment of a
  process. macOS has no switch that hides the environment of a process
  from the same user: the file is the only safe place.
- Exit 5 means another boardd serves the schema. Exit 4 means the
  workspace refuses the start: the schema is missing, not migrated,
  newer than this boardd, or the runtime role lacks a privilege. launchd
  has no `RestartPreventExitStatus`: exit 4 retries every 10 s, and
  each try writes the same line to the log. Fix the fault, or unload the
  agent.
