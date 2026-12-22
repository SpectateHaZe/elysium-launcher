//! Discord Rich Presence: the pack you're playing and for how long, or what you're doing
//! in Elysium when no game is running. Without Discord running, this quietly does nothing.
//!
//! One thread owns the connection and always shows the latest state, so it recovers when
//! Discord starts late or restarts, and bursts of changes stay within Discord's rate limit.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use discord_rich_presence::activity::{Activity, Assets, StatusDisplayType, Timestamps};
use discord_rich_presence::{DiscordIpc, DiscordIpcClient};

/// Elysium's Discord application (public, not a secret). A build can point at another.
const APP_ID: Option<&str> = match option_env!("ELYSIUM_DISCORD_APP_ID") {
    // CI passes an empty value when the secret isn't set.
    Some(id) if !id.is_empty() => Some(id),
    _ => Some("1568200385967951902"),
};

/// How often the playtime is refreshed, and a closed or restarted Discord is retried.
const REFRESH: Duration = Duration::from_secs(30);
/// Discord allows five updates per 20 seconds.
const MIN_GAP: Duration = Duration::from_secs(4);
/// Discord refuses longer text.
const MAX_TEXT: usize = 128;

/// A game being played.
#[derive(Debug, Clone)]
pub struct Game {
    /// Instance id.
    pub id: String,
    /// The pack's name.
    pub name: String,
    /// "Minecraft 1.21.1 with NeoForge".
    pub version: String,
    pub mods: usize,
    /// The pack's picture, when it has one on the web (Discord can't show local files).
    pub image: Option<String>,
    /// Unix time the game started.
    pub started: i64,
    /// Playtime from earlier sessions.
    pub played_before: u64,
}

#[derive(Default)]
struct State {
    enabled: bool,
    /// Games being played, newest last. Browsing is only shown when there are none.
    games: Vec<Game>,
    /// What the launcher window shows (details, state), shown between games.
    browsing: Option<(String, Option<String>)>,
    /// When the launcher started, for the "elapsed" timer while browsing.
    opened: i64,
    /// Something changed since the thread last looked.
    dirty: bool,
}

#[derive(Clone)]
pub struct Presence {
    shared: Arc<(Mutex<State>, Condvar)>,
}

