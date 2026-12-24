# Vigil — agent notes

Personal macOS tool, shipped as a Homebrew formula in `thangaram611/homebrew-tap`. Scope and what was dropped: [`ROADMAP.md`](./ROADMAP.md). Do not start cross-OS work: no Linux or Windows port, no Scoop or winget package.

## Verify

Cargo is the sole suite. It may not be on `PATH`: `export PATH="$HOME/.cargo/bin:$PATH"`.

```bash
cargo fmt --check
cargo build
cargo clippy --workspace --all-targets -- -D warnings
cargo test
cargo test --features helper-test-seam   # only when touching the root-helper boundary
```

The LaunchAgent runs the install snapshot in `~/Library/Application Support/vigil/bin/`, not the dev build. After a code change, `vigil reload` — then check `vigil doctor`. `reload` also restarts the menu-bar stream.

## Invariants

- **Chord rules live twice.** `validate_combo` (`crates/vigil/src/commands/lock.rs`) and `parse_chord` (`native/vigil-lock-helper/src/combo.rs`) are independent implementations. Change both in one commit or capture and unlock silently diverge.
- **The root helper is a privilege boundary.** It accepts only `engage`, `release`, `status`, and runs fixed argv: `pmset` to set and read `SleepDisabled`, plus `ioreg` and `pmset sleepnow` when a hold expires. Never build a privileged command from request content. A hold ends 50 s after the last `engage`; only the daemon's main loop renews it, never another thread, because a renewal says the guards are alive.
- **Thermal and battery guards outrank everything**, including `vigil mode on`.
- **The closed-lid follow-ups are load-bearing** (`power/lid.rs`): `sleepnow` after a release, startup recovery's included (the root helper runs it when a hold expires), `displaysleepnow` when the lid closes under a hold. macOS does neither by itself; the measurements are in [`docs/apple-silicon-lid-closed.md`](./docs/apple-silicon-lid-closed.md). A shutdown release is the exception: `reload` over SSH must not sleep the Mac. Do not remove them as "redundant".
- **`status` and `doctor` are read-only.** They never write, refresh, or GC state.
- **The menu-bar stream must not exit by itself.** SwiftBar starts a streamable plugin once and restarts it only on a refresh, so a stream that ends leaves the last menu frozen. Never change a plugin's type under the same file name: SwiftBar keeps the old schedule and starts a new never-ending stream on every run.
- **A companion job needs both halves.** A live execution record and a live runtime under a live bridge. A record alone can be left `running` by a crash, and a process alone is not a job.
- **A test that spawns a CPU-burning or long-lived child must make it end by itself**, and kill it when the test ends ([`docs/testing.md`](./docs/testing.md)).

## Workflow

Single-user repo: commit to `main`, no feature branches. Latest crate versions, no pins.
