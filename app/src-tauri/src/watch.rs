//! Notices games Elysium didn't start itself, mostly ones played through the official
//! Minecraft Launcher, so they count towards playtime and show on Discord.

use std::time::Duration;

use chrono::{DateTime, Utc};
use elysium_core::instance::Instance;
use elysium_core::system::{GameProcess, GameWatcher};
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{AppState, presence_game};

const INTERVAL: Duration = Duration::from_secs(10);

struct Tracked {
    process: GameProcess,
    instance: String,
    started: DateTime<Utc>,
}

pub fn start(app: AppHandle) {
    let spawned = std::thread::Builder::new()
        .name("game-watch".into())
        .spawn(move || {
            let Some(mut watcher) = GameWatcher::new() else {
                return;
            };
            let (mut tracked, mut own) = (Vec::new(), Vec::new());
            loop {
                check(&app, &mut tracked, &mut own, watcher.running());
                std::thread::sleep(INTERVAL);
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("couldn't watch for running games: {e}");
    }
}

fn check(
    app: &AppHandle,
    tracked: &mut Vec<Tracked>,
    own: &mut Vec<GameProcess>,
    running: Vec<GameProcess>,
) {
    let state = app.state::<AppState>();
    tracked.retain(|t| {
        if running.contains(&t.process) {
            return true;
        }
        let secs = (Utc::now() - t.started).num_seconds().max(0) as u64;
        if let Err(e) = state.instances.record_session(&t.instance, t.started, secs) {
            tracing::warn!("could not save playtime: {e}");
        }
        state.presence.ended(&t.instance);
        let _ = app.emit("session-ended", &t.instance);
        false
    });

    own.retain(|p| running.contains(p));
    let new: Vec<_> = running
        .into_iter()
        .filter(|p| !own.contains(p) && tracked.iter().all(|t| t.process != *p))
        .collect();
    if new.is_empty() {
        return;
    }
    let instances = state.instances.list().unwrap_or_default();
    for process in new {
        let Some(instance) = instances.iter().find(|i| process.plays_in(&i.game_dir())) else {
            continue;
        };
        // Games Elysium started are counted by their own session, even if the process
        // outlives it for a moment.
        let started_here = state
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&instance.id)
            .is_some_and(|s| s.phase().is_active());
        if started_here {
            own.push(process);
            continue;
        }
        if tracked.iter().any(|t| t.instance == instance.id) {
            continue;
        }
        tracked.push(track(&state, instance, process));
    }
}

fn track(state: &AppState, instance: &Instance, process: GameProcess) -> Tracked {
    let started = DateTime::from_timestamp(process.started as i64, 0).unwrap_or_else(Utc::now);
    state.presence.started(presence_game(instance, started));
    Tracked {
        process,
        instance: instance.id.clone(),
        started,
    }
}
