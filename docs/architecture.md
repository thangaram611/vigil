# Architecture

![Vigil architecture diagram](assets/vigil-architecture.svg)

## Current (Rust, single self-contained binary)

There is no bash daemon and no `lib/*.sh` anymore — those were deleted in the
5.7 cutover. Vigil is a single Rust workspace. The user-facing `vigil` binary
runs the resident daemon under a hidden `daemon` subcommand; a separate root
binary, `vigil-root-helper`, runs the privileged power helper. The two
communicate only through a per-uid, file-based IPC queue. A third native binary,
`vigil-lock-helper`, implements the optional input-freeze (`vigil lock`).

```
                ┌─────────────────────────────────────────────────┐
                │ launchd LaunchAgent (gui/{uid}, KeepAlive)      │
                │   com.thangaram.vigil                           │
                │   ProgramArguments = [<install>/bin/vigil,      │
                │                       daemon]                   │
                └──────────────────────┬──────────────────────────┘
                                       │ runs
                                       ▼
   ┌────────────────────────────────────────────────────────────────┐
   │ vigil daemon  (Rust tick loop, default 5s, VIGIL_TICK_SECS)    │
   │  ├─ procscan: one sysinfo::System, process identities           │
   │  │     match: cli-claude/codex/copilot, app-codex,             │
   │  │            app-vscode-copilot-chat                          │
   │  ├─ refcount: one *.pid file per match in state/active/        │
   │  ├─ activity: per-session reducers + uncertain fallback        │
   │  │     agent-companion jobs from their execution records       │
   │  │     VS Code Copilot Chat content-hash                       │
   │  ├─ thermal: pmset -g therm (CPU_Scheduler_Limit floor)       │
   │  ├─ battery: pmset -g ps (VIGIL_BATTERY_FLOOR_PCT)            │
   │  ├─ on engage: snapshot baseline.json + caffeinate -i         │
   │  └─ on release: kill caffeinate + clear baseline.json         │
   └───────────────────────────────┬────────────────────────────────┘
                                    │ per-uid IPC queue (req.<id>/resp.<id>)
                                    │ exactly one of engage / release / status
                                    ▼
   ┌────────────────────────────────────────────────────────────────┐
   │ launchd LaunchDaemon (system, KeepAlive)                       │
   │   com.thangaram.vigil.helper                                   │
   │   vigil-root-helper --serve  (long-lived poll loop, root)     │
   │  ├─ claim req via renameat into root-owned processing/        │
   │  ├─ fstat-validate: regular, owner==allowed-uid, nlink==1,    │
   │  │     not group/other-writable, body ≤ 64 bytes              │
   │  ├─ accept only one action: engage / release / status         │
   │  ├─ run FIXED /usr/bin/pmset -a disablesleep 0|1 (env_clear)  │
   │  └─ no engage for 50 s: end the hold by itself                │
   └───────────────────────────────▲────────────────────────────────┘
                                    │
                writes wrapper PID  │
                file (RAII guard)   │
   ┌────────────────────────────────┴───────────────────────────────┐
   │ vigil run <cmd> [args...]                                       │
   │   - write wrapper-<pid>.pid into state/active/                  │
   │   - run "<cmd> args" as a foreground subprocess (NOT exec)      │
   │   - RAII PidfileGuard removes the pidfile on return             │
   │   - propagate child exit code (128+sig on signal, 127 ENOENT)  │
   └────────────────────────────────────────────────────────────────┘

   status/doctor read this whole picture through ONE read-only CheckEngine:
   it scans pid/tick/state files + launchctl, never writes/refreshes/GCs.
```

## Signal flow

One shared `ActivityCollector` supplies daemon, recovery and diagnostics. A
process host is an anchor for native session evidence, not a working-session
count. Collection validates PID/start, parentage, same-user and non-zombie
identity. Only candidate commands have the three native session markers read;
other environment variables are discarded. Codex rollout association uses a
bounded read-only `lsof`, without connecting to private APIs or issuing provider
list commands.

Claude, Codex and Copilot retain their own native lifecycle semantics. Session
aggregation prefers verified running work, then unresolved evidence, then fully
observed human waits, then idle. Independent commands/children survive parent
waits, turn completion and abort until their own terminal or exit evidence.
A witnessed command can remain attributed after reparenting while its PID/start
matches; this witness is in memory only. Cold detached-command attribution and
Codex approval waits remain explicit coverage limits.

JSONL history is buffered incrementally: 64 KiB chunks, an 8 MiB complete-record
limit and a 16 MiB read budget per evaluation. Partial, replaced, truncated,
malformed or oversized evidence produces unknown reconstruction. Required
history continues on later daemon ticks; unchanged files read no transcript
bytes after stat. These limits do not create a work-expiry timer.

`ActivitySnapshot` contains sessions, detected hosts, wrappers, the existing
VS Code content-hash gate and uncertain demand. Exact working-session counts
never come from multiplying a provider boolean by pidfile count. Recent-file
fallback uses the configured idle window only for unresolved evidence and
contributes at most one uncertain demand per provider. It looks only where a
transcript can be: under a Claude project that is `<session>.jsonl` and
`<session>/subagents/`, not the rest of what an agent leaves there
(`activity/scan.rs::walk`). A currently owned
unfinished native lifecycle with ambiguous wait state retains uncertain demand
until its matching end or ownership invalidation.

