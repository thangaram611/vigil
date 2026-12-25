# Changelog

A release is a tag `vX.Y.Z`, built by the Homebrew formula in
[`thangaram611/homebrew-tap`](https://github.com/thangaram611/homebrew-tap).
The sections below 0.1.0 are history at a high level, from before Vigil had
releases. Per-commit detail lives in `git log`; scope lives in
[`ROADMAP.md`](./ROADMAP.md).

## 0.1.4 — 2026-12-25

- **One upgrade.** Upgrading took `brew upgrade vigil`, then `vigil setup`. Now
  `vigil upgrade` does both. It runs `brew update`, and stops there if there is
  nothing newer. If there is, it asks for the password before the build and
  changes nothing when `sudo` refuses, and it ends by becoming the new version's
  `vigil setup`. To reach 0.1.4 from 0.1.3 the two commands are needed one last
  time.
- **`vigil doctor` says `ready` when nothing is wrong.** It always counted
  `responsiveness: unchecked` as a warning. Now it reads when the root helper
  last answered, from the answers the daemon gets every 15 s while it holds:
  `ok (answered 7s ago)`, or `silent`, a warning, when a request waits and the
  last answer is more than 35 s old. With no hold on it says `unchecked`, which
  is a note. In the JSON, `power_helper.responsiveness` takes those three
  values, `last_answer_age_secs` is new, and the schema version is 4.
- **The root helper runs at the daemon's priority.** At the lowest one there is
  it left renewals of a hold untaken on a very busy Mac: four in 100 minutes,
  two of them in a row. A third would have ended the hold.
- **No `<defunct>` children.** Every `caffeinate` that ended stayed in the
  process table until the daemon did. The daemon waits for them now.
- **An upgrade is seen after `brew unlink vigil` too.** `setup` recorded
  `/opt/homebrew/bin/vigil`, which is gone then. It records Homebrew's `opt`
  link, which every package has.

## 0.1.3 — 2026-12-24

- **One uninstall.** Removing Vigil took `vigil uninstall`, then `brew uninstall
  vigil`. Now `vigil uninstall` ends by asking whether to remove the `vigil`
  command too, and on a yes it runs `brew uninstall vigil` itself. A no keeps
  the command for a later `vigil setup`.
- **Homebrew refuses `brew uninstall vigil` while Vigil is set up.** That
  command alone left the root helper, the LaunchAgent and the newsyslog rule
  behind: a formula has no uninstall step, so it cannot run Vigil's. Homebrew
  does refuse to remove a formula that another installed one depends on. So
  `vigil setup` now ends by installing a second formula from the tap,
  `vigil-uninstall-first`, which holds one README and depends on `vigil`. Its
  name is what Homebrew's refusal says. `vigil uninstall` removes it. `vigil
  doctor` says whether it is there; a marker that cannot be installed is a
  warning, and the next `setup` tries again.
- Measured on the way: `brew upgrade` and `brew reinstall` of `vigil` run as
  before with the marker installed, and leave it alone. Locking a file in the
  keg instead was ruled out: `brew uninstall` deleted the rest of the keg and
  left it half removed.

## 0.1.2 — 2026-12-24

- **The notice's first row is its action.** The menu's notice was three rows: a
  headline with a symbol ("An update is ready"), a line of explanation, and the
  action ("Finish the update…"). SwiftBar lights up every row that has a
  colour, so the headline looked like the thing to click, and did nothing. Now
  the row with the symbol is the action, and one grey line below it says why.
  The same for `Removed` and "Uninstall…". Found on the first real upgrade,
  0.1.0 to 0.1.1, which otherwise went as designed: the menu said nothing
  while Homebrew built, said `Update` once the new command was linked, and
  `vigil setup` from the menu finished it.

## 0.1.1 — 2026-12-24

Nothing Vigil does has changed. This release exists to take the upgrade for
real: `brew upgrade vigil`, the `Update` notice, `vigil setup`.

Measured on the way to it, with 0.1.0 installed from the tap:

- With the daemon stopped (`kill -STOP`), the root helper ended the hold by
  itself: `SleepDisabled` was back at 0 after 43 s. Continued, the daemon took
  the hold again within a second and logged `hold not seen`.
- `vigil uninstall` with a `sudo` that refuses removed nothing, and asked
  `sudo` only to validate.

## 0.1.0 — 2026-12-24

The first release. It holds what Vigil did before it had releases, and what it
took to install it without a source checkout.

- **Vigil installs with Homebrew.** `brew install thangaram611/tap/vigil`, then
  `vigil setup`. The formula builds from source on Apple Silicon with macOS 26
  or later, the only kind of Mac Vigil has been measured on. Homebrew cannot
  write `~/Library` or `/Library`, start a launchd job or run anything at
  uninstall, so it installs the command and `vigil setup` installs what runs.
- **`setup` and `reload` install the binaries beside the `vigil` that ran
  them**: `libexec/bin` in the keg, `target/release` in a checkout. They built
  with `cargo` from a checkout found above the executable, and failed without
  one. A `vigil` in a checkout still builds first; any other never calls cargo.
- **An upgrade waits for `vigil setup`, and says so.** `brew upgrade` replaces
  the command; the daemon, the lock helper and the root helper stay as they
  were until `setup` has run. `setup` records the `vigil` it installed from
  and the directory that was in. When that `vigil` is in another directory, or
  the root helper running is not the one staged, the menu bar shows `Update`
  and offers **Finish the update…**, and `status` and `doctor` say that an
  update is ready, with the command. The second half catches a `reload` that
  left an older root helper running: `doctor` could not see that, and said
  `hold lease: ok`.
- **`brew uninstall` before `vigil uninstall` is visible, and recoverable.**
  Homebrew cannot remove the root helper, the LaunchAgent or the newsyslog
  rule. The menu bar shows `Removed` and offers **Uninstall…**, which runs the
  installed copy's own `vigil uninstall`. Run from Homebrew, or on what
  Homebrew's `vigil` installed, `vigil uninstall` ends by naming `brew uninstall
  vigil`. While `brew upgrade` or `brew reinstall` builds, the link is gone and
  the package is not: that is not a removal, and the menu says nothing.
- **`setup` and `uninstall` ask for the password before they change anything.**
  They asked at the first privileged step. A `sudo` that refused there, on an
  account whose admin rights are switched off or after a wrong password, left
  the daemon stopped and its binaries replaced under the old root helper, or an
  uninstall half done after three prompts. Now `sudo -v` runs first: refused,
  nothing is changed, and the command says so. An uninstall with nothing of
  root's to remove asks for no password.
- **Nothing links `vigil` onto `PATH`.** `setup` made `~/.local/bin/vigil`, a
  link to the dev build, which would now hide the release. `uninstall` still
  removes a link an earlier `setup` made, and only that: a link to
  `target/release/vigil`. `VIGIL_BIN_LINK_DIR` and `VIGIL_REPO_ROOT` are gone.
- **The privacy grant is the launching app's.** The README, `vigil uninstall`
  and the architecture note said that `vigil-lock-helper` holds Input Monitoring
  and Accessibility grants, and that the installed copy protects them. Measured
  on macOS 27.2: macOS has no record for the helper, and `vigil lock` runs under
  the Accessibility grant of the app that starts it. `vigil lock doctor` now
  says which app to switch on.
- The templates in `etc/` are gone. Nothing read them: the plists and the
  newsyslog rule are rendered in Rust.

## Companion jobs and a plain menu — 2026-11-21

- **A job delegated through agent-companion is work.** Its execution record,
  matched to a live runtime its bridge spawned, counts for every companion
  (Codex, Claude Code, OpenCode, Copilot) and whatever the delegating session is
  doing. OpenCode jobs were invisible before; Codex and Claude jobs counted only
  when their own transcripts resolved. The night that prompted this was not a
  miss: Vigil held through 21 Codex jobs and released at 02:00 for the battery
  floor (19% on battery).
- **The menu speaks plainly.** "Staying awake — 3 agents are working · since
  10:52 PM" replaces hold/session/policy vocabulary. Each agent is a row with
  its project and what it is doing, and its helpers hang beneath it as a tree:
  the subagents it is running and the jobs it delegated; a
  guard says what it is doing and what to do about it ("Battery is low (19%)",
  "Plug in to keep agents running"). The icon is an eye, open and blinking while
  the Mac stays awake.
- **The menu streams.** `vigil menubar --stream` is a SwiftBar streamable
  plugin: one process instead of a spawn every 5 seconds, following the daemon
  within a second. `setup` and `reload` restart it. The shim is a new file,
  `vigil.1d.sh`; installing it removes `vigil.5s.sh`, which SwiftBar would
  otherwise keep running on its old schedule.
- **`vigil status` says the same thing as the menu**, from the daemon's last
  evaluation, so it no longer calls a running job unknown while the daemon holds
  for it. The code's own terms (hold, cached policy, uncertain demand) moved
  under `--verbose` as evidence.
- **A resumed subagent is work.** A finished Claude subagent that is sent a
  message runs again, recorded as a `SendMessage` result rather than a launch.
  It was neither counted nor shown, and its completion marked the session
  unreadable from then on.
- **Stopping Vigil removes the menu.** `vigil stop`, and the menu's new
  **Quit Vigil**, quit SwiftBar as well; `vigil start` opens it again. The
  menu used to stay up saying Vigil was not running, and SwiftBar shows its
  own icon once no plugin is visible, so hiding the item alone was not enough.
- **`vigil uninstall` removes everything Vigil installed.** Logs,
  `~/.config/vigil`, the `~/.local/bin/vigil` symlink and the folders SwiftBar
  keeps for the plugin now go too, and SwiftBar is quit. The app stays
  installed. The outro names what macOS keeps: launchd and Login Items records,
  and the lock helper's privacy grants.
- **A busy Mac no longer reads as "Vigil is not running".** launchd ran the
  daemon as a `Background` job, the lowest priority there is, so it was starved
  whenever agents filled every core. It also waited between ticks by counting
  fifty 100 ms sleeps, each of which ends late at that priority: 8 s for the 5 s
  wait on a quiet Mac, 27 s on a busy one. The menu, `status` and `doctor` took
  a tick older than 15 s for a stopped daemon. The daemon is now an
  `Interactive` job, the wait is timed against the clock, and a tick is stale
  after a minute awake: one from before a sleep is aged from the wake, so a
  wake no longer reads as a stopped daemon until the next tick.
- **`setup` and `reload` finish as the binary they just built.** The one on
  PATH is older than the source it installs, and it went on to render the plist
  and write the menu-bar shim, so a change to either took a second `reload`.
- **Only transcripts are scanned.** A Claude project directory also holds
  whatever an agent leaves there, and the scan for transcripts walked all of
  it: 62,817 files for 231 transcripts, 1.3 s each time. That was every tick
  with a Claude host not yet identified (an agent starting), and every `vigil
  status` and `vigil doctor` (4.6 s and 6.3 s; now 0.5 s). The walk enters a
  session's `subagents` directory and nothing else below a project.
- **`stop` waits until the daemon is gone.** It gave up after 5 s and said
  "booted out"; a daemon slower than that to exit (it releases the hold first)
  was then found "already loaded" by `reload`, which started nothing and left
  Vigil stopped. The wait now lasts as long as launchd lets the daemon live.
- **A hold expires.** The root helper kept the Mac awake until it was told to
  stop, so a daemon that hung took its thermal and battery guards with it and
  left the Mac awake for good, while the menu said it "sleeps on its usual
  schedule". A release that failed was never tried again either. The daemon now
  renews the hold every 15 s from the loop that runs the guards, and the helper
  ends one not renewed for 50 s; with the lid closed it also puts the Mac to
  sleep. `vigil setup` installs the new helper (`reload` does not), and
  `vigil doctor` warns until that helper is the one running. A daemon that
  finds its hold gone engages again and logs it.
- A FIFO in the root helper's request directory is rejected like any other
  request that is not a file. Opening it blocked the helper for good, with the
  hold on.
- The root helper marks a hold before it sets it. One that died in between left
  the Mac awake with nothing to end it, and the next engage saved that as the
  state to go back to.
- A helper release that fails is logged. It was ignored without a word.
- **`vigil uninstall` does not leave the Mac awake.** It printed "released if
  active" whatever happened and removed the helper, the only thing that could
  still end a hold. It now stops the helper, looks, turns sleep back on itself
  if the hold is known to be Vigil's, and says what it found. If the helper
  cannot be stopped (no admin password), it stops there and says so, rather
  than delete the files of a helper that is still running.
- A hold released while the daemon starts puts a closed Mac to sleep, like any
  other release. It stayed awake.
- A directory in the root helper's request directory is removed with what is in
  it, after requests and the lease, and at most 1000 entries a pass. It was
  rejected and then kept in the root-owned `processing` folder for good. Immutable
  files, mounted volumes and someone else's directories that are not empty still
  stay. A FIFO named `refresh.request` no longer hangs the daemon.
- The root helper's log is rotated like the daemon's (`vigil setup` installs the
  rule), and a rejected request directory is logged once, not every second.
- The settings `stale_age_secs` and `stale_cpu_pct` are gone: nothing read them
  any more. A config file that sets them still loads.
- Status JSON is version 3: `power_helper` gains `hold_lease_secs` and
  `binary_modified`, and its `process_pid` and `process_start` are filled in.
  They were always null, because a user cannot read a root process's arguments.
- The mode's check mark follows its text. The native check made macOS reserve
  a column down the left of the whole menu.
- The tick gains `changed_at`, `on_battery`, `battery_pct` and `sessions`.
  Session rows carry `project`, `delegated` and `subagents` in status JSON too.
- The engage log line names every source of the demand (`because=`).

## Per-session activity — 2026-10-13

- Shared Claude, Codex and Copilot session reducers replace provider-wide
  active-pidfile counts. Native waits, independent commands/children and
  supported background loop gaps have separate evidence; unobservable state is
  reported as unknown with explicit uncertain demand.
- One process collector supplies identity/ownership. Wrapper registration now
  uses actual process birth, retaining PID-reuse protection. Quiet verified work
  has no arbitrary transcript timeout; recent-file fallback is bounded and labeled.
- Automatic demand gets a monotonic 30-second release grace. `vigil refresh`
  and menu **Refresh now** request a token/identity-bound post-action evaluation
  with a single 2-second deadline. Guards/manual-off consume old grace.
- Status JSON and daemon tick schemas are version 2. Fresh activity and cached
  policy are separate; legacy ticks have unknown counts and cannot refresh.
- `status`, `doctor` and `debug` no longer write helper health requests. Helper
  installation is checked read-only; responsiveness is explicitly unchecked and
  warns without failing valid static installation.
- Codex approval waits, cold orphan ownership and unmeasured Desktop/remote paths
  remain coverage limits. Native fixtures and the research handoff preserve the
  difference between live measurements, source evidence and synthetic tests.

## Scope reset — 2026-09-20

- **Personal macOS tool.** Linux (5.8), Windows (5.9), the native tray app, and
  the release gate are dropped. The partial Linux power path, its `zbus` /
  `logind-zbus` / `service-manager` dependencies, and every platform gate were
  removed; the workspace refuses to compile off macOS. Evidence:
  [`VIABILITY-REVIEW-2026-08-04.md`](./VIABILITY-REVIEW-2026-08-04.md).
- **Manual mode.** `vigil mode auto|on|off` overrides agent detection. Thermal
  and battery guards still release the hold in every mode. The daemon tick file
  gains a tenth `mode=` line.
- **Menu bar.** `vigil menubar` prints a SwiftBar menu from the tick and mode
  files alone; `vigil setup` writes the `vigil.5s.sh` shim into SwiftBar's
  plugin folder and `vigil uninstall` removes it.
- **Clamshell experiment** under `tests/experiments/clamshell/`, run on
  2026-09-21: `disablesleep` holds a closed M5 Pro awake on battery. It also
  found two defects, both fixed in `power/lid.rs`: a release with the lid closed
  left the Mac awake (now followed by `pmset sleepnow`), and a held Mac did not
  lock when its lid closed (now followed by `pmset displaysleepnow`). Results:
  [`docs/apple-silicon-lid-closed.md`](./docs/apple-silicon-lid-closed.md).

## History

### Detection, wrapper, and power core (phases 1–4)

- **Phase 1 — CLI + wrapper + power boundary.** Detects the `claude`, `codex`,
  and `copilot` CLIs by process basename, holds sleep prevention via a
  refcount over per-agent pidfiles, and exposes `vigil run <cmd> [args...]` to
  hold the assertion while a wrapped command runs. A resident daemon, a per-user
  LaunchAgent, and a root LaunchDaemon power helper drive `pmset disablesleep`
  through a validated file-IPC queue; thermal/battery guards and baseline-state
  restore round out the loop.
- **Phase 2 — copilot-companion (audited, no code change).** Confirmed the
  companion's `copilot --acp` worker is the real `copilot` CLI and is already
  covered by the existing process + session-activity probes.
- **Phase 3 — desktop-app detection.** Adds `app-codex` (the Codex.app host,
  carved out before the `/Applications/` exclusion), Claude.app Local Agent Mode
  coverage (transitive, via the bundled `claude` basename), and the VS Code
  OpenAI ChatGPT extension's bundled `codex` worker.
- **Phase 3.1 — VS Code + GitHub Copilot Chat.** Adds the
  `app-vscode-copilot-chat` host anchor (VS Code / Insiders) and a semantic
  content-hash activity gate over
  `workspaceStorage/*/chatEditingSessions/*/state.json` — raw mtime is ignored
  because VS Code rewrites the file while idle.
- **Phase 4 — lock guard.** Adds `vigil lock` (and `vigil lock doctor`) plus the
  native `vigil-lock-helper`, a macOS event tap that freezes input until a
  configured key combo unlocks. The default combo-unlock path is a local freeze
  guard, not the OS Lock Screen.

### Phase 5 — full Rust rewrite (5.1–5.7)

The Bash implementation has been fully replaced by a single Rust workspace; all
`bin/*.sh` and `lib/*.sh` are deleted.

- **Self-contained binary.** One shipped `vigil` binary (the daemon is a hidden
  `vigil daemon` subcommand) plus a separate root `vigil-root-helper`. `vigil
  setup` builds and copies both into `~/Library/Application Support/vigil/bin/`
  (the install snapshot the LaunchAgent execs — mandatory for the TCC grant,
  which is tied to the binary path) and symlinks the dev build onto PATH at
  `~/.local/bin/vigil` (overridable via `VIGIL_BIN_LINK_DIR`).
- **Daemon + launchd service.** The resident tick loop runs under the per-user
  LaunchAgent `com.thangaram.vigil`; the privileged power helper runs as the
  long-lived root LaunchDaemon `com.thangaram.vigil.helper` (`--serve`). They
  communicate only through a per-uid, fd-validated file-IPC queue
  (`engage`/`release`/`status`); the daemon never runs `pmset` itself. The
  user-idle hold is `caffeinate -i` (no display assertion), so macOS can lock and
  displays can sleep while agent work continues.
- **Unified CheckEngine.** One read-only engine builds both the `vigil status`
  snapshot (`--json` / `--verbose`) and the three-state `vigil doctor` checklist
  (`--power` / `--verbose`), so status and doctor share one source of truth.

### Phase 5.6 — native lock overlay + CF migration + ordered-chord unlock

- **objc2 / CoreFoundation migration.** The lock helper moved off
  `core-graphics 0.25` to `objc2` / `objc2-core-foundation` /
  `objc2-core-graphics` for the event tap, run loop, and overlay window.
- **Opaque centered overlay.** A hand-rolled borderless `NSWindow` (above dock
  and menu bar) is fully opaque and shows a generic "press your unlock chord"
  hint — the literal combo is never rendered on screen.
- **Ordered-chord unlock.** Chords are now an ordered key sequence (press order
  is significant, floor of 3 keys, any mix). `vigil lock setup` captures the
  chord by pressing it (anchor = first key down; finalized on anchor release),
  and unlock fires only on an exact in-order match.

### UX overhaul (shipped)

- **clack-style TUI** for the interactive `setup` / `uninstall` / lock flows.
- **PATH-managed install:** `setup` symlinks `vigil` onto PATH (never clobbers a
  real file at the target), prints a PATH hint when needed, and `uninstall`
  leaves the symlink and logs in place; `reload` heals the symlink in place.
- **Faster `status` / `doctor`:** the helper-liveness probe is capped at 2s
  (vs. the daemon's full 10s power-helper timeout), so a dead or slow helper no
  longer blocks the status/doctor paint.
