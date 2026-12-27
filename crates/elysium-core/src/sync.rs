//! Synced packs & Co-op building.
//!
//! The host shares an instance straight from their PC over a small HTTP server on [`PORT`].
//! - **Play together (read-only)**: friends join with a share code and pull the host's mods
//!   and configs before every launch.
//! - **Co-op building (read-write)**: modpack developers share a co-op builder code with
//!   teammates so they can add, toggle, or delete mods and edit configs live on the host.
//!   Mods with a public download (Modrinth, CurseForge CDN) are fetched from CDN on sync;
//!   everything else (including custom dev JARs and configs) transfers directly between peers.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

use crate::configs::{self, ConfigContent, MAX_CONFIG_BYTES};
use crate::content::install::{self as content_install, ContentEntry, ContentIndex};
use crate::error::{Error, IoContext, Result};
use crate::fsutil;
use crate::http::{DownloadTask, Http, Verify};
use crate::instance::{Instance, InstanceManager, ModLoader, PackOrigin};
use crate::java::safe_join;
use crate::progress::Progress;

pub const PORT: u16 = 47630;
const SHARE_FILE: &str = "share.json";
const SYNC_FILE: &str = "sync.json";
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_JSON_BODY_BYTES: usize = 256 * 1024;
const MAX_MOD_UPLOAD_BYTES: u64 = 128 * 1024 * 1024;
const MAX_EVENTS_PER_INSTANCE: usize = 100;

/// Top-level folders that are the player's own, never synced.
const SKIP_DIRS: &[&str] = &[
    "saves",
    "logs",
    "crash-reports",
    "screenshots",
    "natives",
    ".fabric",
    ".cache",
    "downloads",
    "backups",
    "journeymap",
    "xaero",
    "XaeroWaypoints",
    "XaeroWorldMap",
    "schematics",
    "local",
    "hotwire",
    "embersatlas",
    "distant_horizons_server_data",
    "replay_recordings",
    // What these mods remember about the worlds and servers this player visited.
    "rustling_leaves",
    "esm",
    "debug",
];
/// Files the game, the loader or a tool writes while running. They aren't part of a pack,
/// and native code is never sent to friends.
const SKIP_EXTENSIONS: &[&str] = &[
    "bak", "log", "tmp", "part", "old", "dat_old", "dmp", "hprof", "dll", "exe", "so", "dylib",
    "x", "bat", "cmd", "ps1",
];
/// The multiplayer server list. Every player keeps their own.
const SERVER_LIST: &str = "servers.dat";
/// Mods that only change how the game looks, sounds or runs for one player, and whose
/// config names don't say so. Matched against the start of the name inside `config/`.
const CLIENT_CONFIGS: &[&str] = &[
    "ambientsounds",
    "appleskin",
    "badoptimizations",
    "betterf3",
    "chat_heads",
    "controlling",
    "distanthorizons",
    "dynamic_fps",
    "emi",
    "emotecraft",
    "entity_model_features",
    "entity_texture_features",
    "entityculling",
    "euphoria_patcher",
    "extremesoundmuffler",
    "fancymenu",
    "immediatelyfast",
    "iris",
    "itemscroller",
    "jade",
    "jei",
    "justzoom",
    "minihud",
    "modmenu",
    "moreculling",
    "mousetweaks",
    "notenoughanimations",
    "oculus",
    "particle_core",
    "presencefootsteps",
    "rei",
    "roughlyenoughitems",
    "showthelyrics",
    "skinlayers",
    "sodium",
    "sound_physics",
    "sounds",
    "tweakeroo",
    "voicechat",
    "voxy",
    "xaero",
    "zoomify",
];
/// Top-level files that hold one player's own settings or history.
const SKIP_FILES: &[&str] = &[
    SERVER_LIST,
    "options.txt",
    "optionsof.txt",
    "optionsshaders.txt",
    "usercache.json",
    "usernamecache.json",
    "realms_persistence.json",
    "command_history.txt",
    "launcher_profiles.json",
];
/// Where friends may download public files from instead of the owner's PC.
const PUBLIC_HOSTS: &[&str] = &[
    "cdn.modrinth.com",
    "edge.forgecdn.net",
    "mediafilez.forgecdn.net",
];

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareRole {
    #[default]
    ReadOnly,
    Coop,
}

fn is_read_only_role(role: &ShareRole) -> bool {
    *role == ShareRole::ReadOnly
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoopPermissions {
    #[serde(default = "default_true")]
    pub allow_mods: bool,
    #[serde(default = "default_true")]
    pub allow_configs: bool,
}

impl Default for CoopPermissions {
    fn default() -> Self {
        Self {
            allow_mods: true,
            allow_configs: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoopAction {
    Added,
    Updated,
    Removed,
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoopEvent {
    pub seq: u64,
    pub at: DateTime<Utc>,
    pub instance_id: String,
    pub actor: String,
    pub action: CoopAction,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoopStatus {
    pub rev: u64,
    pub fingerprint: String,
    pub name: String,
    pub game_version: String,
    pub loader: ModLoader,
    pub loader_version: Option<String>,
    pub permissions: CoopPermissions,
    pub events: Vec<CoopEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoopGuestStatus {
    pub online: bool,
    pub behind: bool,
    pub actor: String,
    pub host_name: String,
    pub status: Option<CoopStatus>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoopHostConfig {
    pub token: String,
    pub permissions: CoopPermissions,
    pub custom_addr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ConfigSaveOutcome {
    Saved {
        file: ConfigContent,
    },
    Conflict {
        current_sha1: String,
        current_content: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncFile {
    pub path: String,
    pub sha1: String,
    pub size: u64,
    /// A public download for the same file, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncManifest {
    pub name: String,
    pub game_version: String,
    pub loader: ModLoader,
    pub loader_version: Option<String>,
    pub files: Vec<SyncFile>,
    /// The owner's content list for the synced files (names, icons, update info).
    #[serde(default)]
    pub entries: Vec<ContentEntry>,
    /// SHA-1 of the instance's picture, if it has one.
    #[serde(default)]
    pub icon: Option<String>,
    /// Fast metadata fingerprint of the host's syncable files at manifest time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

/// What friends paste to join: where the owner's PC is and the pack's token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShareCode {
    /// `host:port` addresses to try in order.
    pub addrs: Vec<String>,
    pub token: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "is_read_only_role")]
    pub role: ShareRole,
}

impl ShareCode {
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        format!(
            "elysium-{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
        )
    }

    pub fn decode(code: &str) -> Result<Self> {
        let bad = || Error::Invalid("that isn't a share code from Elysium".into());
        let body = code.trim().strip_prefix("elysium-").ok_or_else(bad)?;
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| bad())?;
        let code: Self = serde_json::from_slice(&json).map_err(|_| bad())?;
        if code.addrs.is_empty()
            || code.token.len() < 16
            || !code
                .token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || code.addrs.iter().any(|a| !valid_addr(a))
        {
            return Err(bad());
        }
        Ok(code)
    }
}

pub fn valid_addr(addr: &str) -> bool {
    !addr.is_empty()
        && !addr.contains(['/', '\\', '@', '?', '#', ' ', '\t', '\r', '\n'])
        && url::Url::parse(&format!("http://{addr}")).is_ok_and(|u| {
            u.host_str().is_some()
                && u.port().is_some()
                && u.username().is_empty()
                && u.path() == "/"
        })
}

/// Normalizes an optional custom host or `host:port` (appending [`PORT`] if omitted).
pub fn normalize_custom_addr(raw: Option<&str>) -> Result<Option<String>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let s = s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("https://"))
        .unwrap_or(s)
        .trim_end_matches('/');
    let with_port = if s.contains(':') {
        s.to_owned()
    } else {
        format!("{s}:{PORT}")
    };
    if !valid_addr(&with_port) {
        return Err(Error::Invalid(format!(
            "invalid address '{s}'. Use host:port (for example 100.64.0.1:{PORT})."
        )));
    }
    Ok(Some(with_port))
}

/// The owner's side of a shared / co-op instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ShareState {
    #[serde(default)]
    token: String,
    #[serde(default = "default_true")]
    read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coop_token: Option<String>,
    #[serde(default)]
    coop: CoopPermissions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_addr: Option<String>,
}

/// A friend's side: where the pack comes from and what the last sync put in place.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SyncState {
    code: Option<ShareCode>,
    /// Synced path to its SHA-1, as of the last sync.
    #[serde(default)]
    files: HashMap<String, String>,
    /// SHA-1 of the owner's picture as of the last sync.
    #[serde(default)]
    icon: Option<String>,
    /// Display name sent as `X-Actor` for co-op edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
    /// Host fingerprint observed on the last sync or push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_fingerprint: Option<String>,
}

/// Shared runtime state for the sync & co-op server: hash cache + live activity stream.
pub struct CoopHub {
    cache: HashCache,
    seq: AtomicU64,
    events: Mutex<HashMap<String, VecDeque<CoopEvent>>>,
    tx: broadcast::Sender<CoopEvent>,
}

impl Default for CoopHub {
    fn default() -> Self {
        Self::new()
    }
}

impl CoopHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            cache: HashCache::default(),
            seq: AtomicU64::new(1),
            events: Mutex::new(HashMap::new()),
            tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CoopEvent> {
        self.tx.subscribe()
    }

    /// Hashes the pack ahead of time, so the first friend to join doesn't wait for it.
    pub fn warm(&self, instance: &Instance) {
        let _ = build_manifest(instance, &self.cache);
    }

    pub fn rev(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    pub fn record(
        &self,
        instance_id: impl Into<String>,
        actor: impl Into<String>,
        action: CoopAction,
        path: impl Into<String>,
        detail: Option<String>,
    ) -> CoopEvent {
        let instance_id = instance_id.into();
        let event = CoopEvent {
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            at: Utc::now(),
            instance_id: instance_id.clone(),
            actor: sanitize_actor(&actor.into()),
            action,
            path: path.into(),
            detail,
        };
        let mut map = self.events.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.entry(instance_id).or_default();
        list.push_back(event.clone());
        while list.len() > MAX_EVENTS_PER_INSTANCE {
            list.pop_front();
        }
        let _ = self.tx.send(event.clone());
        event
    }

    pub fn events_for(&self, instance_id: &str) -> Vec<CoopEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance_id)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn sanitize_actor(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(32)
        .collect();
    if clean.is_empty() {
        "Friend".into()
    } else {
        clean
    }
}

/// Whether a path (relative to the game folder, `/`-separated) belongs in a synced pack.
pub fn syncable(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.contains(['\\', ':', '\0']) {
        return false;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return false;
    }
    let first = parts[0];
    let nested = parts.len() > 1;
    let name = parts[parts.len() - 1].to_ascii_lowercase();
    // Half-written downloads are named `file.jar.part.12`.
    if name.contains(".part.")
        || name.starts_with("hs_err_pid")
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| SKIP_EXTENSIONS.contains(&ext))
    {
        return false;
    }
    if nested {
        let top = first.to_ascii_lowercase();
        if top.starts_with('.') || top.contains("backup") {
            return false;
        }
        // Mods keep caches inside `config/` too, some rewritten every few seconds.
        if parts[..parts.len() - 1].iter().any(|d| {
            let d = d.to_ascii_lowercase();
            d.starts_with("cache") || d.starts_with(".cache") || d.ends_with("cache")
        }) {
            return false;
        }
    }
    let is_skip_dir = SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(first));
    if nested {
        !is_skip_dir
    } else {
        !is_skip_dir && !SKIP_FILES.iter().any(|s| s.eq_ignore_ascii_case(first))
    }
}

/// Whether the owner sends a file. Launchers before 0.1.26 delete a server list the owner
/// stops sending, so it stays in the list for them; newer ones ignore it.
fn offered(rel: &str) -> bool {
    syncable(rel) || rel == SERVER_LIST
}

/// Who decides what a synced file contains once a friend has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    /// Mods, packs and scripts: always the same as the owner's.
    Pack,
    /// Gameplay configs: follow the owner until the friend changes them.
    PackUntilEdited,
    /// Personal settings: the owner's copy is only a starting point.
    Player,
}

fn ownership(rel: &str) -> Ownership {
    let rel = rel.to_ascii_lowercase();
    let Some((top, rest)) = rel.split_once('/') else {
        // Loose files in the game folder are things mods remember about the player.
        return Ownership::Player;
    };
    match top {
        "config" => {
            let client = rest
                .split(['/', '.', '-', '_', ' '])
                .any(|word| word == "client");
            if client || is_client_config(rest) {
                Ownership::Player
            } else {
                Ownership::PackUntilEdited
            }
        }
        "defaultconfigs" | "serverconfig" => Ownership::PackUntilEdited,
        // Iris keeps a shader's settings next to it as `shader.zip.txt`.
        "shaderpacks" if rest.ends_with(".txt") => Ownership::Player,
        _ => Ownership::Pack,
    }
}

/// `name` is lowercase and relative to `config/`. Whole words only, so `emi` doesn't
/// match `emissive.toml`.
fn is_client_config(name: &str) -> bool {
    CLIENT_CONFIGS.iter().any(|c| {
        name.strip_prefix(c)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphabetic()))
    })
}

