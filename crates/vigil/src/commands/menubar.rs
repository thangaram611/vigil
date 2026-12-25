//! `vigil menubar` — the SwiftBar menu, in plain words.
//!
//! One frame is the whole menu: the menu-bar title (an eye, open while Vigil
//! keeps the Mac awake), then what is happening and why, who is working, the
//! power source, the three modes and the actions. It reads only the daemon
//! tick, the mode file, when the Mac last woke, and whether the `vigil` this
//! copy was installed from is still the same one ([`vigil::origin`]): no
//! process scan, no `launchctl`, no helper round-trip.
//!
//! `--stream` runs as a SwiftBar streamable plugin: it prints a frame after a
//! `~~~` line whenever the menu changes, so the menu follows the daemon within
//! a second, and the eye blinks while it watches. SwiftBar starts a streamable
//! plugin once and restarts it only on a refresh (measured on 2.1.1), so the
//! loop never ends by itself while SwiftBar is its parent.
//!
//! Output follows the SwiftBar plugin format: the first line is the title,
//! `---` separates sections, and `key=value` pairs after ` | ` are line
//! parameters (`color` = `light,dark`, `bash`/`paramN`/`terminal`/`refresh` for
//! actions).
//!
//! Two ways to draw an SF Symbol, and they are not interchangeable. The title
//! uses `sfimage`, which the menu bar tints as its own. A menu line names the
//! symbol in its text (`:circle.fill:`) and tints it with `sfcolor`: SwiftBar
//! applies `sfcolor` to symbols in text only, and when it patches a changed
//! line in place an `sfimage` is lost (seen on 2.1.1, macOS 27).

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use chrono::TimeZone;
use vigil::activity::{AgentRow, State as Work};
use vigil::daemon::tick::{self, TickSnapshot};
use vigil::mode::{self, Mode};
use vigil::origin::{self, Origin};

use super::{load_config_or_exit, now_unix};

/// What the daemon is doing, as the menu bar shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    /// No fresh tick: the daemon is not running or not ticking.
    Down,
    Holding,
    /// Demand exists, but the thermal guard (cut or cooldown) released the hold.
    Thermal,
    /// Demand exists, but the battery floor released the hold.
    Battery,
    /// Demand exists and nothing blocks it; the daemon engages on its next tick.
    Engaging,
    Idle,
}

impl State {
    pub(super) fn of(tick: Option<&TickSnapshot>, now: i64, woke_at: i64) -> State {
        let Some(t) = tick else {
            return State::Down;
        };
        if tick::stale(t, now, woke_at) {
            State::Down
        } else if t.engaged {
            State::Holding
        } else if t
            .mode
            .demand(t.refcount_active.max(u32::from(t.grace_remaining > 0)))
            == 0
        {
            State::Idle
        } else if t.thermal_cut || t.cooling {
            State::Thermal
        } else if t.battery_cut {
            State::Battery
        } else {
            State::Engaging
        }
    }
}

const AMBER: &str = "#B25E00,#FFC766";
const GREEN: &str = "#1F8A3B,#32D74B";
const ORANGE: &str = "#C25A00,#FF9F0A";
const RED: &str = "#C4281C,#FF453A";
/// Body text that stays readable whether or not the line has an action.
const INK: &str = "#1D1D1F,#F5F5F7";
const QUIET: &str = "#6E6E73,#98989D";

/// The eye in the menu bar: open while Vigil keeps watch, a moon when the Mac
/// is free to sleep, and the reason itself when a guard has stepped in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Face {
    Open,
    /// The work is done and the hold is about to end.
    Drowsy,
    Opening,
    Moon,
    /// Keep-awake is turned off.
    Shut,
    Battery,
    Hot,
    Down,
}

impl Face {
    fn of(state: State, t: Option<&TickSnapshot>, requested: Mode) -> Face {
        match state {
            State::Down => Face::Down,
            State::Thermal => Face::Hot,
            State::Battery => Face::Battery,
            State::Engaging => Face::Opening,
            State::Idle if requested == Mode::Off => Face::Shut,
            State::Idle => Face::Moon,
            State::Holding if t.is_some_and(lingering) => Face::Drowsy,
            State::Holding => Face::Open,
        }
    }

    /// `blink` is the closed half of a blink; only an open eye blinks.
    fn symbol(self, blink: bool) -> &'static str {
        match self {
            Face::Open if blink => "eye.half.closed.fill",
            Face::Open => "eye.fill",
            Face::Drowsy => "eye.half.closed.fill",
            Face::Opening => "eye",
            Face::Moon => "moon.zzz",
            Face::Shut => "eye.slash",
            Face::Battery => "battery.25percent",
            Face::Hot => "thermometer.high",
            Face::Down => "exclamationmark.triangle.fill",
        }
    }

    /// The tint of the face beside the headline.
    fn color(self) -> &'static str {
        match self {
            Face::Open | Face::Drowsy | Face::Opening => AMBER,
            Face::Battery | Face::Hot => ORANGE,
            Face::Down => RED,
            Face::Moon | Face::Shut => QUIET,
        }
    }
}

/// Only the release grace still holds: the work itself has ended.
fn lingering(t: &TickSnapshot) -> bool {
    t.mode == Mode::Auto && t.grace_remaining > 0 && t.refcount_active == 0
}

