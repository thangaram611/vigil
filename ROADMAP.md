# Vigil Roadmap

**Vigil is a personal macOS tool**, shipped as a Homebrew formula in [`thangaram611/homebrew-tap`](https://github.com/thangaram611/homebrew-tap). It is not a product, and there is no cross-OS port. A release is a tag that the formula builds; `main` is the working state.

The scope was decided on 2026-09-20, with no releases and no Homebrew tap. That part was reversed on 2026-12-24: `brew install thangaram611/tap/vigil` followed by `vigil setup` replaces the install from a source checkout. The rest stands. The category is covered — [`adrafinil`](https://github.com/kageroumado/adrafinil) owns the macOS niche, and Claude Code, Codex, and Copilot CLI all inhibit idle sleep themselves. The evidence is in [`VIABILITY-REVIEW-2026-08-04.md`](./VIABILITY-REVIEW-2026-08-04.md). What Vigil still does that nothing else does for this machine: hookless Copilot CLI and VS Code Copilot Chat detection, restoring the prior `SleepDisabled` value, and the built-in lock guard.

## Shipped

| Phase | Scope |
| --- | --- |
| **1. CLI + wrapper** | Detect `claude`, `codex`, `copilot`. `vigil run <cmd>`. Resident daemon, root LaunchDaemon helper for `pmset`, LaunchAgent, refcount, thermal/battery guards, baseline restore. |
| **2. copilot-companion** | Audited, no code change: the `node` router is excluded by the `node_repl` guard; the bundled `copilot` worker is caught by basename plus `~/.copilot/session-state` activity. |
| **3. Desktop app detection** | Codex.app host, Claude.app Local Agent Mode, and the ChatGPT VS Code extension's bundled `codex` worker. |
| **3.1. VS Code + Copilot Chat** | Host-process anchor plus sha256 content-hash changes in `chatEditingSessions/*/state.json` (raw mtime is unusable — VS Code rewrites the file while idle). |
| **4. Lock guard** | `vigil lock`: CoreGraphics event tap freezes input until an ordered chord. The macOS Lock Screen passes through. |
| **5. Rust rewrite** | One `vigil` binary, a root `vigil-root-helper`, and `vigil-lock-helper`. All shell deleted. Unified `CheckEngine` behind `status` and `doctor`. |
| **6. Manual mode + menu bar** | `vigil mode auto\|on\|off` overrides agent detection; thermal and battery guards still win. A SwiftBar plugin shows state and switches mode from the menu bar. |
| **7. Clamshell test + closed-lid fixes** | Measured on the M5 Pro: `disablesleep` beats the lid sensor on battery. Found and fixed two closed-lid defects — sleep after a release, lock under a hold. [`docs/apple-silicon-lid-closed.md`](./docs/apple-silicon-lid-closed.md). |
| **8. Per-session activity** | Shared native session reducers and process ownership, explicit unknown/uncertain demand, 30-second release grace, acknowledged refresh, schema 2 status/tick, and read-only diagnostics. Coverage limits remain below. |
| **9. Companion jobs + plain menu** | A job delegated through agent-companion counts as work from its execution record, for every companion and an idle host. The menu says in plain words what is happening and why, lists agents by project, and streams: an eye that is open, and blinks, while the Mac stays awake. |
| **10. Homebrew formula** | `brew install thangaram611/tap/vigil`, then `vigil setup`. `setup` and `reload` install the binaries beside the `vigil` that ran them, from a keg or a checkout. `vigil upgrade` is `brew upgrade` and that `setup` in one command. The menu, `status` and `doctor` say when an upgrade is waiting for `vigil setup`, and when the command was removed before `vigil uninstall`. Homebrew refuses that removal while Vigil is set up, and `vigil uninstall` removes the package at its end. Apple Silicon, macOS 26 or later. |

## Dropped

- **Linux (5.8) and Windows (5.9).** The partial Linux power path was removed; the workspace refuses to compile off macOS. Scoop and winget packages are out with them.
- **Native menu-bar/tray app.** Replaced by the SwiftBar plugin.
- **The all-phases release gate.** Releases began on 2026-12-24 without it.
- **Pause on lid close (2026-11-19).** The commute failures were network loss under a hold, not sleep. Claude Code's `CLAUDE_CODE_RETRY_WATCHDOG` waits out the outage and Codex waits for the network by itself, so the hold now lets a closed Mac resume on any network. No pause feature or provider hooks; agent-companion's `docs/MVP_TRACKER.md` decision 11 has the evidence.

## Open

- **Activity coverage extensions.** Disk-only Codex approval waits, cold detached-process ownership, Claude Desktop and unmeasured remote/restart paths remain unknown rather than exact coverage. The implementation does not add private provider APIs, hooks or another daemon. Evidence and limits: [`future/phase-8-per-session-activity.md`](./future/phase-8-per-session-activity.md) and [`docs/fixtures/phase-8/README.md`](./docs/fixtures/phase-8/README.md).
- **New agent surfaces** — only when one is installed here and can be verified live. Sketch: [`future/phase-N-agent-surface-refresh.md`](./future/phase-N-agent-surface-refresh.md).
- **Stuck-hold follow-ups (2026-11-19).** `b0f85cd` stopped counting the agent-companion bridge, `codex-code-mode-host` and Claude's `ugrep` as work. Confirmed since: the log has `release — no demand` throughout 2026-11-20. Still open:
  - Any other long-lived MCP server child of a session would still count as work; only the bridge is excluded by name.
  - A hold of about 5½ minutes (idle window plus grace) with every provider idle follows many wakes, dark wakes at night included: five on 2026-11-20 between 01:12 and 07:37, on battery. Nothing in the provider homes was last written in those windows, so the cause is not known. The engage line now names it (`because=uncertain:claude`); read the next one before changing anything. One candidate is fixed, unproven as the cause: completing a resumed subagent marked its Claude session unreadable, and an unreadable idle session holds for the idle window after each transcript write.
  - There is no "retrying" state. A session waiting out an outage under the retry watchdog counts as working, holding the Mac for up to the retry window (about 6 h with `CLAUDE_CODE_MAX_RETRIES=600`), bounded by the battery and thermal guards. That is deliberate for now: work resumes on any network.
  - Proposal, not adopted: after the fix, log the detector against vendor sleep assertions for two weeks, and retire the detector if they agree.
- **Conflict detection** against other sleep holders. Sketch: [`future/phase-N-conflict-detection.md`](./future/phase-N-conflict-detection.md).

## Working policy

- **Cargo is the sole test suite.** `tests/` holds only fixtures and an experiment script.
- **Re-plan a sketch before implementing it.**
- **Rust over Swift**, latest crate versions, no pins.