/// Whether the friend's copy of a file stays as it is instead of matching the owner's.
/// `synced` is its SHA-1 as of the last sync.
fn keeps_own(rel: &str, dest: &Path, synced: Option<&String>, role: ShareRole) -> bool {
    match ownership(rel) {
        Ownership::Pack => false,
        Ownership::Player => dest.is_file(),
        // Co-op builders edit one set of configs together.
        Ownership::PackUntilEdited if role == ShareRole::Coop => false,
        // A file that can't be read is in use, so leave it alone too.
        Ownership::PackUntilEdited => {
            dest.is_file()
                && synced.is_some_and(|old| fsutil::sha1_file(dest).map_or(true, |now| now != *old))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoopTargetKind {
    ModOrPack,
    Config,
}

/// Classifies whether `rel` is allowed to be written/deleted by a Co-op editor.
fn classify_coop_path(rel: &str) -> Result<CoopTargetKind> {
    if !syncable(rel) {
        return Err(Error::Invalid(format!("cannot modify {rel} over co-op")));
    }
    if let Some(rest) = rel.strip_prefix("mods/") {
        if rest.contains('/') || rest.is_empty() {
            return Err(Error::Invalid(format!("invalid mod path: {rel}")));
        }
        let base = rest.strip_suffix(".disabled").unwrap_or(rest);
        if !base.to_ascii_lowercase().ends_with(".jar") {
            return Err(Error::Invalid("mods must be .jar files".into()));
        }
        return Ok(CoopTargetKind::ModOrPack);
    }
    if let Some(rest) = rel
        .strip_prefix("resourcepacks/")
        .or_else(|| rel.strip_prefix("shaderpacks/"))
    {
        if rest.contains('/') || rest.is_empty() {
            return Err(Error::Invalid(format!("invalid pack path: {rel}")));
        }
        let base = rest.strip_suffix(".disabled").unwrap_or(rest);
        if !base.to_ascii_lowercase().ends_with(".zip") {
            return Err(Error::Invalid(
                "resource packs and shaders must be .zip files".into(),
            ));
        }
        return Ok(CoopTargetKind::ModOrPack);
    }
    configs::validate_path(rel)?;
    Ok(CoopTargetKind::Config)
}

/// Fast metadata-only fingerprint of an instance's syncable state (no file content reads).
/// Changes whenever any mod/config/icon/version changes, including external edits on disk.
pub fn fast_fingerprint(instance: &Instance) -> String {
    use sha1::{Digest, Sha1};
    let mut rows = Vec::new();
    let game_dir = instance.game_dir();
    let mut stack = vec![game_dir.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            let rel = path
                .strip_prefix(&game_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if ft.is_dir() {
                if syncable(&format!("{rel}/x")) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() || !syncable(&rel) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            rows.push(format!("{rel}|{}|{mtime}", meta.len()));
        }
    }
    rows.sort();
    let mut hasher = Sha1::new();
    hasher.update(instance.config.game_version.as_bytes());
    hasher.update(b"|");
    hasher.update(instance.config.loader.name().as_bytes());
    hasher.update(b"|");
    hasher.update(
        instance
            .config
            .loader_version
            .as_deref()
            .unwrap_or("")
            .as_bytes(),
    );
    hasher.update(b"|");
    if let Some(icon) = instance.icon_path()
        && let Ok(meta) = std::fs::metadata(&icon)
    {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        hasher.update(format!("icon|{}|{mtime}\n", meta.len()).as_bytes());
    }
    for row in rows {
        hasher.update(row.as_bytes());
        hasher.update(b"\n");
    }
    fsutil::hex(&hasher.finalize())
}

/// Remembers file hashes between manifest requests so only changed files are re-read.
#[derive(Default)]
pub struct HashCache(Mutex<HashMap<PathBuf, (u64, SystemTime, String)>>);

impl HashCache {
    pub(crate) fn sha1(&self, path: &Path, meta: &std::fs::Metadata) -> Result<String> {
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if let Some((len, time, hash)) = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(path)
            && *len == meta.len()
            && *time == modified
        {
            return Ok(hash.clone());
        }
        let hash = match fsutil::sha1_file(path) {
            Ok(h) => h,
            // Briefly locked by the game: the last known version is still the best answer.
            Err(e) => {
                let cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
                return cache.get(path).map(|(_, _, h)| h.clone()).ok_or(e);
            }
        };
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_owned(), (meta.len(), modified, hash.clone()));
        Ok(hash)
    }
}

/// Lists everything a friend needs from this instance.
pub fn build_manifest(instance: &Instance, cache: &HashCache) -> Result<SyncManifest> {
    let game_dir = instance.game_dir();
    // Taken first, so a change made while hashing still shows up as new to friends.
    let fingerprint = Some(fast_fingerprint(instance));
    let index = ContentIndex::load(instance).unwrap_or_default();
    let urls: HashMap<&str, &str> = index
        .entries
        .iter()
        .filter_map(|e| Some((e.file.as_str(), e.url.as_deref()?)))
        .filter(|(_, u)| public_url(u))
        .collect();
    let mut files = Vec::new();
    let mut stack = vec![game_dir.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(&game_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                // Checked with a placeholder child so skipped folders aren't walked.
                if syncable(&format!("{rel}/x")) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() || !offered(&rel) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            // One unreadable file must not stop the whole pack from syncing.
            let sha1 = match cache.sha1(&path, &meta) {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("leaving {rel} out of the shared pack: {e}");
                    continue;
                }
            };
            // An entry matches the file whether or not the owner disabled it.
            let key = rel.strip_suffix(".disabled").unwrap_or(&rel);
            files.push(SyncFile {
                url: urls.get(key).map(|u| (*u).to_owned()),
                path: rel,
                sha1,
                size: meta.len(),
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let entries = index
        .entries
        .into_iter()
        .filter(|e| {
            files
                .iter()
                .any(|f| f.path.strip_suffix(".disabled").unwrap_or(&f.path) == e.file)
        })
        .collect();
    Ok(SyncManifest {
        name: instance.config.name.clone(),
        game_version: instance.config.game_version.clone(),
        loader: instance.config.loader,
        loader_version: instance.config.loader_version.clone(),
        icon: match instance.icon_path() {
            Some(p) => Some(cache.sha1(&p, &std::fs::metadata(&p).at(&p)?)?),
            None => None,
        },
        files,
        entries,
        fingerprint,
    })
}

fn public_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https" && u.host_str().is_some_and(|h| PUBLIC_HOSTS.contains(&h))
    })
}

fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn read_share_state(instance: &Instance) -> Option<ShareState> {
    fsutil::read_json::<ShareState>(&instance.dir.join(SHARE_FILE))
        .ok()
        .flatten()
}

// ---- Owner side ----

/// The instance's read-only share token, creating one the first time it's shared.
pub fn start_sharing(instance: &Instance) -> Result<String> {
    let path = instance.dir.join(SHARE_FILE);
    let mut state = fsutil::read_json::<ShareState>(&path)?.unwrap_or(ShareState {
        token: String::new(),
        read_only: true,
        coop_token: None,
        coop: CoopPermissions::default(),
        custom_addr: None,
    });
    if state.token.len() < 16 {
        state.token = new_token();
    }
    state.read_only = true;
    fsutil::write_json_atomic(&path, &state)?;
    Ok(state.token)
}

/// Stops read-only sharing. Keeps Co-op active if it was turned on separately.
pub fn stop_sharing(instance: &Instance) -> Result<()> {
    let path = instance.dir.join(SHARE_FILE);
    let Some(mut state) = fsutil::read_json::<ShareState>(&path)? else {
        return Ok(());
    };
    state.read_only = false;
    state.token.clear();
    if state.coop_token.is_none() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).at(&path),
            _ => Ok(()),
        }
    } else {
        fsutil::write_json_atomic(&path, &state)
    }
}

/// Starts or updates Co-op building on `instance`, returning its co-op builder token.
pub fn start_coop(
    instance: &Instance,
    permissions: CoopPermissions,
    custom_addr: Option<&str>,
) -> Result<String> {
    let custom_addr = normalize_custom_addr(custom_addr)?;
    let path = instance.dir.join(SHARE_FILE);
    let mut state = fsutil::read_json::<ShareState>(&path)?.unwrap_or(ShareState {
        token: String::new(),
        read_only: false,
        coop_token: None,
        coop: permissions,
        custom_addr: None,
    });
    let token = state.coop_token.clone().unwrap_or_else(new_token);
    state.coop_token = Some(token.clone());
    state.coop = permissions;
    state.custom_addr = custom_addr;
    fsutil::write_json_atomic(&path, &state)?;
    Ok(token)
}

/// Rotates the Co-op builder token so old co-op codes stop working immediately.
pub fn regenerate_coop_token(instance: &Instance) -> Result<String> {
    let path = instance.dir.join(SHARE_FILE);
    let mut state = fsutil::read_json::<ShareState>(&path)?
        .ok_or_else(|| Error::Invalid("co-op isn't enabled on this instance".into()))?;
    if state.coop_token.is_none() {
        return Err(Error::Invalid(
            "co-op isn't enabled on this instance".into(),
        ));
    }
    let token = new_token();
    state.coop_token = Some(token.clone());
    fsutil::write_json_atomic(&path, &state)?;
    Ok(token)
}

/// Stops Co-op building. Old co-op codes stop working immediately; read-only share stays if enabled.
pub fn stop_coop(instance: &Instance) -> Result<()> {
    let path = instance.dir.join(SHARE_FILE);
    let Some(mut state) = fsutil::read_json::<ShareState>(&path)? else {
        return Ok(());
    };
    state.coop_token = None;
    if !state.read_only || state.token.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).at(&path),
            _ => Ok(()),
        }
    } else {
        fsutil::write_json_atomic(&path, &state)
    }
}

/// Whether this instance needs the sync server running (read-only OR co-op hosting).
pub fn is_shared(instance: &Instance) -> bool {
    read_share_state(instance)
        .is_some_and(|s| (s.read_only && !s.token.is_empty()) || s.coop_token.is_some())
}

/// Whether read-only "Play together" sharing is active.
pub fn is_read_only_shared(instance: &Instance) -> bool {
    read_share_state(instance).is_some_and(|s| s.read_only && !s.token.is_empty())
}

/// Whether this instance is currently hosting a Co-op building session.
pub fn is_coop_host(instance: &Instance) -> bool {
    read_share_state(instance).is_some_and(|s| s.coop_token.is_some())
}

pub fn coop_host_config(instance: &Instance) -> Option<CoopHostConfig> {
    let s = read_share_state(instance)?;
    let token = s.coop_token?;
    Some(CoopHostConfig {
        token,
        permissions: s.coop,
        custom_addr: s.custom_addr,
    })
}

/// How friends can reach this PC.
#[derive(Debug, Clone, Serialize)]
pub struct Reach {
    /// Addresses for the share code, internet first.
    pub addrs: Vec<String>,
    /// Whether the router opened the port by itself (UPnP). If not, friends outside the
    /// owner's network can only connect once the owner forwards [`PORT`].
    pub opened: bool,
}

/// Restore the same TCP mapping used when the share code was created. Keep
/// discovery and SOAP calls bounded even if the router stops responding.
async fn map_port(lan: IpAddr) -> Option<IpAddr> {
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut options = igd_next::SearchOptions::default();
        // Use the same interface for discovery and forwarding. On Windows the
        // wildcard bind can miss the router's unicast reply to multicast SSDP.
        options.bind_addr = SocketAddr::new(lan, 0);
        options.timeout = Some(Duration::from_secs(5));
        let gateway = igd_next::aio::tokio::search_gateway(options).await.ok()?;
        let local = SocketAddr::new(lan, PORT);
        let proto = igd_next::PortMappingProtocol::TCP;
        // Prefer a lease that expires when the launcher stops renewing it.
        match gateway
            .add_port(proto, PORT, local, 24 * 3600, "Elysium pack sync")
            .await
        {
            Ok(()) => {}
            Err(igd_next::AddPortError::OnlyPermanentLeasesSupported) => {
                gateway
                    .add_port(proto, PORT, local, 0, "Elysium pack sync")
                    .await
                    .ok()?;
            }
            Err(_) => return None,
        }
        gateway
            .get_external_ip()
            .await
            .ok()
            .filter(|ip| is_public(*ip))
    })
    .await
    .ok()
    .flatten()
}

/// On restart there is no Share dialog to open the router port. New shares
/// already do so in reach(). Recheck saved shares before each renewal, since
/// the listener stays up even after the user stops sharing the last pack.
pub async fn maintain_sharing(instances: InstanceManager, resuming: bool) {
    let mut delay = if resuming {
        Duration::ZERO
    } else {
        RENEW_INTERVAL
    };
    let mut previous = None;
    loop {
        tokio::time::sleep(delay).await;
        let status = refresh_shares(&instances, async || match local_ip() {
            Some(lan) => map_port(lan).await.is_some(),
            None => false,
        })
        .await;
        if status != previous {
            match status {
                Some(true) => {
                    tracing::info!("Pack sharing: router mapping confirmed for TCP {PORT}")
                }
                Some(false) => tracing::warn!(
                    "Pack sharing: automatic forwarding of TCP {PORT} unconfirmed, will retry"
                ),
                None => {}
            }
            previous = status;
        }
        delay = match status {
            Some(false) if delay != RETRY_INTERVAL => RETRY_INTERVAL,
            _ => RENEW_INTERVAL,
        };
    }
}

const RENEW_INTERVAL: Duration = Duration::from_secs(600);
const RETRY_INTERVAL: Duration = Duration::from_secs(30);

async fn refresh_shares(
    instances: &InstanceManager,
    refresh: impl AsyncFnOnce() -> bool,
) -> Option<bool> {
    if instances.list().ok()?.iter().any(is_shared) {
        Some(refresh().await)
    } else {
        None
    }
}

