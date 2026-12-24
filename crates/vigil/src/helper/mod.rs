//! Privileged power helper — Rust port of bash `bin/vigil-root-helper` (Phase 5.5).
//!
//! This module owns ALL helper logic; the `[[bin]] vigil-root-helper`'s `main()`
//! is a thin shell over [`parse_args`] / [`require_root`] / [`serve`] /
//! [`process_once_with_seams`]. Putting the logic here makes every decision
//! cfg(test)-unit-testable without root or real pmset.
//!
//! ## §3.3 hardening (the crux — see [`validate`])
//! - The request file and EVERY dir check on BOTH sides use
//!   `open(O_NOFOLLOW)` + `fstat`-on-fd, never `std::fs::metadata`/`is_file`
//!   (which follow symlinks and drop the fd/nlink guarantee).
//! - Claim-then-validate: a request is `renameat`-moved into the root-owned
//!   processing subdir of the validated state_dir BEFORE it is validated, then
//!   `O_NOFOLLOW`-opened from there.
//! - The response is written `O_WRONLY|O_CREAT|O_EXCL` to a temp, `fchmod 0644`,
//!   then `renameat` relative to the validated response-dir fd so an id-charset
//!   bug cannot escape the dir.
//! - Liveness: on ANY rejection the moved request file is removed AND (when the
//!   id is charset-valid) an error response is written atomically — a rejection
//!   never becomes a client timeout, and leaves nothing in the queue that the
//!   helper can move.
//!
//! ## Test seams are COMPILE-TIME only
//! The non-root bypass and the pmset/SleepDisabled/lid fakes are behind
//! `cfg(any(test, feature = "helper-test-seam"))`. The shipped binary (no
//! feature) refuses non-root EVEN with `VIGIL_ROOT_HELPER_TESTING=1` in its env
//! (the red-team test proves this). `--allowed-uid` / `--allowed-user` are baked
//! at install time from argv, NEVER derived from request content.

pub mod validate;

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat, renameat};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::power::lid::Lid;
use crate::power::pmset::{PmsetDisableSleep, SleepReader};
use validate::{
    Action, Reason, dir_stat_ok, file_stat_ok, id_from_base, open_nofollow_dir,
    open_nofollow_dir_at, request_is_single_action,
};

/// Fixed name of the processing subdir under the (validated) state dir.
const PROCESSING_DIR: &str = "processing";

/// Hard cap on how many bytes we read from a validated request file. A legitimate
/// request is a single newline-terminated action word (`engage`/`release`/
/// `status`) — at most 8 bytes + a newline. We read at most this many bytes so a
/// huge regular file planted by the served (non-root) uid cannot OOM the ROOT
/// helper on a single poll tick. Anything beyond the cap is content after the
/// first action line, which [`validate::request_is_single_action`] already
/// classifies as `extra_content` — so the cap changes NO accept/reject outcome,
/// it only makes the read total and cheap (bash reads at most two lines too).
const MAX_REQUEST_BYTES: usize = 64;

/// How long a hold outlives the last accepted `engage`. A constant on purpose:
/// argv, the environment and requests have no say in it.
pub const HOLD_LEASE: Duration = Duration::from_secs(50);

/// Helper configuration parsed from argv. `allowed_uid`/`allowed_user` are baked
/// at install time and NEVER influenced by request content.
#[derive(Debug, Clone)]
pub struct HelperConfig {
    pub request_dir: PathBuf,
    pub response_dir: PathBuf,
    pub state_dir: PathBuf,
    pub log_file: PathBuf,
    pub allowed_uid: u32,
    pub allowed_user: String,
    pub poll_secs: u64,
    /// `--serve` (false) vs `--once` (true).
    pub once: bool,
}

/// Argument-parse / validation errors. `Display` mirrors the bash `helper_die`
/// messages closely enough for diagnostics.
#[derive(Debug)]
pub enum ArgError {
    Missing(&'static str),
    InvalidUid(String),
    Unknown(String),
    Help,
    /// `--hold-lease-secs`: print [`HOLD_LEASE`] and exit.
    HoldLeaseSecs,
}

impl std::fmt::Display for ArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArgError::Missing(what) => write!(f, "missing {what}"),
            ArgError::InvalidUid(v) => write!(f, "missing/invalid --allowed-uid: {v}"),
            ArgError::Unknown(a) => write!(f, "unknown argument: {a}"),
            ArgError::Help => write!(f, "help requested"),
            ArgError::HoldLeaseSecs => write!(f, "hold lease requested"),
        }
    }
}