A job delegated through agent-companion is its own evidence. The bridge (an MCP
server child of the host agent) spawns one runtime per job and rewrites
`<host home>/agent-companion/executions/<id>.json` while it runs. The job is
working while that record is `starting`, `delivering` or `running` and its
recorded root process (PID and birth time) is a live child of a live bridge. The
host session's own state is not consulted, and the runtime need not be an agent
Vigil reads natively (`opencode serve`). An orphaned runtime or a record left
`running` by a crash is not work: the bridge is the job's only observer. The
directory is read only while a bridge has a child, and only records written
since that child was born. The row carries the job's folder and the agent that
delegated it, and merges with the runtime's native session when there is one.

Pidfiles retain process/wrapper lifecycle bookkeeping. Wrapper registration uses
the actual process start from the scanner's identity source. GC drops verified
exit/reuse; low CPU does not disprove quiet native work. `vigil run` keeps its
foreground child and removes the wrapper pidfile on exit.

Transitions preserve the power ordering: capture baseline and engage the helper
before starting `caffeinate -i`; reconcile an ongoing hold without recapturing
baseline; release through the helper and clean the caffeinate child/baseline.
Thermal, battery, cooldown and manual-off outrank automatic demand.

Automatic work/uncertainty/VS Code demand starts a monotonic 30-second grace when
its observed count becomes zero. Wrappers and manual-on are separate demand.
There is no grace at startup. Refresh consumes a pending grace; later ticks
cannot resurrect it. Guards/manual-off consume old grace immediately during
evaluation. New observed work can establish a new grace cycle.

## How the two launchd jobs are wired

- **LaunchAgent** `com.thangaram.vigil` (per-user, `gui/{uid}`): plist at
  `~/Library/LaunchAgents/com.thangaram.vigil.plist`. Its `ProgramArguments` is
  the two-element `["<install_dir>/bin/vigil", "daemon"]` — the installed
  snapshot binary plus the hidden `daemon` subcommand, never invoked directly by
  users. Keys: `RunAtLoad`, `KeepAlive`, `ProcessType=Interactive`,
  `ExitTimeOut=60` (sized for the cleanup path: helper release, kill caffeinate,
  drop baseline, release lock), `ThrottleInterval=10`. `Interactive` because
  the daemon works while agents fill every core, and `Background` is the lowest
  priority there is: under a load of 46 to 64 on 15 cores one tick's work took
  0.6 to 6 s as `Background`, 1 to 3 s as `Standard` and 0.1 to 0.3 s as
  `Interactive` (measured 2026-12-23). It carries a fixed
  `EnvironmentVariables` dict (`PATH`, `VIGIL_STATE_DIR`, `VIGIL_LOG_DIR`);
  stdout/stderr go to `daemon.out.log` / `daemon.err.log` under the log dir.

- **LaunchDaemon** `com.thangaram.vigil.helper` (system, root): plist at
  `/Library/LaunchDaemons/com.thangaram.vigil.helper.plist`. Its
  `ProgramArguments` is the frozen 14-element `vigil-root-helper --serve
  --request-dir … --response-dir … --state-dir … --log-file … --allowed-uid …
  --allowed-user …`. The `--allowed-uid`/`--allowed-user` are baked at install
  time from the current uid/username, never from request content. Keys:
  `RunAtLoad`, `KeepAlive`, `ProcessType=Interactive`, `ExitTimeOut=10`,
  `ThrottleInterval=10`. `Interactive` as the daemon, and for the same reason:
  a hold is renewed while agents fill every core. As `Background` the helper
  ran at priority 4 beside the daemon's 31, and under a load of about 100 on 15
  cores it left renewals untaken: four in 100 minutes, two of them in a row,
  and once 46 s between two answers, of a lease of 50 (measured 2026-12-24).
  The `KeepAlive`+`ThrottleInterval=10` pair is what
  makes a crashed helper restart and re-validate. There is no
  `EnvironmentVariables` dict.

The labels `com.thangaram.vigil` and `com.thangaram.vigil.helper` are hardcoded
and never overridable. The plist renderer in `service/mod.rs` is the only
source of the plists; there are no template files.

## The root helper: long-lived `--serve` with an IPC queue

`vigil-root-helper` is **not** a per-request one-shot. Its `main()` is a thin
shell: `parse_args` → `require_root` (`geteuid()==0`; the non-root bypass is
compile-time-only and cannot be flipped by any env var) → `--once` (one pass) or
`--serve` (`helper::serve`: a pass, then a sleep of `poll_secs`, forever;
`poll_secs` default 1, floored ≥1). Each pass re-validates the IPC dirs, processes
pending requests, ends a hold whose lease is over, and only then cleans up: what
`processing/` still holds (a crashed prior instance, a directory not yet taken
apart) and old responses. It tries at most 1000 entries a pass, so that no amount
of them delays a request or the end of a hold. Validation failures are swallowed
and retried next tick. A rejected request dir is logged when that changes, not on
every pass.

