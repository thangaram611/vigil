//! Caffeinate assertion seam — Phase 5.5.
//!
//! Vigil holds user-idle system sleep with `caffeinate -i` (NO display
//! assertion, so native lock + display sleep remain undisturbed). The liveness
//! check is BY IDENTITY (not a bare `kill -0`): a pid counts as our live
//! assertion ONLY if it is alive AND its `ps` command basename is `caffeinate`
//! AND it is NOT a display-holding caffeinate.
//!
//! The stale-display predicate is the PURE [`is_stale_display`] fn so it is
//! unit-testable without spawning. The trait impl reads the `ps` argv and
//! delegates to it.

/// PURE stale-display predicate over a caffeinate argv string.
///
/// Ports the bash regex `(^|[[:space:]])-[A-Za-z]*d[A-Za-z]*($|[[:space:]])`:
/// a `-`-prefixed flag cluster containing a LITERAL LOWERCASE `d` (the display
/// assertion) anywhere in its letters. So BOTH `-di` and `-dimsu` are stale
/// (they hold the display), while `-i` alone is NOT stale. Uppercase `-D` is NOT
/// stale (the bash regex `d` is lowercase only, and `caffeinate` has no `-D`
/// flag — faithful parity over a defensive super-set).
///
/// Older Vigil used `caffeinate -di`, which held a display assertion. Treat any
/// display-holding caffeinate as stale so the next reconcile replaces it with a
/// fresh `-i`.
pub fn is_stale_display(argv: &str) -> bool {
    // Scan whitespace-delimited tokens; a token of the form `-<letters>` whose
    // letters include `d` is a display-holding flag cluster.
    for token in argv.split_whitespace() {
        if let Some(flags) = token.strip_prefix('-') {
            // The bash regex requires the cluster to be `[A-Za-z]*d[A-Za-z]*`,
            // i.e. ALL letters and containing a LITERAL LOWERCASE `d`. A token
            // like `-d=foo` would not match the all-letters cluster; mirror that
            // by requiring the whole flags run to be ASCII-alphabetic.
            if !flags.is_empty()
                && flags.bytes().all(|b| b.is_ascii_alphabetic())
                && flags.bytes().any(|b| b == b'd')
            {
                return true;
            }
        }
    }
    false
}

/// Caffeinate assertion seam. The real impl spawns `caffeinate -i -t N` (idle
/// hold with a self-timeout backstop); a fake drives unit tests without spawning.
pub trait CaffeinateAssertion {
    /// Spawn a fresh idle assertion (`caffeinate -i -t N`) and return its pid.
    fn spawn(&self) -> std::io::Result<u32>;
    /// True iff `pid` is alive AND is a non-display-holding `caffeinate` (the
    /// alive-BY-IDENTITY check).
    fn is_alive_by_identity(&self, pid: u32) -> bool;
    /// True iff `pid` is alive AND its `ps` argv basename is `caffeinate`
    /// (REGARDLESS of the stale-display gate). Mirrors the bash
    /// `vigil_pmset_spawn_caffeinate` guard `[[ "$old_base" == "caffeinate" ]]`:
    /// the OLD pid may be a stale display-holding caffeinate (alive but NOT
    /// alive-by-identity) — bash still kills it — but a pid the OS has recycled
    /// onto an unrelated non-caffeinate process must NOT be killed. This is the
    /// predicate `spawn_caffeinate` uses to gate the replacement kill.
    fn is_caffeinate_basename(&self, pid: u32) -> bool;
    /// Send SIGTERM to `pid` (best-effort). Used to replace a stale assertion.
    fn kill(&self, pid: u32);
}

/// Self-timeout (`caffeinate -i -t N`) backstop, in seconds. Caps the lifetime
/// of an UNTRACKED orphaned assertion — one the daemon can no longer find or kill
/// (e.g. a daemon SIGKILL'd in the spawn→pidfile-write gap, or killed with no
/// restart) — so it cannot hold idle system sleep open indefinitely. 30 min is
/// far longer than any reconcile interval, so a normally-tracked assertion is
/// killed on release/shutdown long before it would self-exit; this value only
/// bounds an orphan. `is_stale_display("-i -t 1800")` is false, so the identity
/// reconcile still recognizes this as a live, non-display caffeinate.
const CAFFEINATE_SELF_TIMEOUT_SECS: u32 = 1800;

/// Real macOS caffeinate. Spawns `caffeinate -i -t N` (no display hold) via
/// `std::process::Command`.
pub struct MacCaffeinate;