/// Parse argv (excluding argv[0]) into a [`HelperConfig`]. `--allowed-uid` must
/// match `^[0-9]+$` and parse to a `u32` (baked at install time).
pub fn parse_args<I, S>(args: I) -> Result<HelperConfig, ArgError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut request_dir: Option<String> = None;
    let mut response_dir: Option<String> = None;
    let mut state_dir: Option<String> = None;
    let mut log_file: Option<String> = None;
    let mut allowed_uid_raw: Option<String> = None;
    let mut allowed_user: Option<String> = None;
    let mut poll_secs: u64 = 1;
    let mut once = false;

    let mut it = args.into_iter().map(|s| s.into());
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--serve" => once = false,
            "--once" => once = true,
            "--request-dir" => request_dir = it.next(),
            "--response-dir" => response_dir = it.next(),
            "--state-dir" => state_dir = it.next(),
            "--log-file" => log_file = it.next(),
            "--allowed-uid" => allowed_uid_raw = it.next(),
            "--allowed-user" => allowed_user = it.next(),
            "--poll-secs" => {
                poll_secs = it.next().and_then(|v| v.parse().ok()).unwrap_or(1);
            }
            "--help" | "-h" => return Err(ArgError::Help),
            "--hold-lease-secs" => return Err(ArgError::HoldLeaseSecs),
            other => return Err(ArgError::Unknown(other.to_string())),
        }
    }

    let allowed_uid_raw = allowed_uid_raw.ok_or(ArgError::Missing("--allowed-uid"))?;
    // ^[0-9]+$ then parse to u32.
    if allowed_uid_raw.is_empty() || !allowed_uid_raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ArgError::InvalidUid(allowed_uid_raw));
    }
    let allowed_uid: u32 = allowed_uid_raw
        .parse()
        .map_err(|_| ArgError::InvalidUid(allowed_uid_raw.clone()))?;

    Ok(HelperConfig {
        request_dir: request_dir
            .ok_or(ArgError::Missing("--request-dir"))?
            .into(),
        response_dir: response_dir
            .ok_or(ArgError::Missing("--response-dir"))?
            .into(),
        state_dir: state_dir.ok_or(ArgError::Missing("--state-dir"))?.into(),
        log_file: log_file.ok_or(ArgError::Missing("--log-file"))?.into(),
        allowed_uid,
        allowed_user: allowed_user.ok_or(ArgError::Missing("--allowed-user"))?,
        poll_secs: poll_secs.max(1),
        once,
    })
}

/// Refuse to run as non-root. COMPILE-TIME bypass only: when built with
/// `cfg(test)` OR the `helper-test-seam` feature this returns Ok regardless
/// (so the lib unit tests + the subprocess adversarial test can run unprivileged
/// against tempdirs). The SHIPPED binary (no feature) has NO bypass — even
/// `VIGIL_ROOT_HELPER_TESTING=1` in the env cannot reach this branch, because
/// the env var is NEVER read here.
pub fn require_root() -> Result<(), String> {
    // COMPILE-TIME seam: under cfg(test) OR the feature, ALWAYS allow.
    #[cfg(any(test, feature = "helper-test-seam"))]
    let allowed = true;
    // SHIPPED binary: require euid 0. SAFETY: geteuid() is always safe.
    #[cfg(not(any(test, feature = "helper-test-seam")))]
    let allowed = unsafe { libc::geteuid() } == 0;

    if allowed {
        Ok(())
    } else {
        Err("must run as root".to_string())
    }
}

/// Best-effort timestamped log line to the helper log file. Re-guards the log
/// dir as a non-symlink (`O_NOFOLLOW` dir open) before writing; refuses a
/// symlinked log dir. Never fails the caller.
fn helper_log(cfg: &HelperConfig, level: &str, msg: &str) {
    let Some(parent) = cfg.log_file.parent() else {
        return;
    };
    // Re-guard the log dir: open it O_NOFOLLOW|O_DIRECTORY; a symlinked dir fails.
    let Some(parent_str) = parent.to_str() else {
        return;
    };
    let Ok(dir_fd) = open_nofollow_dir(parent_str) else {
        return;
    };
    let Some(name) = cfg.log_file.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    // openat the log file relative to the validated dir fd, append mode.
    let fd = openat(
        &dir_fd,
        name,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_APPEND | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    );
    if let Ok(fd) = fd {
        let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%z");
        let line = format!("{ts} {level} {msg}\n");
        let mut f = std::fs::File::from(fd);
        let _ = f.write_all(line.as_bytes());
    }
}

