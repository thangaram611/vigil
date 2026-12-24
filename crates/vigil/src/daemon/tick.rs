//! One deterministic tick parser/writer for daemon policy and all consumers.
//! Version 1 is read as legacy policy: its session counts and refresh identity
//! are unknown. Version 2 acknowledges refresh only after the power action.
use std::collections::BTreeMap;
use std::io;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::activity::AgentRow;
use crate::helper::HOLD_LEASE;
use crate::mode::Mode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickSnapshot {
    pub version: u32,
    pub pid: u32,
    pub daemon_start: Option<i64>,
    pub updated_at: i64,
    pub tick_secs: u32,
    pub evaluation_sequence: u64,
    /// Legacy policy demand. This is not a session count.
    pub refcount_active: u32,
    pub working: Option<u32>,
    pub waiting: Option<u32>,
    pub idle: Option<u32>,
    pub unknown: Option<u32>,
    pub detected_hosts: Option<u32>,
    pub wrappers: Option<u32>,
    pub uncertain: Option<u32>,
    pub vscode: Option<bool>,
    pub grace_remaining: u32,
    pub refresh_token: Option<String>,
    pub desired_hold: bool,
    /// POST-action engaged state.
    pub engaged: bool,
    pub thermal_cut: bool,
    pub battery_cut: bool,
    pub cooling: bool,
    pub mode: Mode,
    /// When `engaged` last changed. `None` until this daemon has seen a change.
    pub changed_at: Option<i64>,
    pub on_battery: Option<bool>,
    pub battery_pct: Option<u32>,
    /// The agents as the menu lists them: a tree, not the flat session count.
    pub sessions: Vec<AgentRow>,
}

impl Default for TickSnapshot {
    fn default() -> Self {
        Self {
            version: 2,
            pid: 0,
            daemon_start: None,
            updated_at: 0,
            tick_secs: 5,
            evaluation_sequence: 0,
            refcount_active: 0,
            working: Some(0),
            waiting: Some(0),
            idle: Some(0),
            unknown: Some(0),
            detected_hosts: Some(0),
            wrappers: Some(0),
            uncertain: Some(0),
            vscode: Some(false),
            grace_remaining: 0,
            refresh_token: None,
            desired_hold: false,
            engaged: false,
            thermal_cut: false,
            battery_cut: false,
            cooling: false,
            mode: Mode::Auto,
            changed_at: None,
            on_battery: None,
            battery_pct: None,
            sessions: Vec::new(),
        }
    }
}

impl TickSnapshot {
    pub fn supports_refresh(&self) -> bool {
        self.version == 2 && self.pid > 0 && self.daemon_start.is_some_and(|v| v > 0)
    }

    pub fn policy_reason(&self) -> &'static str {
        if self.mode == Mode::Off {
            "manual-off"
        } else if self.thermal_cut {
            "thermal-cut"
        } else if self.battery_cut {
            "battery-cut"
        } else if self.cooling {
            "thermal-cooldown"
        } else if self.mode == Mode::On {
            "manual-on"
        } else if self.version == 1 {
            "legacy-policy"
        } else if self.working.unwrap_or(0) > 0 {
            "working-sessions"
        } else if self.uncertain.unwrap_or(0) > 0 {
            "uncertain-activity"
        } else if self.wrappers.unwrap_or(0) > 0 {
            "wrappers"
        } else if self.vscode == Some(true) {
            "vscode-copilot-chat"
        } else if self.grace_remaining > 0 {
            "release-grace"
        } else {
            "no-demand"
        }
    }
}

const LEGACY_KEYS: [&str; 10] = [
    "pid",
    "updated_at",
    "tick_secs",
    "refcount_active",
    "desired_hold",
    "engaged",
    "thermal_cut",
    "battery_cut",
    "cooling",
    "mode",
];
const V2_KEYS: [&str; 23] = [
    "version",
    "pid",
    "daemon_start",
    "updated_at",
    "tick_secs",
    "evaluation_sequence",
    "refcount_active",
    "working",
    "waiting",
    "idle",
    "unknown",
    "detected_hosts",
    "wrappers",
    "uncertain",
    "vscode",
    "grace_remaining",
    "refresh_token",
    "desired_hold",
    "engaged",
    "thermal_cut",
    "battery_cut",
    "cooling",
    "mode",
];
/// What the menu shows beyond policy. Written together; a version 2 tick from
/// a daemon that predates them reads with all four unknown.
const DISPLAY_KEYS: [&str; 4] = ["changed_at", "on_battery", "battery_pct", "sessions"];