/// Works out the addresses friends can use, asking the router to open [`PORT`] if it can.
pub async fn reach(http: &Http) -> Reach {
    let lan = local_ip();
    let mut addrs = Vec::new();
    let mut opened = false;
    if let Some(lan) = lan
        && let Some(ip) = map_port(lan).await
    {
        addrs.push(SocketAddr::new(ip, PORT).to_string());
        opened = true;
    }
    if !opened
        && let Ok(ip) = http.get_bytes("https://api.ipify.org").await
        && let Ok(ip) = String::from_utf8_lossy(&ip).trim().parse::<IpAddr>()
    {
        addrs.push(SocketAddr::new(ip, PORT).to_string());
    }
    if let Some(lan) = lan {
        addrs.push(SocketAddr::new(lan, PORT).to_string());
    }
    Reach { addrs, opened }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (a == 100 && (64..128).contains(&b)))
        }
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unspecified()),
    }
}

/// The address this PC uses on its local network.
pub fn local_ip() -> Option<IpAddr> {
    // Connecting a UDP socket sends nothing; it only picks the outgoing interface.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:80").ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Serves every shared and co-op instance on `port` (0 picks a free one) until process exit.
pub async fn serve(instances: InstanceManager, port: u16) -> Result<u16> {
    serve_with_hub(instances, port, Arc::new(CoopHub::new())).await
}

/// Same as [`serve`], using a caller-owned [`CoopHub`] so the app can subscribe to live
/// co-op events and record host-side activity.
pub async fn serve_with_hub(
    instances: InstanceManager,
    port: u16,
    hub: Arc<CoopHub>,
) -> Result<u16> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|e| Error::Invalid(format!("couldn't open port {port} for sharing: {e}")))?;
    let port = listener.local_addr().at("sync server")?.port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let (instances, hub) = (instances.clone(), Arc::clone(&hub));
            tokio::spawn(async move {
                let mut stream = stream;
                if let Err(e) = handle(&mut stream, &instances, &hub).await {
                    tracing::warn!("sync request failed: {e}");
                    if !matches!(e, Error::Io { .. }) {
                        let _ =
                            respond(&mut stream, 500, "text/plain", e.to_string().as_bytes()).await;
                    }
                }
            });
        }
    });
    Ok(port)
}

struct ParsedHead {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    leftover: Vec<u8>,
}

async fn read_head(stream: &mut TcpStream) -> Result<Option<ParsedHead>> {
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    let mut len = 0;
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf[len..]))
            .await
            .map_err(|_| Error::Invalid("request timed out".into()))?
            .at("sync request")?;
        if n == 0 {
            return Ok(None);
        }
        len += n;
        if let Some(pos) = buf[..len].windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if len == buf.len() {
            respond(stream, 431, "text/plain", b"headers too large").await?;
            return Ok(None);
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("").to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    if headers
        .get("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .at("sync continue")?;
    }
    let leftover = buf[header_end + 4..len].to_vec();
    Ok(Some(ParsedHead {
        method,
        target,
        headers,
        leftover,
    }))
}

async fn read_body_bytes(
    stream: &mut TcpStream,
    leftover: Vec<u8>,
    content_length: usize,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if content_length > max_bytes {
        return Err(Error::Invalid("request body too large".into()));
    }
    let mut out = Vec::with_capacity(content_length);
    let take = leftover.len().min(content_length);
    out.extend_from_slice(&leftover[..take]);
    let mut buf = [0u8; 8192];
    while out.len() < content_length {
        let want = (content_length - out.len()).min(buf.len());
        let n = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut buf[..want]))
            .await
            .map_err(|_| Error::Invalid("request body timed out".into()))?
            .at("sync request body")?;
        if n == 0 {
            return Err(Error::Invalid("unexpected end of request body".into()));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

async fn stream_body_to_temp(
    stream: &mut TcpStream,
    leftover: &[u8],
    content_length: u64,
    tmp_path: &Path,
) -> Result<String> {
    use sha1::{Digest, Sha1};
    if let Some(parent) = tmp_path.parent() {
        tokio::fs::create_dir_all(parent).await.at(parent)?;
    }
    let mut file = tokio::fs::File::create(tmp_path).await.at(tmp_path)?;
    let mut hasher = Sha1::new();
    let mut written: u64 = 0;

    let initial = (leftover.len() as u64).min(content_length) as usize;
    if initial > 0 {
        file.write_all(&leftover[..initial]).await.at(tmp_path)?;
        hasher.update(&leftover[..initial]);
        written += initial as u64;
    }

    let mut buf = vec![0u8; 64 * 1024];
    while written < content_length {
        let want = ((content_length - written) as usize).min(buf.len());
        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut buf[..want]))
            .await
            .map_err(|_| Error::Invalid("upload timed out".into()))?
            .at("sync upload")?;
        if n == 0 {
            return Err(Error::Invalid("upload disconnected early".into()));
        }
        file.write_all(&buf[..n]).await.at(tmp_path)?;
        hasher.update(&buf[..n]);
        written += n as u64;
    }
    file.flush().await.at(tmp_path)?;
    drop(file);
    Ok(fsutil::hex(&hasher.finalize()))
}

enum AuthMatch {
    ReadOnly(Instance),
    Coop(Instance, CoopPermissions),
}

fn find_by_token(instances: &InstanceManager, token: &str) -> Option<AuthMatch> {
    for inst in instances.list().unwrap_or_default() {
        let Some(state) = read_share_state(&inst) else {
            continue;
        };
        if let Some(ct) = state.coop_token.as_deref()
            && constant_eq(ct, token)
        {
            return Some(AuthMatch::Coop(inst, state.coop));
        }
        if state.read_only && !state.token.is_empty() && constant_eq(&state.token, token) {
            return Some(AuthMatch::ReadOnly(inst));
        }
    }
    None
}

async fn handle(stream: &mut TcpStream, instances: &InstanceManager, hub: &CoopHub) -> Result<()> {
    let Some(head) = read_head(stream).await? else {
        return Ok(());
    };
    let Ok(url) = url::Url::parse(&format!("http://pack{}", head.target)) else {
        return respond(stream, 400, "text/plain", b"bad request").await;
    };
    let segs: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    if !head.target.starts_with('/') || segs.len() < 3 || segs[0] != "v1" {
        return respond(stream, 404, "text/plain", b"not found").await;
    }
    let token = segs[1];
    let mut auth = find_by_token(instances, token);
    // Windows refuses reads of a settings file for a moment while it's being replaced.
    for _ in 0..3 {
        if auth.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        auth = find_by_token(instances, token);
    }
    let Some(auth) = auth else {
        return respond(stream, 404, "text/plain", b"this pack isn't shared anymore").await;
    };

    // Read-only routes (accessible to both ReadOnly and Coop tokens).
    if segs.len() == 3 && head.method == "GET" {
        let instance = match &auth {
            AuthMatch::ReadOnly(i) | AuthMatch::Coop(i, _) => i,
        };
        return match segs[2] {
            "manifest" => {
                let inst = instance.clone();
                let manifest = tokio::task::block_in_place(|| build_manifest(&inst, &hub.cache))?;
                let json = serde_json::to_vec(&manifest).map_err(|source| Error::Json {
                    context: "sync manifest".into(),
                    source,
                })?;
                respond(stream, 200, "application/json", &json).await
            }
            "icon" => match instance.icon_path().map(std::fs::read) {
                Some(Ok(bytes)) => respond(stream, 200, "application/octet-stream", &bytes).await,
                _ => respond(stream, 404, "text/plain", b"no picture").await,
            },
            "file" => {
                let rel = query_param(&url, "p").unwrap_or_default();
                let game_dir = instance.game_dir();
                let path = offered(&rel)
                    .then(|| safe_join(&game_dir, &rel).ok())
                    .flatten()
                    .and_then(|p| {
                        let canon_root = std::fs::canonicalize(&game_dir).ok()?;
                        let canon_file = std::fs::canonicalize(&p).ok()?;
                        (canon_file.starts_with(&canon_root) && canon_file.is_file())
                            .then_some(canon_file)
                    });
                let Some(path) = path else {
                    return respond(stream, 404, "text/plain", b"no such file").await;
                };
                let mut file = tokio::fs::File::open(&path).await.at(&path)?;
                let size = file.metadata().await.at(&path)?.len();
                // The downloader resumes with a single open-ended byte range.
                let offset = head
                    .headers
                    .get("range")
                    .and_then(|h| {
                        h.strip_prefix("bytes=")?
                            .strip_suffix('-')?
                            .parse::<u64>()
                            .ok()
                    })
                    .filter(|&n| n < size);
                let status = if let Some(n) = offset {
                    file.seek(std::io::SeekFrom::Start(n)).await.at(&path)?;
                    format!(
                        "206 Partial Content\r\nContent-Range: bytes {n}-{}/{size}",
                        size - 1
                    )
                } else {
                    "200 OK".to_owned()
                };
                let left = size - offset.unwrap_or(0);
                stream.write_all(format!("HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nContent-Length: {left}\r\nConnection: close\r\n\r\n").as_bytes()).await.at("sync response")?;
                tokio::io::copy(&mut file.take(left), stream)
                    .await
                    .at(&path)?;
                stream.shutdown().await.ok();
                Ok(())
            }
            _ => respond(stream, 404, "text/plain", b"not found").await,
        };
    }

    // Co-op routes require a Coop token.
    if segs.len() == 4 && segs[2] == "coop" {
        let AuthMatch::Coop(instance, perms) = auth else {
            return respond(stream, 403, "text/plain", b"this share code is read-only").await;
        };
        let actor = sanitize_actor(
            head.headers
                .get("x-actor")
                .map(String::as_str)
                .unwrap_or("Friend"),
        );
        return handle_coop(stream, &head, &url, segs[3], &instance, perms, &actor, hub).await;
    }

    respond(stream, 404, "text/plain", b"not found").await
}