/// The uid the root-tree dirs (response/state/log/processing) must be owned by.
///
/// In the SHIPPED binary this is ALWAYS `0` (root) — the dirs are installed
/// root-owned by `vigil setup`. Under the COMPILE-TIME test seam (cfg(test) OR
/// `helper-test-seam`) the dirs are created by the unprivileged test user, so we
/// validate against the running euid instead. This mirrors the bash test, which
/// drives `helper_process_pending` directly and never runs the root-dir checks.
/// It is a COMPILE-TIME relaxation only — `VIGIL_ROOT_HELPER_TESTING=1` in the
/// env cannot reach it.
fn expected_root_uid() -> u32 {
    // COMPILE-TIME seam: under cfg(test) OR the feature the dirs are owned by the
    // unprivileged test user; otherwise the shipped binary requires root (uid 0).
    #[cfg(any(test, feature = "helper-test-seam"))]
    {
        // SAFETY: geteuid is always safe.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(any(test, feature = "helper-test-seam")))]
    {
        0
    }
}

/// Open + validate a ROOT-owned directory (uid==[`expected_root_uid`], S_ISDIR,
/// not group/other writable) via `O_NOFOLLOW|O_DIRECTORY` + fstat. Returns the
/// validated fd. The O_NOFOLLOW open is what rejects a symlinked dir, regardless
/// of the owner relaxation.
fn open_validated_root_dir(path: &Path) -> Result<OwnedFd, String> {
    let path_str = path.to_str().ok_or("non-utf8 path")?;
    let fd = open_nofollow_dir(path_str).map_err(|e| format!("open {path_str}: {e}"))?;
    let st = fstat(&fd).map_err(|e| format!("fstat {path_str}: {e}"))?;
    if !dir_stat_ok(&st, expected_root_uid()) {
        return Err(format!("dir not root-owned/secure: {path_str}"));
    }
    Ok(fd)
}

/// Validate the helper's config dirs at startup: response/state/log root dirs
/// must be root-owned, non-symlink, not group/other-writable. The processing
/// subdir of state_dir must exist (created here) and be root-owned + 0700.
///
/// Returns the validated state-dir fd (used to claim-rename requests into
/// processing) and the validated response-dir fd (used to write the response).
pub struct ValidatedDirs {
    pub state_fd: OwnedFd,
    pub response_fd: OwnedFd,
    /// fd of the processing subdir (root-owned, 0700).
    pub processing_fd: OwnedFd,
}

/// Ensure a directory exists and CONVERGES to `mode` (best-effort create + set).
/// Does NOT follow symlinks for the fd-validation that follows.
///
/// The per-dir mode MUST match what `vigil setup` installs (the §4.10 matrix), so
/// a self-heal on an existing dir can never tighten it BELOW setup's intent. In
/// particular the response dir is root-owned `0755` (root writes, the non-root
/// daemon must traverse+read it): tightening it to `0700` makes every helper
/// round-trip time out because the daemon can no longer read `resp.<id>`. Because
/// this runs each poll, it also self-REPAIRS a response dir an older buggy helper
/// left at `0700` back to `0755` on the next pass.
fn ensure_dir_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    if !path.exists() {
        std::fs::create_dir_all(path)?;
    }
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(mode);
        let _ = std::fs::set_permissions(path, perms);
    }
    Ok(())
}

/// Startup validation. Creates the response/state/log dirs + the processing
/// subdir if absent, then fd-validates each as root-owned + non-symlink +
/// not-group/other-writable.
pub fn validate_dirs(cfg: &HelperConfig) -> Result<ValidatedDirs, String> {
    // Create dirs if absent (matches bash `mkdir -p`) and CONVERGE each to the
    // mode `vigil setup` installs (§4.10 matrix). The fd-based validation below
    // is what actually enforces ownership/symlink/not-group-other-writable. The
    // response + log dirs are root-owned 0755 (the non-root daemon must traverse
    // them); the state + processing dirs are root-only 0700.
    let _ = ensure_dir_mode(&cfg.response_dir, 0o755);
    let _ = ensure_dir_mode(&cfg.state_dir, 0o700);
    if let Some(log_parent) = cfg.log_file.parent() {
        let _ = ensure_dir_mode(log_parent, 0o755);
    }
    let processing = cfg.state_dir.join(PROCESSING_DIR);
    let _ = ensure_dir_mode(&processing, 0o700);

    // Validate each root dir via fd.
    let response_fd = open_validated_root_dir(&cfg.response_dir)
        .map_err(|e| format!("invalid response directory: {e}"))?;
    let state_fd = open_validated_root_dir(&cfg.state_dir)
        .map_err(|e| format!("invalid state directory: {e}"))?;
    if let Some(log_parent) = cfg.log_file.parent() {
        open_validated_root_dir(log_parent).map_err(|e| format!("invalid log directory: {e}"))?;
    }
    // Processing dir: a root-owned 0700 subdir of the validated state dir. Open
    // it RELATIVE to the validated state fd (so it cannot be a redirect).
    let processing_fd = open_nofollow_dir_at(&state_fd, PROCESSING_DIR)
        .map_err(|e| format!("invalid processing directory: {e}"))?;
    let pst = fstat(&processing_fd).map_err(|e| format!("fstat processing: {e}"))?;
    if !dir_stat_ok(&pst, expected_root_uid()) {
        return Err("processing dir not root-owned/secure".to_string());
    }

    Ok(ValidatedDirs {
        state_fd,
        response_fd,
        processing_fd,
    })
}

/// Open + fd-validate the request DIR for the per-poll ownership re-check. The
/// request dir is owned by the ALLOWED_UID (the per-uid request dir), NOT root.
/// Returns the validated request-dir fd.
fn open_validated_request_dir(cfg: &HelperConfig) -> Result<OwnedFd, String> {
    let path = cfg.request_dir.to_str().ok_or("non-utf8 request dir")?;
    let fd = open_nofollow_dir(path).map_err(|e| format!("open request dir {path}: {e}"))?;
    let st = fstat(&fd).map_err(|e| format!("fstat request dir: {e}"))?;
    if !dir_stat_ok(&st, cfg.allowed_uid) {
        return Err(format!(
            "request dir not owned by allowed uid {}",
            cfg.allowed_uid
        ));
    }
    Ok(fd)
}