/// Render in a fixed key order. `unknown` is reserved for legacy/missing data.
pub fn render(t: &TickSnapshot) -> String {
    let policy = format!(
        "desired_hold={}\nengaged={}\nthermal_cut={}\nbattery_cut={}\ncooling={}\nmode={}\n",
        t.desired_hold as u8,
        t.engaged as u8,
        t.thermal_cut as u8,
        t.battery_cut as u8,
        t.cooling as u8,
        t.mode.as_str()
    );
    if t.version == 1 {
        return format!(
            "pid={}\nupdated_at={}\ntick_secs={}\nrefcount_active={}\n{policy}",
            t.pid, t.updated_at, t.tick_secs, t.refcount_active
        );
    }
    let value = |v: Option<u32>| {
        v.map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    };
    let known = |v: Option<i64>| {
        v.map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    };
    let display = format!(
        "changed_at={}\non_battery={}\nbattery_pct={}\nsessions={}\n",
        known(t.changed_at),
        known(t.on_battery.map(i64::from)),
        known(t.battery_pct.map(i64::from)),
        serde_json::to_string(&t.sessions).unwrap_or_else(|_| "[]".into()),
    );
    format!(
        "version=2\npid={}\ndaemon_start={}\nupdated_at={}\ntick_secs={}\nevaluation_sequence={}\nrefcount_active={}\nworking={}\nwaiting={}\nidle={}\nunknown={}\ndetected_hosts={}\nwrappers={}\nuncertain={}\nvscode={}\ngrace_remaining={}\nrefresh_token={}\n{policy}{display}",
        t.pid,
        t.daemon_start
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".into()),
        t.updated_at,
        t.tick_secs,
        t.evaluation_sequence,
        t.refcount_active,
        value(t.working),
        value(t.waiting),
        value(t.idle),
        value(t.unknown),
        value(t.detected_hosts),
        value(t.wrappers),
        value(t.uncertain),
        value(t.vscode.map(u32::from)),
        t.grace_remaining,
        t.refresh_token.as_deref().unwrap_or("-")
    )
}

/// Require a complete supported schema and reject duplicate keys. Atomic writes
/// mean partial files cannot be interpreted as evaluated policy.
pub fn parse(text: &str) -> Option<TickSnapshot> {
    let mut fields = BTreeMap::new();
    for line in text.lines() {
        let (key, value) = line.split_once('=')?;
        if fields.insert(key, value).is_some() {
            return None;
        }
    }
    let version = match fields.get("version") {
        None => 1,
        Some(&"2") => 2,
        _ => return None,
    };
    let keys: &[&str] = if version == 1 { &LEGACY_KEYS } else { &V2_KEYS };
    let display = version == 2 && fields.len() == keys.len() + DISPLAY_KEYS.len();
    if !(display || fields.len() == keys.len())
        || keys.iter().any(|key| !fields.contains_key(key))
        || (display && DISPLAY_KEYS.iter().any(|key| !fields.contains_key(key)))
    {
        return None;
    }
    let field = |key: &str| fields.get(key).copied();
    let flag = |key: &str| match field(key)? {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    };
    let mut t = TickSnapshot {
        version,
        pid: field("pid")?.parse().ok()?,
        updated_at: field("updated_at")?.parse().ok()?,
        tick_secs: field("tick_secs")?.parse().ok()?,
        refcount_active: field("refcount_active")?.parse().ok()?,
        desired_hold: flag("desired_hold")?,
        engaged: flag("engaged")?,
        thermal_cut: flag("thermal_cut")?,
        battery_cut: flag("battery_cut")?,
        cooling: flag("cooling")?,
        mode: Mode::parse(field("mode")?)?,
        working: None,
        waiting: None,
        idle: None,
        unknown: None,
        detected_hosts: None,
        wrappers: None,
        uncertain: None,
        vscode: None,
        ..Default::default()
    };
    if version == 2 {
        t.daemon_start = match field("daemon_start")? {
            "unknown" => None,
            s => Some(s.parse().ok()?),
        };
        t.evaluation_sequence = field("evaluation_sequence")?.parse().ok()?;
        let count = |key: &str| match field(key)? {
            "unknown" => Some(None),
            s => Some(Some(s.parse::<u32>().ok()?)),
        };
        t.working = count("working")?;
        t.waiting = count("waiting")?;
        t.idle = count("idle")?;
        t.unknown = count("unknown")?;
        t.detected_hosts = count("detected_hosts")?;
        t.wrappers = count("wrappers")?;
        t.uncertain = count("uncertain")?;
        t.vscode = match field("vscode")? {
            "unknown" => None,
            "0" => Some(false),
            "1" => Some(true),
            _ => return None,
        };
        t.grace_remaining = field("grace_remaining")?.parse().ok()?;
        t.refresh_token = match field("refresh_token")? {
            "-" => None,
            token if crate::daemon::refresh::valid_token(token) => Some(token.into()),
            _ => return None,
        };
    }
    if display {
        let known = |key: &str| match field(key)? {
            "unknown" => Some(None),
            s => Some(Some(s.parse::<i64>().ok()?)),
        };
        t.changed_at = known("changed_at")?;
        t.on_battery = match known("on_battery")? {
            None => None,
            Some(0) => Some(false),
            Some(1) => Some(true),
            Some(_) => return None,
        };
        t.battery_pct = match known("battery_pct")? {
            None => None,
            Some(pct) => Some(u32::try_from(pct).ok()?),
        };
        t.sessions = serde_json::from_str(field("sessions")?).ok()?;
    }
    Some(t)
}

