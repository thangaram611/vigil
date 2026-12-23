//! `vigil refresh` — force an identity-bound evaluation and consume grace.
use std::path::{Path, PathBuf};
use vigil::daemon::refresh;

use super::menubar::{State, View, headline};
use super::{die, load_config_or_exit, now_unix};

pub fn run() -> ! {
    let cfg = load_config_or_exit();
    let mut allowed = vec![PathBuf::from(&cfg.install_dir).join("bin/vigil")];
    if let Ok(exe) = std::env::current_exe() {
        allowed.push(exe);
    }
    match refresh::request_refresh(
        Path::new(&cfg.state_dir),
        Path::new(&cfg.daemon_tick_file),
        Path::new(&cfg.daemon_pidfile),
        &allowed,
    ) {
        Ok(tick) => {
            // The same words as the menu and `vigil status`.
            let now = now_unix();
            let view = View {
                tick: Some(&tick),
                requested: vigil::mode::read(Path::new(&cfg.mode_file)),
                now,
                woke_at: vigil::daemon::tick::last_wake(),
                battery_floor: cfg.battery_floor_pct,
                exe: "",
                zone: &chrono::Local,
            };
            let state = State::of(view.tick, now, view.woke_at);
            let (title, details) = headline(&view, state);
            anstream::println!("{title} — {}", details.join(" · "));
            std::process::exit(0);
        }
        Err(error) => die(&error),
    }
}