/// Read the live SleepDisabled via the seam.
fn read_sleepdisabled<S: SleepReader>(sleep: &S) -> u8 {
    sleep.read()
}

// ── baseline + engaged state files ────────────────────────────────────────────

fn baseline_file(cfg: &HelperConfig) -> PathBuf {
    cfg.state_dir.join("baseline")
}
fn engaged_file(cfg: &HelperConfig) -> PathBuf {
    cfg.state_dir.join("engaged")
}

fn is_engaged(cfg: &HelperConfig) -> bool {
    engaged_file(cfg).exists()
}

fn mark_engaged(cfg: &HelperConfig) -> std::io::Result<()> {
    let f = engaged_file(cfg);
    std::fs::write(&f, "1\n")?;
    set_mode_0600(&f);
    Ok(())
}

fn mark_released(cfg: &HelperConfig) {
    let _ = std::fs::remove_file(engaged_file(cfg));
}

fn set_mode_0600(path: &PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        let _ = std::fs::set_permissions(path, perms);
    }
}

/// Read the helper-side baseline file ("0"|"1"|none). For the response field.
fn current_baseline(cfg: &HelperConfig) -> String {
    let f = baseline_file(cfg);
    if let Ok(s) = std::fs::read_to_string(&f) {
        match s.trim() {
            "0" => return "0".to_string(),
            "1" => return "1".to_string(),
            _ => {}
        }
    }
    "none".to_string()
}

/// Capture the baseline for an engage IDEMPOTENTLY: if already engaged AND a
/// baseline file exists, keep it; else read SleepDisabled and write it (0600).
fn capture_baseline_for_engage<S: SleepReader>(cfg: &HelperConfig, sleep: &S) {
    let f = baseline_file(cfg);
    if is_engaged(cfg) && f.exists() {
        return;
    }
    let prior = read_sleepdisabled(sleep);
    let _ = std::fs::write(&f, format!("{prior}\n"));
    set_mode_0600(&f);
}

// ── action handlers ────────────────────────────────────────────────────────────

/// engage: capture-baseline-for-engage → mark engaged → pmset disablesleep 1.
/// The mark comes before the hold: a helper that died with the hold set and not
/// marked would leave one that neither a release nor the lease can end, and the
/// next engage would take its 1 for the baseline. On failure: Err (the caller
/// emits `pmset_engage_failed`), and a mark this call made is removed. `Ok(false)`
/// is a renewal that found the hold intact and did nothing.
fn action_engage<P: PmsetDisableSleep, S: SleepReader>(
    cfg: &HelperConfig,
    pmset: &P,
    sleep: &S,
) -> Result<bool, &'static str> {
    let was_engaged = is_engaged(cfg);
    if was_engaged && read_sleepdisabled(sleep) == 1 {
        return Ok(false);
    }
    capture_baseline_for_engage(cfg, sleep);
    if mark_engaged(cfg).is_err() || pmset.set(1).is_err() {
        if !was_engaged {
            mark_released(cfg);
        }
        return Err("pmset_engage_failed");
    }
    Ok(true)
}

/// release: if NOT engaged → no-op (do not clobber externally-set SleepDisabled).
/// If engaged → [`restore_baseline`].
fn action_release<P: PmsetDisableSleep>(cfg: &HelperConfig, pmset: &P) -> Result<(), &'static str> {
    if !is_engaged(cfg) {
        // idle release: no pmset transition, must NOT clobber SleepDisabled.
        return Ok(());
    }
    restore_baseline(cfg, pmset).map(|_| ())
}

/// End the hold: target = baseline (corrupt/missing => 0, FAIL-SAFE) → pmset
/// disablesleep <target> → mark released (KEEP baseline file). Returns the
/// target. On pmset failure: Err (`pmset_release_failed`), KEEP engaged for
/// retry.
fn restore_baseline<P: PmsetDisableSleep>(
    cfg: &HelperConfig,
    pmset: &P,
) -> Result<u8, &'static str> {
    let target: u8 = match current_baseline(cfg).as_str() {
        "0" => 0,
        "1" => 1,
        _ => 0, // FAIL-SAFE
    };
    pmset.set(target).map_err(|_| "pmset_release_failed")?;
    mark_released(cfg);
    Ok(target)
}

