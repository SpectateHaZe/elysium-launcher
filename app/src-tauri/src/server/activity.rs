//! Session state comes from the child process, even when the dialog is closed.
use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    time::Instant,
};

const CHAT_LIMIT: usize = 150;

#[derive(Clone, Serialize)]
pub(super) struct Event {
    pub(super) id: u64,
    time: String,
    kind: &'static str,
    name: String,
    text: String,
}

#[derive(Default)]
pub(super) struct Activity {
    started: Option<Instant>,
    elapsed: u64,
    online: BTreeMap<String, Option<Instant>>,
    peak: usize,
    lag_warnings: u64,
    pub(super) chat: VecDeque<Event>,
}

#[derive(Serialize)]
pub(super) struct Summary {
    uptime: u64,
    players: BTreeMap<String, Option<u64>>,
    peak: usize,
    lag_warnings: u64,
}

impl Activity {
    pub(super) fn start(&mut self) {
        self.started = Some(Instant::now());
    }

    pub(super) fn finish(&mut self) {
        self.elapsed = self.uptime();
        self.started = None;
        self.online.clear();
    }

    fn uptime(&self) -> u64 {
        self.started.map_or(self.elapsed, |t| t.elapsed().as_secs())
    }

    pub(super) fn summary(&self) -> Summary {
        Summary {
            uptime: self.uptime(),
            players: self
                .online
                .iter()
                .map(|(name, since)| (name.clone(), since.map(|t| t.elapsed().as_secs())))
                .collect(),
            peak: self.peak,
            lag_warnings: self.lag_warnings,
        }
    }

    fn record(&mut self, id: u64, kind: &'static str, name: &str, text: &str) {
        if self.chat.len() >= CHAT_LIMIT {
            self.chat.pop_front();
        }
        self.chat.push_back(Event {
            id,
            time: chrono::Local::now().format("%H:%M").to_string(),
            kind,
            name: name.to_owned(),
            text: text.chars().take(2048).collect(),
        });
    }

    // Accept only complete /list replies. A modded or truncated response
    // must never wipe out players we know are connected.
    fn reconcile(&mut self, list: &str) {
        let Some((count, tail)) = list.split_once(" of a max of ") else {
            return;
        };
        let Some((_, names)) = tail.split_once(" players online:") else {
            return;
        };
        let mut players = BTreeMap::new();
        for name in names.trim().split(", ").filter(|s| !s.is_empty()) {
            if !username(name) {
                return;
            }
            players.insert(name.to_owned(), self.online.get(name).copied().flatten());
        }
        if count.parse::<usize>().ok() == Some(players.len()) {
            self.online = players;
            self.peak = self.peak.max(self.online.len());
        }
    }

    pub(super) fn observe(&mut self, id: u64, msg: &str) {
        let msg = msg.strip_prefix("[Not Secure] ").unwrap_or(msg);
        if let Some(chat) = msg.strip_prefix('<') {
            if let Some((name, text)) = chat.split_once("> ")
                && username(name)
            {
                self.record(id, "message", name, text);
            }
        } else if let Some(text) = msg.strip_prefix("[Server] ") {
            self.record(id, "server", "Server", text);
        } else if let Some(list) = msg.strip_prefix("There are ") {
            self.reconcile(list);
        } else if msg.starts_with("Can't keep up!") {
            self.lag_warnings += 1;
        } else if let Some(player) = msg.strip_suffix(" joined the game") {
            let name = player
                .split_once(" (formerly known as ")
                .map_or(player, |(n, _)| n);
            if username(name) && !self.online.contains_key(name) {
                self.online.insert(name.to_owned(), Some(Instant::now()));
                self.peak = self.peak.max(self.online.len());
                self.record(id, "join", name, "");
            }
        } else if let Some(name) = msg
            .strip_suffix(" left the game")
            .or_else(|| msg.split_once(" lost connection:").map(|(n, _)| n))
            && self.online.remove(name).is_some()
        {
            self.record(id, "leave", name, "");
        }
    }
}

fn username(s: &str) -> bool {
    (1..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_independent_and_chat_cannot_change_server_stats() {
        let mut a = Activity::default();
        a.start();
        for (id, line) in [
            "Alex joined the game",
            "Alex joined the game",
            "Steve_2 (formerly known as Steve) joined the game",
            "[Not Secure] <Alex> Steve_2 left the game",
            "<Alex> Can't keep up!",
            "[Server] There are 0 of a max of 8 players online:",
            "Can't keep up! Is the server overloaded?",
            "Alex lost connection: Disconnected",
            "Alex left the game",
        ]
        .into_iter()
        .enumerate()
        {
            a.observe(id as u64, line);
        }
        assert_eq!(a.peak, 2);
        assert_eq!(a.lag_warnings, 1);
        assert_eq!(a.chat.len(), 6);
        assert!(a.summary().players["Steve_2"].is_some());
        assert_eq!(a.online.len(), 1);
        a.finish();
        assert!(a.online.is_empty());
        assert_eq!(a.peak, 2);
    }

    #[test]
    fn list_repairs_missed_events_and_keeps_known_join_times() {
        let mut a = Activity::default();
        a.observe(1, "Alex joined the game");
        a.observe(2, "There are 2 of a max of 30 players online: Alex, Steve");
        a.observe(3, "There are 2 of a max of 30 players online: Alex");
        assert!(a.online["Alex"].is_some());
        assert!(a.online["Steve"].is_none());
        a.observe(4, "There are 0 of a max of 30 players online:");
        assert!(a.online.is_empty());
        assert_eq!(a.peak, 2);
    }
}