#[allow(clippy::too_many_arguments)]
async fn handle_coop(
    stream: &mut TcpStream,
    head: &ParsedHead,
    url: &url::Url,
    route: &str,
    instance: &Instance,
    perms: CoopPermissions,
    actor: &str,
    hub: &CoopHub,
) -> Result<()> {
    // Lets the friend tell whether anything else changed since their last sync.
    let before = if head.method == "GET" {
        String::new()
    } else {
        tokio::task::block_in_place(|| fast_fingerprint(instance))
    };
    match (head.method.as_str(), route) {
        ("GET", "status") => {
            let inst = instance.clone();
            let fingerprint = tokio::task::block_in_place(|| fast_fingerprint(&inst));
            let status = CoopStatus {
                rev: hub.rev(),
                fingerprint,
                name: instance.config.name.clone(),
                game_version: instance.config.game_version.clone(),
                loader: instance.config.loader,
                loader_version: instance.config.loader_version.clone(),
                permissions: perms,
                events: hub.events_for(&instance.id),
            };
            respond_json(stream, 200, &status).await
        }
        ("PUT", "file") => {
            let rel = query_param(url, "p").unwrap_or_default();
            let kind = match classify_coop_path(&rel) {
                Ok(k) => k,
                Err(e) => {
                    return respond(stream, 400, "text/plain", e.to_string().as_bytes()).await;
                }
            };
            if kind == CoopTargetKind::ModOrPack && !perms.allow_mods {
                return respond(
                    stream,
                    403,
                    "text/plain",
                    b"The host has disabled mod changes for this co-op session",
                )
                .await;
            }
            if kind == CoopTargetKind::Config && !perms.allow_configs {
                return respond(
                    stream,
                    403,
                    "text/plain",
                    b"The host has disabled config changes for this co-op session",
                )
                .await;
            }
            let Some(cl) = head
                .headers
                .get("content-length")
                .and_then(|v| v.parse::<u64>().ok())
            else {
                return respond(stream, 411, "text/plain", b"missing Content-Length").await;
            };
            let max_bytes = match kind {
                CoopTargetKind::ModOrPack => MAX_MOD_UPLOAD_BYTES,
                CoopTargetKind::Config => MAX_CONFIG_BYTES,
            };
            if cl > max_bytes {
                return respond(stream, 413, "text/plain", b"file is too large").await;
            }
            let game_dir = instance.game_dir();
            let dest = match safe_join(&game_dir, &rel) {
                Ok(p) => p,
                Err(e) => {
                    return respond(stream, 400, "text/plain", e.to_string().as_bytes()).await;
                }
            };
            // Refuse symlinks along the path.
            if has_symlink_component(&game_dir, &rel) {
                return respond(stream, 400, "text/plain", b"refusing symlink target").await;
            }

            let existed = dest.is_file();
            let force = head.headers.get("x-force").is_some_and(|v| v == "1");
            if !force && let Some(base_sha1) = head.headers.get("x-base-sha1") {
                if base_sha1.eq_ignore_ascii_case("none") && existed {
                    let current_sha1 = fsutil::sha1_file(&dest).unwrap_or_default();
                    let current_content = (kind == CoopTargetKind::Config)
                        .then(|| std::fs::read_to_string(&dest).ok())
                        .flatten();
                    return respond_json(
                        stream,
                        409,
                        &serde_json::json!({
                            "error": "file already exists on host",
                            "current_sha1": current_sha1,
                            "current_content": current_content,
                        }),
                    )
                    .await;
                } else if !base_sha1.eq_ignore_ascii_case("none") && existed {
                    let current_sha1 = fsutil::sha1_file(&dest).unwrap_or_default();
                    if !current_sha1.eq_ignore_ascii_case(base_sha1) {
                        let current_content = (kind == CoopTargetKind::Config)
                            .then(|| std::fs::read_to_string(&dest).ok())
                            .flatten();
                        return respond_json(
                            stream,
                            409,
                            &serde_json::json!({
                                "error": "file changed on host",
                                "current_sha1": current_sha1,
                                "current_content": current_content,
                            }),
                        )
                        .await;
                    }
                }
            }

            // Take a safety restore point on the host before remote modifications.
            let inst_snap = instance.clone();
            let actor_snap = actor.to_owned();
            tokio::task::block_in_place(|| {
                let _ = crate::snapshot::take(&inst_snap, &format!("Co-op edit by {actor_snap}"));
            });

            let tmp = dest.with_file_name(format!(
                ".coop-{}-{}.tmp",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            let sha1 = match stream_body_to_temp(stream, &head.leftover, cl, &tmp).await {
                Ok(h) => h,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return respond(stream, 400, "text/plain", e.to_string().as_bytes()).await;
                }
            };

            if kind == CoopTargetKind::Config {
                let valid_text = tokio::task::block_in_place(|| {
                    std::fs::read(&tmp)
                        .ok()
                        .is_some_and(|b| !b.contains(&0) && std::str::from_utf8(&b).is_ok())
                });
                if !valid_text {
                    let _ = std::fs::remove_file(&tmp);
                    return respond(
                        stream,
                        400,
                        "text/plain",
                        b"config files must be valid UTF-8 text",
                    )
                    .await;
                }
            }

            // Metadata for mods installed from Modrinth / CurseForge.
            let base_rel = rel.strip_suffix(".disabled").unwrap_or(&rel).to_owned();
            let meta = (kind == CoopTargetKind::ModOrPack)
                .then(|| head.headers.get("x-content-meta"))
                .flatten()
                .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
                .and_then(|b| serde_json::from_slice::<ContentEntry>(&b).ok())
                .map(|mut entry| {
                    entry.file = base_rel.clone();
                    entry.sha1 = Some(sha1.clone());
                    entry
                });
            // The jar this one replaces goes first: two versions of a mod crash the game.
            if kind == CoopTargetKind::ModOrPack
                && let Err(e) = content_install::clear_replaced(instance, &rel, meta.as_ref())
            {
                let _ = std::fs::remove_file(&tmp);
                return respond(
                    stream,
                    409,
                    "text/plain",
                    format!(
                        "Couldn't replace the old version on host (is Minecraft running?): {e}"
                    )
                    .as_bytes(),
                )
                .await;
            }

            if let Err(e) = std::fs::rename(&tmp, &dest) {
                let _ = std::fs::remove_file(&tmp);
                return respond(
                    stream,
                    409,
                    "text/plain",
                    format!("Couldn't save file on host (is Minecraft running?): {e}").as_bytes(),
                )
                .await;
            }

            let detail = meta.as_ref().map(|m| m.title.clone());
            if let Some(entry) = meta {
                let _ = content_install::upsert_entry(instance, entry);
            }

            let action = if existed {
                CoopAction::Updated
            } else {
                CoopAction::Added
            };
            hub.record(&instance.id, actor, action, &rel, detail);
            let inst = instance.clone();
            let fingerprint = tokio::task::block_in_place(|| fast_fingerprint(&inst));
            respond_json(
                stream,
                200,
                &serde_json::json!({
                    "sha1": sha1,
                    "size": cl,
                    "rev": hub.rev(),
                    "fingerprint": fingerprint,
                    "before": before,
                }),
            )
            .await
        }
        ("DELETE", "file") => {
            let rel = query_param(url, "p").unwrap_or_default();
            let kind = match classify_coop_path(&rel) {
                Ok(k) => k,
                Err(e) => {
                    return respond(stream, 400, "text/plain", e.to_string().as_bytes()).await;
                }
            };
            if kind == CoopTargetKind::ModOrPack && !perms.allow_mods {
                return respond(
                    stream,
                    403,
                    "text/plain",
                    b"The host has disabled mod changes for this co-op session",
                )
                .await;
            }
            if kind == CoopTargetKind::Config && !perms.allow_configs {
                return respond(
                    stream,
                    403,
                    "text/plain",
                    b"The host has disabled config changes for this co-op session",
                )
                .await;
            }
            let inst_snap = instance.clone();
            let actor_snap = actor.to_owned();
            tokio::task::block_in_place(|| {
                let _ = crate::snapshot::take(&inst_snap, &format!("Co-op edit by {actor_snap}"));
            });

            let res = match kind {
                CoopTargetKind::ModOrPack => {
                    let base = rel.strip_suffix(".disabled").unwrap_or(&rel);
                    content_install::remove(instance, base)
                }
                CoopTargetKind::Config => configs::delete(instance, &rel),
            };
            if let Err(e) = res {
                return respond(
                    stream,
                    409,
                    "text/plain",
                    format!("Couldn't remove file on host (is Minecraft running?): {e}").as_bytes(),
                )
                .await;
            }
            hub.record(&instance.id, actor, CoopAction::Removed, &rel, None);
            let inst = instance.clone();
            let fingerprint = tokio::task::block_in_place(|| fast_fingerprint(&inst));
            respond_json(
                stream,
                200,
                &serde_json::json!({
                    "rev": hub.rev(),
                    "fingerprint": fingerprint,
                    "before": before,
                }),
            )
            .await
        }
        ("POST", "toggle") => {
            if !perms.allow_mods {
                return respond(
                    stream,
                    403,
                    "text/plain",
                    b"The host has disabled mod changes for this co-op session",
                )
                .await;
            }
            let cl = head
                .headers
                .get("content-length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let body = match read_body_bytes(stream, head.leftover.clone(), cl, MAX_JSON_BODY_BYTES)
                .await
            {
                Ok(b) => b,
                Err(e) => {
                    return respond(stream, 400, "text/plain", e.to_string().as_bytes()).await;
                }
            };
            #[derive(Deserialize)]
            struct ToggleReq {
                file: String,
                enabled: bool,
            }
            let Ok(req) = serde_json::from_slice::<ToggleReq>(&body) else {
                return respond(stream, 400, "text/plain", b"invalid toggle request").await;
            };
            if classify_coop_path(&req.file).ok() != Some(CoopTargetKind::ModOrPack) {
                return respond(stream, 400, "text/plain", b"not a mod or pack file").await;
            }
            if let Err(e) = content_install::set_enabled(instance, &req.file, req.enabled) {
                return respond(
                    stream,
                    409,
                    "text/plain",
                    format!("Couldn't toggle on host: {e}").as_bytes(),
                )
                .await;
            }
            hub.record(
                &instance.id,
                actor,
                if req.enabled {
                    CoopAction::Enabled
                } else {
                    CoopAction::Disabled
                },
                &req.file,
                None,
            );
            let inst = instance.clone();
            let fingerprint = tokio::task::block_in_place(|| fast_fingerprint(&inst));
            respond_json(
                stream,
                200,
                &serde_json::json!({
                    "rev": hub.rev(),
                    "fingerprint": fingerprint,
                    "before": before,
                }),
            )
            .await
        }
        _ => respond(stream, 404, "text/plain", b"not found").await,
    }
}

fn has_symlink_component(root: &Path, rel: &str) -> bool {
    let mut cur = root.to_owned();
    for seg in rel.split('/') {
        cur.push(seg);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn query_param(url: &url::Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

async fn respond(stream: &mut TcpStream, status: u16, kind: &str, body: &[u8]) -> Result<()> {
    let reason = status_reason(status);
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .at("sync response")?;
    stream.write_all(body).await.at("sync response")?;
    stream.shutdown().await.ok();
    // Closing with unread upload data resets the connection on Windows, and the friend
    // would see "connection reset" instead of the reason. Read what's left first.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let mut sink = vec![0u8; 64 * 1024];
        while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
    })
    .await;
    Ok(())
}

async fn respond_json<T: Serialize>(stream: &mut TcpStream, status: u16, value: &T) -> Result<()> {
    let json = serde_json::to_vec(value).map_err(|source| Error::Json {
        context: "coop response".into(),
        source,
    })?;
    respond(stream, status, "application/json", &json).await
}

// ---- Friend / Co-op guest side ----

/// Whether this instance follows someone else's pack (read-only OR co-op).
pub fn is_synced(instance: &Instance) -> bool {
    instance.dir.join(SYNC_FILE).is_file()
}

const PENDING: &str = "sync-incomplete";

/// Never expose the share token or signed URL in the launch dialog.
pub fn sync_error_detail(e: Error) -> String {
    let name = |url: &url::Url| query_param(url, "p").unwrap_or_else(|| "shared pack".into());
    match e {
        Error::Http(err) => {
            let file = err.url().map(name).unwrap_or_else(|| "shared pack".into());
            let cause = if let Some(status) = err.status() {
                status.to_string()
            } else if err.is_timeout() {
                "connection timed out".into()
            } else if err.is_connect() {
                "could not connect to the host".into()
            } else {
                "transfer interrupted".into()
            };
            format!("Download failed for {file} ({cause}).")
        }
        Error::Io { path, source } => format!(
            "File error for {} ({source})",
            path.file_name().unwrap_or_default().to_string_lossy()
        ),
        Error::Checksum { url, .. } => {
            let file = url::Url::parse(&url)
                .ok()
                .as_ref()
                .map(name)
                .unwrap_or_else(|| "shared pack".into());
            format!("{file} failed verification. Retry after the host finishes updating.")
        }
        other => other.to_string(),
    }
}

/// Check only on failure, so normal launches never rehash the entire pack.
pub fn can_launch_cached(instance: &Instance) -> bool {
    // 0.1.27 created an empty marker even when no files had changed.
    // Only a new interrupted install is known to be mid-commit.
    if std::fs::read(instance.dir.join(PENDING)).is_ok_and(|v| !v.is_empty()) {
        return false;
    }
    let Ok(Some(state)) = fsutil::read_json::<SyncState>(&instance.dir.join(SYNC_FILE)) else {
        return false;
    };
    let game = instance.game_dir();
    (state.last_fingerprint.is_some() || !state.files.is_empty())
        && state
            .files
            .iter()
            .filter(|(path, _)| path.starts_with("mods/"))
            .all(|(path, hash)| {
                safe_join(&game, path)
                    .is_ok_and(|p| fsutil::sha1_file(&p).is_ok_and(|h| h == *hash))
            })
}

/// Whether this instance joined a friend's Co-op building session.
pub fn is_coop_guest(instance: &Instance) -> bool {
    fsutil::read_json::<SyncState>(&instance.dir.join(SYNC_FILE))
        .ok()
        .flatten()
        .and_then(|s| s.code)
        .is_some_and(|c| c.role == ShareRole::Coop)
}

fn load_coop_state(instance: &Instance) -> Result<(SyncState, ShareCode)> {
    let state: SyncState = fsutil::read_json(&instance.dir.join(SYNC_FILE))?.unwrap_or_default();
    let Some(code) = state.code.clone() else {
        return Err(Error::Invalid(
            "this instance isn't connected to co-op".into(),
        ));
    };
    if code.role != ShareRole::Coop {
        return Err(Error::Invalid(
            "this pack was joined as read-only; ask the host for a Co-op builder code".into(),
        ));
    }
    Ok((state, code))
}

fn save_sync_state(instance: &Instance, state: &SyncState) -> Result<()> {
    fsutil::write_json_atomic(&instance.dir.join(SYNC_FILE), state)
}

pub fn coop_set_actor(instance: &Instance, actor: &str) -> Result<String> {
    let (mut state, _) = load_coop_state(instance)?;
    let clean = sanitize_actor(actor);
    state.actor = Some(clean.clone());
    save_sync_state(instance, &state)?;
    Ok(clean)
}

/// One lock per joined instance, so pulls and pushes never overwrite each other's record
/// of what is in sync.
fn sync_lock(instance: &Instance) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: Mutex<Option<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        locks
            .get_or_insert_default()
            .entry(instance.dir.clone())
            .or_default(),
    )
}

/// Whether anything answers at `addr`. Checked first so a dead address is skipped quickly
/// while a slow answer (a big pack being hashed) still gets time.
async fn reachable(addr: &str) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// Client for talking to the owner's PC. Unlike [`Http`] it has no limit on silence: hashing
/// a big pack or uploading a jar over a slow line can go a minute without a reply.
fn peer() -> &'static reqwest::Client {
    static PEER: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    PEER.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
            .unwrap_or_default()
    })
}

/// Upload time limit that allows for slow home connections (at least 64 KB/s).
fn upload_timeout(bytes: usize) -> Duration {
    Duration::from_secs(90 + bytes as u64 / (64 * 1024))
}

/// Names may have any letters; plain header strings only allow ASCII.
fn actor_header(actor: &str) -> reqwest::header::HeaderValue {
    reqwest::header::HeaderValue::from_bytes(actor.as_bytes())
        .unwrap_or_else(|_| reqwest::header::HeaderValue::from_static("Friend"))
}

/// Records the host's state after one of our edits. If the host had other changes we
/// haven't pulled yet, the old value stays so the next check still sees them.
fn note_pushed(state: &mut SyncState, reply: &serde_json::Value) {
    let get = |k: &str| reply.get(k).and_then(|x| x.as_str());
    if let (Some(before), Some(after)) = (get("before"), get("fingerprint"))
        && state.last_fingerprint.as_deref() == Some(before)
    {
        state.last_fingerprint = Some(after.to_owned());
    }
}

/// Whether a file can be pushed to a co-op host (data packs live in a world and can't).
pub fn coop_pushable(rel: &str) -> bool {
    classify_coop_path(rel).is_ok()
}