/// End a hold nobody has renewed for [`HOLD_LEASE`]: the daemon that wanted it
/// is gone or hung, and its thermal and battery guards with it.
///
/// `renewed_at` is `None` until this process has seen a hold, so one left by an
/// earlier process (a crash, a reboot) gets a full lease. The clock is
/// [`Instant`], which macOS stops while the Mac sleeps (`CLOCK_UPTIME_RAW`): a
/// sleep does not use up the lease of a daemon that slept too.
fn expire_hold<P: PmsetDisableSleep>(
    cfg: &HelperConfig,
    pmset: &P,
    lid: &dyn Lid,
    renewed_at: &mut Option<Instant>,
    now: Instant,
) {
    if !is_engaged(cfg) {
        return;
    }
    let renewed = *renewed_at.get_or_insert(now);
    if now.duration_since(renewed) < HOLD_LEASE {
        return;
    }
    // If pmset fails, the next try is a lease away, not on the next poll.
    *renewed_at = Some(now);
    let lease = HOLD_LEASE.as_secs();
    let target = match restore_baseline(cfg, pmset) {
        Ok(target) => target,
        Err(e) => {
            let msg = format!("hold expired, no engage for {lease}s: {e}, next try in {lease}s");
            return helper_log(cfg, "WARN", &msg);
        }
    };
    // Closing the lid under the hold did not sleep the Mac, and ending the hold
    // does not either (see `power::lid`).
    let sleep_now = target == 0 && lid.closed();
    let then = if sleep_now {
        ", lid closed: sleeping now"
    } else {
        ""
    };
    let msg = format!("hold expired, no engage for {lease}s: disablesleep {target}{then}");
    helper_log(cfg, "WARN", &msg);
    if sleep_now && !lid.sleep_now() {
        helper_log(cfg, "WARN", "pmset sleepnow failed");
    }
}

// ── response write (openat/renameat relative to validated response-dir fd) ─────

/// Write the response atomically into the validated response dir. Creates a temp
/// `O_WRONLY|O_CREAT|O_EXCL`, `fchmod 0644`, writes the five `key=value` lines,
/// then `renameat(response_fd, tmp, response_fd, resp.<id>)` so an id-charset bug
/// cannot escape the dir.
fn write_response(
    response_fd: &OwnedFd,
    cfg: &HelperConfig,
    current: &str,
    id: &str,
    status: &str,
    action: &str,
    message: &str,
) -> std::io::Result<()> {
    let baseline = current_baseline(cfg);
    let body = format!(
        "status={status}\naction={action}\nbaseline={baseline}\ncurrent={current}\nmessage={message}\n"
    );

    let tmp_name = format!(".resp.{id}.{}", std::process::id());
    let final_name = format!("resp.{id}");

    // O_WRONLY|O_CREAT|O_EXCL temp relative to the validated response fd.
    let tmp_fd = openat(
        response_fd,
        tmp_name.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o644),
    )
    .map_err(std::io::Error::other)?;

    // fchmod 0644 (umask may have masked the open mode).
    let _ = nix::sys::stat::fchmod(&tmp_fd, Mode::from_bits_truncate(0o644));

    {
        let mut f = std::fs::File::from(tmp_fd);
        f.write_all(body.as_bytes())?;
        f.flush()?;
    }

    // renameat(tmp -> resp.<id>) relative to the validated response fd.
    renameat(
        response_fd,
        tmp_name.as_str(),
        response_fd,
        final_name.as_str(),
    )
    .map_err(std::io::Error::other)?;
    Ok(())
}

// ── claim-then-validate request processing ─────────────────────────────────────

