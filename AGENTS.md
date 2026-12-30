# Vigil — agent notes

Personal macOS tool, shipped as a Homebrew formula in `thangaram611/homebrew-tap`. Scope and what was dropped: [`ROADMAP.md`](./ROADMAP.md). Do not start cross-OS work: no Linux or Windows port, no Scoop or winget package.

## Verify

Cargo is the sole suite. It may not be on `PATH`: `export PATH="$HOME/.cargo/bin:$PATH"`.

```bash
cargo fmt --check
cargo build
cargo clippy --workspace --all-targets -- -D warnings
cargo test
cargo test --features helper-test-seam --test helper_adversarial   # only when touching the root-helper boundary
```

`target/` stays under 4 GB. Cargo never prunes it: each dependency bump, toolchain update and version change leaves a full set behind, and it once held 20 GB. Before a build, `du -sh target`; over 4 GB, `cargo clean` first. A fresh suite is about 1 GB and a cold run takes about a minute.

This Mac runs the Homebrew release: `vigil` on `PATH` is Homebrew's, and launchd runs the copy `vigil setup` made in `~/Library/Application Support/vigil/bin/`. To try a change on the running Mac, run the dev build by its path: `./target/release/vigil reload` (it builds first), then `./target/release/vigil doctor`. `reload` also restarts the menu-bar stream. It cannot install the root helper, and a dev build's is never the release's byte for byte: the menu says `Update` until the user has run `./target/release/vigil setup`, which asks for a password. `vigil setup` puts the release back.

## Invariants

- **Chord rules live twice.** `validate_combo` (`crates/vigil/src/commands/lock.rs`) and `parse_chord` (`native/vigil-lock-helper/src/combo.rs`) are independent implementations. Change both in one commit or capture and unlock silently diverge.
- **The root helper is a privilege boundary.** It accepts only `engage`, `release`, `status`, and runs fixed argv: `pmset` to set and read `SleepDisabled`, plus `ioreg` and `pmset sleepnow` when a hold expires. Never build a privileged command from request content. A hold ends 50 s after the last `engage`; only the daemon's main loop renews it, never another thread, because a renewal says the guards are alive.
- **Thermal and battery guards outrank everything**, including `vigil mode on`.
- **The closed-lid follow-ups are load-bearing** (`power/lid.rs`): `sleepnow` after a release, startup recovery's included (the root helper runs it when a hold expires), `displaysleepnow` when the lid closes under a hold. macOS does neither by itself; the measurements are in [`docs/apple-silicon-lid-closed.md`](./docs/apple-silicon-lid-closed.md). A shutdown release is the exception: `reload` over SSH must not sleep the Mac. Do not remove them as "redundant".
- **An install changes only in `setup` and `reload`.** (`upgrade` ends by becoming the new version's `setup`.) They copy the three binaries beside the `vigil` that ran them and record it; `origin.rs` asks whether that `vigil` is still where it was, and whether the root helper running is the one staged. It looks at the package by its path and never opens it: the menu runs under SwiftBar, and macOS asks the user before an app reads `~/Documents`. Homebrew only builds: its install, post-install and test steps are sandboxed away from `~/Library`, `/Library` and launchd, and a formula has no uninstall step. Never point launchd, the root helper's plist or the menu-bar shim at the keg: the prefix is user-writable, and `brew upgrade` would swap the daemon under an older root helper.
- **Homebrew refuses `brew uninstall vigil` while Vigil is set up.** A formula has no uninstall step, so `setup` installs the tap's second formula, `vigil-uninstall-first`, which depends on `vigil` and holds one README; Homebrew's rule about dependents does the rest. `uninstall` removes it last, then offers `brew uninstall vigil` (`commands/homebrew.rs`). Its formula has a fixed version and is not touched by a release. `brew` is run by its path in the keg's prefix, with `HOMEBREW_NO_AUTO_UPDATE`; `upgrade` is the one place that runs `brew update`. A marker that cannot be installed is a warning, never a failed setup.
- **The password comes first.** `setup` and `uninstall` run `sudo -v` before they stop, copy or remove anything, and `upgrade` before Homebrew builds; they exit unchanged when it refuses. Admin rights on this Mac are switched on and off: asked later, a refusal left the daemon stopped.
- **`status` and `doctor` are read-only.** They never write, refresh, or GC state.
- **The menu-bar stream must not exit by itself.** SwiftBar starts a streamable plugin once and restarts it only on a refresh, so a stream that ends leaves the last menu frozen. Never change a plugin's type under the same file name: SwiftBar keeps the old schedule and starts a new never-ending stream on every run.
- **A companion job needs both halves.** A live execution record and a live runtime under a live bridge. A record alone can be left `running` by a crash, and a process alone is not a job.
- **A test that spawns a CPU-burning or long-lived child must make it end by itself**, and kill it when the test ends ([`docs/testing.md`](./docs/testing.md)).

## Workflow

Single-user repo: commit to `main`, no feature branches. Latest crate versions, no pins.

## Release

A release is a tag `vX.Y.Z` on `main`, a GitHub release with its notes and no files, and `Formula/vigil.rb` in `thangaram611/homebrew-tap` pointing at the tag's tarball. Between releases `crates/vigil/Cargo.toml` carries the next version with `-dev`. Ask before each step that publishes: the push, the tag, the release, the tap.

1. `rustup update stable`: Homebrew builds the release with its own `rust`, which follows the latest stable, and the suite must run on that compiler. Drop `-dev` from the version, `cargo build` for `Cargo.lock`, and give the CHANGELOG a `## X.Y.Z — date` section. Run the suite. Commit.
2. `git push origin main`, `git tag vX.Y.Z`, `git push origin vX.Y.Z`, then `gh release create vX.Y.Z` with the CHANGELOG section as its notes.
3. In the tap's clone, `$(brew --repository thangaram611/tap)`, set `url` and `sha256` in `Formula/vigil.rb` (`curl -L <url> | shasum -a 256`). Homebrew reads that clone, so the formula is tested before anyone else can get it: with `HOMEBREW_NO_AUTO_UPDATE=1`, `brew upgrade vigil`, `brew test vigil` and `brew audit --strict vigil` must pass. Then commit `vigil X.Y.Z` and push the tap. Its remote is HTTPS with no stored login: `git -c credential.helper='!gh auth git-credential' push origin main`. The build takes Homebrew's `rust`, which brings `llvm`: about 2 GB, kept until the next `brew autoremove`, `brew uninstall` or `brew cleanup`: each removes dependencies that nothing installed needs.
4. The menu says `Update`. The user runs `vigil setup`, and `vigil doctor` must then say `state: current`.
5. Set the next version with `-dev`. Commit and push.