**IPC protocol.** The client (daemon) writes a request file `0600` via
`O_CREAT|O_EXCL` then atomically renames it to `req.<id>` (high-entropy id). The
helper claims it by `renameat`-ing it into the root-owned `processing/` subdir,
opens the moved file with `O_NOFOLLOW` and `O_NONBLOCK` (opening a FIFO would
otherwise wait for a writer, and the helper with it), `fstat`s **that fd** (must
be a regular file, owner == allowed-uid, `nlink==1`, not group/other-writable),
reads the body bounded to 64 bytes from the **same fd**, and parses exactly one of
`engage|release|status` on a single newline-terminated line with no trailing
content. Every check operates on an fd's `fstat`, never a path-based
`metadata`/`is_file`, to close TOCTOU and symlink-redirect attacks. On any
rejection the helper removes the moved entry and (when the id is charset-valid and
at most 200 bytes) writes an error response, so a rejection never becomes a client
timeout. A directory is taken apart one level a pass, because the user may still
have it open and change what is in it: root opens only the directory itself,
removes what it can by name relative to that fd, and moves a directory that is not
empty up into `processing/` for the next pass. It follows no link, and empties or
moves up only a directory the user owns, on the same volume. So some things stay:
an immutable file, a non-empty directory someone else owns, a mounted volume. The
helper leaves them in `processing/` and does not try them again until it restarts;
an entry it cannot even move, such as an immutable file, stays in the queue. The
helper writes a five-line `key=value` response
(`status/action/baseline/current/message`) via `O_CREAT|O_EXCL` temp → `fchmod
0644` → `renameat` to `resp.<id>` relative to the validated response-dir fd. A
rejection says `current=unknown`, because reading it starts a process, which is
slow when a pass rejects hundreds of entries. The client polls the response dir up
to `power_helper_timeout_secs`, validates `resp.<id>` once with `O_NOFOLLOW` +
fstat (uid==0, regular, `nlink==1`, not group/other-writable) and reads from the
same fd. Helper validates requests, client validates responses; neither side's
validation is optimized away.

**Helper-side action semantics** (root):

- `engage`: idempotent baseline capture (read live `SleepDisabled`, write the
  helper's own `state_dir/baseline` `0600` unless already engaged + present),
  mark `state_dir/engaged`, run `pmset` set 1. The mark comes first so that a
  helper that dies in between leaves no hold it cannot end. On pmset failure →
  error, and a mark this engage made is removed. When the hold is already intact
  (engaged, and `SleepDisabled` reads 1) it is a renewal: no `pmset -a`, no log line.
- `release`: if NOT engaged → no-op (must not clobber an externally-set
  `SleepDisabled`); else target = the helper's baseline (corrupt/missing ⇒ 0,
  fail-safe), run `pmset` set target, mark released, KEEP the baseline file. On
  pmset failure → error, KEEP engaged for retry.
- `status`: always ok.
- no request at all: 50 s after the last accepted `engage` (`HOLD_LEASE`) the
  helper releases by itself and logs why. If that left `SleepDisabled` at 0 and
  the lid is closed, it runs `pmset sleepnow`. On pmset failure it stays engaged
  and tries again 50 s later. Only an accepted `engage` renews, and a renewal
  waiting in the queue is served before the lease is judged. The time is kept in
  memory, on a clock that stops while the Mac sleeps; a helper that starts and
  finds `engaged` gives it a full 50 s.

The daemon renews every 15 s while it holds (`RENEW_EVERY`), from the loop that
runs the thermal and battery guards and never from another thread: when that loop
stops, so do the renewals. A renewal is an `engage` whose answer nobody waits for,
because a slow helper must not stall that loop. At most one is outstanding: the
client takes it back before it sends anything else, so it cannot be served after a
release of the same daemon's. One that an earlier, killed daemon left could be:
requests are served in name order, not by age. The `status` request at startup
bounds that: whatever was queued before it is served before anything sent after
its answer. If no answer comes, the lease bounds it. A full disk means that no
renewal can be written, so a healthy daemon's hold ends after the lease (measured
at 51 s): the safe direction. A renewal still there after 15 s was never taken;
that is logged, the next one goes out, and the hold stays. `vigil-root-helper
--hold-lease-secs` prints the lease without needing root, which is how `vigil
doctor` recognises an installed helper from before it. That is the file; doctor
also warns when the helper that runs started before the file was installed.

The helper keeps its own `baseline`/`engaged` state files under its `state_dir`,
distinct from the daemon-side `baseline.json`.

## Daemon tick loop

The daemon collects processes once, updates/GCs identity records, evaluates the
shared activity snapshot, applies guards/manual mode/grace, performs the power
transition, then atomically writes the **post-action** tick. The interruptible
wait honors INT/TERM and SIGUSR1; SIGUSR1 requests a wakeup, not proof of refresh.
The wait is timed against the clock: counted as fifty 100 ms sleeps it ran 8 s
on a quiet Mac and 27 s on a busy one, because at background priority every
sleep ends late (measured 2026-12-23). Readers of the tick take the daemon for
stopped only when its hold must be over too: awake for a tick, the lease and 5 s
without a new one (`tick::stale`; 60 s at the default tick). A late tick is a busy
Mac. A tick from before the Mac last woke (`kern.waketime`) is aged from
the wake, since a sleeping daemon cannot write one.
Recovery uses the same activity collector before retaining a leftover baseline.
It does not restore old grace or recreate detached-work ownership from old files.

Single-instance remains guarded by the existing directory lock. Clean shutdown
releases the hold, removes daemon pid/tick state and releases the lock. The
closed-lid follow-ups remain required: `sleepnow` after release and
`displaysleepnow` when the lid closes under a hold. A shutdown skips them: a
`vigil reload` over SSH with the lid closed must not sleep the Mac mid-command.

## Tick schema and refresh