/// What Discord shows.
#[derive(Debug, Clone, PartialEq)]
struct Card {
    details: String,
    state: Option<String>,
    started: i64,
    image: Option<String>,
    hover: String,
    playing: bool,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Discord rejects text shorter than 2 or longer than 128 characters.
fn fit(s: &str) -> String {
    let n = s.chars().count();
    if n < 2 {
        format!("{s:\u{2800}<2}")
    } else if n > MAX_TEXT {
        s.chars().take(MAX_TEXT - 1).chain(['…']).collect()
    } else {
        s.to_owned()
    }
}

fn playtime(secs: u64) -> String {
    match (secs / 3600, secs % 3600 / 60) {
        (0, 0) => "Just started".into(),
        (0, m) => format!("{m} min played"),
        (h, 0) => format!("{h} hr played"),
        (h, m) => format!("{h} hr {m} min played"),
    }
}

impl State {
    fn card(&self, now: i64) -> Option<Card> {
        if !self.enabled {
            return None;
        }
        if let Some(g) = self.games.last() {
            let total = g.played_before + now.saturating_sub(g.started).max(0) as u64;
            let hover = match g.mods {
                0 => g.version.clone(),
                1 => format!("{}, 1 mod", g.version),
                n => format!("{}, {n} mods", g.version),
            };
            return Some(Card {
                details: fit(&g.name),
                state: Some(fit(&format!("{} · {}", playtime(total), g.version))),
                started: g.started,
                image: g.image.clone(),
                hover: fit(&hover),
                playing: true,
            });
        }
        let (details, state) = self.browsing.as_ref()?;
        Some(Card {
            details: fit(details),
            state: state.as_deref().map(fit),
            started: self.opened,
            image: None,
            hover: "Elysium Launcher".into(),
            playing: false,
        })
    }
}

fn send(client: &mut DiscordIpcClient, card: Option<&Card>) -> Result<(), String> {
    match card {
        None => client.clear_activity(),
        Some(c) => {
            let mut assets = Assets::new()
                .large_image(c.image.as_deref().unwrap_or("elysium"))
                .large_text(c.hover.as_str());
            if c.image.is_some() {
                assets = assets.small_image("elysium").small_text("Elysium Launcher");
            }
            let mut activity = Activity::new()
                .details(c.details.as_str())
                .timestamps(Timestamps::new().start(c.started))
                .assets(assets);
            if let Some(s) = &c.state {
                activity = activity.state(s.as_str());
            }
            if c.playing {
                // The member list then says the pack's name instead of "Elysium Launcher".
                activity = activity.status_display_type(StatusDisplayType::Details);
            }
            client.set_activity(activity)
        }
    }
    .map_err(|e| e.to_string())?;
    let (op, reply) = client.recv().map_err(|e| e.to_string())?;
    if op == 2 {
        return Err(format!("Discord closed the connection: {reply}"));
    }
    if reply["evt"] == "ERROR" {
        tracing::warn!("Discord refused the presence: {}", reply["data"]);
    }
    Ok(())
}

fn run(shared: &(Mutex<State>, Condvar), app_id: &str) {
    let mut client: Option<DiscordIpcClient> = None;
    // Whether Discord currently shows something from us.
    let mut shown = false;
    loop {
        let card = {
            let mut s = lock(&shared.0);
            s.dirty = false;
            s.card(now())
        };
        if card.is_some() || shown {
            if client.is_none() {
                let mut c = DiscordIpcClient::new(app_id);
                if c.connect().is_ok() {
                    client = Some(c);
                }
            }
            // Sent even when unchanged: that's how a restarted Discord is noticed.
            match client.as_mut().map(|c| send(c, card.as_ref())) {
                Some(Ok(())) => {
                    shown = card.is_some();
                    std::thread::sleep(MIN_GAP);
                }
                Some(Err(e)) => {
                    tracing::info!("lost Discord: {e}");
                    client = None;
                    shown = false;
                }
                None => shown = false,
            }
        }
        let mut s = lock(&shared.0);
        while !s.dirty {
            if s.card(0).is_none() {
                s = shared.1.wait(s).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let (guard, wait) = shared
                .1
                .wait_timeout(s, REFRESH)
                .unwrap_or_else(|e| e.into_inner());
            s = guard;
            if wait.timed_out() {
                break;
            }
        }
    }
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Presence {
    pub fn new(enabled: bool) -> Self {
        let shared = Arc::new((
            Mutex::new(State {
                enabled,
                opened: now(),
                ..State::default()
            }),
            Condvar::new(),
        ));
        if let Some(id) = APP_ID {
            let shared = Arc::clone(&shared);
            let spawned = std::thread::Builder::new()
                .name("discord".into())
                .spawn(move || run(&shared, id));
            if let Err(e) = spawned {
                tracing::warn!("couldn't start Discord presence: {e}");
            }
        }
        Self { shared }
    }

    pub fn available() -> bool {
        APP_ID.is_some()
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        let mut s = lock(&self.shared.0);
        f(&mut s);
        s.dirty = true;
        self.shared.1.notify_one();
    }

    /// Turns presence on or off, also in the middle of a game.
    pub fn set_enabled(&self, on: bool) {
        self.change(|s| s.enabled = on);
    }

    pub fn started(&self, game: Game) {
        self.change(|s| {
            s.games.retain(|g| g.id != game.id);
            s.games.push(game);
        });
    }

    /// A game ended: back to showing what the launcher is doing.
    pub fn ended(&self, id: &str) {
        self.change(|s| s.games.retain(|g| g.id != id));
    }

    /// What the launcher window shows right now.
    pub fn browsing(&self, what: Option<(String, Option<String>)>) {
        self.change(|s| s.browsing = what);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(id: &str, name: &str) -> Game {
        Game {
            id: id.into(),
            name: name.into(),
            version: "Minecraft 1.21.1 with NeoForge".into(),
            mods: 199,
            image: None,
            started: 1000,
            played_before: 3600,
        }
    }

    #[test]
    fn shows_the_newest_game_then_browsing() {
        let mut s = State {
            enabled: true,
            browsing: Some(("Browsing the library".into(), None)),
            games: vec![game("a", "First"), game("b", "Second")],
            ..State::default()
        };
        let c = s.card(1000 + 25 * 60).unwrap();
        assert_eq!(c.details, "Second");
        assert_eq!(
            c.state.as_deref(),
            Some("1 hr 25 min played · Minecraft 1.21.1 with NeoForge")
        );
        assert_eq!(c.hover, "Minecraft 1.21.1 with NeoForge, 199 mods");
        assert_eq!(c.started, 1000);
        s.games.clear();
        assert_eq!(s.card(0).unwrap().details, "Browsing the library");
        s.enabled = false;
        assert!(s.card(0).is_none());
    }

    #[test]
    fn text_fits_discords_limits() {
        assert_eq!(fit("a").chars().count(), 2);
        assert_eq!(fit(&"ş".repeat(300)).chars().count(), MAX_TEXT);
        assert_eq!(playtime(59), "Just started");
        assert_eq!(playtime(7200), "2 hr played");
    }
}