/// Takes back files that couldn't be pushed, so the friend's copy keeps matching the host.
/// The next sync restores anything they had replaced.
pub async fn coop_rollback(instance: &Instance, files: &[String]) -> Result<()> {
    let lock = sync_lock(instance);
    let _guard = lock.lock().await;
    for f in files {
        content_install::remove(instance, f)?;
    }
    let (mut state, _) = load_coop_state(instance)?;
    state.last_fingerprint = Some(String::new());
    save_sync_state(instance, &state)
}

/// Fetches the owner's manifest from the first address that answers.
async fn fetch(code: &ShareCode) -> Result<(String, SyncManifest)> {
    let mut last = None;
    let mut gone = false;
    for addr in &code.addrs {
        if !reachable(addr).await {
            last = Some("no answer".into());
            continue;
        }
        let url = format!("http://{addr}/v1/{}/manifest", code.token);
        // The first request after the owner starts Elysium hashes the whole pack.
        let r = tokio::time::timeout(Duration::from_secs(300), async {
            let resp = peer().get(&url).send().await?;
            let status = resp.status();
            if !status.is_success() {
                return Ok((status, None));
            }
            Ok::<_, reqwest::Error>((status, Some(resp.json::<SyncManifest>().await?)))
        })
        .await;
        match r {
            Ok(Ok((_, Some(manifest)))) => return Ok((addr.clone(), manifest)),
            // Could be someone else's Elysium at the same LAN address; try the others.
            Ok(Ok((status, None))) if status == reqwest::StatusCode::NOT_FOUND => gone = true,
            Ok(Ok((status, None))) => last = Some(format!("the owner's PC answered {status}")),
            Ok(Err(e)) => last = Some(e.without_url().to_string()),
            Err(_) => last = Some("no answer".into()),
        }
    }
    if gone {
        return Err(Error::Invalid(format!(
            "{} isn't shared anymore. Ask for a new share code.",
            code.name
        )));
    }
    Err(Error::Invalid(format!(
        "couldn't reach the PC sharing {}. It needs Elysium open, and port {PORT} reachable from \
         your network ({})",
        code.name,
        last.unwrap_or_default()
    )))
}

/// [`fetch`], asking a few more times while joining, when a blip would lose the install.
async fn fetch_with(
    http: &Http,
    code: &ShareCode,
    progress: &Progress,
) -> Result<(String, SyncManifest)> {
    let mut tries = if http.is_patient() { 4 } else { 1 };
    loop {
        tries -= 1;
        progress.check()?;
        let request = fetch(code);
        tokio::pin!(request);
        let result = loop {
            tokio::select! {
                r = &mut request => break r,
                _ = tokio::time::sleep(Duration::from_millis(200)) => progress.check()?,
            }
        };
        progress.check()?;
        match result {
            Err(e) if tries > 0 => tracing::info!("asking for the pack again: {e}"),
            r => return r,
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Creates an instance that follows a shared pack (or joins a Co-op build), then syncs it.
pub async fn join(
    http: &Http,
    instances: &InstanceManager,
    code: &str,
    concurrency: usize,
    progress: Arc<Progress>,
) -> Result<String> {
    join_with_actor(http, instances, code, None, concurrency, progress).await
}

/// Same as [`join`], recording the builder's display name for Co-op activity logs.
pub async fn join_with_actor(
    http: &Http,
    instances: &InstanceManager,
    code: &str,
    actor: Option<&str>,
    concurrency: usize,
    progress: Arc<Progress>,
) -> Result<String> {
    let code = ShareCode::decode(code)?;
    let source_tag = if code.role == ShareRole::Coop {
        "coop"
    } else {
        "sync"
    };
    progress.set_stage(format!("Connecting to {}", code.name), 0);
    let (_, manifest) = fetch_with(http, &code, &progress).await?;
    let instance = instances.create_with(
        &manifest.name,
        &manifest.game_version,
        manifest.loader,
        manifest.loader_version.clone(),
    )?;
    crate::resume::begin(&instance)?;
    let instance = instances.update(&instance.id, |c| {
        c.pack = Some(PackOrigin {
            source: source_tag.into(),
            project_id: None,
            version_id: None,
            name: manifest.name.clone(),
        });
    })?;
    fsutil::write_json_atomic(
        &instance.dir.join(SYNC_FILE),
        &SyncState {
            code: Some(code),
            actor: actor.map(sanitize_actor),
            ..Default::default()
        },
    )?;
    if let Err(e) = sync(http, instances, &instance.id, concurrency, progress).await {
        crate::resume::discard(instances, &instance, &e);
        return Err(e);
    }
    crate::resume::finish(instances, &instance)?;
    Ok(instance.id)
}

/// What a sync changed.
#[derive(Debug, Default, Clone, Serialize)]
pub struct SyncReport {
    pub updated: usize,
    pub removed: usize,
}

/// Brings a synced or co-op instance up to date with the owner's pack.
pub async fn sync(
    http: &Http,
    instances: &InstanceManager,
    id: &str,
    concurrency: usize,
    progress: Arc<Progress>,
) -> Result<SyncReport> {
    let lock = sync_lock(&instances.get(id)?);
    let _guard = lock.lock().await;
    // Import, Play and Sync Now must tolerate the same network interruptions.
    let http = http.patient();
    let mut attempt = 0;
    loop {
        let last = attempt == 2;
        match sync_once(
            &http,
            instances,
            id,
            concurrency,
            last,
            Arc::clone(&progress),
        )
        .await
        {
            // The owner changed a file after sending the list: ask for a new list.
            Err(e) if !last && changed_underneath(&e) => {
                attempt += 1;
                tracing::info!("the pack changed during a sync, starting over: {e}");
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
            r => return r,
        }
    }
}

fn changed_underneath(e: &Error) -> bool {
    match e {
        Error::Checksum { .. } => true,
        Error::Http(e) => e.status() == Some(reqwest::StatusCode::NOT_FOUND),
        _ => false,
    }
}

/// One pass. The game rewrites configs and the like while the owner plays, so on the
/// `last` try such files are left for the next sync instead of failing the whole pack.
/// Mods still have to match.
async fn sync_once(
    http: &Http,
    instances: &InstanceManager,
    id: &str,
    concurrency: usize,
    last: bool,
    progress: Arc<Progress>,
) -> Result<SyncReport> {
    let instance = instances.get(id)?;
    let state_path = instance.dir.join(SYNC_FILE);
    let mut state: SyncState = fsutil::read_json(&state_path)?.unwrap_or_default();
    let Some(mut code) = state.code.clone() else {
        return Ok(SyncReport::default());
    };
    progress.set_stage(format!("Checking {} for changes", code.name), 0);
    let (addr, manifest) = fetch_with(http, &code, &progress).await?;
    // Try the address that worked first next time.
    code.addrs.retain(|a| *a != addr);
    code.addrs.insert(0, addr.clone());

    // Persist across restarts. Once mutations begin, only a complete sync clears this.
    let pending = instance.dir.join(PENDING);
    let interrupted = pending.exists();
    let last_sync = std::fs::metadata(&state_path)
        .and_then(|m| m.modified())
        .ok();
    let game_dir = instance.game_dir();
    // First imports already have an isolated instance and their own resume store.
    let staging = instance.dir.join("sync-staging");
    let updating = !state.files.is_empty() || state.last_fingerprint.is_some();
    let download_dir = if updating { &staging } else { &game_dir };
    let mut replacements = Vec::new();
    let mut public_tasks = Vec::new();
    let mut direct_tasks = Vec::new();
    let mut kept = std::collections::HashSet::new();
    for f in &manifest.files {
        if !syncable(&f.path) {
            continue;
        }
        let dest = safe_join(&game_dir, &f.path)?;
        let synced = state.files.get(&f.path);
        if keeps_own(&f.path, &dest, synced, code.role) {
            kept.insert(f.path.as_str());
            continue;
        }
        let current = synced == Some(&f.sha1)
            && std::fs::metadata(&dest).is_ok_and(|m| {
                if m.len() != f.size {
                    return false;
                }
                // A manual replacement or interrupted update can leave a same-size old JAR.
                let unchanged = matches!((last_sync, m.modified()), (Some(t), Ok(mt)) if mt < t);
                !f.path.starts_with("mods/")
                    || (!interrupted && unchanged)
                    || fsutil::sha1_file(&dest).is_ok_and(|h| h == f.sha1)
            });
        // 0.1.27 could put a new JAR in place without saving its hash.
        // Recover that work without downloading it again on a weak connection.
        if current
            || (interrupted
                && synced != Some(&f.sha1)
                && f.path.starts_with("mods/")
                && fsutil::sha1_file(&dest).is_ok_and(|h| h == f.sha1))
        {
            continue;
        }
        let target = safe_join(download_dir, &f.path)?;
        if updating {
            replacements.push((target.clone(), dest));
        }
        let dest = target;
        let p: String = url::form_urlencoded::byte_serialize(f.path.as_bytes()).collect();
        let owner_url = format!("http://{addr}/v1/{}/file?p={p}", code.token);
        match &f.url {
            Some(u) if public_url(u) => public_tasks.push((
                DownloadTask::new(u.clone(), &dest)
                    .sha1(Some(f.sha1.clone()))
                    .size(Some(f.size)),
                DownloadTask::new(owner_url, &dest)
                    .sha1(Some(f.sha1.clone()))
                    .size(Some(f.size)),
            )),
            _ => direct_tasks.push(
                DownloadTask::new(owner_url, &dest)
                    .sha1(Some(f.sha1.clone()))
                    .size(Some(f.size)),
            ),
        }
    }
    let updated = public_tasks.len() + direct_tasks.len();
    progress.set_stage(format!("Syncing {}", code.name), 0);
    crate::resume::reuse(instances, &direct_tasks);
    if !public_tasks.is_empty() {
        let cdn: Vec<DownloadTask> = public_tasks.iter().map(|(t, _)| t.clone()).collect();
        crate::resume::reuse(instances, &cdn);
        if let Err(e) = http
            .download_all(cdn, concurrency, Verify::Hash, Arc::clone(&progress))
            .await
        {
            if matches!(e, Error::Cancelled) {
                return Err(e);
            }
            tracing::warn!("public CDN download failed during sync, falling back to host: {e}");
            // Any file still missing or invalid after CDN failure will be pulled from the owner.
            direct_tasks.extend(public_tasks.into_iter().map(|(_, fallback)| fallback));
        }
    }
    let mut skipped = Vec::new();
    if !direct_tasks.is_empty() {
        let mods = download_dir.join("mods");
        let concurrency = concurrency.clamp(1, 2);
        let (needed, rest): (Vec<_>, Vec<_>) = direct_tasks
            .into_iter()
            .partition(|t| t.path.starts_with(&mods));
        let owner = http.direct();
        owner
            .download_all(needed, concurrency, Verify::Hash, Arc::clone(&progress))
            .await?;
        // Everything else is fetched before starting over, so a new try has little left.
        skipped = owner
            .download_all_but(
                rest,
                concurrency,
                Verify::Hash,
                Arc::clone(&progress),
                changed_underneath,
            )
            .await?;
        if !skipped.is_empty() && !last {
            return Err(Error::Checksum {
                url: format!("{} file(s) in {}", skipped.len(), code.name),
                expected: "the listed version".into(),
                actual: "a newer one".into(),
            });
        }
    }

    progress.check()?;
    // The owner's picture. `set_icon` checks it's a real image of sensible size.
    if manifest.icon != state.icon {
        match &manifest.icon {
            Some(_) => {
                let bytes = http
                    .direct()
                    .get_bytes(&format!("http://{addr}/v1/{}/icon", code.token))
                    .await?;
                instances.set_icon(id, &bytes)?;
            }
            None => {
                instances.clear_icon(id)?;
            }
        }
        state.icon = manifest.icon.clone();
    }

    progress.check()?;
    std::fs::write(&pending, b"applying").map_err(|source| Error::Io {
        path: pending.clone(),
        source,
    })?;
    let c = &instance.config;
    if c.game_version != manifest.game_version
        || c.loader != manifest.loader
        || c.loader_version != manifest.loader_version
    {
        instances.update(id, |c| {
            c.game_version = manifest.game_version.clone();
            c.loader = manifest.loader;
            c.loader_version = manifest.loader_version.clone();
        })?;
    }

    for (source, dest) in replacements {
        if skipped.contains(&source) {
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).at(parent)?;
        }
        std::fs::rename(&source, &dest).at(&dest)?;
    }
    // Files the owner removed. Files the player added themselves are left alone.
    let keep: std::collections::HashSet<&str> =
        manifest.files.iter().map(|f| f.path.as_str()).collect();
    let mut removed = 0;
    // Files in use (the game is running) stay on the list and go on a later sync.
    let mut stuck = Vec::new();
    for (path, sha1) in state
        .files
        .iter()
        .filter(|(p, _)| !keep.contains(p.as_str()) && syncable(p))
    {
        let Ok(full) = safe_join(&game_dir, path) else {
            continue;
        };
        if keeps_own(path, &full, Some(sha1), code.role) {
            continue;
        }
        match std::fs::remove_file(&full) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!("couldn't remove {path} yet: {e}");
                if path.starts_with("mods/") {
                    return Err(Error::Io {
                        path: full,
                        source: e,
                    });
                }
                stuck.push((path.clone(), sha1.clone()));
            }
        }
    }

    // The content list: the owner's entries for synced files, plus the player's own.
    let mut index = ContentIndex::load(&instance).unwrap_or_default();
    let synced_before: std::collections::HashSet<&str> = state
        .files
        .keys()
        .map(|p| p.strip_suffix(".disabled").unwrap_or(p))
        .collect();
    let synced_now: std::collections::HashSet<&str> = manifest
        .files
        .iter()
        .map(|f| f.path.strip_suffix(".disabled").unwrap_or(&f.path))
        .collect();
    index.entries.retain(|e| {
        !synced_before.contains(e.file.as_str()) && !synced_now.contains(e.file.as_str())
    });
    index.entries.extend(manifest.entries.iter().cloned());
    index.save(&instance)?;

    state.code = Some(code);
    state.files = manifest
        .files
        .iter()
        .filter(|f| syncable(&f.path))
        .filter(|f| !safe_join(download_dir, &f.path).is_ok_and(|p| skipped.contains(&p)))
        .filter_map(|f| {
            // For a file the friend changed, what they last got from the owner is what
            // tells the next sync that it's theirs.
            let sha1 = if kept.contains(f.path.as_str()) {
                state.files.get(&f.path)?
            } else {
                &f.sha1
            };
            Some((f.path.clone(), sha1.clone()))
        })
        .chain(stuck)
        .collect();
    // Files left out this time should make the next check see something new.
    state.last_fingerprint = if skipped.is_empty() {
        manifest.fingerprint
    } else {
        Some(String::new())
    };
    fsutil::write_json_atomic(&state_path, &state)?;
    std::fs::remove_file(&pending).map_err(|source| Error::Io {
        path: pending,
        source,
    })?;
    if updating {
        let _ = std::fs::remove_dir_all(&staging);
    }
    Ok(SyncReport { updated, removed })
}

/// Checks live co-op status against the host (permissions, events, whether local copy is behind).
pub async fn coop_guest_status(instance: &Instance) -> Result<CoopGuestStatus> {
    let (state, code) = load_coop_state(instance)?;
    let actor = state.actor.clone().unwrap_or_else(|| "Friend".into());
    let mut last = None;
    let mut gone = false;
    for addr in code.addrs.clone() {
        let url = format!("http://{addr}/v1/{}/coop/status", code.token);
        let r = tokio::time::timeout(Duration::from_secs(5), peer().get(&url).send()).await;
        match r {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let status = resp.json::<CoopStatus>().await?;
                let behind = state
                    .last_fingerprint
                    .as_deref()
                    .is_some_and(|fp| fp != status.fingerprint);
                // Remember which address works, unless a sync is writing the same file.
                if code.addrs.first() != Some(&addr)
                    && let Ok(_guard) = sync_lock(instance).try_lock()
                    && let Ok((mut fresh, mut code)) = load_coop_state(instance)
                {
                    code.addrs.retain(|a| a != &addr);
                    code.addrs.insert(0, addr);
                    fresh.code = Some(code);
                    let _ = save_sync_state(instance, &fresh);
                }
                return Ok(CoopGuestStatus {
                    online: true,
                    behind,
                    actor,
                    host_name: status.name.clone(),
                    status: Some(status),
                    error: None,
                });
            }
            Ok(Ok(resp)) if resp.status() == reqwest::StatusCode::NOT_FOUND => gone = true,
            Ok(Ok(resp)) => {
                let text = resp.text().await.unwrap_or_default();
                last = Some(if text.is_empty() {
                    "host returned an error".into()
                } else {
                    text
                });
            }
            Ok(Err(e)) => last = Some(e.to_string()),
            Err(_) => last = Some("host timed out".into()),
        }
    }
    Ok(CoopGuestStatus {
        online: false,
        behind: false,
        actor,
        host_name: code.name,
        status: None,
        error: Some(if gone {
            "Co-op sharing was stopped or rotated on the host. Ask for a new code.".into()
        } else {
            format!(
                "Host is offline ({})",
                last.unwrap_or_else(|| "no answer".into())
            )
        }),
    })
}