`daemon.tick` schema 2 has one deterministic key/value parser and atomic writer.
It includes daemon PID/start, evaluation sequence, session/host/wrapper counts,
VS Code and uncertain demand, grace remaining, mode/guard/desired/post-action
engaged state and an optional refresh token. Legacy ten-field ticks remain
readable as policy, with unknown session counts and refresh unsupported.
Four display keys follow the policy: `changed_at` (when the hold last engaged or
released), `on_battery`, `battery_pct` and `sessions`. They are written together; a
version 2 tick without them still reads.

`sessions` is one JSON line: the agents as a tree, each with provider, project,
state, uncertainty and its helpers. A helper is a subagent the session is
running or a job it delegated. Subagents are Claude's: unfinished background
children plus `Agent` calls the main thread still awaits, both since the host
started, labelled with the type and description of the launching call. A
finished subagent that is sent a message runs again: Claude records that as a
`SendMessage` result naming the agent (`resumedAgentId`), and the resumed run's
completion notice names that call, not the launch. The reducer therefore moves
the child onto the resuming call; without that the run is not work, and its
completion reads as a notice matching nothing, which marks the whole session
unreadable (measured on Claude Code 2.1.329, 22 resumes in one session). A job
hangs under the session its record names as host; when the subagent that owns
it resolves (a background child by its id, a foreground one through its
`subagents/agent-<id>.meta.json`), the job stands in that subagent's place. A
job whose host session is not a row stays at the top, marked with who delegated
it. The tree is for reading only: counts and demand stay on the flat sessions.

The menu reads this cache alone; it does not scan transcripts. `vigil menubar
--stream` is a SwiftBar streamable plugin: it rereads the tick and mode file
every second and prints a frame only when the menu changes, plus a two-frame
blink of the title while the eye is open. SwiftBar 2.1.1 starts a streamable
plugin once, ignores the interval in its file name, does not restart it when it
exits, and restarts it on `swiftbar://refreshplugin` (measured 2026-11-21). So
the stream ends only when its pipe closes or SwiftBar is no longer its parent,
and `setup` and `reload` refresh the plugin after installing. SwiftBar fixes a
plugin's type when it first sees the file: the earlier standard `vigil.5s.sh`,
rewritten in place as streamable, was still run every 5 seconds and each run
never ended. The streamable shim is therefore a new file, `vigil.1d.sh`, and
installing it removes the old one.

The menu lives as long as Vigil does. `stop`, which the menu's **Quit Vigil**
runs, quits SwiftBar with SIGTERM once its own output is written (a quit Apple
Event would need Automation consent). SwiftBar shows its own icon once no
plugin item is visible, so hiding Vigil's item would only swap icons. `start`,
`setup` and `reload` launch SwiftBar when it is not running and refresh the
plugin when it is: a `swiftbar://` URL does not launch SwiftBar (2.1.1, macOS
27), and SwiftBar answers a reopen of a running copy with its menu-bar recovery
alert on macOS 26 and later. `uninstall` quits SwiftBar too, removes the shim,
and removes the cache and data folders SwiftBar makes for each plugin and never
removes: named by file name for a streamable plugin and by full path for a
standard one, so the old `vigil.5s.sh` left folders nested under both roots.

Menu lines name their SF Symbol in the text (`:circle.fill:`) and tint it with
`sfcolor`; only the title uses `sfimage`. SwiftBar applies `sfcolor` to symbols
in text alone, and a line it patches in place loses an `sfimage` (2.1.1 on
macOS 27: the two lines that had changed since the first frame had no icon).

`vigil refresh` serializes callers using a user-only advisory lock, writes an
atomic request with a unique token and expected daemon identity, validates the
actual daemon executable/role/PID/start, then sends SIGUSR1. Its single 2-second
deadline includes serialization. The daemon captures the token before evaluation
and acknowledges that same token only in the post-action tick. A request arriving
during a scan is left for another pass. Ordinary ticks, legacy ticks and a
replaced daemon cannot acknowledge the request. Timeout reports unknown outcome.
The command never starts an absent daemon or clears genuine work/uncertain demand.

## status / doctor / debug

`vigil status` leads with the menu's own summary, drawn by the same code from
the daemon's tick while that is fresh and provably the running daemon's. A scan
made by `status` itself starts cold: it reads large transcripts within one
evaluation's budget and has none of the daemon's witnessed ownership, so it can
call unknown what the daemon knows is working. That scan is the summary only
when Vigil is down, labelled as such, and is otherwise shown under `--verbose`
as evidence.

Diagnostics use the same collector/reducers and read the cached VS Code gate,
without creating files, GC, provider list commands or helper requests. Status
JSON schema 3 separates fresh `activity` from `cached_policy` and includes policy
age/identity plus per-session evidence, reason and foreground wait. It replaces
legacy active/total pidfile ratios with explicit working/waiting/idle/unknown
counts, detected hosts, wrappers and uncertain demand. Schema 4 adds
`power_helper.last_answer_age_secs`, and `responsiveness` beside it takes three
values where it had one.

The helper view validates static installation/IPC permissions and reads launchd
and the pid and start time of the helper that runs. Presence does not verify a
responsive helper, and asking it would write a request. But the daemon asks while
it holds, every 15 s, and each answer is a `resp.<id>` that only root can create:
the mtime of the newest one is when the helper last answered. A renewal that it
has not taken is still a `req.<id>` in the request directory. Diagnostics list
both directories and `lstat` the answers; they open none. "A hold is on" is what
the daemon's tick says, under the same rule as the summary: fresh, and provably
the running daemon's.