/// Read the body from an already-validated fd, BOUNDED to [`MAX_REQUEST_BYTES`]
/// (plus one sentinel byte to detect overflow). A request is a single short
/// action line; reading the whole file would let the served uid OOM the root
/// helper with a multi-GB regular file. We read at most `MAX_REQUEST_BYTES + 1`
/// bytes: the first line of any legitimate request fits in the cap, and anything
/// past it is content [`validate::request_is_single_action`] already rejects as
/// `extra_content` — so the bound is transparent to accept/reject outcomes.
fn read_all_from_fd(fd: &OwnedFd) -> std::io::Result<Vec<u8>> {
    // Dup the fd into a File without consuming the OwnedFd (we still hold it).
    // SAFETY: as_raw_fd is valid for the lifetime of `fd`; we read then drop the
    // borrowed File without closing the underlying fd (use into-from carefully).
    let raw = fd.as_raw_fd();
    // SAFETY: dup the fd so the File we build owns its own descriptor and
    // dropping it does not close `fd`.
    let dup = unsafe { libc::dup(raw) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `dup` is a fresh owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(dup) };
    let f = std::fs::File::from(owned);
    // Read at most MAX_REQUEST_BYTES + 1 (the +1 sentinel makes any over-cap file
    // present > MAX_REQUEST_BYTES bytes, which carries content past the first
    // action line into the parser => extra_content, matching bash).
    let mut buf = Vec::new();
    f.take(MAX_REQUEST_BYTES as u64 + 1).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Process ONE request file named `base` found in the request dir.
///
/// Claim-then-validate:
/// 1. id charset guard ([`id_from_base`]); bad => remove from request dir, no
///    response (no valid id to name one).
/// 2. `renameat` the file from the request dir into the root-owned processing
///    dir (claims it; an attacker can no longer swap it).
/// 3. `O_NOFOLLOW`-open the MOVED file, fstat the fd ([`file_stat_ok`]).
/// 4. read the whole body from the SAME fd; single-action-line parse.
/// 5. dispatch engage/release/status. An accepted engage renews the lease.
/// 6. write the response; ALWAYS remove the moved file.
///
/// On ANY rejection (steps 3–5) the moved file is removed AND an error response
/// is written (the id is charset-valid by step 1) — never a client timeout.
#[allow(clippy::too_many_arguments)]
fn process_request<P: PmsetDisableSleep, S: SleepReader>(
    cfg: &HelperConfig,
    dirs: &ValidatedDirs,
    request_dir_fd: &OwnedFd,
    pmset: &P,
    sleep: &S,
    renewed_at: &mut Option<Instant>,
    now: Instant,
    base: &str,
) {
    // Step 1: id charset guard. Bad filename => remove from the request dir and
    // bail (no valid id to name a response). A directory goes to the processing
    // dir, for the cleanup.
    let Some(id) = id_from_base(base) else {
        if !remove_entry(request_dir_fd, base.as_ref()) {
            move_up(dirs, cfg, request_dir_fd, base.as_ref());
        }
        helper_log(
            cfg,
            "WARN",
            &format!("reject request base={base} reason=bad_filename"),
        );
        return;
    };

    // Step 2: claim by renameat into the root-owned processing dir.
    let moved_name = format!("{base}.{}", std::process::id());
    if renameat(
        request_dir_fd,
        base,
        &dirs.processing_fd,
        moved_name.as_str(),
    )
    .is_err()
    {
        // Could not claim (already gone / race). Nothing to do.
        return;
    }

    // Helper closure to finalize a rejection: remove the moved file + write an
    // error response. A directory that is not empty is left to the cleanup.
    // `action_word` is the `action=` token written into the
    // response — mirrors bash `helper_reject_processed`: `unknown` for the
    // file-validation rejections (invalid_request_file/bad_filename), and the
    // attempted/valid action word for the content rejections. `current` stays
    // unread: that starts a process, 0.2 s on a busy Mac, for every rejection.
    let reject = |reason: Reason, action_word: &str| {
        remove_entry(&dirs.processing_fd, moved_name.as_ref());
        let _ = write_response(
            &dirs.response_fd,
            cfg,
            "unknown",
            &id,
            "error",
            action_word,
            reason.message(),
        );
        helper_log(
            cfg,
            "WARN",
            &format!(
                "reject request id={id} action={action_word} reason={}",
                reason.message()
            ),
        );
    };

    // Step 3: O_NOFOLLOW open the MOVED file + fstat the fd.
    let fd = match validate::open_nofollow_regular(&dirs.processing_fd, moved_name.as_str()) {
        Ok(fd) => fd,
        // open(2) fails on a symlink (ELOOP) — that IS the symlink rejection.
        Err(_) => return reject(Reason::InvalidRequestFile, "unknown"),
    };
    let st = match fstat(&fd) {
        Ok(st) => st,
        Err(_) => return reject(Reason::InvalidRequestFile, "unknown"),
    };
    if let Err(reason) = file_stat_ok(&st, cfg.allowed_uid) {
        return reject(reason, "unknown");
    }

    // Step 4: read the WHOLE body from the SAME fd; single-action-line parse.
    let body = match read_all_from_fd(&fd) {
        Ok(b) => b,
        Err(_) => return reject(Reason::InvalidRequestFile, "unknown"),
    };
    let action = match request_is_single_action(&body) {
        Ok(a) => a,
        // The rejection carries the attempted action word for the response
        // action= field (bash parity).
        Err(rej) => return reject(rej.reason, &rej.action_word),
    };

    // Step 5: dispatch. The action is now trusted (validated id + fd + content).
    let mut renewal_only = false;
    let (status, message): (&str, &str) = match action {
        Action::Engage => match action_engage(cfg, pmset, sleep) {
            Ok(changed) => {
                *renewed_at = Some(now);
                renewal_only = !changed;
                ("ok", "ok")
            }
            Err(m) => ("error", m),
        },
        Action::Release => match action_release(cfg, pmset) {
            Ok(()) => ("ok", "ok"),
            Err(m) => ("error", m),
        },
        Action::Status => ("ok", "ok"),
    };

    // Step 6: write the response, then ALWAYS remove the moved file.
    let _ = write_response(
        &dirs.response_fd,
        cfg,
        &read_sleepdisabled(sleep).to_string(),
        &id,
        status,
        action.as_str(),
        message,
    );
    let _ = unlinkat(
        &dirs.processing_fd,
        moved_name.as_str(),
        UnlinkatFlags::NoRemoveDir,
    );
    // One comes every 15 s for as long as the Mac is held.
    if renewal_only {
        return;
    }
    let action_str = action.as_str();
    helper_log(
        cfg,
        "INFO",
        &format!(
            "request id={id} uid={} user={} action={action_str} result={status} message={message}",
            cfg.allowed_uid, cfg.allowed_user
        ),
    );
}

/// List the `req.*` basenames currently in the request dir (a directory read).
/// Orphaned `.<x>` temp files and non-`req.` entries are ignored.
fn list_request_bases(cfg: &HelperConfig) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&cfg.request_dir) {
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with("req.")
            {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    out
}

/// Hard floor on how long a `resp.*` (or in-flight `.resp.*`) file lives in the
/// response dir before the helper reclaims it. The response dir is root-owned, so
/// the non-root daemon CANNOT unlink its own consumed responses (unlink needs
/// write on the dir, which only root holds) — the privileged helper is the ONLY
/// party that can reclaim them. Without this, every round-trip (consumed AND
/// abandoned-on-client-timeout) leaks a response file, growing the dir without
/// bound. The floor is comfortably larger than any plausible client operation
/// timeout (`power_helper_timeout_secs`, default 10s) so a response a client is
/// still polling for is NEVER swept out from under it.
const STALE_RESPONSE_SECS: u64 = 300;

/// Sweep `resp.*` / `.resp.*` files older than `max_age_secs` from the validated
/// response dir. Best-effort; never fails the caller. Enumerates by path (the dir
/// is root-owned + fd-validated, and a non-root party cannot plant symlinks in a
/// root-owned dir — same trust basis as [`cleanup_orphaned_processing`]) but
/// unlinks via `unlinkat` relative to the validated response fd so a swapped path
/// cannot redirect the removal. A file whose mtime is in the future (clock skew)
/// is conservatively KEPT.
fn cleanup_stale_responses(
    dirs: &ValidatedDirs,
    cfg: &HelperConfig,
    max_age_secs: u64,
    budget: &mut usize,
) {
    let now = std::time::SystemTime::now();
    let Ok(rd) = std::fs::read_dir(&cfg.response_dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // Only the helper's own response artifacts: finished `resp.<id>` and the
        // in-flight `.resp.<id>.<pid>` temps. Never touch anything else.
        if !name.starts_with("resp.") && !name.starts_with(".resp.") {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age.as_secs() >= max_age_secs);
        if stale {
            if *budget == 0 {
                return;
            }
            *budget -= 1;
            let _ = unlinkat(&dirs.response_fd, name.as_str(), UnlinkatFlags::NoRemoveDir);
        }
    }
}

/// Clean up what the processing dir still holds: files a crashed prior instance
/// left (KeepAlive restart), and directories, which take a pass per level.
fn cleanup_orphaned_processing(
    dirs: &ValidatedDirs,
    cfg: &HelperConfig,
    stuck: &mut HashSet<OsString>,
    budget: &mut usize,
) {
    // Read the processing dir via its path (the fd validated it is root-owned).
    // The whole list first: removing a directory can add to it.
    let entries = std::fs::read_dir(cfg.state_dir.join(PROCESSING_DIR));
    let entries = entries.into_iter().flatten().flatten();
    let names: Vec<_> = entries.map(|entry| entry.file_name()).collect();
    for name in names {
        if *budget == 0 {
            return;
        }
        if stuck.contains(&name) {
            continue;
        }
        let whole_budget = *budget == MAX_REMOVED_PER_PASS;
        let got_somewhere = remove_claimed(dirs, cfg, &name, budget);
        // A try the budget cut short proves nothing, unless it had all of it.
        if !got_somewhere && (whole_budget || *budget > 0) {
            stuck.insert(name);
        }
    }
}

/// How many entries one pass tries to remove, in all directories together. The
/// user decides how many there are, and the next request waits for the pass. Few
/// in tests, which have to make them first.
const MAX_REMOVED_PER_PASS: usize = if cfg!(test) { 20 } else { 1000 };

/// The name in the processing dir of a directory moved there to be removed.
fn set_aside(inode: u64) -> String {
    format!("dir.{inode}")
}

/// Whether the entry is the user's own: what is not, they could not move or empty.
fn is_the_users(cfg: &HelperConfig, st: &FileStat) -> bool {
    #[cfg(test)]
    if tests::SOMEONE_ELSES.get() == Some(st.st_ino) {
        return false;
    }
    st.st_uid == cfg.allowed_uid
}

/// Remove one entry of `dir`: a file, a link, an empty directory. No link is
/// followed. `rmdir` first, because plain `unlink` on a directory is something
/// BSD leaves open to root.
fn remove_entry(dir: &OwnedFd, name: &OsStr) -> bool {
    match unlinkat(dir, name, UnlinkatFlags::RemoveDir) {
        Err(Errno::ENOTDIR) => unlinkat(dir, name, UnlinkatFlags::NoRemoveDir).is_ok(),
        removed => removed.is_ok(),
    }
}

/// Remove the entry `name` of the processing dir, or as much of it as `budget`
/// allows. False if none of it would go.
///
/// A directory is still the user's: a process that has it open can fill it and
/// swap what is in it. So root never walks a path through it. It opens only the
/// directory itself, whose name in the processing dir is root's to change, and
/// takes one level out of it: what [`remove_entry`] can remove is gone, and a
/// directory that is not empty moves up into the processing dir, where the next
/// pass finds it.
fn remove_claimed(
    dirs: &ValidatedDirs,
    cfg: &HelperConfig,
    name: &OsStr,
    budget: &mut usize,
) -> bool {
    *budget -= 1;
    if remove_entry(&dirs.processing_fd, name) {
        return true;
    }
    let Ok(dir) = open_nofollow_dir_at(&dirs.processing_fd, name) else {
        return false;
    };
    // Only what the user could empty too: a directory of theirs, and not a volume
    // mounted on it.
    let (Ok(st), Ok(processing)) = (fstat(&dir), fstat(&dirs.processing_fd)) else {
        return false;
    };
    if !is_the_users(cfg, &st) || st.st_dev != processing.st_dev {
        return false;
    }
    let entries = std::fs::read_dir(cfg.state_dir.join(PROCESSING_DIR).join(name));
    let entries = entries.into_iter().flatten().flatten();
    let mut got_somewhere = false;
    for entry in entries.take(*budget) {
        *budget -= 1;
        let child = entry.file_name();
        got_somewhere |= remove_entry(&dir, &child) || move_up(dirs, cfg, &dir, &child);
    }
    remove_entry(&dirs.processing_fd, name) || got_somewhere
}

/// Move the entry `name` of `dir` into the processing dir, if it is the user's.
fn move_up(dirs: &ValidatedDirs, cfg: &HelperConfig, dir: &OwnedFd, name: &OsStr) -> bool {
    let Ok(st) = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) else {
        return false;
    };
    let new_name = set_aside(st.st_ino);
    is_the_users(cfg, &st) && renameat(dir, name, &dirs.processing_fd, new_name.as_str()).is_ok()
}