fn encode_query_path(rel: &str) -> String {
    url::form_urlencoded::byte_serialize(rel.as_bytes()).collect()
}

/// Uploads a local file from a Co-op guest instance to the host.
pub async fn coop_push_file(
    instance: &Instance,
    rel: &str,
    entry_meta: Option<&ContentEntry>,
) -> Result<()> {
    classify_coop_path(rel)?;
    let lock = sync_lock(instance);
    let _guard = lock.lock().await;
    let (mut state, mut code) = load_coop_state(instance)?;
    let actor = state.actor.clone().unwrap_or_else(|| "Friend".into());
    let local_path = safe_join(&instance.game_dir(), rel)?;
    let bytes = tokio::fs::read(&local_path).await.at(&local_path)?;
    let sha1 = fsutil::sha1_bytes(&bytes);
    let meta_header = entry_meta
        .and_then(|e| serde_json::to_vec(e).ok())
        .map(|j| base64::engine::general_purpose::STANDARD.encode(j));
    let p = encode_query_path(rel);

    let mut last = None;
    for addr in code.addrs.clone() {
        if !reachable(&addr).await {
            last = Some("no answer".into());
            continue;
        }
        let url = format!("http://{addr}/v1/{}/coop/file?p={p}", code.token);
        let mut req = peer()
            .put(&url)
            .header("X-Actor", actor_header(&actor))
            .header("X-Force", "1")
            .body(bytes.clone());
        if let Some(m) = &meta_header {
            req = req.header("X-Content-Meta", m);
        }
        let r = tokio::time::timeout(upload_timeout(bytes.len()), req.send()).await;
        match r {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let v: serde_json::Value = resp.json().await.unwrap_or_default();
                code.addrs.retain(|a| a != &addr);
                code.addrs.insert(0, addr);
                state.code = Some(code);
                state.files.insert(rel.to_owned(), sha1);
                note_pushed(&mut state, &v);
                save_sync_state(instance, &state)?;
                return Ok(());
            }
            Ok(Ok(resp)) => {
                let status = resp.status();
                let msg = resp.text().await.unwrap_or_default();
                if matches!(
                    status,
                    reqwest::StatusCode::FORBIDDEN
                        | reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::BAD_REQUEST
                        | reqwest::StatusCode::CONFLICT
                        | reqwest::StatusCode::PAYLOAD_TOO_LARGE
                ) {
                    return Err(Error::Invalid(if msg.is_empty() {
                        format!("Co-op host rejected the change ({status})")
                    } else {
                        msg
                    }));
                }
                last = Some(format!("host answered {status}"));
            }
            Ok(Err(e)) => last = Some(e.to_string()),
            Err(_) => last = Some("upload timed out".into()),
        }
    }
    Err(Error::Invalid(format!(
        "Couldn't push {rel} to the co-op host ({}). Keep the host's Elysium open.",
        last.unwrap_or_default()
    )))
}

/// Pushes a config edit from a Co-op guest to the host with optimistic conflict detection,
/// then saves locally on success.
pub async fn coop_push_config(
    instance: &Instance,
    rel: &str,
    content: &str,
    base_sha1: Option<&str>,
    force: bool,
) -> Result<ConfigSaveOutcome> {
    let rel = configs::validate_path(rel)?;
    let bytes = content.as_bytes();
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(Error::Invalid(
            "config files larger than 2 MB can't be saved here".into(),
        ));
    }
    if bytes.contains(&0) {
        return Err(Error::Invalid(
            "config text cannot contain null bytes".into(),
        ));
    }
    let lock = sync_lock(instance);
    let _guard = lock.lock().await;
    let (mut state, mut code) = load_coop_state(instance)?;
    let actor = state.actor.clone().unwrap_or_else(|| "Friend".into());
    let p = encode_query_path(&rel);

    let mut last = None;
    for addr in code.addrs.clone() {
        if !reachable(&addr).await {
            last = Some("no answer".into());
            continue;
        }
        let url = format!("http://{addr}/v1/{}/coop/file?p={p}", code.token);
        let mut req = peer()
            .put(&url)
            .header("X-Actor", actor_header(&actor))
            .body(bytes.to_vec());
        if force {
            req = req.header("X-Force", "1");
        } else if let Some(base) = base_sha1 {
            req = req.header("X-Base-Sha1", base);
        }
        let r = tokio::time::timeout(upload_timeout(0), req.send()).await;
        match r {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let v: serde_json::Value = resp.json().await.unwrap_or_default();
                let saved = configs::write(instance, &rel, content)?;
                code.addrs.retain(|a| a != &addr);
                code.addrs.insert(0, addr);
                state.code = Some(code);
                state.files.insert(rel.clone(), saved.sha1.clone());
                note_pushed(&mut state, &v);
                save_sync_state(instance, &state)?;
                return Ok(ConfigSaveOutcome::Saved { file: saved });
            }
            Ok(Ok(resp)) if resp.status() == reqwest::StatusCode::CONFLICT => {
                let text = resp.text().await.unwrap_or_default();
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
                    && let Some(current_sha1) = v.get("current_sha1").and_then(|x| x.as_str())
                {
                    let current_content = v
                        .get("current_content")
                        .and_then(|x| x.as_str())
                        .map(str::to_owned);
                    return Ok(ConfigSaveOutcome::Conflict {
                        current_sha1: current_sha1.to_owned(),
                        current_content,
                    });
                }
                return Err(Error::Invalid(if text.is_empty() {
                    "Config conflict on host".into()
                } else {
                    text
                }));
            }
            Ok(Ok(resp)) => {
                let status = resp.status();
                let msg = resp.text().await.unwrap_or_default();
                if matches!(
                    status,
                    reqwest::StatusCode::FORBIDDEN
                        | reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::BAD_REQUEST
                        | reqwest::StatusCode::PAYLOAD_TOO_LARGE
                ) {
                    return Err(Error::Invalid(if msg.is_empty() {
                        format!("Co-op host rejected the edit ({status})")
                    } else {
                        msg
                    }));
                }
                last = Some(format!("host answered {status}"));
            }
            Ok(Err(e)) => last = Some(e.to_string()),
            Err(_) => last = Some("request timed out".into()),
        }
    }
    Err(Error::Invalid(format!(
        "Couldn't reach the co-op host to save {rel} ({})",
        last.unwrap_or_default()
    )))
}

/// Deletes a mod/pack/config on the Co-op host and updates the guest's sync ledger.
pub async fn coop_delete_file(instance: &Instance, rel: &str) -> Result<()> {
    classify_coop_path(rel)?;
    let lock = sync_lock(instance);
    let _guard = lock.lock().await;
    let (mut state, mut code) = load_coop_state(instance)?;
    let actor = state.actor.clone().unwrap_or_else(|| "Friend".into());
    let p = encode_query_path(rel);
    let mut last = None;
    for addr in code.addrs.clone() {
        if !reachable(&addr).await {
            last = Some("no answer".into());
            continue;
        }
        let url = format!("http://{addr}/v1/{}/coop/file?p={p}", code.token);
        let req = peer().delete(&url).header("X-Actor", actor_header(&actor));
        let r = tokio::time::timeout(upload_timeout(0), req.send()).await;
        match r {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let v: serde_json::Value = resp.json().await.unwrap_or_default();
                code.addrs.retain(|a| a != &addr);
                code.addrs.insert(0, addr);
                state.code = Some(code);
                let base = rel.strip_suffix(".disabled").unwrap_or(rel);
                state.files.remove(base);
                state.files.remove(&format!("{base}.disabled"));
                note_pushed(&mut state, &v);
                save_sync_state(instance, &state)?;
                return Ok(());
            }
            Ok(Ok(resp)) => {
                let status = resp.status();
                let msg = resp.text().await.unwrap_or_default();
                if matches!(
                    status,
                    reqwest::StatusCode::FORBIDDEN
                        | reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::BAD_REQUEST
                        | reqwest::StatusCode::CONFLICT
                ) {
                    return Err(Error::Invalid(if msg.is_empty() {
                        format!("Co-op host rejected the delete ({status})")
                    } else {
                        msg
                    }));
                }
                last = Some(format!("host answered {status}"));
            }
            Ok(Err(e)) => last = Some(e.to_string()),
            Err(_) => last = Some("request timed out".into()),
        }
    }
    Err(Error::Invalid(format!(
        "Couldn't reach the co-op host to remove {rel} ({})",
        last.unwrap_or_default()
    )))
}