| Situation | Responsiveness | Warning |
| --- | --- | --- |
| hold on, last answer at most 35 s old | **ok** | no |
| hold on, no answer for longer (two renewals in a row, before the 50 s lease ends), and a renewal waits | **silent** | yes |
| no hold on, a tick that cannot be trusted, or nothing asked | **unchecked** | no |

An old answer alone is not silence. The daemon asks nothing while the Mac sleeps
or while a tick's work runs long, and then no renewal waits: the row is
**unchecked**, and the daemon's own row says if it has stopped. Reading has two
limits. The first renewal after such a pause waits up to a second for the
helper, and for that second the row reads **silent**. And an answer dated ahead
of the clock is left over from before the clock was set back: more than 35 s
ahead it counts for nothing, and less than that it passes for a fresh one. The
words are the same in `power_helper.responsiveness` of the JSON, with the age in
`last_answer_age_secs`. Warnings leave the exit code at 0.
Concrete missing/invalid installation remains an error. `status` always exits 0
except for invalid usage. Operational power paths retain the separate helper IPC
contract.

## Why a root helper instead of runtime sudo

The daemon runs under user-domain `launchd` with no controlling tty. Runtime
`sudo` either needs a brittle `NOPASSWD` rule or risks blocking with no password
prompt. Vigil installs one root LaunchDaemon helper during `vigil setup`; normal
runtime does not execute `sudo`.

The helper boundary is intentionally narrow:

- request actions are only `engage`, `release`, and `status`;
- the helper rejects symlinks, non-regular files, unexpected owners,
  group/other-writable request files, unknown actions, and extra request
  content — and every check is an fstat on a claimed-and-moved fd, not a
  path-based stat, so symlink-redirect and TOCTOU are closed;
- request files with multiple hard links are rejected (`nlink==1`), and request
  bodies are bounded to 64 bytes;
- helper response, state, and log directories are root-owned and not
  group/other-writable; the user daemon also rejects helper response files that
  are not regular, root-owned files;
- the helper runs only fixed argv, with `env_clear()` and a pinned `PATH`, never
  from request content: `/usr/bin/pmset -a disablesleep 0|1`, `/usr/bin/pmset -g`
  to read it back, and, when its own timer ends a hold, `/usr/sbin/ioreg` to read
  the lid and `/usr/bin/pmset sleepnow`;
- the helper tracks active engagement separately from its retained baseline, so
  each fresh engage re-captures current system state and idle releases do not
  run `pmset`;
- setup/uninstall still need admin access to install, bootstrap, bootout, or
  remove root-owned files. Both ask for it first (`sudo -v`) and change nothing
  when it is refused. Uninstall boots the helper out before it
  looks at `SleepDisabled`, so that nothing can take the hold again. If Vigil's
  hold is still on then, it runs `sudo /usr/bin/pmset -a disablesleep 0`.

This reduces noisy repeated sudo execution but increases responsibility: Vigil
owns a persistent privileged component, so the request queue is treated as a
real privilege boundary. Development tests reinforce that boundary by setting
`VIGIL_TEST_NO_ADMIN=1` so admin paths refuse to run.

## Why baseline restoration matters

If you have Amphetamine or another tool already holding `disablesleep=1` when
Vigil engages, a naive design would set it back to `0` on release — clobbering
the other tool's setting. Vigil snapshots the prior value at the first acquire
(into the daemon's `baseline.json` and the helper's own root-owned baseline) and
restores exactly that on the last release.

### Baseline stickiness: `SleepDisabled=1` is captured and re-captured

If `SleepDisabled=1` is the value vigil captures on its first engage — because
another tool was already holding it, or a prior vigil crash left it pinned —
every subsequent release restores to `1`, and the **next** engage re-captures
`1` (since `baseline.json` was cleared on release and the live value is still
`1`). The daemon log will then show a captured baseline of `1` on every engage.
This is the design working as intended: vigil never lowers a sleep-prevention
flag it didn't originally raise. Helper-side baseline parsing is fail-safe to
`0` on a missing/corrupt/out-of-range value, so it never reports a stuck `1`.

To reset the baseline back to `0`-state — i.e., to make vigil release all the
way to sleep-enabled on the next quiet window — do one of:

- While Vigil has **no demand or grace** (no `baseline.json` on disk): release the
  other sleep-prevention tool, or intentionally reset `SleepDisabled` as an admin
  outside Vigil. The next vigil engage will then capture `0`, and the next release
  will go back to `0`.
- `vigil uninstall`, then `vigil setup` — uninstall restores baseline and
  removes everything; setup starts fresh.

If another tool (Amphetamine, an open `caffeinate` shell, etc.) is the *reason*
`SleepDisabled=1` keeps coming back, Vigil cannot fix that — the other tool will
re-assert. Quit the other tool first.

## Crash recovery

A daemon that crashes or hangs stops renewing. Unless it is back within 50 s, the
root helper ends the hold.

If the daemon restarts and finds `baseline.json`, it refreshes live process
evidence through the shared collector before deciding what to do. If verified or
uncertain work or wrappers still demand a hold and thermal/battery guards allow it,
vigil keeps the captured baseline and reasserts `SleepDisabled=1` plus
`caffeinate -i`. If no active work remains, it restores the captured baseline and
clears the stale state; if that ended a hold and the lid is closed, it runs `pmset
sleepnow` like any other release. This recovery runs once, before the tick loop
starts.