pub fn read(tick_file: &Path) -> Option<TickSnapshot> {
    parse(&std::fs::read_to_string(tick_file).ok()?)
}

/// How old a tick may grow before its daemon is taken for stopped. The menu then
/// says that the Mac sleeps on its usual schedule, so the daemon's hold must be
/// over: it can renew until the end of its wait, a tick after this one, and the
/// hold lasts a [`HOLD_LEASE`] more. The 5 s are for the helper, which looks once
/// a second and can be late.
///
/// That also leaves room for a tick whose work runs long: a helper round trip has
/// its own 10 s timeout, and a daemon starved of the CPU took 27 s over one tick
/// (measured 2026-12-23, at background priority).
pub fn stale_after(tick_secs: i64) -> i64 {
    let hold_over = tick_secs.saturating_add(HOLD_LEASE.as_secs() as i64 + 5);
    (tick_secs.saturating_mul(2).saturating_add(5)).max(hold_over)
}

/// Whether the daemon behind `t` is taken for stopped: awake for longer than
/// [`stale_after`] with no tick. A tick from before the Mac last woke is aged
/// from the wake, because a sleeping daemon cannot write one: by the wall clock
/// alone every wake reads as a stopped daemon until the next tick.
pub fn stale(t: &TickSnapshot, now: i64, woke_at: i64) -> bool {
    now - t.updated_at.max(woke_at) > stale_after(t.tick_secs.into())
}

/// When the Mac last woke from sleep, in epoch seconds: 0 if it has not slept
/// since it started, or the kernel will not say.
pub fn last_wake() -> i64 {
    let mut woke = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of::<libc::timeval>();
    // SAFETY: the kernel writes at most `len` bytes, the size of `woke`.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.waketime".as_ptr(),
            (&raw mut woke).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if read == 0 { woke.tv_sec } else { 0 }
}