impl MacCaffeinate {
    /// Read the `ps -p <pid> -o command=` argv for `pid`, trimmed. None if the
    /// pid is not found / ps failed.
    fn ps_command(pid: u32) -> Option<String> {
        let out = std::process::Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    /// Basename of the first whitespace-delimited token of an argv string.
    fn argv_basename(argv: &str) -> &str {
        let exe = argv.split_whitespace().next().unwrap_or("");
        exe.rsplit('/').next().unwrap_or(exe)
    }

    /// Apply the alive-by-identity rule to a known argv string. Pure given the
    /// argv (the IO is the `ps` read in [`Self::ps_command`]).
    fn identity_ok(argv: &str) -> bool {
        Self::argv_basename(argv) == "caffeinate" && !is_stale_display(argv)
    }
}

/// Start `command`, with a thread of its own to wait for it. Nothing else waits
/// for a `caffeinate`: the daemon starts one for every hold and another each
/// time one times out, and each stayed a zombie until the daemon ended. Three
/// stood under a daemon 96 minutes old (2026-12-24).
fn spawn_reaped(command: &mut std::process::Command) -> std::io::Result<u32> {
    let mut child = command.spawn()?;
    let pid = child.id();
    // If the thread cannot be started the child runs all the same, and is a
    // zombie when it ends, as before.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

impl CaffeinateAssertion for MacCaffeinate {
    fn spawn(&self) -> std::io::Result<u32> {
        let mut caffeinate = std::process::Command::new("/usr/bin/caffeinate");
        caffeinate
            .arg("-i")
            // Self-timeout backstop (see CAFFEINATE_SELF_TIMEOUT_SECS): bounds an
            // orphan's lifetime; a tracked assertion is killed on release long
            // before it self-exits, and the helper's pmset disablesleep covers
            // the brief per-tick reconcile gap on a hold longer than the timeout.
            .arg("-t")
            .arg(CAFFEINATE_SELF_TIMEOUT_SECS.to_string())
            // Detach stdio so an orphan never pins the daemon's log/stdout/stderr
            // fds. caffeinate produces no output we consume.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        spawn_reaped(&mut caffeinate)
    }

    fn is_alive_by_identity(&self, pid: u32) -> bool {
        // kill(pid, 0) liveness, then identity via ps argv.
        // SAFETY: kill with signal 0 only probes for existence; no memory ops.
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        if !alive {
            return false;
        }
        match Self::ps_command(pid) {
            Some(argv) => Self::identity_ok(&argv),
            None => false,
        }
    }

    fn is_caffeinate_basename(&self, pid: u32) -> bool {
        // kill(pid, 0) liveness, then basename via ps argv (NO stale-display
        // gate — bash kills a stale display-holding caffeinate too).
        // SAFETY: kill with signal 0 only probes for existence; no memory ops.
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        if !alive {
            return false;
        }
        match Self::ps_command(pid) {
            Some(argv) => Self::argv_basename(&argv) == "caffeinate",
            None => false,
        }
    }

    fn kill(&self, pid: u32) {
        // SAFETY: SIGTERM to a pid; no invariants. Best-effort.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_display_matches_bash_regex() {
        // -i alone is NOT stale (no `d`).
        assert!(!is_stale_display("caffeinate -i"));
        assert!(!is_stale_display("/usr/bin/caffeinate -i"));
        // -di IS stale.
        assert!(is_stale_display("caffeinate -di"));
        // -dimsu IS stale (the full old display+others cluster).
        assert!(is_stale_display("caffeinate -dimsu"));
        // leading/trailing spaces around the token.
        assert!(is_stale_display("  caffeinate   -dimsu  "));
        // -s alone is NOT stale.
        assert!(!is_stale_display("caffeinate -s"));
        // a cluster with d in the middle.
        assert!(is_stale_display("caffeinate -ides"));
        // no flags at all.
        assert!(!is_stale_display("caffeinate"));
        // uppercase -D is NOT a display hold: the bash regex `d` is lowercase
        // only, and caffeinate has no `-D` flag. Faithful parity with bash.
        assert!(!is_stale_display("caffeinate -D"));
    }

    #[test]
    fn argv_basename_extraction() {
        assert_eq!(
            MacCaffeinate::argv_basename("/usr/bin/caffeinate -i"),
            "caffeinate"
        );
        assert_eq!(MacCaffeinate::argv_basename("caffeinate -i"), "caffeinate");
        assert_eq!(MacCaffeinate::argv_basename("/bin/sleep 60"), "sleep");
    }

    /// A child that ended is gone from the process table once someone has
    /// waited for it. Until then it is a zombie, and `kill(pid, 0)` finds it.
    #[test]
    fn a_child_that_ends_does_not_stay_a_zombie() {
        let pid = spawn_reaped(&mut std::process::Command::new("/usr/bin/true")).unwrap();
        // SAFETY: kill with signal 0 only probes for existence; no memory ops.
        let gone = || unsafe { libc::kill(pid as libc::pid_t, 0) } == -1;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !gone() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(gone(), "pid {pid} is still in the process table");
    }

    #[test]
    fn identity_ok_requires_caffeinate_basename_and_not_stale() {
        assert!(MacCaffeinate::identity_ok("/usr/bin/caffeinate -i"));
        // right basename but display-holding => not ok (stale).
        assert!(!MacCaffeinate::identity_ok("caffeinate -di"));
        // wrong basename even with -i => not ok.
        assert!(!MacCaffeinate::identity_ok("/bin/sleep -i"));
    }

    #[test]
    fn self_timeout_argv_stays_identity_ok() {
        // The spawned `caffeinate -i -t N` must still be recognized as a live,
        // non-display caffeinate by the reconcile/kill identity check — otherwise
        // the daemon could not adopt or replace its own assertion.
        let argv = format!("/usr/bin/caffeinate -i -t {CAFFEINATE_SELF_TIMEOUT_SECS}");
        assert!(
            !is_stale_display(&argv),
            "self-timeout argv must NOT be stale"
        );
        assert!(MacCaffeinate::identity_ok(&argv), "must stay identity-ok");
        assert_eq!(MacCaffeinate::argv_basename(&argv), "caffeinate");
    }
}