## Why `caffeinate -i`

Reading `man caffeinate`:

- `-d`: prevent display sleep. Deliberately not used; Vigil should allow display
  sleep and native lock.
- `-i`: prevent system idle sleep. Useful.
- `-m`: prevent disk idle sleep. Cosmetic — doesn't affect agent runtime.
- `-s`: prevent system sleep. **Only effective on AC power**; no-op on battery.
- `-u`: declare user active. **Requires `-t <timeout>`** to be useful — without
  it, the assertion times out in 5 seconds.

For Vigil's unified mode, `pmset disablesleep` (via the root helper) is the
strongest available best-effort lever for system/lid sleep, and `-i` is the
correct narrow caffeinate assertion: it prevents idle system sleep while allowing
display sleep. Caffeinate liveness is checked by identity — the recorded PID must
still be alive, its `ps` basename must be `caffeinate`, and it must not be
holding a display assertion (any `-…d…` flag cluster is rejected). The
replacement-kill is gated on `basename==caffeinate`, so a PID the OS recycled
onto an unrelated process is never SIGTERMed.

## Why per-user state and log paths

`/tmp/vigil/...` was an early draft. Two problems:

1. `/tmp` (i.e. `/private/tmp`) is periodically cleaned and may be empty after
   long uptime; symlink attacks are easier to mount in shared `/tmp`.
2. **launchd opens log files before exec'ing the program.** If the log directory
   doesn't exist when launchd tries to open the log files, the daemon fails to
   start with no useful error. Putting log paths under a directory that the
   installer creates first is the only reliable pattern.

So:

- State: `~/Library/Application Support/vigil/state/` (mode 0700, created by
  `vigil setup`; default `<install_dir>/state`). Contains `active/`,
  `baseline.json`, `caffeinate.pid`, `daemon.pid`, `daemon.tick`, `state.lock`,
  `vscode-copilot-chat.state`, and the serialized `refresh.lock` /
  `refresh.request` protocol slot.
- Logs: `~/Library/Logs/vigil/` (created by `vigil setup`); the daemon log is
  `<log_dir>/daemon.log`. newsyslog rotates it and the root helper's log at 1 MiB.

The root helper's tree lives separately under `VIGIL_ROOT =
/Library/Application Support/vigil` with per-uid IPC dirs
(`helper/requests/<uid>`, `helper/responses/<uid>`), `helper/state`, and
`helper/logs/helper.log`.

## Why what runs is a copy

`brew install` puts a `vigil` command on `PATH`. launchd and the menu-bar
plugin never run it, and `vigil lock` starts the copy's lock helper. `vigil
setup` copies the three binaries that sit
beside the `vigil` you ran (`libexec/bin` in the Homebrew keg, `target/release`
in a checkout) into `install_dir` (default `~/Library/Application
Support/vigil/`), installs the root helper from there into the root tree, and
points the LaunchAgent at `<install_dir>/bin/vigil daemon`. Three reasons:

- **An install changes only when you say so.** `brew upgrade` replaces the keg
  under a running daemon. Run from the keg, the daemon would pick up the new
  version at its next restart, by itself, beside a root helper that was still
  the old one. With a copy, nothing changes until `vigil setup`, and then all
  of it does.
- **The root helper cannot live in the keg.** Homebrew's prefix is writable by
  the user, and what runs as root must not be. `setup` installs it root-owned
  under `/Library/Application Support/vigil`.
- **launchd may not execute from `~/Documents`.** A checkout there cannot be
  what the LaunchAgent runs, and a symlink back into it is refused the same
  way.

Earlier versions of this note gave another reason, and it is wrong: that the
copy keeps privacy grants stable. Measured on 2026-12-24 (macOS 27.2): macOS
has no privacy record for `vigil-lock-helper`. A copy of it with another
signature hash, at another path, passed every check of `vigil lock doctor`,
because the grant in use is the Accessibility grant of the app that started it
(Ghostty, SwiftBar). Only a binary that is its own responsible process gets a
record of its own, and that record names its path and exact hash: a probe run
that way was denied and recorded as `cdhash H"…"`. Nothing in Vigil runs the
helper that way.

`setup` and `reload` refuse a `vigil` without both helpers beside it, before
they stop anything. They record two lines in `<install_dir>/installed-from`: a
path to the `vigil` they were run from, and the directory it was really in
(`…/Cellar/vigil/0.1.0/libexec/bin`). For a keg the path is Homebrew's `opt`
link, `/opt/homebrew/opt/vigil/bin/vigil`, whichever one was typed: every keg has
that link, and an upgrade moves it. The path in the keg is gone after the next
upgrade, and `/opt/homebrew/bin/vigil`, which was recorded up to 0.1.3, is only
there while the keg is linked: after `brew unlink vigil` an upgrade was never
seen, and **Finish the update…** would have run whatever else was put there. For
a checkout it is the path as given.
`origin.rs` asks where the first leads today, and whether the root helper in
the root tree is byte for byte the one staged in `install_dir`. The menu asks
once a second and reads the two helpers again only when one was replaced;
`status` and `doctor` ask when run.

| What it finds | Menu | `status`, `doctor` |
| --- | --- | --- |
| The same directory, and the staged root helper running | nothing | `doctor`: `state: current` |
| Another directory (after `brew upgrade`), or a root helper that is not the one staged (after a `reload`) | `Update`, **Finish the update…** runs that `vigil`'s `setup` | "an update is ready", and that command |
| Nothing, and the package gone too: Homebrew forced to remove it before `vigil uninstall` | `Removed`, **Uninstall…** runs the installed copy's `uninstall` | the command to run |

Two things shaped this.

- **The package is looked at, never opened.** The menu is a child of SwiftBar,
  and macOS asks the user before an app reads a file in `~/Documents`, where a
  checkout may be. Resolving a path there and asking whether a directory exists
  needs no grant: a process with none did both (measured 2026-12-24, macOS
  27.2). The price is that binaries replaced in place, by a rebuild in a
  checkout or `brew reinstall`, go unnoticed until the next `setup` or `reload`.
- **A link that leads nowhere is not a removal.** `brew upgrade` leaves the
  `opt` link on the old keg while it builds, and moves it once the new one is
  there (`install/formula_installers.rb`, `keg.rb`, Homebrew 7.0). But `brew
  reinstall` moves the keg aside, to `0.1.0.reinstall`
  (`reinstall/reinstall.rb`): for as long as it builds the link leads nowhere,
  and `Cellar/vigil` is there: the menu says nothing. Only `brew uninstall`
  removes `Cellar/vigil`, and that is what `Removed` waits for. `brew unlink
  vigil` leaves the `opt` link, and changes nothing here.

A `vigil` in a checkout builds the workspace first (`cargo build --release`)
and continues as the `vigil` just built: the binary you ran is older than the
source it installs, and left to finish the job it rendered the plist and wrote
the menu-bar shim as the old code would. A `vigil` anywhere else is installed
as it is and never calls cargo. Nothing links a dev build onto `PATH`.

`vigil reload` copies the daemon and the lock helper again, re-renders the
plist and goes bootout→bootstrap, never `kickstart -k`. It stages the root
helper but cannot install it, having no password: when the one running is
another, the menu says `Update` until `setup` has run.

## Why Homebrew holds a second formula

`brew uninstall vigil` deletes the keg and nothing else. A formula has no
uninstall step (only casks do, and a cask cannot build from source), so the root
helper, the LaunchAgent and the newsyslog rule would stay, with no `vigil` left
to remove them. Homebrew does refuse to remove a formula that another installed
one depends on. `vigil setup`, run from a keg, therefore ends by installing
`vigil-uninstall-first` from the tap: it depends on `vigil` and holds one
README. Its name is the one thing Homebrew says about it:

```text
Error: Refusing to uninstall /opt/homebrew/Cellar/vigil/0.1.3
because it is required by vigil-uninstall-first, which is currently installed.
You can override this and force removal with:
  brew uninstall --ignore-dependencies vigil