pub fn write_tick(tick_file: &Path, t: &TickSnapshot) -> io::Result<()> {
    let mut tmp = tick_file.as_os_str().to_os_string();
    tmp.push(format!(".{}", t.pid));
    let tmp = std::path::PathBuf::from(tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(render(t).as_bytes())?;
    std::fs::rename(&tmp, tick_file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{Helper, State};
    fn sample() -> TickSnapshot {
        TickSnapshot {
            pid: 4242,
            daemon_start: Some(1_699_999_999),
            updated_at: 1_700_000_000,
            evaluation_sequence: 7,
            refcount_active: 2,
            working: Some(2),
            desired_hold: true,
            engaged: true,
            ..Default::default()
        }
    }

    #[test]
    fn v2_bytes_exact_and_round_trip() {
        let want = "version=2\npid=4242\ndaemon_start=1699999999\nupdated_at=1700000000\ntick_secs=5\nevaluation_sequence=7\nrefcount_active=2\nworking=2\nwaiting=0\nidle=0\nunknown=0\ndetected_hosts=0\nwrappers=0\nuncertain=0\nvscode=0\ngrace_remaining=0\nrefresh_token=-\ndesired_hold=1\nengaged=1\nthermal_cut=0\nbattery_cut=0\ncooling=0\nmode=auto\nchanged_at=unknown\non_battery=unknown\nbattery_pct=unknown\nsessions=[]\n";
        assert_eq!(render(&sample()), want);
        assert_eq!(parse(want), Some(sample()));
    }

    #[test]
    fn display_keys_round_trip_and_a_tick_without_them_still_reads() {
        let t = TickSnapshot {
            changed_at: Some(1_699_990_000),
            on_battery: Some(true),
            battery_pct: Some(64),
            sessions: vec![AgentRow {
                provider: "claude".into(),
                // A value may hold the separators the line format uses.
                project: Some("a=b\nc".into()),
                state: State::Working,
                delegated_by: None,
                uncertain: false,
                helpers: vec![Helper {
                    provider: Some("codex".into()),
                    label: "atlas-api".into(),
                }],
            }],
            ..sample()
        };
        let body = render(&t);
        assert!(body.ends_with(
            "changed_at=1699990000\non_battery=1\nbattery_pct=64\nsessions=[{\"provider\":\"claude\",\"project\":\"a=b\\nc\",\"state\":\"working\",\"delegated_by\":null,\"uncertain\":false,\"helpers\":[{\"provider\":\"codex\",\"label\":\"atlas-api\"}]}]\n"
        ));
        assert_eq!(parse(&body), Some(t));
        let older = render(&sample());
        let older = older.split("changed_at=").next().unwrap();
        assert_eq!(parse(older), Some(sample()));
        // All four or none: a partial set is not a tick this code wrote.
        assert!(parse(&format!("{older}changed_at=unknown\n")).is_none());
        assert!(parse(&body.replace("on_battery=1", "on_battery=2")).is_none());
        assert!(parse(&body.replace("sessions=[", "sessions=[x")).is_none());
    }

    #[test]
    fn legacy_policy_reads_with_unknown_counts_and_no_refresh() {
        let body = "pid=4242\nupdated_at=1700000000\ntick_secs=5\nrefcount_active=2\ndesired_hold=1\nengaged=1\nthermal_cut=0\nbattery_cut=0\ncooling=0\nmode=auto\n";
        let t = parse(body).unwrap();
        assert_eq!(t.version, 1);
        assert_eq!(t.working, None);
        assert_eq!(t.unknown, None);
        assert!(!t.supports_refresh());
        assert_eq!(render(&t), body);
    }

    #[test]
    fn rejects_duplicates_partial_and_unsupported_versions() {
        let full = render(&sample());
        for bad in [
            full.replace("version=2", "version=3"),
            full.replace("mode=auto\n", ""),
            full.replace("engaged=1", "engaged=yes"),
            full.replace("pid=4242", "pid=abc"),
            format!("{full}engaged=0\n"),
            full.replace("refresh_token=-", "refresh_token=a=b"),
        ] {
            assert!(parse(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn refresh_token_and_same_second_evaluation_survive_round_trip() {
        let t = TickSnapshot {
            refresh_token: Some("abcd1234".into()),
            evaluation_sequence: 8,
            ..sample()
        };
        assert_eq!(parse(&render(&t)), Some(t));
    }

    #[test]
    fn stale_after_follows_the_tick_and_the_lease() {
        assert_eq!(stale_after(1), 56);
        assert_eq!(stale_after(5), 60);
        assert_eq!(stale_after(40), 95);
        assert_eq!(stale_after(60), 125);
    }

    /// Past `stale_after` the menu says the Mac sleeps on its usual schedule.
    /// With the daemon gone that is true once the helper has ended its hold.
    #[test]
    fn a_dead_daemons_hold_is_over_when_its_tick_is_stale() {
        // `vigil-root-helper --serve` looks once a second.
        const POLL: i64 = 1;
        let lease = i64::try_from(HOLD_LEASE.as_secs()).unwrap();
        for tick in [1, 5, 15, 27, 40, 60, 3600] {
            // The last thing a daemon can do is renew at the end of its wait. The
            // helper takes that a poll later, and sees the lease over a poll late.
            let renewed = tick + POLL;
            let over = renewed + lease + POLL;
            let stale = stale_after(tick);
            assert!(over <= stale, "tick {tick}s: over {over}s, stale {stale}s");
        }
    }

    #[test]
    fn a_tick_from_before_a_sleep_is_aged_from_the_wake() {
        let now = 1_700_007_200;
        let t = sample(); // written two hours before `now`
        assert!(stale(&t, now, 0), "no sleep since: two hours old");
        assert!(!stale(&t, now, now - 3), "woke 3 s ago: not yet late");
        assert!(!stale(&t, now, now - 60), "woke a minute ago: the limit");
        assert!(stale(&t, now, now - 61), "awake past the limit, no tick");
        // A wake before the tick changes nothing.
        let fresh = TickSnapshot {
            updated_at: now - 2,
            ..sample()
        };
        assert!(!stale(&fresh, now, now - 3600));
    }

    #[test]
    fn the_last_wake_is_not_in_the_future() {
        let now = chrono::Local::now().timestamp();
        assert!((0..=now).contains(&last_wake()));
    }

    #[test]
    fn writes_atomically_with_private_permissions_and_appended_pid_tmp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.tick");
        write_tick(&path, &sample()).unwrap();
        assert_eq!(read(&path), Some(sample()));
        assert!(!dir.path().join("daemon.tick.4242").exists());
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