/// Toggles a mod/pack on the Co-op host and updates the guest's sync ledger.
pub async fn coop_toggle_content(instance: &Instance, file: &str, enabled: bool) -> Result<()> {
    if classify_coop_path(file)? != CoopTargetKind::ModOrPack {
        return Err(Error::Invalid("not a mod or pack file".into()));
    }
    let lock = sync_lock(instance);
    let _guard = lock.lock().await;
    let (mut state, mut code) = load_coop_state(instance)?;
    let actor = state.actor.clone().unwrap_or_else(|| "Friend".into());
    let payload = serde_json::json!({ "file": file, "enabled": enabled });
    let mut last = None;
    for addr in code.addrs.clone() {
        if !reachable(&addr).await {
            last = Some("no answer".into());
            continue;
        }
        let url = format!("http://{addr}/v1/{}/coop/toggle", code.token);
        let req = peer()
            .post(&url)
            .header("X-Actor", actor_header(&actor))
            .json(&payload);
        let r = tokio::time::timeout(upload_timeout(0), req.send()).await;
        match r {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let v: serde_json::Value = resp.json().await.unwrap_or_default();
                code.addrs.retain(|a| a != &addr);
                code.addrs.insert(0, addr);
                state.code = Some(code);
                let base = file.strip_suffix(".disabled").unwrap_or(file);
                let on_key = base.to_owned();
                let off_key = format!("{base}.disabled");
                let (from, to) = if enabled {
                    (off_key, on_key)
                } else {
                    (on_key, off_key)
                };
                if let Some(hash) = state.files.remove(&from) {
                    state.files.insert(to, hash);
                }
                note_pushed(&mut state, &v);
                save_sync_state(instance, &state)?;
                return Ok(());
            }
            Ok(Ok(resp)) => {
                let status = resp.status();
                let msg = resp.text().await.unwrap_or_default();
                if matches!(
                    status,
                    reqwest::StatusCode::FORBIDDEN
                        | reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::BAD_REQUEST
                        | reqwest::StatusCode::CONFLICT
                ) {
                    return Err(Error::Invalid(if msg.is_empty() {
                        format!("Co-op host rejected the toggle ({status})")
                    } else {
                        msg
                    }));
                }
                last = Some(format!("host answered {status}"));
            }
            Ok(Err(e)) => last = Some(e.to_string()),
            Err(_) => last = Some("request timed out".into()),
        }
    }
    Err(Error::Invalid(format!(
        "Couldn't reach the co-op host to toggle {file} ({})",
        last.unwrap_or_default()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restart_renews_saved_shares_without_rotating_the_code() {
        let dir = tempfile::tempdir().unwrap();
        let owner = InstanceManager::new(dir.path());
        let pack = owner.create("Pack", "1.21.1").unwrap();
        let token = start_sharing(&pack).unwrap();
        let restarted = InstanceManager::new(dir.path());
        assert_eq!(
            refresh_shares(&restarted, async || false).await,
            Some(false)
        );
        assert_eq!(refresh_shares(&restarted, async || true).await, Some(true));
        assert_eq!(read_share_state(&pack).unwrap().token, token);
        let coop = start_coop(&pack, CoopPermissions::default(), None).unwrap();
        stop_sharing(&pack).unwrap();
        assert_eq!(refresh_shares(&restarted, async || true).await, Some(true));
        assert_eq!(coop_host_config(&pack).unwrap().token, coop);
        stop_coop(&pack).unwrap();
        assert_eq!(
            refresh_shares(&restarted, async || panic!("unexpected router request")).await,
            None
        );
    }

    #[test]
    fn share_codes_round_trip() {
        let code = ShareCode {
            addrs: vec!["1.2.3.4:47630".into(), "192.168.1.5:47630".into()],
            token: "0123456789abcdef0123456789abcdef".into(),
            name: "Friends pack".into(),
            role: ShareRole::ReadOnly,
        };
        assert_eq!(ShareCode::decode(&code.encode()).unwrap(), code);
        let coop = ShareCode {
            role: ShareRole::Coop,
            ..code.clone()
        };
        assert_eq!(ShareCode::decode(&coop.encode()).unwrap(), coop);
        assert!(ShareCode::decode("hello").is_err());
        assert!(ShareCode::decode("elysium-!!").is_err());
    }

    #[test]
    fn normalizes_custom_addr() {
        assert_eq!(
            normalize_custom_addr(Some("100.64.1.2")).unwrap(),
            Some(format!("100.64.1.2:{PORT}"))
        );
        assert_eq!(
            normalize_custom_addr(Some("https://my.tunnel.gg:12345/")).unwrap(),
            Some("my.tunnel.gg:12345".into())
        );
        assert_eq!(normalize_custom_addr(Some("   ")).unwrap(), None);
        assert!(normalize_custom_addr(Some("bad/path:123")).is_err());
    }

    #[test]
    fn only_pack_files_sync() {
        assert!(syncable("mods/sodium.jar"));
        assert!(syncable("config/sodium-options.json"));
        assert!(!syncable("servers.dat"));
        assert!(offered("servers.dat"));
        assert!(!syncable("options.txt"));
        assert!(!syncable("OPTIONS.TXT"));
        assert!(!syncable("./options.txt"));
        assert!(!syncable("./saves/world/level.dat"));
        assert!(!syncable("saves\\world\\level.dat"));
        assert!(!syncable("saves/world/level.dat"));
        assert!(!syncable("mods/../options.txt"));
        assert!(!syncable("/etc/passwd"));
        assert!(!syncable(""));
        assert!(!syncable("config//x"));
        // Generated files and native code stay on the owner's PC.
        assert!(!syncable("voxy-before-fog.bak"));
        assert!(!syncable("glfw.dll"));
        assert!(!syncable("rustling_leaves/servers/a/r.0.0.bin"));
        assert!(!syncable("servers.dat_old"));
        assert!(!syncable("hs_err_pid26244.log"));
        assert!(!syncable("mods/big.jar.part.12"));
        assert!(!syncable("config/showthelyrics/cache3/song.lrc"));
        assert!(!syncable("dynamic-data-pack-cache/x.json"));
        assert!(!syncable(".mixin.out/a.class"));
        assert!(syncable("config/cached-shaders.toml"));
        assert!(syncable("kubejs/server_scripts/main.js"));
        assert!(syncable("mods/a.jar.disabled"));
    }

    #[test]
    fn coop_path_classification_blocks_unsafe_writes() {
        assert_eq!(
            classify_coop_path("mods/sodium.jar").unwrap(),
            CoopTargetKind::ModOrPack
        );
        assert_eq!(
            classify_coop_path("mods/sodium.jar.disabled").unwrap(),
            CoopTargetKind::ModOrPack
        );
        assert_eq!(
            classify_coop_path("resourcepacks/faithful.zip").unwrap(),
            CoopTargetKind::ModOrPack
        );
        assert_eq!(
            classify_coop_path("config/create/client.toml").unwrap(),
            CoopTargetKind::Config
        );
        assert!(classify_coop_path("mods/nested/bad.jar").is_err());
        assert!(classify_coop_path("mods/evil.exe").is_err());
        assert!(classify_coop_path("config/evil.exe").is_err());
        assert!(classify_coop_path("config/smuggle.jar").is_err());
        assert!(classify_coop_path("options.txt").is_err());
        assert!(classify_coop_path("saves/world/level.dat").is_err());
        assert!(classify_coop_path("servers.dat").is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn friend_follows_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = InstanceManager::new(tmp.path().join("owner"));
        let friend = InstanceManager::new(tmp.path().join("friend"));
        let pack = owner.create("Pack", "1.21.1").unwrap();
        let dir = pack.game_dir();
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(dir.join("mods/a.jar"), b"mod a").unwrap();
        std::fs::write(dir.join("config/a.toml"), b"x = 1").unwrap();
        std::fs::write(dir.join("options.txt"), b"mine").unwrap();
        let png = b"\x89PNG\r\n\x1a\nfake picture";
        owner.set_icon(&pack.id, png).unwrap();
        let token = start_sharing(&pack).unwrap();
        let port = serve(owner.clone(), 0).await.unwrap();
        let resumed = peer()
            .get(format!(
                "http://127.0.0.1:{port}/v1/{token}/file?p=mods%2Fa.jar"
            ))
            .header("Range", "bytes=2-")
            .send()
            .await
            .unwrap();
        assert_eq!(resumed.status(), 206);
        assert_eq!(resumed.headers()["content-range"], "bytes 2-4/5");
        assert_eq!(resumed.bytes().await.unwrap().as_ref(), b"d a");
        let code = ShareCode {
            addrs: vec![format!("127.0.0.1:{port}")],
            token,
            name: "Pack".into(),
            role: ShareRole::ReadOnly,
        }
        .encode();

        let http = Http::new().unwrap();
        let id = join(&http, &friend, &code, 4, Arc::new(Progress::new()))
            .await
            .unwrap();
        let mine = friend.get(&id).unwrap().game_dir();
        assert_eq!(std::fs::read(mine.join("mods/a.jar")).unwrap(), b"mod a");
        assert!(!mine.join("options.txt").exists());
        let icon = friend.get(&id).unwrap().icon_path().unwrap();
        assert_eq!(std::fs::read(icon).unwrap(), png);

        // The owner swaps a mod and edits a config; a friend's own mod stays.
        std::fs::remove_file(dir.join("mods/a.jar")).unwrap();
        std::fs::write(dir.join("mods/b.jar"), b"mod b").unwrap();
        std::fs::write(dir.join("config/a.toml"), b"x = 2").unwrap();
        std::fs::write(mine.join("mods/mine.jar"), b"own").unwrap();
        let r = sync(&http, &friend, &id, 4, Arc::new(Progress::new()))
            .await
            .unwrap();
        assert_eq!((r.updated, r.removed), (2, 1));
        assert!(!mine.join("mods/a.jar").exists());
        assert_eq!(std::fs::read(mine.join("mods/b.jar")).unwrap(), b"mod b");
        assert_eq!(std::fs::read(mine.join("config/a.toml")).unwrap(), b"x = 2");
        assert!(mine.join("mods/mine.jar").exists());

        owner.clear_icon(&pack.id).unwrap();
        sync(&http, &friend, &id, 4, Arc::new(Progress::new()))
            .await
            .unwrap();
        assert!(friend.get(&id).unwrap().icon_path().is_none());

        stop_sharing(&pack).unwrap();
        assert!(
            sync(&http, &friend, &id, 4, Arc::new(Progress::new()))
                .await
                .is_err()
        );
    }

    #[test]
    fn personal_settings_are_told_from_the_packs() {
        for player in [
            "config/create-client.toml",
            "config/create/client.toml",
            "config/sodium-options.json",
            "config/voicechat/voicechat-client.properties",
            "config/iris.properties",
            "config/MouseTweaks.cfg",
            "config/ftbchunks-client.snbt",
            "shaderpacks/Complementary.zip.txt",
            "patchouli_data.json",
        ] {
            assert_eq!(ownership(player), Ownership::Player, "{player}");
        }
        for shared in [
            "config/create-server.toml",
            "config/create-common.toml",
            "config/emissive.toml",
            "defaultconfigs/create-server.toml",
        ] {
            assert_eq!(ownership(shared), Ownership::PackUntilEdited, "{shared}");
        }
        for pack in [
            "mods/a.jar",
            "kubejs/client_scripts/main.js",
            "shaderpacks/Complementary.zip",
        ] {
            assert_eq!(ownership(pack), Ownership::Pack, "{pack}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn friends_keep_their_own_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = InstanceManager::new(tmp.path().join("owner"));
        let friend = InstanceManager::new(tmp.path().join("friend"));
        let pack = owner.create("Pack", "1.21.1").unwrap();
        let host = pack.game_dir();
        let put = |dir: &Path, rel: &str, text: &str| {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        const CLIENT: &str = "config/a-client.toml";
        const EDITED: &str = "config/a-server.toml";
        const UNTOUCHED: &str = "config/b-server.toml";
        const GONE: &str = "config/c-server.toml";
        put(&host, "mods/a.jar", "mod a");
        put(&host, "servers.dat", "owner's servers");
        for rel in [CLIENT, EDITED, UNTOUCHED, GONE] {
            put(&host, rel, "owner 1");
        }
        let token = start_sharing(&pack).unwrap();
        let port = serve(owner.clone(), 0).await.unwrap();
        let code = ShareCode {
            addrs: vec![format!("127.0.0.1:{port}")],
            token,
            name: "Pack".into(),
            role: ShareRole::ReadOnly,
        }
        .encode();
        let http = Http::new().unwrap();
        let progress = || Arc::new(Progress::new());
        let id = join(&http, &friend, &code, 4, progress()).await.unwrap();
        let joined = friend.get(&id).unwrap();
        let mine = joined.game_dir();
        let read = |rel: &str| std::fs::read_to_string(mine.join(rel)).unwrap();
        // The owner's settings are the starting point, but never their server list.
        assert_eq!(read(CLIENT), "owner 1");
        assert_eq!(read(EDITED), "owner 1");
        assert!(!mine.join("servers.dat").exists());

        // As if an older Elysium had synced the server list too.
        let path = joined.dir.join(SYNC_FILE);
        let mut state: SyncState = fsutil::read_json(&path).unwrap().unwrap();
        state.files.insert("servers.dat".into(), "0".repeat(40));
        fsutil::write_json_atomic(&path, &state).unwrap();
        put(&mine, "servers.dat", "my servers");
        put(&mine, EDITED, "my own value");
        put(&mine, GONE, "my own value");

        // Same length as the friend's text: only the content tells them apart.
        for rel in [CLIENT, EDITED, UNTOUCHED] {
            put(&host, rel, "owner 2 new!");
        }
        std::fs::remove_file(host.join(GONE)).unwrap();
        // Twice, since the second sync relies on what the first one remembered.
        for _ in 0..2 {
            sync(&http, &friend, &id, 4, progress()).await.unwrap();
            assert_eq!(read("servers.dat"), "my servers");
            assert_eq!(read(CLIENT), "owner 1");
            assert_eq!(read(EDITED), "my own value");
            assert_eq!(read(GONE), "my own value");
            assert_eq!(read(UNTOUCHED), "owner 2 new!");
        }

        // Deleting a changed file brings the owner's version back.
        std::fs::remove_file(mine.join(EDITED)).unwrap();
        sync(&http, &friend, &id, 4, progress()).await.unwrap();
        assert_eq!(read(EDITED), "owner 2 new!");
    }

    fn entry(file: &str, project: &str) -> ContentEntry {
        ContentEntry {
            file: file.into(),
            kind: crate::content::ContentKind::Mod,
            source: Some(crate::content::Source::CurseForge),
            project_id: Some(project.into()),
            version_id: None,
            title: project.into(),
            version_number: None,
            sha1: None,
            url: None,
            icon_url: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn joining_ignores_the_system_proxy() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let proxy = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(404))
            .mount(&proxy)
            .await;
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let owner = InstanceManager::new(a.path());
        let pack = owner.create("Pack", "1.21.1").unwrap();
        for (file, text) in [("mods/a.jar", "mod"), ("config/a.toml", "config")] {
            let path = pack.game_dir().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let token = start_sharing(&pack).unwrap();
        let port = serve(owner, 0).await.unwrap();
        let code = ShareCode {
            addrs: vec![format!("127.0.0.1:{port}")],
            token,
            name: "Pack".into(),
            role: ShareRole::ReadOnly,
        }
        .encode();
        let friend = InstanceManager::new(b.path());
        let http = Http::with_proxy(&proxy.uri());
        let id = join(&http, &friend, &code, 4, Arc::new(Progress::new()))
            .await
            .unwrap();
        let game = friend.get(&id).unwrap().game_dir();
        assert_eq!(std::fs::read(game.join("mods/a.jar")).unwrap(), b"mod");
        assert!(game.join("config/a.toml").is_file());
    }

    #[tokio::test]
    async fn joining_works_while_the_owner_is_playing() {
        use wiremock::matchers::{path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let sha1 = |b: &[u8]| fsutil::hex(&<sha1::Sha1 as sha1::Digest>::digest(b));
        let file = |path: &str, listed: &[u8]| SyncFile {
            path: path.into(),
            sha1: sha1(listed),
            size: listed.len() as u64,
            url: None,
        };
        let manifest = |busy: &[u8], jar: &[u8]| SyncManifest {
            name: "Pack".into(),
            game_version: "1.21.1".into(),
            loader: ModLoader::Vanilla,
            loader_version: None,
            files: vec![
                file("mods/a.jar", jar),
                file("config/still.toml", b"still"),
                file("config/busy.toml", busy),
            ],
            entries: Vec::new(),
            icon: None,
            fingerprint: Some("now".into()),
        };
        // Files as they are on the owner's PC. The game keeps changing `busy.toml`, so
        // it never matches the list.
        let host = MockServer::start().await;
        for (p, body) in [
            ("mods/a.jar", "mod a"),
            ("config/still.toml", "still"),
            ("config/busy.toml", "new"),
        ] {
            Mock::given(path_regex("/file$"))
                .and(query_param("p", p))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&host)
                .await;
        }
        let list = |m: SyncManifest| {
            Mock::given(path_regex("/manifest$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(m))
        };
        let code = ShareCode {
            addrs: vec![host.address().to_string()],
            token: new_token(),
            name: "Pack".into(),
            role: ShareRole::ReadOnly,
        }
        .encode();
        let http = Http::new().unwrap();
        let progress = || Arc::new(Progress::new());
        let tmp = tempfile::tempdir().unwrap();
        let friend = InstanceManager::new(tmp.path());

        let playing = list(manifest(b"old", b"mod a"))
            .mount_as_scoped(&host)
            .await;
        let id = join(&http, &friend, &code, 4, progress()).await.unwrap();
        let joined = friend.get(&id).unwrap();
        let mine = joined.game_dir();
        assert_eq!(std::fs::read(mine.join("mods/a.jar")).unwrap(), b"mod a");
        assert!(mine.join("config/still.toml").is_file());
        assert!(!mine.join("config/busy.toml").exists());
        let state: SyncState = fsutil::read_json(&joined.dir.join(SYNC_FILE))
            .unwrap()
            .unwrap();
        assert!(!state.files.contains_key("config/busy.toml"));
        assert_eq!(state.last_fingerprint.as_deref(), Some(""));
        drop(playing);

        // A new mod finishes before the next file fails. The old pack must
        // still run, and a retry should reuse the verified download.
        let mut update = manifest(b"new", b"mod a");
        update.files.push(file("mods/b.jar", b"mod b"));
        update.files.push(file("config/unavailable.toml", b"later"));
        let updating = list(update).mount_as_scoped(&host).await;
        Mock::given(path_regex("/file$"))
            .and(query_param("p", "mods/b.jar"))
            .respond_with(ResponseTemplate::new(200).set_body_string("mod b"))
            .expect(1)
            .mount(&host)
            .await;
        Mock::given(path_regex("/file$"))
            .and(query_param("p", "config/unavailable.toml"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&host)
            .await;
        for _ in 0..2 {
            let error = sync(&http, &friend, &id, 4, progress()).await.unwrap_err();
            let msg = sync_error_detail(error);
            assert!(
                msg.contains("unavailable.toml") && msg.contains("403") && !msg.contains("/v1/")
            );
            assert!(!mine.join("mods/b.jar").exists());
            assert!(joined.dir.join("sync-staging/mods/b.jar").exists());
            assert!(can_launch_cached(&joined));
        }
        drop(updating);
        assert!(can_launch_cached(&joined));
        std::fs::write(mine.join("mods/a.jar"), b"bad a").unwrap();
        assert!(!can_launch_cached(&joined));
        std::fs::write(joined.dir.join(PENDING), b"").unwrap();
        // First manifest request fails, then the same Play attempt recovers.
        Mock::given(path_regex("/manifest$"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&host)
            .await;
        // Once it settles, the next sync brings what was left out.
        let settled = list(manifest(b"new", b"mod a"))
            .mount_as_scoped(&host)
            .await;
        sync(&http, &friend, &id, 4, progress()).await.unwrap();
        assert_eq!(
            std::fs::read(mine.join("config/busy.toml")).unwrap(),
            b"new"
        );
        assert!(can_launch_cached(&joined));
        assert_eq!(std::fs::read(mine.join("mods/a.jar")).unwrap(), b"mod a");
        std::fs::write(joined.dir.join(PENDING), b"").unwrap();
        assert!(can_launch_cached(&joined));
        std::fs::write(joined.dir.join(PENDING), b"applying").unwrap();
        assert!(!can_launch_cached(&joined));
        drop(settled);

        // A mod that doesn't match is never skipped: the pack wouldn't work.
        let _wrong = list(manifest(b"new", b"other"))
            .mount_as_scoped(&host)
            .await;
        assert!(join(&http, &friend, &code, 4, progress()).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn coop_edits_keep_both_sides_matching() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = InstanceManager::new(tmp.path().join("owner"));
        let friend = InstanceManager::new(tmp.path().join("friend"));
        let pack = owner.create("Pack", "1.21.1").unwrap();
        let host = pack.game_dir();
        std::fs::create_dir_all(host.join("mods")).unwrap();
        std::fs::create_dir_all(host.join("config")).unwrap();
        std::fs::write(host.join("mods/a-1.jar"), b"v1").unwrap();
        std::fs::write(host.join("config/a.toml"), b"x = 1").unwrap();
        content_install::upsert_entry(&pack, entry("mods/a-1.jar", "77")).unwrap();
        let token = start_coop(&pack, CoopPermissions::default(), None).unwrap();
        let port = serve(owner.clone(), 0).await.unwrap();
        // A dead address first, as when the owner's router isn't reachable.
        let code = ShareCode {
            addrs: vec!["127.0.0.1:1".into(), format!("127.0.0.1:{port}")],
            token,
            name: "Pack".into(),
            role: ShareRole::Coop,
        }
        .encode();
        let http = Http::new().unwrap();
        let progress = || Arc::new(Progress::new());
        // Names with non-ASCII letters used to break every edit.
        let id = join_with_actor(&http, &friend, &code, Some("Çağan"), 4, progress())
            .await
            .unwrap();
        let inst = friend.get(&id).unwrap();
        let mine = inst.game_dir();

        // The owner edits a config; before pulling it, the friend pushes a new mod version.
        std::fs::write(host.join("config/a.toml"), b"x = 22").unwrap();
        std::fs::write(mine.join("mods/a-2.jar"), b"v2").unwrap();
        coop_push_file(&inst, "mods/a-2.jar", Some(&entry("mods/a-2.jar", "77")))
            .await
            .unwrap();
        assert!(!host.join("mods/a-1.jar").exists(), "old version replaced");
        assert!(host.join("mods/a-2.jar").is_file());
        let st = coop_guest_status(&inst).await.unwrap();
        assert!(st.behind, "the owner's edit is still waiting");
        assert_eq!(st.status.unwrap().events[0].actor, "Çağan");
        sync(&http, &friend, &id, 4, progress()).await.unwrap();
        assert_eq!(
            std::fs::read(mine.join("config/a.toml")).unwrap(),
            b"x = 22"
        );
        assert!(!mine.join("mods/a-1.jar").exists());
        assert!(!coop_guest_status(&inst).await.unwrap().behind);

        // With nothing else waiting, an edit doesn't leave the friend behind.
        coop_toggle_content(&inst, "mods/a-2.jar", false)
            .await
            .unwrap();
        content_install::set_enabled(&inst, "mods/a-2.jar", false).unwrap();
        assert!(!coop_guest_status(&inst).await.unwrap().behind);

        // A refused upload tells the friend why, even for a big file, and can be undone.
        start_coop(
            &pack,
            CoopPermissions {
                allow_mods: false,
                allow_configs: true,
            },
            None,
        )
        .unwrap();
        std::fs::write(mine.join("mods/big.jar"), vec![7u8; 6 * 1024 * 1024]).unwrap();
        let e = coop_push_file(&inst, "mods/big.jar", None)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("disabled mod changes"), "{e}");
        coop_rollback(&inst, &["mods/big.jar".into()])
            .await
            .unwrap();
        assert!(!mine.join("mods/big.jar").exists());
        assert!(coop_guest_status(&inst).await.unwrap().behind);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn coop_friend_edits_mods_and_configs_live() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = InstanceManager::new(tmp.path().join("owner"));
        let friend = InstanceManager::new(tmp.path().join("friend"));
        let pack = owner.create("DevPack", "1.21.1").unwrap();
        let host_dir = pack.game_dir();
        std::fs::create_dir_all(host_dir.join("mods")).unwrap();
        std::fs::create_dir_all(host_dir.join("config")).unwrap();
        std::fs::write(host_dir.join("mods/base.jar"), b"base mod").unwrap();
        std::fs::write(host_dir.join("config/base.toml"), b"debug = false\n").unwrap();

        let hub = Arc::new(CoopHub::new());
        let mut rx = hub.subscribe();
        let coop_token = start_coop(&pack, CoopPermissions::default(), None).unwrap();
        assert!(is_coop_host(&pack));
        let port = serve_with_hub(owner.clone(), 0, Arc::clone(&hub))
            .await
            .unwrap();
        let code = ShareCode {
            addrs: vec![format!("127.0.0.1:{port}")],
            token: coop_token,
            name: "DevPack".into(),
            role: ShareRole::Coop,
        }
        .encode();

        let http = Http::new().unwrap();
        let fid = join_with_actor(
            &http,
            &friend,
            &code,
            Some("Alex"),
            4,
            Arc::new(Progress::new()),
        )
        .await
        .unwrap();
        let f_inst = friend.get(&fid).unwrap();
        assert!(is_coop_guest(&f_inst));
        assert_eq!(f_inst.config.pack.as_ref().unwrap().source, "coop");

        // 1. Friend adds a custom dev JAR and pushes it live to host.
        std::fs::write(f_inst.game_dir().join("mods/custom-dev.jar"), b"dev jar").unwrap();
        coop_push_file(&f_inst, "mods/custom-dev.jar", None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(host_dir.join("mods/custom-dev.jar")).unwrap(),
            b"dev jar"
        );
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.actor, "Alex");
        assert_eq!(ev.action, CoopAction::Added);
        assert_eq!(ev.path, "mods/custom-dev.jar");

        // 2. Friend disables a mod on the host.
        coop_toggle_content(&f_inst, "mods/base.jar", false)
            .await
            .unwrap();
        assert!(host_dir.join("mods/base.jar.disabled").is_file());
        assert!(!host_dir.join("mods/base.jar").exists());

        // 3. Friend deletes the disabled mod on the host.
        coop_delete_file(&f_inst, "mods/base.jar").await.unwrap();
        assert!(!host_dir.join("mods/base.jar.disabled").exists());

        // 4. Friend edits a config file with optimistic concurrency check.
        let initial = configs::read(&f_inst, "config/base.toml").unwrap();
        let outcome = coop_push_config(
            &f_inst,
            "config/base.toml",
            "debug = true\n",
            Some(&initial.sha1),
            false,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, ConfigSaveOutcome::Saved { .. }));
        assert_eq!(
            std::fs::read_to_string(host_dir.join("config/base.toml")).unwrap(),
            "debug = true\n"
        );

        // 5. Host edits the config independently -> friend gets a conflict instead of overwriting!
        std::fs::write(host_dir.join("config/base.toml"), b"debug = host\n").unwrap();
        let conflict = coop_push_config(
            &f_inst,
            "config/base.toml",
            "debug = stale\n",
            Some(&initial.sha1),
            false,
        )
        .await
        .unwrap();
        match conflict {
            ConfigSaveOutcome::Conflict {
                current_content, ..
            } => assert_eq!(current_content.as_deref(), Some("debug = host\n")),
            ConfigSaveOutcome::Saved { .. } => panic!("expected conflict"),
        }

        // 6. Status detects guest is behind after host edit.
        let gs = coop_guest_status(&f_inst).await.unwrap();
        assert!(gs.online);
        assert!(gs.behind);

        // 7. Permission enforcement: turning off allow_configs blocks config writes.
        start_coop(
            &pack,
            CoopPermissions {
                allow_mods: true,
                allow_configs: false,
            },
            None,
        )
        .unwrap();
        assert!(
            coop_push_config(&f_inst, "config/base.toml", "x", None, true)
                .await
                .is_err()
        );

        // 8. Regenerating token revokes the old code immediately.
        let _new_tok = regenerate_coop_token(&pack).unwrap();
        let gs2 = coop_guest_status(&f_inst).await.unwrap();
        assert!(!gs2.online);
    }
}