```

`vigil uninstall` removes the marker when everything else is gone, and then
asks whether to remove the command too: a yes makes it `brew uninstall vigil`.
One command uninstalls Vigil, and the other is refused until it has run.

What was measured, on 2026-12-24 with Homebrew 7.0:

- With the marker installed, `brew upgrade` and `brew reinstall` of the main
  formula run as before and leave the marker alone. Its formula has a fixed
  version, so a release never touches it.
- Removing the marker leaves `vigil` installed: it was installed on request,
  not as a dependency.
- Installing the marker takes about 12 s, once. `setup` skips it when it is
  there. If `brew` fails, `setup` warns and finishes; `doctor` shows a missing
  marker, and the next `setup` tries again.
- `brew leaves` lists the marker, not `vigil`.
- A lock would not have worked: with a file in the keg made immutable, `brew
  uninstall` printed "Operation not permitted", deleted the rest of the keg
  and left it half removed.

Forcing Homebrew still works (`--ignore-dependencies`, or naming both
formulae). Then the `Removed` notice above is what is left, and its
**Uninstall…** removes the marker too.

`brew` is run by its path in the prefix the keg is in, never looked up on
`PATH`, with `HOMEBREW_NO_AUTO_UPDATE`: the tap that brought this `vigil` has
the marker's formula. A dev build from a checkout installs no marker.

## Why upgrading is one command

`brew upgrade vigil` replaces the command, and what runs waits for `vigil
setup`. `vigil upgrade` does both. It finds Homebrew as `uninstall` does: from
the record of the install, then from the `vigil` that was run. So it upgrades
the package that the running copy came from, whichever `vigil` was typed. If
neither is in a keg, or the package is gone, it refuses and says what to run.
Then, in this order:

1. **`brew update`**, always. Homebrew's own auto-update is not enough: before
   an upgrade it fetches only if its last fetch is older than a day, or than
   five minutes for a formula named with its tap. A release cut a minute ago
   could be missed. If this fails, nothing else is tried.
2. **Is there a newer version?** `brew outdated thangaram611/tap/vigil` prints
   the name and exits 1 when there is. It exits 1 for an error too, with
   nothing on stdout: then nobody knows, and that is the end. When there is no
   newer one and the installed copy is current, that is the end as well, and no
   password was asked. When the copy is behind the package (a `brew upgrade` by
   hand, or no `setup` yet), only step 5 is left.
3. **`sudo -v`.** `setup` needs the password at the end. Asked only there, a
   refusal would come after a build of a minute or more, with the new command
   beside the old daemon. `sudo` cannot say without a password whether the
   account may use it, so there is no quieter check.
4. **`brew upgrade thangaram611/tap/vigil`**. If it fails, the command ends
   there. The copy that runs is not in the keg, so it was not touched.
5. **`exec` of the new keg's `vigil setup`.** Homebrew has as a rule deleted
   the old keg by then, and with it, maybe, the file this process runs from.
   And only the new version knows how it is installed: the old process must not
   finish the job with old code. Plain `setup` is the one thing an old version
   asks of a newer one. It asks before it starts, and runs its own `sudo -v`,
   which is silent while the first answer holds (5 minutes by default). The
   `vigil` is `<prefix>/opt/vigil/bin/vigil`: Homebrew keeps that link for every
   keg, and an upgrade moves it to the keg it built. `<prefix>/bin/vigil` is
   missing when the keg is not linked, and may then be an older keg's or
   another program.

What it does not do:

- **It is not a health check.** "Nothing to upgrade" says that the copy is the
  package's, not that Vigil runs. A `setup` that failed halfway, after it had
  copied the binaries, is finished by `vigil setup`; `vigil doctor` says what
  is missing.
- **A second refusal is possible.** If the build outlasts sudo's 5 minutes,
  `setup` asks again. Refused then, the new package waits for `vigil setup`
  beside the old copy, as after a `brew upgrade` by hand.

Read from Homebrew's source, 7.0.22, on 2026-12-24:

- `utils/auto-update.sh`: the age that makes an auto-update fetch is
  `HOMEBREW_AUTO_UPDATE_SECS`, 86400 s by default and 300 s when a formula is
  named with its tap. `HOMEBREW_NO_AUTO_UPDATE` is read there, not by `brew
  update`.
- `cmd/update.sh`: `brew update` leaves a tap's clone alone when it is at its
  remote's commit, uncommitted changes included. Otherwise it stashes those and
  rebases local commits, and puts the stash back only in developer mode, which
  a developer command such as `brew audit` switches on. That matters on the Mac
  where the tap is edited before a release is pushed.
- `cmd/outdated.rb`, `brew.rb`: the exit code is 1 when a formula asked about
  by name is outdated, and 1 for an error.
- `install/formula_installers.rb`: an upgrade unlinks the old keg before it
  builds. If the build fails it tries to link it again, and says nothing if
  that fails too.
- `keg.rb`, `upgrade/installer.rb`, `formula_installer.rb`: every keg has a
  link in `opt`, and an upgrade moves it to the new keg. Unlinking, which an
  upgrade does before it builds, leaves it. A keg that was not linked is
  upgraded without being linked.
- `cleanup.rb`: the old keg is removed after an upgrade, unless cleanup is
  switched off, for all (`HOMEBREW_NO_INSTALL_CLEANUP`) or for this formula
  (`HOMEBREW_NO_CLEANUP_FORMULAE`).
- `utils/sudo.sh`, `system_command.rb`, `sandbox.rb`: Homebrew resets sudo's
  timestamp only when one of its own commands first needs `sudo`. Building a
  formula does not, and a build has a terminal of its own. So the password given
  in step 3 still counts in step 5, unless the build outlasts it.
- `install/prompt.rb`, `ask.rb`: in a terminal, `brew upgrade` asks before it
  goes on if it has to install or upgrade anything else too, such as `rust` to
  build with. A no exits 1, and `vigil upgrade` stops there as for a failed
  build.

Measured the same day:

- With 0.1.3 the newest, `brew outdated thangaram611/tap/vigil` printed nothing
  and exited 0, and `brew upgrade --dry-run` of it warned "already installed"
  and exited 0.
- With the tap's formula pointed at a newer version, `brew outdated` printed
  `thangaram611/tap/vigil` and exited 1. For a formula that does not exist it
  printed only an error, and exited 1 as well.
- With admin rights switched off, `sudo -n -k -l` answered "a password is
  required".
- `vigil upgrade`, from a dev build on the Mac that 0.1.3 was set up on, with
  0.1.3 the newest: a real `brew update`, then "nothing to upgrade" and exit 0.
  Homebrew updated itself, and nothing else changed.
- The same with the formula in the tap's clone pointed, uncommitted, at a
  tarball of `main` as version 0.1.3.1: `brew update` left the edit alone,
  Vigil said that there was a newer version and stopped at the password, which
  `VIGIL_TEST_NO_ADMIN` refused in sudo's place. Exit 1, and no build.

Run for real the next day, 2026-12-25, with the tap's formula pointed at tarballs
of `main` as 0.1.3.1 and then 0.1.3.2:

- A dev build upgraded the installed 0.1.3, and then the installed `vigil`
  upgraded itself. Each took about 80 s and 130 s, questions included; Homebrew's
  part of that was about 40 s.
- Both times the process that was `vigil upgrade` became `vigil setup` under the
  same pid, a second after Homebrew had deleted the old keg. The second time that
  was the keg it had been started from.
- `bin/vigil` was missing for the 40 s that Homebrew built. `opt/vigil` never
  was.
- Afterwards the three installed binaries and the root helper that runs were byte
  for byte the new keg's, the record named the `opt` link, `doctor` said `state:
  current` and `ready`, and the helper ran at priority 31, as the daemon does. It
  had been 4.

Not tried: a build that outlasts sudo's 5 minutes, and an upgrade for which
Homebrew has to install something else first.