/// What a helper process carries from one pass to the next.
#[derive(Default)]
pub struct Carried {
    /// See [`expire_hold`].
    renewed_at: Option<Instant>,
    /// Why the request dir was rejected on the last pass. Logged when it changes:
    /// a pass comes every second.
    rejection: Option<String>,
    /// What in the processing dir could not be removed, not to be tried again: an
    /// immutable file, someone else's directory.
    stuck: HashSet<OsString>,
}

/// One poll pass: re-validate the request DIR ownership (fd-based), then process
/// every pending `req.*`. Returns the number of requests processed.
pub fn process_pending<P: PmsetDisableSleep, S: SleepReader>(
    cfg: &HelperConfig,
    dirs: &ValidatedDirs,
    pmset: &P,
    sleep: &S,
    carried: &mut Carried,
    now: Instant,
) -> usize {
    // Per-poll request-DIR ownership re-check (fd-based, uid==ALLOWED_UID).
    let request_dir_fd = match open_validated_request_dir(cfg) {
        Ok(fd) => fd,
        Err(e) => {
            if carried.rejection.as_ref() != Some(&e) {
                helper_log(cfg, "ERROR", &format!("request dir rejected: {e}"));
                carried.rejection = Some(e);
            }
            return 0;
        }
    };
    if carried.rejection.take().is_some() {
        helper_log(cfg, "INFO", "request dir accepted again");
    }

    let mut count = 0;
    for base in list_request_bases(cfg) {
        process_request(
            cfg,
            dirs,
            &request_dir_fd,
            pmset,
            sleep,
            &mut carried.renewed_at,
            now,
            &base,
        );
        count += 1;
    }
    count
}