fn working(t: &TickSnapshot) -> u32 {
    t.working.unwrap_or(0)
}

fn agents(n: u32, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("1 agent {singular}")
    } else {
        format!("{n} agents {plural}")
    }
}

/// `10:52 PM` today, `Fri 10:52 PM` on another day.
fn clock<Tz: TimeZone>(at: i64, now: i64, zone: &Tz) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let at = zone.timestamp_opt(at, 0).single()?;
    let today = zone.timestamp_opt(now, 0).single()?.date_naive();
    let format = if at.date_naive() == today {
        "%-I:%M %p"
    } else {
        "%a %-I:%M %p"
    };
    Some(at.format(format).to_string())
}

/// A provider token as a person writes the product's name.
fn name(provider: &str) -> String {
    match provider {
        "claude" => "Claude".into(),
        "codex" => "Codex".into(),
        "copilot" => "Copilot".into(),
        "opencode" => "OpenCode".into(),
        "antigravity" => "Antigravity".into(),
        other => {
            let mut letters = other.chars();
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect())
                .unwrap_or_default()
        }
    }
}

/// A value inside a SwiftBar line: ` | ` would start the parameters early.
fn plain(text: &str) -> String {
    text.replace('|', "/").replace(['\n', '\r'], " ")
}

/// How an agent's state is marked: a symbol and tint in the menu, a glyph in
/// `vigil status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Mark {
    Working,
    Maybe,
    Waiting,
    Idle,
}

impl Mark {
    fn symbol(self) -> (&'static str, &'static str) {
        match self {
            Mark::Working => ("circle.fill", GREEN),
            Mark::Maybe => ("circle.dotted", AMBER),
            Mark::Waiting => ("circle.lefthalf.filled", ORANGE),
            Mark::Idle => ("circle", QUIET),
        }
    }

    pub(super) fn glyph(self) -> char {
        match self {
            Mark::Working => '●',
            Mark::Maybe => '◌',
            Mark::Waiting => '◐',
            Mark::Idle => '○',
        }
    }
}

/// One agent and the helpers working for it, in words alone, so the menu and
/// `vigil status` say the same thing.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Agent {
    pub(super) mark: Mark,
    pub(super) text: String,
    pub(super) helpers: Vec<String>,
}

/// The agents to list, most active first. A process Vigil saw but neither
/// read nor holds for is not an agent to show.
pub(super) fn agent_list(rows: &[AgentRow], vscode: bool, wrappers: u32) -> Vec<Agent> {
    let mut list: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let (mark, doing) = match row.state {
                Work::Working => (Mark::Working, "working"),
                Work::Unknown if row.uncertain => (Mark::Maybe, "may be working"),
                Work::Unknown => return None,
                Work::Waiting => (Mark::Waiting, "waiting for you"),
                Work::Idle => (Mark::Idle, "idle"),
            };
            let mut who = name(&row.provider);
            if let Some(project) = row.project.as_deref().filter(|p| !p.is_empty()) {
                let _ = write!(who, " · {}", plain(project));
            }
            let whom = match (&row.delegated_by, row.state) {
                (Some(host), Work::Working) => format!(" for {}", name(host)),
                _ => String::new(),
            };
            let helpers = row.helpers.iter().map(|helper| {
                let label = plain(&helper.label);
                match &helper.provider {
                    Some(provider) if label.is_empty() => name(provider),
                    Some(provider) => format!("{} · {label}", name(provider)),
                    None => label,
                }
            });
            Some(Agent {
                mark,
                text: format!("{who} — {doing}{whom}"),
                helpers: helpers.collect(),
            })
        })
        .collect();
    let working = |text: String| Agent {
        mark: Mark::Working,
        text,
        helpers: Vec::new(),
    };
    if vscode {
        list.push(working("Copilot Chat · VS Code — working".into()));
    }
    if wrappers > 0 {
        list.push(working(format!(
            "{wrappers} started with 'vigil run' — working"
        )));
    }
    list.sort();
    list
}

/// Everything one frame is drawn from.
pub(super) struct View<'a, Tz: TimeZone> {
    pub(super) tick: Option<&'a TickSnapshot>,
    /// The mode file, so a click shows at once, before the daemon's next tick.
    pub(super) requested: Mode,
    pub(super) now: i64,
    /// When the Mac last woke: see [`tick::stale`].
    pub(super) woke_at: i64,
    pub(super) battery_floor: u32,
    /// This binary, for the actions.
    pub(super) exe: &'a str,
    pub(super) zone: &'a Tz,
}