/// The `--serve` loop: one pass, then `pause` for the poll interval, for as long
/// as `pause` says to go on. A pass that fails is tried again (bash's `|| true`).
pub fn serve<P: PmsetDisableSleep, S: SleepReader>(
    cfg: &HelperConfig,
    pmset: &P,
    sleep: &S,
    lid: &dyn Lid,
    now: impl Fn() -> Instant,
    mut pause: impl FnMut(Duration) -> bool,
) {
    let mut carried = Carried::default();
    loop {
        let _ = process_once_with_seams(cfg, pmset, sleep, lid, &mut carried, now());
        if !pause(Duration::from_secs(cfg.poll_secs)) {
            return;
        }
    }
}

/// Run one poll pass against the real seams (`MacPmset` / `MacSleepReader` /
/// `MacLid`), with startup dir validation + orphan cleanup. Used by `--once` and
/// by each pass of [`serve`].
pub fn process_once_with_seams<P: PmsetDisableSleep, S: SleepReader>(
    cfg: &HelperConfig,
    pmset: &P,
    sleep: &S,
    lid: &dyn Lid,
    carried: &mut Carried,
    now: Instant,
) -> Result<usize, String> {
    let dirs = validate_dirs(cfg);
    let processed = dirs.as_ref().map_or(0, |dirs| {
        process_pending(cfg, dirs, pmset, sleep, carried, now)
    });
    // After the queue, so a renewal waiting in it counts. Even when the dirs are
    // rejected: a helper that can no longer be asked to release must not hold on.
    expire_hold(cfg, pmset, lid, &mut carried.renewed_at, now);
    // Last, so neither waits for it.
    let dirs = dirs?;
    let mut budget = MAX_REMOVED_PER_PASS;
    cleanup_orphaned_processing(&dirs, cfg, &mut carried.stuck, &mut budget);
    cleanup_stale_responses(&dirs, cfg, STALE_RESPONSE_SECS, &mut budget);
    Ok(processed)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