/// The two or three lines at the top: what is happening, and why.
pub(super) fn headline<Tz: TimeZone>(v: &View<Tz>, state: State) -> (&'static str, Vec<String>)
where
    Tz::Offset: std::fmt::Display,
{
    let Some(t) = v.tick.filter(|_| state != State::Down) else {
        return (
            "Vigil is not running",
            vec!["Your Mac sleeps on its usual schedule".into()],
        );
    };
    let since = t
        .changed_at
        .and_then(|at| clock(at, v.now, v.zone))
        .map(|at| format!(" · since {at}"))
        .unwrap_or_default();
    let busy = working(t);
    // What asks for the hold, most certain first.
    let why = if t.mode == Mode::On {
        "You chose Always".to_string()
    } else if busy > 0 {
        agents(busy, "is working", "are working")
    } else if t.uncertain.unwrap_or(0) > 0 {
        "An agent may still be working".into()
    } else if t.wrappers.unwrap_or(0) > 0 {
        "A command started with 'vigil run' is going".into()
    } else if t.vscode == Some(true) {
        "Copilot Chat in VS Code is working".into()
    } else if t.grace_remaining > 0 {
        format!(
            "Work just finished · sleep is allowed in {}s",
            t.grace_remaining
        )
    } else {
        "No agents are working".into()
    };
    let pct = t
        .battery_pct
        .map(|pct| format!(" ({pct}%)"))
        .unwrap_or_default();
    match state {
        State::Down => unreachable!("handled above"),
        State::Holding => ("Staying awake", vec![format!("{why}{since}")]),
        State::Engaging => ("Staying awake in a moment", vec![why]),
        State::Thermal => (
            "Letting your Mac cool down",
            vec![
                format!("It is running hot{since}"),
                "Staying awake resumes once it has cooled".into(),
            ],
        ),
        State::Battery => (
            "Letting your Mac sleep",
            vec![
                format!("Battery is low{pct}{since}"),
                "Plug in to keep agents running".into(),
            ],
        ),
        State::Idle if t.mode == Mode::Off && busy > 0 => (
            "Not keeping your Mac awake",
            vec![
                "You chose Never".into(),
                format!(
                    "{} and will pause if it sleeps",
                    agents(busy, "is working", "are working")
                ),
            ],
        ),
        State::Idle if t.mode == Mode::Off => {
            ("Not keeping your Mac awake", vec!["You chose Never".into()])
        }
        State::Idle => ("Free to sleep", vec![format!("{why}{since}")]),
    }
}

/// The power source and where the battery guard steps in: symbol, its tint,
/// and the words.
pub(super) fn power(
    t: &TickSnapshot,
    state: State,
    floor: u32,
) -> Option<(&'static str, &'static str, String)> {
    let pct = t.battery_pct;
    let level = pct.map(|pct| format!(" · {pct}%")).unwrap_or_default();
    if !t.on_battery? {
        return Some(("powerplug.fill", QUIET, format!("Plugged in{level}")));
    }
    let symbol = match pct {
        Some(88..) => "battery.100percent",
        Some(63..) => "battery.75percent",
        Some(38..) => "battery.50percent",
        Some(13..) => "battery.25percent",
        _ => "battery.0percent",
    };
    Some(if state == State::Battery {
        (
            symbol,
            ORANGE,
            format!("On battery{level} · below the {floor}% limit"),
        )
    } else {
        (
            symbol,
            QUIET,
            format!("On battery{level} · sleep is allowed below {floor}%"),
        )
    })
}

/// What the installed copy needs from its user: the word for the menu bar, the
/// symbol and its tint, the one thing to do about it with the `vigil` that
/// does it and its argument, and why.
struct Notice<'a> {
    word: &'static str,
    symbol: &'static str,
    tint: &'static str,
    action: (&'static str, &'a str, &'static str),
    why: &'static str,
}

/// The notice for `origin`, if it calls for one. An upgrade is finished by the
/// new `vigil`; one that is gone leaves only the installed copy (`exe`) to
/// remove what it installed.
fn notice<'a>(origin: &'a Origin, exe: &'a str) -> Option<Notice<'a>> {
    match origin {
        Origin::Changed(vigil) => Some(Notice {
            word: "Update",
            symbol: "arrow.down.circle.fill",
            tint: INK,
            action: ("Finish the update…", vigil.to_str()?, "setup"),
            why: "An update is ready · this Mac still runs the copy installed before",
        }),
        Origin::Gone(_) => Some(Notice {
            word: "Removed",
            symbol: "exclamationmark.triangle.fill",
            tint: ORANGE,
            action: ("Uninstall…", exe, "uninstall"),
            why: "The vigil command was removed · what it installed is still running",
        }),
        Origin::Current(_) | Origin::Unknown => None,
    }
}

/// Render one frame. `blink` draws the closed half of a blink in the title.
fn render<Tz: TimeZone>(v: &View<Tz>, origin: &Origin, blink: bool) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let state = State::of(v.tick, v.now, v.woke_at);
    let face = Face::of(state, v.tick, v.requested);
    let live = v.tick.filter(|_| state != State::Down);
    let exe = v.exe;
    let mut o = String::new();

    // Title: the eye, the number of agents it watches, the word for a manual
    // mode so a forgotten override stays visible, and the word for a notice.
    let mut word = match (v.requested, live.map(working)) {
        (Mode::On, _) => "Always".to_string(),
        (Mode::Off, _) => "Never".to_string(),
        (Mode::Auto, Some(n)) if state == State::Holding && n > 0 => n.to_string(),
        (Mode::Auto, _) => String::new(),
    };
    let notice = notice(origin, exe);
    if let Some(notice) = &notice {
        if !word.is_empty() {
            word.push_str(" · ");
        }
        word.push_str(notice.word);
    }
    let _ = writeln!(o, "{word} | sfimage={}", face.symbol(blink));
    o.push_str("---\n");

    let (title, details) = headline(v, state);
    let _ = writeln!(
        o,
        ":{}: {title} | sfcolor={} color={INK}",
        face.symbol(false),
        face.color()
    );
    for detail in details {
        let _ = writeln!(o, "{detail} | size=12 color={QUIET}");
    }
    if state == State::Down {
        let _ = writeln!(
            o,
            "Find out why… | bash=\"{exe}\" param0=doctor terminal=true"
        );
    }
    if let Some(notice) = &notice {
        // The row with the symbol is the action. SwiftBar lights up every row
        // that has a colour, so a headline above the action looked like a
        // second button, and did nothing.
        let (label, vigil, argument) = notice.action;
        o.push_str("---\n");
        let _ = writeln!(
            o,
            ":{}: {label} | sfcolor={} color={INK} bash=\"{vigil}\" param0={argument} terminal=true",
            notice.symbol, notice.tint
        );
        let _ = writeln!(o, "{} | size=12 color={QUIET}", notice.why);
    }

    if let Some(t) = live {
        let list = agent_list(&t.sessions, t.vscode == Some(true), t.wrappers.unwrap_or(0));
        if !list.is_empty() {
            o.push_str("---\n");
            const AGENTS: usize = 10;
            const HELPERS: usize = 8;
            for agent in list.iter().take(AGENTS) {
                // The agent's own mark is drawn a little small, so the list
                // reads as agents with their helpers hung beneath.
                let (symbol, color) = agent.mark.symbol();
                let _ = writeln!(
                    o,
                    ":{symbol}: {} | sfcolor={color} sfsize=10 color={INK}",
                    agent.text
                );
                let more = agent.helpers.len().saturating_sub(HELPERS);
                let mut branches: Vec<_> = agent.helpers.iter().take(HELPERS).cloned().collect();
                if more > 0 {
                    branches.push(format!("and {more} more"));
                }
                for (at, branch) in branches.iter().enumerate() {
                    let joint = if at + 1 == branches.len() {
                        '└'
                    } else {
                        '├'
                    };
                    // SwiftBar trims a line unless told not to.
                    let _ = writeln!(o, "     {joint} {branch} | trim=false color={INK}");
                }
            }
            if list.len() > AGENTS {
                let _ = writeln!(
                    o,
                    "and {} more | size=12 color={QUIET}",
                    list.len() - AGENTS
                );
            }
        }
        if let Some((symbol, tint, text)) = power(t, state, v.battery_floor) {
            o.push_str("---\n");
            let _ = writeln!(o, ":{symbol}: {text} | sfcolor={tint} color={QUIET}");
        }
    }

    o.push_str("---\n");
    let _ = writeln!(o, "Keep this Mac awake | size=12 color={QUIET}");
    for (label, m) in [
        ("While agents are working", Mode::Auto),
        ("Always", Mode::On),
        ("Never", Mode::Off),
    ] {
        // The mark follows the words. A native check (`checked=true`) makes
        // macOS reserve a column down the left of the whole menu for it.
        let chosen = if m == v.requested {
            format!(" :checkmark: | sfcolor={INK}")
        } else {
            " |".to_string()
        };
        let _ = writeln!(
            o,
            "{label}{chosen} bash=\"{exe}\" param0=mode param1={} terminal=false refresh=true",
            m.as_str(),
        );
    }
    o.push_str("---\n");
    let _ = writeln!(
        o,
        "Check again | bash=\"{exe}\" param0=refresh terminal=false refresh=true"
    );
    let _ = writeln!(o, "Details… | bash=\"{exe}\" param0=status terminal=true");
    let _ = writeln!(
        o,
        "History… | bash=\"{exe}\" param0=log param1=-f terminal=true"
    );
    o.push_str("---\n");
    // `stop` quits SwiftBar too, so there is no menu left to refresh.
    let _ = writeln!(
        o,
        "Quit Vigil | bash=\"{exe}\" param0=stop param1=--yes terminal=false"
    );
    o
}

/// How often the open eye blinks, and for how long it stays shut.
const BLINK_EVERY: Duration = Duration::from_secs(7);
const BLINK: Duration = Duration::from_millis(160);

/// Print `frame` as the next streamed update. A closed pipe means SwiftBar has
/// gone, and with it the menu.
fn emit(frame: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    if out
        .write_all(b"~~~\n")
        .and_then(|()| out.write_all(frame.as_bytes()))
        .and_then(|()| out.flush())
        .is_err()
    {
        std::process::exit(0);
    }
}

pub fn run(stream: bool) -> ! {
    let cfg = load_config_or_exit();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "vigil".to_string());
    let frame = |origin: &Origin, blink: bool| {
        let tick = tick::read(std::path::Path::new(&cfg.daemon_tick_file));
        let requested = mode::read(std::path::Path::new(&cfg.mode_file));
        let now = now_unix();
        let view = View {
            tick: tick.as_ref(),
            requested,
            now,
            woke_at: tick::last_wake(),
            battery_floor: cfg.battery_floor_pct,
            exe: &exe,
            zone: &chrono::Local,
        };
        let state = State::of(view.tick, now, view.woke_at);
        let open = Face::of(state, view.tick, requested) == Face::Open;
        (render(&view, origin, blink), open)
    };
    if !stream {
        // Plain print: SwiftBar parses this, so no ANSI.
        print!("{}", frame(&origin::of(&cfg), false).0);
        std::process::exit(0);
    }
    let mut shown = String::new();
    let mut blink_at = Instant::now() + BLINK_EVERY;
    let mut installed = origin::Watch::default();
    loop {
        let origin = installed.origin(&cfg);
        let (menu, open) = frame(&origin, false);
        if menu != shown {
            emit(&menu);
            shown = menu;
        } else if open && Instant::now() >= blink_at {
            emit(&frame(&origin, true).0);
            std::thread::sleep(BLINK);
            emit(&shown);
            blink_at = Instant::now() + BLINK_EVERY;
        }
        // SwiftBar is the parent. Orphaned, there is no menu left to draw.
        if unsafe { libc::getppid() } == 1 {
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn tick() -> TickSnapshot {
        TickSnapshot {
            pid: 4242,
            updated_at: NOW - 3,
            tick_secs: 5,
            refcount_active: 2,
            desired_hold: true,
            engaged: true,
            thermal_cut: false,
            battery_cut: false,
            cooling: false,
            mode: Mode::Auto,
            working: Some(2),
            ..Default::default()
        }
    }
    fn session(provider: &str, project: Option<&str>, state: Work) -> AgentRow {
        AgentRow {
            provider: provider.into(),
            project: project.map(str::to_owned),
            state,
            delegated_by: None,
            uncertain: false,
            helpers: Vec::new(),
        }
    }
    fn helper(provider: Option<&str>, label: &str) -> vigil::activity::Helper {
        vigil::activity::Helper {
            provider: provider.map(str::to_owned),
            label: label.into(),
        }
    }
    fn menu_at(tick: Option<&TickSnapshot>, requested: Mode, blink: bool) -> String {
        menu_from(tick, requested, &Origin::Unknown, blink)
    }
    fn menu_from(
        tick: Option<&TickSnapshot>,
        requested: Mode,
        origin: &Origin,
        blink: bool,
    ) -> String {
        let view = View {
            tick,
            requested,
            now: NOW,
            woke_at: 0,
            battery_floor: 20,
            exe: "/a b/vigil",
            zone: &chrono::Utc,
        };
        render(&view, origin, blink)
    }
    fn menu(tick: Option<&TickSnapshot>, requested: Mode) -> String {
        menu_at(tick, requested, false)
    }
    /// The lines above the first separator after the title: headline and why.
    fn top(menu: &str) -> Vec<&str> {
        menu.split("---\n")
            .nth(1)
            .unwrap()
            .lines()
            .map(|line| line.split(" | ").next().unwrap())
            // Without the symbol a line leads with.
            .map(|text| match text.split_once(": ") {
                Some((symbol, rest)) if symbol.starts_with(':') => rest,
                _ => text,
            })
            .collect()
    }
    fn title(menu: &str) -> &str {
        menu.lines().next().unwrap()
    }

    #[test]
    fn state_table() {
        let idle = TickSnapshot {
            refcount_active: 0,
            working: Some(0),
            desired_hold: false,
            engaged: false,
            ..tick()
        };
        let released = TickSnapshot {
            engaged: false,
            ..tick()
        };
        let cases: &[(&str, Option<TickSnapshot>, State)] = &[
            ("no tick file", None, State::Down),
            (
                "stale tick",
                Some(TickSnapshot {
                    updated_at: NOW - 61,
                    ..tick()
                }),
                State::Down,
            ),
            (
                "a tick late on a busy Mac",
                Some(TickSnapshot {
                    updated_at: NOW - 27,
                    ..tick()
                }),
                State::Holding,
            ),
            ("engaged", Some(tick()), State::Holding),
            ("no agents", Some(idle.clone()), State::Idle),
            (
                "mode off hides active agents",
                Some(TickSnapshot {
                    mode: Mode::Off,
                    ..released.clone()
                }),
                State::Idle,
            ),
            (
                "mode on with no agents, not yet engaged",
                Some(TickSnapshot {
                    mode: Mode::On,
                    ..idle.clone()
                }),
                State::Engaging,
            ),
            (
                "thermal cut",
                Some(TickSnapshot {
                    thermal_cut: true,
                    ..released.clone()
                }),
                State::Thermal,
            ),
            (
                "cooldown",
                Some(TickSnapshot {
                    cooling: true,
                    ..released.clone()
                }),
                State::Thermal,
            ),
            (
                "battery cut",
                Some(TickSnapshot {
                    battery_cut: true,
                    ..released.clone()
                }),
                State::Battery,
            ),
            (
                "thermal outranks battery",
                Some(TickSnapshot {
                    thermal_cut: true,
                    battery_cut: true,
                    ..released.clone()
                }),
                State::Thermal,
            ),
            ("demand, nothing blocking", Some(released), State::Engaging),
        ];
        for (label, t, want) in cases {
            assert_eq!(State::of(t.as_ref(), NOW, 0), *want, "{label}");
        }
        // Asleep, the daemon could not tick: its last word stands on waking.
        let slept = TickSnapshot {
            updated_at: NOW - 7200,
            ..tick()
        };
        assert_eq!(State::of(Some(&slept), NOW, NOW - 3), State::Holding);
        assert_eq!(State::of(Some(&slept), NOW, NOW - 61), State::Down);
    }

    #[test]
    fn menu_bytes_exact_staying_awake_for_agents() {
        let t = TickSnapshot {
            working: Some(3),
            refcount_active: 3,
            changed_at: Some(NOW - 3600),
            on_battery: Some(true),
            battery_pct: Some(64),
            sessions: vec![
                session("claude", Some("atlas"), Work::Idle),
                session("copilot", None, Work::Waiting),
                // A job whose delegating session is not in the list.
                AgentRow {
                    delegated_by: Some("claude".into()),
                    ..session("codex", Some("elsewhere"), Work::Working)
                },
                AgentRow {
                    helpers: vec![
                        helper(Some("codex"), "atlas-api"),
                        helper(Some("opencode"), ""),
                        helper(None, "Explore · Find the | callers"),
                    ],
                    ..session("claude", Some("vigil"), Work::Working)
                },
                // Seen, unreadable and not held for: not an agent to show.
                session("claude", None, Work::Unknown),
                AgentRow {
                    uncertain: true,
                    ..session("opencode", Some("a | b"), Work::Unknown)
                },
            ],
            ..tick()
        };
        let want = "3 | sfimage=eye.fill\n\
            ---\n\
            :eye.fill: Staying awake | sfcolor=#B25E00,#FFC766 color=#1D1D1F,#F5F5F7\n\
            3 agents are working · since 9:13 PM | size=12 color=#6E6E73,#98989D\n\
            ---\n\
            :circle.fill: Claude · vigil — working | sfcolor=#1F8A3B,#32D74B sfsize=10 color=#1D1D1F,#F5F5F7\n\
            \x20    ├ Codex · atlas-api | trim=false color=#1D1D1F,#F5F5F7\n\
            \x20    ├ OpenCode | trim=false color=#1D1D1F,#F5F5F7\n\
            \x20    └ Explore · Find the / callers | trim=false color=#1D1D1F,#F5F5F7\n\
            :circle.fill: Codex · elsewhere — working for Claude | sfcolor=#1F8A3B,#32D74B sfsize=10 color=#1D1D1F,#F5F5F7\n\
            :circle.dotted: OpenCode · a / b — may be working | sfcolor=#B25E00,#FFC766 sfsize=10 color=#1D1D1F,#F5F5F7\n\
            :circle.lefthalf.filled: Copilot — waiting for you | sfcolor=#C25A00,#FF9F0A sfsize=10 color=#1D1D1F,#F5F5F7\n\
            :circle: Claude · atlas — idle | sfcolor=#6E6E73,#98989D sfsize=10 color=#1D1D1F,#F5F5F7\n\
            ---\n\
            :battery.75percent: On battery · 64% · sleep is allowed below 20% | sfcolor=#6E6E73,#98989D color=#6E6E73,#98989D\n\
            ---\n\
            Keep this Mac awake | size=12 color=#6E6E73,#98989D\n\
            While agents are working :checkmark: | sfcolor=#1D1D1F,#F5F5F7 bash=\"/a b/vigil\" param0=mode param1=auto terminal=false refresh=true\n\
            Always | bash=\"/a b/vigil\" param0=mode param1=on terminal=false refresh=true\n\
            Never | bash=\"/a b/vigil\" param0=mode param1=off terminal=false refresh=true\n\
            ---\n\
            Check again | bash=\"/a b/vigil\" param0=refresh terminal=false refresh=true\n\
            Details… | bash=\"/a b/vigil\" param0=status terminal=true\n\
            History… | bash=\"/a b/vigil\" param0=log param1=-f terminal=true\n\
            ---\n\
            Quit Vigil | bash=\"/a b/vigil\" param0=stop param1=--yes terminal=false\n";
        assert_eq!(menu(Some(&t), Mode::Auto), want);
    }

    #[test]
    fn every_state_says_what_is_happening_and_why_in_plain_words() {
        let idle = TickSnapshot {
            refcount_active: 0,
            working: Some(0),
            desired_hold: false,
            engaged: false,
            ..tick()
        };
        let released = TickSnapshot {
            engaged: false,
            changed_at: Some(NOW - 60),
            ..tick()
        };
        let cases: &[(TickSnapshot, &[&str], &str)] = &[
            (
                TickSnapshot {
                    working: Some(1),
                    ..tick()
                },
                &["Staying awake", "1 agent is working"],
                "1 | sfimage=eye.fill",
            ),
            (
                TickSnapshot {
                    working: Some(0),
                    uncertain: Some(1),
                    ..tick()
                },
                &["Staying awake", "An agent may still be working"],
                " | sfimage=eye.fill",
            ),
            (
                TickSnapshot {
                    working: Some(0),
                    wrappers: Some(1),
                    ..tick()
                },
                &[
                    "Staying awake",
                    "A command started with 'vigil run' is going",
                ],
                " | sfimage=eye.fill",
            ),
            (
                TickSnapshot {
                    working: Some(0),
                    vscode: Some(true),
                    ..tick()
                },
                &["Staying awake", "Copilot Chat in VS Code is working"],
                " | sfimage=eye.fill",
            ),
            (
                TickSnapshot {
                    working: Some(0),
                    refcount_active: 0,
                    grace_remaining: 12,
                    ..tick()
                },
                &[
                    "Staying awake",
                    "Work just finished · sleep is allowed in 12s",
                ],
                " | sfimage=eye.half.closed.fill",
            ),
            (
                released.clone(),
                &["Staying awake in a moment", "2 agents are working"],
                " | sfimage=eye",
            ),
            (
                TickSnapshot {
                    battery_cut: true,
                    battery_pct: Some(19),
                    ..released.clone()
                },
                &[
                    "Letting your Mac sleep",
                    "Battery is low (19%) · since 10:12 PM",
                    "Plug in to keep agents running",
                ],
                " | sfimage=battery.25percent",
            ),
            (
                TickSnapshot {
                    cooling: true,
                    ..released.clone()
                },
                &[
                    "Letting your Mac cool down",
                    "It is running hot · since 10:12 PM",
                    "Staying awake resumes once it has cooled",
                ],
                " | sfimage=thermometer.high",
            ),
            (
                TickSnapshot {
                    changed_at: Some(NOW - 86_400),
                    ..idle.clone()
                },
                &[
                    "Free to sleep",
                    "No agents are working · since Mon 10:13 PM",
                ],
                " | sfimage=moon.zzz",
            ),
        ];
        for (t, lines, bar) in cases {
            let menu = menu(Some(t), Mode::Auto);
            assert_eq!(top(&menu), *lines);
            assert_eq!(title(&menu), *bar, "{lines:?}");
        }
    }

    #[test]
    fn a_manual_mode_is_named_in_the_bar_and_explained_in_the_menu() {
        let always = TickSnapshot {
            mode: Mode::On,
            working: Some(0),
            refcount_active: 0,
            ..tick()
        };
        let m = menu(Some(&always), Mode::On);
        assert_eq!(title(&m), "Always | sfimage=eye.fill");
        assert_eq!(top(&m), ["Staying awake", "You chose Always"]);
        assert!(m.contains("Always :checkmark: | sfcolor="), "{m}");

        let never = TickSnapshot {
            mode: Mode::Off,
            engaged: false,
            ..tick()
        };
        let m = menu(Some(&never), Mode::Off);
        assert_eq!(title(&m), "Never | sfimage=eye.slash");
        assert_eq!(
            top(&m),
            [
                "Not keeping your Mac awake",
                "You chose Never",
                "2 agents are working and will pause if it sleeps",
            ]
        );
        let quiet = TickSnapshot {
            working: Some(0),
            ..never
        };
        assert_eq!(
            top(&menu(Some(&quiet), Mode::Off)),
            ["Not keeping your Mac awake", "You chose Never"]
        );
    }

    #[test]
    fn an_install_that_needs_its_user_says_so_in_the_bar_and_offers_the_way() {
        let t = tick();
        let brewed = std::path::PathBuf::from("/opt/home brew/bin/vigil");
        let current = menu_from(
            Some(&t),
            Mode::Auto,
            &Origin::Current(brewed.clone()),
            false,
        );
        assert_eq!(current, menu(Some(&t), Mode::Auto), "nothing to say");

        // After `brew upgrade`: the new `vigil` finishes the job.
        let update = menu_from(
            Some(&t),
            Mode::Auto,
            &Origin::Changed(brewed.clone()),
            false,
        );
        assert_eq!(title(&update), "2 · Update | sfimage=eye.fill");
        assert_eq!(top(&update), ["Staying awake", "2 agents are working"]);
        // The row that draws the eye is the one that acts. A headline above the
        // action lit up under the pointer like it, and did nothing when clicked.
        let section: Vec<_> = update.split("---\n").nth(2).unwrap().lines().collect();
        assert_eq!(
            section,
            [
                ":arrow.down.circle.fill: Finish the update… | sfcolor=#1D1D1F,#F5F5F7 color=#1D1D1F,#F5F5F7 bash=\"/opt/home brew/bin/vigil\" param0=setup terminal=true",
                "An update is ready · this Mac still runs the copy installed before | size=12 color=#6E6E73,#98989D",
            ]
        );

        // After `brew uninstall` alone: only the installed copy can remove it.
        let removed = menu_from(None, Mode::Off, &Origin::Gone(brewed), false);
        assert_eq!(
            title(&removed),
            "Never · Removed | sfimage=exclamationmark.triangle.fill"
        );
        let section: Vec<_> = removed.split("---\n").nth(2).unwrap().lines().collect();
        assert_eq!(
            section,
            [
                ":exclamationmark.triangle.fill: Uninstall… | sfcolor=#C25A00,#FF9F0A color=#1D1D1F,#F5F5F7 bash=\"/a b/vigil\" param0=uninstall terminal=true",
                "The vigil command was removed · what it installed is still running | size=12 color=#6E6E73,#98989D",
            ]
        );

        // With nothing else to say, the word stands alone.
        let idle = TickSnapshot {
            refcount_active: 0,
            working: Some(0),
            desired_hold: false,
            engaged: false,
            ..tick()
        };
        let brewed = Origin::Changed("/opt/homebrew/opt/vigil/bin/vigil".into());
        let quiet = menu_from(Some(&idle), Mode::Auto, &brewed, false);
        assert_eq!(title(&quiet), "Update | sfimage=moon.zzz");
    }

    #[test]
    fn requested_mode_shows_before_the_daemon_applies_it() {
        // The tick still says auto; the mode file already says on.
        let m = menu(Some(&tick()), Mode::On);
        assert!(title(&m).starts_with("Always | sfimage="), "{m}");
        assert!(m.contains("Always :checkmark: | sfcolor="), "{m}");
        assert!(m.contains("While agents are working | bash="), "{m}");
        assert!(!m.contains("checked="), "no native check, no gutter");
    }

    #[test]
    fn daemon_down_says_so_and_offers_the_way_to_find_out_why() {
        let m = menu(None, Mode::Off);
        assert_eq!(title(&m), "Never | sfimage=exclamationmark.triangle.fill");
        assert_eq!(
            top(&m),
            [
                "Vigil is not running",
                "Your Mac sleeps on its usual schedule",
                "Find out why…",
            ]
        );
        // A stale tick's agents and battery are not shown as current.
        let stale = TickSnapshot {
            updated_at: NOW - 61,
            on_battery: Some(true),
            sessions: vec![session("claude", None, Work::Working)],
            ..tick()
        };
        let m = menu(Some(&stale), Mode::Auto);
        assert_eq!(
            m.split_once('\n').unwrap().1,
            menu(None, Mode::Auto).split_once('\n').unwrap().1
        );
    }

    #[test]
    fn only_the_open_eye_blinks() {
        let watching = menu_at(Some(&tick()), Mode::Auto, true);
        assert_eq!(title(&watching), "2 | sfimage=eye.half.closed.fill");
        // The blink is the title alone; the menu below it does not move.
        assert_eq!(
            watching.split_once('\n').unwrap().1,
            menu(Some(&tick()), Mode::Auto).split_once('\n').unwrap().1
        );
        let idle = TickSnapshot {
            refcount_active: 0,
            working: Some(0),
            engaged: false,
            ..tick()
        };
        assert_eq!(
            menu_at(Some(&idle), Mode::Auto, true),
            menu(Some(&idle), Mode::Auto)
        );
    }

    #[test]
    fn the_power_line_names_the_source_and_the_limit() {
        let line = |t: &TickSnapshot, state| power(t, state, 20);
        let on = |pct| TickSnapshot {
            on_battery: Some(true),
            battery_pct: pct,
            ..tick()
        };
        assert_eq!(line(&tick(), State::Holding), None, "source unknown");
        assert_eq!(
            line(&on(Some(9)), State::Battery).unwrap(),
            (
                "battery.0percent",
                ORANGE,
                "On battery · 9% · below the 20% limit".to_string()
            )
        );
        assert_eq!(
            line(&on(None), State::Holding).unwrap(),
            (
                "battery.0percent",
                QUIET,
                "On battery · sleep is allowed below 20%".to_string()
            )
        );
        for (pct, symbol) in [
            (100, "100"),
            (88, "100"),
            (87, "75"),
            (38, "50"),
            (13, "25"),
        ] {
            assert_eq!(
                line(&on(Some(pct)), State::Holding).unwrap().0,
                format!("battery.{symbol}percent"),
                "{pct}"
            );
        }
        let plugged = TickSnapshot {
            on_battery: Some(false),
            battery_pct: Some(80),
            ..tick()
        };
        assert_eq!(
            line(&plugged, State::Holding).unwrap(),
            ("powerplug.fill", QUIET, "Plugged in · 80%".to_string())
        );
    }

    #[test]
    fn a_long_list_of_helpers_is_cut_under_its_agent() {
        let t = TickSnapshot {
            sessions: vec![AgentRow {
                helpers: (0..11)
                    .map(|i| helper(None, &format!("task {i:02}")))
                    .collect(),
                ..session("claude", Some("vigil"), Work::Working)
            }],
            ..tick()
        };
        let m = menu(Some(&t), Mode::Auto);
        assert_eq!(m.matches("├ task").count(), 8);
        assert!(m.contains("     └ and 3 more | trim=false"), "{m}");
    }

    #[test]
    fn a_legacy_tick_without_agent_rows_still_says_whether_the_mac_stays_awake() {
        let t = TickSnapshot {
            version: 1,
            working: None,
            waiting: None,
            idle: None,
            unknown: None,
            ..tick()
        };
        let m = menu(Some(&t), Mode::Auto);
        assert_eq!(top(&m), ["Staying awake", "No agents are working"]);
        assert_eq!(title(&m), " | sfimage=eye.fill");
    }

    #[test]
    fn long_lists_are_cut_and_other_providers_are_named_as_written() {
        let t = TickSnapshot {
            sessions: (0..12)
                .map(|i| session("gemini", Some(&format!("p{i:02}")), Work::Working))
                .collect(),
            ..tick()
        };
        let m = menu(Some(&t), Mode::Auto);
        assert_eq!(m.matches("Gemini · p").count(), 10);
        assert!(m.contains("and 2 more | "), "{m}");
        assert_eq!(name(""), "");
    }
}
