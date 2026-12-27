//! Commands invoked from the web UI. Errors are returned as user-facing strings.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use elysium_core::account::{Account, AccountKind, AccountStore, LaunchSession};
use elysium_core::auth::{DeviceCode, MicrosoftAuth, MicrosoftTokens};
use elysium_core::content::install::{
    self as content_install, ContentService, InstalledContent, ManualDownload, SourceFilter,
};
use elysium_core::content::modpack;
use elysium_core::content::{
    ContentKind, ProjectDetails, ProjectVersion, SearchPage, SearchQuery, Source,
};
use elysium_core::http::{Http, Verify};
use elysium_core::install::{self, InstallOptions};
use elysium_core::instance::{Instance, InstanceManager, InstanceOverrides, ModLoader, PackOrigin};
use elysium_core::launch;
use elysium_core::loaders::{self, LoaderVersion};
use elysium_core::logs::{LogLevel, LogLine};
use elysium_core::meta::VersionManifest;
use elysium_core::secrets::SecretStore;
use elysium_core::settings::Settings;
use elysium_core::{Paths, Progress, horizon, java, official, versions};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::jobs::{self, JobView, Jobs};
use crate::sessions::{self, LogBuffer, LogEntry, Phase, Session, SessionView, Sessions};

const CURSEFORGE_KEY: &str = "curseforge-api-key";

/// CurseForge API key baked in at build time (the release workflow passes the repository
/// secret), like Prism Launcher ships its own. A key the user enters overrides it.
const BUILTIN_CURSEFORGE_KEY: Option<&str> = option_env!("ELYSIUM_CURSEFORGE_KEY");

fn refresh_key(uuid: Uuid) -> String {
    format!("msa-refresh:{}", uuid.simple())
}

#[derive(Default)]
pub struct MsaLogin {
    pub attempt: u64,
    pub code: Option<DeviceCode>,
    pub cancel: Arc<AtomicBool>,
    pub result: Option<Result<Option<String>, String>>,
}

pub struct AppState {
    pub paths: Paths,
    pub http: Http,
    pub instances: InstanceManager,
    pub settings: Mutex<Settings>,
    pub accounts: Mutex<AccountStore>,
    pub server: Mutex<crate::server::Host>,
    pub sessions: Sessions,
    pub secrets: SecretStore,
    pub tokens: Mutex<HashMap<Uuid, MicrosoftTokens>>,
    pub jobs: Jobs,
    pub msa: Mutex<MsaLogin>,
    pub presence: crate::presence::Presence,
    pub coop_hub: Arc<elysium_core::sync::CoopHub>,
}

impl AppState {
    fn curseforge_custom_key(&self) -> bool {
        self.secrets
            .get(CURSEFORGE_KEY)
            .is_some_and(|k| !k.trim().is_empty())
    }

    fn curseforge_key(&self) -> String {
        self.secrets
            .get(CURSEFORGE_KEY)
            .filter(|k| !k.trim().is_empty())
            .or_else(|| BUILTIN_CURSEFORGE_KEY.map(str::to_owned))
            .unwrap_or_default()
    }

    fn content(&self) -> ContentService {
        ContentService::new(self.http.clone(), &self.curseforge_key())
    }

    /// For installing whole packs: waits out a dropped connection instead of failing.
    fn pack_content(&self) -> ContentService {
        ContentService::new(self.http.patient(), &self.curseforge_key())
    }

    fn msa(&self) -> CmdResult<MicrosoftAuth> {
        MicrosoftAuth::new(self.http.clone(), lock(&self.settings).msa_client_id()).map_err(err)
    }

    pub(crate) fn install_options(
        &self,
        java_path: Option<PathBuf>,
        verify: Verify,
    ) -> InstallOptions {
        InstallOptions {
            java_path,
            concurrency: lock(&self.settings).concurrent_downloads.clamp(1, 64),
            verify,
        }
    }

    /// The launch session for `account`, refreshing Microsoft tokens when needed.
    async fn session_for(&self, account: &Account) -> CmdResult<LaunchSession> {
        if account.kind == AccountKind::Offline {
            return Ok(LaunchSession::offline(account));
        }
        if let Some(t) = lock(&self.tokens)
            .get(&account.uuid)
            .filter(|t| t.is_fresh())
        {
            return Ok(t.session(account));
        }
        let refresh = self
            .secrets
            .get(&refresh_key(account.uuid))
            .ok_or("Sign in to this Microsoft account again")?;
        let (fresh, tokens) = self.msa()?.refresh(&refresh).await.map_err(err)?;
        self.store_microsoft(fresh.clone(), tokens.clone())?;
        Ok(tokens.session(&fresh))
    }

    fn store_microsoft(
        &self,
        account: Account,
        tokens: MicrosoftTokens,
    ) -> CmdResult<AccountStore> {
        self.secrets
            .set(&refresh_key(account.uuid), &tokens.refresh_token);
        lock(&self.tokens).insert(account.uuid, tokens);
        let mut store = lock(&self.accounts);
        let active = store.active;
        store.add(account.clone());
        // Refreshing shouldn't switch the active account.
        if active.is_some()
            && active != Some(account.uuid)
            && store.accounts.iter().any(|a| Some(a.uuid) == active)
        {
            store.active = active;
        }
        store.save(&self.paths).map_err(err)?;
        Ok(store.clone())
    }
}

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceView {
    pub id: String,
    pub name: String,
    pub game_version: String,
    pub material: Option<String>,
    pub loader: ModLoader,
    pub loader_version: Option<String>,
    pub pack: Option<PackOrigin>,
    pub created: DateTime<Utc>,
    pub last_played: Option<DateTime<Utc>>,
    pub playtime_secs: u64,
    pub overrides: InstanceOverrides,
    pub linked_dir: Option<PathBuf>,
    /// The launcher a shared instance is also deleted from.
    pub linked_launcher: Option<String>,
    /// The instance's picture, served to the UI over the asset protocol.
    pub icon: Option<PathBuf>,
    /// Changes whenever the picture does, so the UI can bust its cache.
    pub icon_version: u64,
    /// Friends can join this instance with a read-only share code.
    pub shared: bool,
    /// This instance is actively hosting a Co-op building session.
    pub coop_host: bool,
    /// This instance joined a friend's Co-op building session.
    pub coop_guest: bool,
    /// Pinned/favorite instances stay at the top of the library.
    pub pinned: bool,
    /// CurseForge files still waiting for manual download on this instance.
    pub pending_manual: usize,
}

impl From<Instance> for InstanceView {
    fn from(i: Instance) -> Self {
        let icon = i.icon_path();
        let shared = elysium_core::sync::is_read_only_shared(&i);
        let coop_host = elysium_core::sync::is_coop_host(&i);
        let coop_guest = elysium_core::sync::is_coop_guest(&i);
        let linked_launcher = elysium_core::instance::linked_home(&i.config).map(|h| h.launcher);
        let pending_manual = content_install::pending_manual_count(&i);
        let icon_version = icon
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        Self {
            icon,
            icon_version,
            id: i.id,
            name: i.config.name,
            game_version: i.config.game_version,
            material: i.config.material,
            loader: i.config.loader,
            loader_version: i.config.loader_version,
            pack: i.config.pack,
            created: i.config.created,
            last_played: i.config.last_played,
            playtime_secs: i.config.playtime_secs,
            overrides: i.config.overrides,
            linked_dir: i.config.linked_dir,
            linked_launcher,
            shared,
            coop_host,
            coop_guest,
            pinned: i.config.pinned,
            pending_manual,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Bootstrap {
    pub settings: Settings,
    pub curseforge_configured: bool,
    pub curseforge_builtin: bool,
    pub curseforge_custom_key: bool,
    pub horizon_supported: bool,
    pub accounts: AccountStore,
    pub instances: Vec<InstanceView>,
    pub data_dir: PathBuf,
    pub version: String,
}

#[tauri::command]
pub fn bootstrap(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Bootstrap> {
    Ok(Bootstrap {
        settings: lock(&state.settings).clone(),
        curseforge_configured: !state.curseforge_key().is_empty(),
        curseforge_builtin: BUILTIN_CURSEFORGE_KEY.is_some_and(|k| !k.is_empty()),
        curseforge_custom_key: state.curseforge_custom_key(),
        horizon_supported: horizon::platform_archive().is_some(),
        accounts: lock(&state.accounts).clone(),
        instances: list(&state)?,
        data_dir: state.paths.root().to_owned(),
        version: app.package_info().version.to_string(),
    })
}

fn list(state: &AppState) -> CmdResult<Vec<InstanceView>> {
    Ok(state
        .instances
        .list()
        .map_err(err)?
        .into_iter()
        .map(Into::into)
        .collect())
}

#[tauri::command]
pub fn instances(state: State<'_, AppState>) -> CmdResult<Vec<InstanceView>> {
    list(&state)
}

#[tauri::command]
pub async fn versions(state: State<'_, AppState>) -> CmdResult<VersionManifest> {
    versions::fetch_manifest(&state.paths, &state.http)
        .await
        .map_err(err)
}

#[tauri::command]
pub fn create_instance(
    state: State<'_, AppState>,
    name: String,
    version: String,
    material: Option<String>,
    loader: Option<ModLoader>,
    loader_version: Option<String>,
) -> CmdResult<InstanceView> {
    let inst = state
        .instances
        .create_with(&name, &version, loader.unwrap_or_default(), loader_version)
        .map_err(err)?;
    let inst = state
        .instances
        .update(&inst.id, |c| c.material = material)
        .map_err(err)?;
    seed_options(&state.paths, &state.instances, &inst.id);
    Ok(inst.into())
}

/// Gives a new instance the global game options (keybinds and settings) once.
fn seed_options(paths: &Paths, instances: &InstanceManager, id: &str) {
    let r = elysium_core::gameopts::load(paths).and_then(|opts| {
        if opts.is_empty() {
            return Ok(());
        }
        elysium_core::gameopts::apply(&instances.get(id)?, &opts)
    });
    if let Err(e) = r {
        tracing::warn!("couldn't apply the global game options to {id}: {e}");
    }
}

/// "Minecraft 1.21.1 with NeoForge", or "Horizon".
fn version_line(instance: &Instance) -> String {
    if instance.config.loader == ModLoader::Horizon {
        return "Horizon".to_owned();
    }
    let loader = match instance.config.loader {
        ModLoader::Vanilla => String::new(),
        l => format!(" with {}", l.name()),
    };
    format!("Minecraft {}{loader}", instance.config.game_version)
}

/// What Discord shows for a game that just started.
pub fn presence_game(instance: &Instance, started: DateTime<Utc>) -> crate::presence::Game {
    let mods = std::fs::read_dir(instance.game_dir().join("mods")).map_or(0, |r| {
        r.flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".jar"))
            .count()
    });
    crate::presence::Game {
        id: instance.id.clone(),
        name: instance.config.name.clone(),
        version: version_line(instance),
        mods,
        image: instance.config.icon_url.clone(),
        started: started.timestamp(),
        played_before: instance.config.playtime_secs,
    }
}

/// What the launcher shows, for Discord while no game runs.
#[tauri::command]
pub fn set_presence(state: State<'_, AppState>, details: Option<String>, line: Option<String>) {
    state.presence.browsing(details.map(|d| (d, line)));
}

#[tauri::command]
pub fn game_options(state: State<'_, AppState>) -> CmdResult<elysium_core::gameopts::GameOptions> {
    elysium_core::gameopts::load(&state.paths).map_err(err)
}

#[tauri::command]
pub fn save_game_options(
    state: State<'_, AppState>,
    options: elysium_core::gameopts::GameOptions,
) -> CmdResult<()> {
    elysium_core::gameopts::save(&state.paths, &options).map_err(err)
}

/// An instance's current options, to start the global ones from.
#[tauri::command]
pub fn game_options_from(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<elysium_core::gameopts::GameOptions> {
    elysium_core::gameopts::from_instance(&state.instances.get(&id).map_err(err)?).map_err(err)
}

#[tauri::command]
pub fn update_instance(
    state: State<'_, AppState>,
    id: String,
    name: String,
    material: Option<String>,
    overrides: InstanceOverrides,
) -> CmdResult<InstanceView> {
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err("Give the instance a name".into());
    }
    state
        .instances
        .update(&id, |c| {
            c.name = name;
            c.material = material;
            c.overrides = overrides;
        })
        .map(Into::into)
        .map_err(err)
}

#[tauri::command]
pub fn set_instance_pinned(
    state: State<'_, AppState>,
    id: String,
    pinned: bool,
) -> CmdResult<InstanceView> {
    state
        .instances
        .update(&id, |c| c.pinned = pinned)
        .map(Into::into)
        .map_err(err)
}

#[tauri::command]
pub async fn duplicate_instance(
    state: State<'_, AppState>,
    id: String,
    name: String,
    include_worlds: bool,
) -> CmdResult<InstanceView> {
    if state_is_running(&state, &id) {
        return Err("Stop the game before duplicating this instance".into());
    }
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err("Give the new instance a name".into());
    }
    let instances = state.instances.clone();
    tokio::task::spawn_blocking(move || instances.duplicate(&id, &name, include_worlds))
        .await
        .map_err(err)?
        .map(Into::into)
        .map_err(err)
}

#[tauri::command]
pub fn change_instance_version(
    state: State<'_, AppState>,
    id: String,
    game_version: String,
    loader: ModLoader,
    loader_version: Option<String>,
) -> CmdResult<InstanceView> {
    if state_is_running(&state, &id) {
        return Err("Stop the game before changing its version".into());
    }
    let gv = game_version.trim().to_owned();
    if gv.is_empty() {
        return Err("Choose a Minecraft version".into());
    }
    if loader != ModLoader::Vanilla && loader != ModLoader::Horizon && loader_version.is_none() {
        return Err(format!("Pick a {} version", loader.name()));
    }
    state
        .instances
        .update(&id, |c| {
            c.game_version = gv;
            c.loader = loader;
            c.loader_version = if matches!(loader, ModLoader::Vanilla | ModLoader::Horizon) {
                None
            } else {
                loader_version
            };
            c.profile_id = None;
        })
        .map(Into::into)
        .map_err(err)
}

fn check_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

#[tauri::command]
pub fn set_instance_icon(
    state: State<'_, AppState>,
    id: String,
    path: PathBuf,
) -> CmdResult<InstanceView> {
    let meta = std::fs::metadata(&path).map_err(|e| format!("Couldn't read that image: {e}"))?;
    if meta.len() > 8 * 1024 * 1024 {
        return Err("That image is larger than 8 MB".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Couldn't read that image: {e}"))?;
    state.instances.set_icon(&id, &bytes).map_err(err)?;
    state
        .instances
        .update(&id, |c| c.icon_url = None)
        .map(Into::into)
        .map_err(err)
}

pub fn backgrounds_dir(paths: &elysium_core::paths::Paths) -> PathBuf {
    paths.root().join("backgrounds")
}

/// Copies a picture into the data folder for the custom theme's background and returns
/// the copy's path. Older copies go, except the one the saved settings still use (the
/// theme editor may be closed without applying).
#[tauri::command]
pub fn import_background(state: State<'_, AppState>, path: PathBuf) -> CmdResult<String> {
    const MAX_BG_BYTES: u64 = 25 * 1024 * 1024;
    let meta = std::fs::metadata(&path).map_err(|e| format!("Couldn't read that picture: {e}"))?;
    if meta.len() > MAX_BG_BYTES {
        return Err("That picture is larger than 25 MB.".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Couldn't read that picture: {e}"))?;
    let ext = check_image_magic(&bytes).ok_or("Choose a PNG, JPEG, GIF or WebP picture.")?;
    let dir = backgrounds_dir(&state.paths);
    std::fs::create_dir_all(&dir).map_err(err)?;
    let keep = PathBuf::from(&lock(&state.settings).appearance.background_image);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            if e.path() != keep {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    // A new name each time, so the window never shows a cached older picture.
    let dest = dir.join(format!("background-{stamp}.{ext}"));
    elysium_core::fsutil::write_atomic(&dest, &bytes).map_err(err)?;
    Ok(dest.to_string_lossy().into_owned())
}

#[tauri::command]
pub fn clear_instance_icon(state: State<'_, AppState>, id: String) -> CmdResult<InstanceView> {
    state.instances.clear_icon(&id).map_err(err)?;
    state
        .instances
        .update(&id, |c| c.icon_url = None)
        .map(Into::into)
        .map_err(err)
}

/// Gives a new instance the picture its source had; a missing picture isn't an error.
async fn adopt_icon(http: &Http, instances: &InstanceManager, id: &str, src: &str) {
    let r = async {
        let bytes = elysium_core::import::icon_bytes(http, src).await?;
        instances.set_icon(id, &bytes)?;
        let url = src.starts_with("https://").then(|| src.to_owned());
        instances.update(id, |c| c.icon_url = url)
    }
    .await;
    if let Err(e) = r {
        tracing::warn!("couldn't bring over the picture for {id}: {e}");
    }
}

#[tauri::command]
pub async fn delete_instance(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    if state.host().active() == Some(id.as_str()) {
        return Err("Stop the server before deleting this instance".into());
    }
    if state_is_running(&state, &id) {
        return Err("Stop the game before deleting this instance".into());
    }
    let instances = state.instances.clone();
    let del_id = id.clone();
    tokio::task::spawn_blocking(move || instances.delete(&del_id))
        .await
        .map_err(err)?
        .map_err(err)?;
    lock(&state.sessions).remove(&id);
    Ok(())
}

#[tauri::command]
pub fn save_settings(state: State<'_, AppState>, mut settings: Settings) -> CmdResult<Settings> {
    settings.appearance.sanitize();
    settings.save(&state.paths).map_err(err)?;
    state.presence.set_enabled(settings.discord_presence);
    *lock(&state.settings) = settings.clone();
    Ok(settings)
}

#[tauri::command]
pub fn add_offline_account(
    state: State<'_, AppState>,
    username: String,
) -> CmdResult<AccountStore> {
    let account = Account::offline(&username).map_err(err)?;
    let mut store = lock(&state.accounts);
    store.add(account);
    store.save(&state.paths).map_err(err)?;
    Ok(store.clone())
}

#[tauri::command]
pub fn remove_account(state: State<'_, AppState>, uuid: Uuid) -> CmdResult<AccountStore> {
    state.secrets.delete(&refresh_key(uuid));
    lock(&state.tokens).remove(&uuid);
    let mut store = lock(&state.accounts);
    store.remove(uuid);
    store.save(&state.paths).map_err(err)?;
    Ok(store.clone())
}

#[tauri::command]
pub fn set_active_account(state: State<'_, AppState>, uuid: Uuid) -> CmdResult<AccountStore> {
    let mut store = lock(&state.accounts);
    if !store.accounts.iter().any(|a| a.uuid == uuid) {
        return Err("That account no longer exists".into());
    }
    store.active = Some(uuid);
    store.save(&state.paths).map_err(err)?;
    Ok(store.clone())
}

#[derive(Debug, Serialize)]
pub struct JavaProbe {
    pub version: String,
    pub major: u32,
    pub arch: String,
}

#[tauri::command]
pub async fn discover_javas() -> Vec<java::DiscoveredJava> {
    java::discover().await
}

#[tauri::command]
pub async fn probe_java(path: PathBuf) -> CmdResult<JavaProbe> {
    let info = java::probe(&path).await.map_err(err)?;
    Ok(JavaProbe {
        version: info.version,
        major: info.major,
        arch: info.arch,
    })
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderTarget {
    Instance,
    Logs,
    Data,
}

#[tauri::command]
pub fn open_folder(
    state: State<'_, AppState>,
    target: FolderTarget,
    id: Option<String>,
) -> CmdResult<()> {
    let path = match target {
        FolderTarget::Data => state.paths.root().to_owned(),
        FolderTarget::Instance | FolderTarget::Logs => {
            let id = id.ok_or("missing instance id")?;
            let game_dir = state.instances.get(&id).map_err(err)?.game_dir();
            if matches!(target, FolderTarget::Logs) {
                game_dir.join("logs")
            } else {
                game_dir
            }
        }
    };
    std::fs::create_dir_all(&path).map_err(err)?;
    open::that_detached(&path).map_err(|e| format!("Couldn't open {}: {e}", path.display()))
}

/// Shows Elysium's own log in Explorer, ready to send to someone.
#[tauri::command]
pub fn show_error_log(state: State<'_, AppState>) -> CmdResult<()> {
    let path = crate::applog::file(&state.paths);
    if !path.exists() {
        return Err("There's no error log yet".into());
    }
    crate::applog::reveal(&path).map_err(err)
}

#[tauri::command]
pub async fn instance_overview(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<elysium_core::overview::Overview> {
    let inst = state.instances.get(&id).map_err(err)?;
    // A linked instance's screenshots live in the other launcher's folder; let the window
    // show that one folder, not anything around it.
    let shots = inst.game_dir().join("screenshots");
    if shots.is_dir() {
        app.asset_protocol_scope()
            .allow_directory(&shots, false)
            .map_err(err)?;
    }
    tokio::task::spawn_blocking(move || elysium_core::overview::overview(&inst))
        .await
        .map_err(err)
}

#[tauri::command]
pub fn startup_report(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Option<elysium_core::startup::StartupReport>> {
    let inst = state.instances.get(&id).map_err(err)?;
    Ok(elysium_core::startup::history(&inst).pop())
}

#[tauri::command]
pub fn snapshot_take(
    state: State<'_, AppState>,
    id: String,
    label: String,
) -> CmdResult<elysium_core::snapshot::Snapshot> {
    let inst = state.instances.get(&id).map_err(err)?;
    elysium_core::snapshot::take(&inst, &label).map_err(err)
}

#[tauri::command]
pub fn snapshot_pending(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Option<elysium_core::snapshot::Snapshot>> {
    let inst = state.instances.get(&id).map_err(err)?;
    Ok(elysium_core::snapshot::pending(&inst))
}

#[tauri::command]
pub fn snapshot_restore(state: State<'_, AppState>, id: String, snapshot: String) -> CmdResult<()> {
    if lock(&state.sessions)
        .get(&id)
        .is_some_and(|s| s.phase().is_active())
    {
        return Err("Stop the game first".into());
    }
    let inst = state.instances.get(&id).map_err(err)?;
    elysium_core::snapshot::restore(&inst, &snapshot).map_err(err)
}

fn screenshot_path(state: &AppState, id: &str, name: &str) -> CmdResult<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\', ':', '\0']) || name.starts_with('.') {
        return Err("Not a screenshot".into());
    }
    let p = std::path::Path::new(name);
    let ok_ext = p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp"
        )
    });
    if !ok_ext || p.components().count() != 1 {
        return Err("Not a screenshot".into());
    }
    let path = state
        .instances
        .get(id)
        .map_err(err)?
        .game_dir()
        .join("screenshots")
        .join(name);
    if !path.is_file() {
        return Err("That screenshot is gone".into());
    }
    Ok(path)
}

#[tauri::command]
pub async fn list_screenshots(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<elysium_core::overview::Screenshot>> {
    let inst = state.instances.get(&id).map_err(err)?;
    let shots = inst.game_dir().join("screenshots");
    if shots.is_dir() {
        app.asset_protocol_scope()
            .allow_directory(&shots, false)
            .map_err(err)?;
    }
    tokio::task::spawn_blocking(move || elysium_core::overview::all_screenshots(&inst))
        .await
        .map_err(err)
}

#[tauri::command]
pub fn open_screenshot(state: State<'_, AppState>, id: String, name: String) -> CmdResult<()> {
    let path = screenshot_path(&state, &id, &name)?;
    open::that_detached(&path).map_err(|e| format!("Couldn't open {name}: {e}"))
}

#[tauri::command]
pub fn delete_screenshot(state: State<'_, AppState>, id: String, name: String) -> CmdResult<()> {
    let path = screenshot_path(&state, &id, &name)?;
    std::fs::remove_file(&path).map_err(|e| format!("Couldn't delete {name}: {e}"))
}

#[tauri::command]
pub fn use_screenshot_as_icon(
    state: State<'_, AppState>,
    id: String,
    name: String,
) -> CmdResult<InstanceView> {
    let path = screenshot_path(&state, &id, &name)?;
    let meta = std::fs::metadata(&path).map_err(err)?;
    if meta.len() > 8 * 1024 * 1024 {
        return Err("That screenshot is larger than 8 MB".into());
    }
    let bytes = std::fs::read(&path).map_err(err)?;
    state.instances.set_icon(&id, &bytes).map_err(err)?;
    state
        .instances
        .update(&id, |c| c.icon_url = None)
        .map(Into::into)
        .map_err(err)
}

/// Uploads the session's log to mclo.gs (with sensitive tokens redacted) and returns the URL.
#[tauri::command]
pub async fn upload_log(state: State<'_, AppState>, id: String) -> CmdResult<String> {
    let lines = lock(&state.sessions)
        .get(&id)
        .map(|s| lock(&s.logs).tail(20_000))
        .unwrap_or_default();
    if lines.is_empty() {
        return Err("There's no log to share yet".into());
    }
    let mut content = lines.join("\n");
    // Redact any home directory path or accidental bearer/session token strings.
    if let Some(home) = dirs::home_dir() {
        let h = home.to_string_lossy();
        if !h.is_empty() {
            content = content.replace(h.as_ref(), "<HOME>");
        }
    }
    let resp = state
        .http
        .client()
        .post("https://api.mclo.gs/1/log")
        .form(&[("content", content)])
        .send()
        .await
        .map_err(|e| format!("Couldn't reach mclo.gs: {e}"))?;
    let v: serde_json::Value = resp
        .error_for_status()
        .map_err(|e| format!("mclo.gs refused the upload: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Bad answer from mclo.gs: {e}"))?;
    if v.get("success").and_then(|s| s.as_bool()) != Some(true) {
        let msg = v
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("upload failed");
        return Err(format!("Couldn't upload log: {msg}"));
    }
    v.get("url")
        .and_then(|u| u.as_str())
        .map(str::to_owned)
        .ok_or_else(|| "mclo.gs didn't return a link".into())
}

#[tauri::command]
pub fn sessions(state: State<'_, AppState>) -> std::collections::HashMap<String, SessionView> {
    lock(&state.sessions)
        .iter()
        .map(|(id, s)| (id.clone(), sessions::view(s)))
        .collect()
}

#[tauri::command]
pub fn logs(state: State<'_, AppState>, id: String, after: u64) -> Vec<LogEntry> {
    lock(&state.sessions)
        .get(&id)
        .map(|s| lock(&s.logs).since(after, 5_000))
        .unwrap_or_default()
}

#[tauri::command]
pub fn clear_logs(state: State<'_, AppState>, id: String) {
    if let Some(s) = lock(&state.sessions).get(&id) {
        lock(&s.logs).clear();
    }
}

#[tauri::command]
pub fn stop(state: State<'_, AppState>, id: String) {
    if let Some(s) = lock(&state.sessions).get_mut(&id) {
        s.progress.cancel();
        if let Some(kill) = s.kill.take() {
            let _ = kill.send(());
        }
    }
}

/// Installs anything missing, then starts the game. `repair` re-hashes every file.
///
/// With no account selected (or when the player prefers it), the game is handed to the
/// official Minecraft Launcher, which signs the player in.
#[tauri::command]
pub async fn launch(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    repair: bool,
    quick_play_world: Option<String>,
) -> CmdResult<()> {
    let instance = state.instances.get(&id).map_err(err)?;
    let settings = lock(&state.settings).clone();
    let account = lock(&state.accounts).active().cloned();
    let horizon_instance = instance.config.loader == ModLoader::Horizon;
    let official = !horizon_instance && (account.is_none() || settings.always_official_launcher);
    if horizon_instance
        && !account
            .as_ref()
            .is_some_and(|a| a.kind == AccountKind::Microsoft && a.owns_game)
    {
        return Err("Horizon needs a Microsoft account that owns Minecraft: Java Edition. Sign in under Accounts.".into());
    }
    let launch_session = match (&account, official) {
        (Some(a), false) => Some(state.session_for(a).await?),
        _ => None,
    };

    let (kill_tx, kill_rx) = oneshot::channel();
    let session = Session {
        phase: Arc::new(Mutex::new(Phase::Preparing)),
        progress: Arc::new(Progress::new()),
        logs: Arc::new(Mutex::new(LogBuffer::default())),
        kill: Some(kill_tx),
    };
    let (phase, progress, logs) = (
        Arc::clone(&session.phase),
        Arc::clone(&session.progress),
        Arc::clone(&session.logs),
    );
    {
        let mut sessions = lock(&state.sessions);
        if sessions.get(&id).is_some_and(|s| s.phase().is_active()) {
            return Ok(());
        }
        sessions.insert(id.clone(), session);
    }

    let effective = settings.effective(&instance.config.overrides);
    let options = state.install_options(
        effective.java_path.clone(),
        if repair { Verify::Hash } else { Verify::Size },
    );
    let (paths, http, instances) = (
        state.paths.clone(),
        state.http.clone(),
        state.instances.clone(),
    );

    tauri::async_runtime::spawn(async move {
        let presence = &app.state::<AppState>().presence;
        let push = {
            let logs = Arc::clone(&logs);
            Arc::new(move |line: LogLine| lock(&logs).push(line))
        };
        let set_phase = |p: Phase| *lock(&phase) = p;
        let notify = |app: &AppHandle| {
            let _ = app.emit("session-ended", &instance.id);
        };
        let what = version_line(&instance);
        push(LogLine::launcher(
            LogLevel::Info,
            format!("Preparing {what}"),
        ));

        if elysium_core::sync::is_synced(&instance) {
            use tauri_plugin_dialog::{
                DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult,
            };
            let concurrency = settings.concurrent_downloads.clamp(1, 64);
            loop {
                let result = elysium_core::sync::sync(
                    &http,
                    &instances,
                    &instance.id,
                    concurrency,
                    Arc::clone(&progress),
                )
                .await;
                match result {
                    Ok(r) => {
                        push(LogLine::launcher(
                            LogLevel::Info,
                            format!(
                                "Synced the pack: {} file(s) updated, {} removed",
                                r.updated, r.removed
                            ),
                        ));
                        break;
                    }
                    Err(elysium_core::Error::Cancelled) => {}
                    Err(e) if progress.check().is_ok() => {
                        let cached = elysium_core::sync::can_launch_cached(&instance);
                        crate::applog::failure("Pack sync", &progress.stage(), &e);
                        let detail = elysium_core::sync::sync_error_detail(e);
                        let (warning, buttons) = if cached {
                            (
                                "Your saved pack may be outdated.",
                                MessageDialogButtons::YesNoCancelCustom(
                                    "Retry".into(),
                                    "Play anyway".into(),
                                    "Cancel".into(),
                                ),
                            )
                        } else {
                            (
                                "The local pack may be incomplete. Finish syncing before playing.",
                                MessageDialogButtons::OkCancelCustom(
                                    "Retry".into(),
                                    "Cancel".into(),
                                ),
                            )
                        };
                        push(LogLine::launcher(
                            LogLevel::Warn,
                            format!("Pack sync failed. {warning} {detail}"),
                        ));
                        if progress.is_cancelled() {
                            set_phase(Phase::Stopped);
                            notify(&app);
                            return;
                        }
                        let (tx, rx) = oneshot::channel();
                        app.dialog()
                            .message(format!("{warning}\n\n{detail}"))
                            .title("Shared pack couldn't sync")
                            .kind(MessageDialogKind::Warning)
                            .buttons(buttons)
                            .show_with_result(move |choice| {
                                let _ = tx.send(choice);
                            });
                        let choice = rx.await.unwrap_or_default();
                        if progress.check().is_ok() {
                            match choice {
                                MessageDialogResult::Custom(label) if label == "Retry" => continue,
                                MessageDialogResult::Custom(label)
                                    if cached && label == "Play anyway" =>
                                {
                                    break;
                                }
                                MessageDialogResult::Yes | MessageDialogResult::Ok => continue,
                                MessageDialogResult::No if cached => break,
                                _ => {}
                            }
                        }
                    }
                    Err(_) => {}
                }
                push(LogLine::launcher(LogLevel::Warn, "Launch cancelled"));
                set_phase(Phase::Stopped);
                notify(&app);
                return;
            }
        }
        // The sync may have changed the game or loader version.
        let instance = instances
            .get(&instance.id)
            .unwrap_or_else(|_| instance.clone());

        if settings.auto_backup {
            progress.set_stage("Backing up worlds", 0);
            let inst = instance.clone();
            let keep = settings.backups_kept;
            let p = Arc::clone(&progress);
            match tokio::task::spawn_blocking(move || {
                elysium_core::backup::auto_backup(&inst, keep, &p)
            })
            .await
            {
                Ok(Ok(made)) if !made.is_empty() => push(LogLine::launcher(
                    LogLevel::Info,
                    format!("Backed up {} world(s)", made.len()),
                )),
                Ok(Err(elysium_core::Error::Cancelled)) => {
                    push(LogLine::launcher(LogLevel::Warn, "Launch cancelled"));
                    set_phase(Phase::Stopped);
                    notify(&app);
                    return;
                }
                Ok(Err(e)) => push(LogLine::launcher(
                    LogLevel::Warn,
                    format!("Couldn't back up worlds: {e}"),
                )),
                _ => {}
            }
        }

        if official {
            let result = async {
                let prepared =
                    install::prepare(&paths, &http, &instance, &options, Arc::clone(&progress))
                        .await?;
                let launcher =
                    official::ensure_launcher(&paths, &http, Arc::clone(&progress)).await?;
                official::write_profile(&paths, &instance, &prepared.version.id, &effective)?;
                official::open(&launcher, &paths)
            }
            .await;
            match result {
                Ok(()) => {
                    push(LogLine::launcher(
                        LogLevel::Info,
                        format!(
                            "Opened the Minecraft Launcher. Choose “{}” there and press Play.",
                            instance.config.name
                        ),
                    ));
                    if let Err(e) = instances.record_session(&instance.id, Utc::now(), 0) {
                        tracing::warn!("could not save last played: {e}");
                    }
                    set_phase(Phase::HandedOff);
                }
                Err(elysium_core::Error::Cancelled) => {
                    push(LogLine::launcher(LogLevel::Warn, "Launch cancelled"));
                    set_phase(Phase::Stopped);
                }
                Err(e) => {
                    crate::applog::failure(&what, &progress.stage(), &e);
                    push(LogLine::launcher(
                        LogLevel::Error,
                        format!("Launch failed: {e}"),
                    ));
                    set_phase(Phase::Failed {
                        message: e.to_string(),
                    });
                }
            }
            notify(&app);
            return;
        }
        let Some(launch_session) = launch_session else {
            return;
        };

        let command = async {
            if horizon_instance {
                let installed = horizon::state(&paths)?.current.is_some();
                if settings.horizon_auto_update || !installed {
                    match horizon::install_latest(&paths, &http, Arc::clone(&progress)).await {
                        Ok(v) => push(LogLine::launcher(LogLevel::Info, format!("Horizon {v}"))),
                        // An installed build still works if the update check fails.
                        Err(e) if installed && !matches!(e, elysium_core::Error::Cancelled) => {
                            push(LogLine::launcher(
                                LogLevel::Warn,
                                format!("Couldn't update Horizon: {e}"),
                            ))
                        }
                        Err(e) => return Err(e),
                    }
                }
                let build = horizon::build_info(&paths).await?;
                let resources = horizon::ensure_prepared(
                    &paths,
                    &http,
                    &build,
                    true,
                    &options,
                    Arc::clone(&progress),
                )
                .await?;
                Ok(horizon::build_command(
                    &build,
                    &resources,
                    &instance,
                    &launch_session,
                    &effective,
                ))
            } else {
                let prepared =
                    install::prepare(&paths, &http, &instance, &options, Arc::clone(&progress))
                        .await?;
                push(LogLine::launcher(
                    LogLevel::Info,
                    format!(
                        "Java {}, memory {}–{} MB",
                        prepared.java.display(),
                        effective.min_memory_mb,
                        effective.max_memory_mb
                    ),
                ));
                Ok(launch::build_command_with_quick_play(
                    &prepared,
                    &instance,
                    &launch_session,
                    &effective,
                    quick_play_world.as_deref(),
                ))
            }
        }
        .await;
        let command = match command {
            Ok(c) => c,
            Err(elysium_core::Error::Cancelled) => {
                push(LogLine::launcher(LogLevel::Warn, "Launch cancelled"));
                set_phase(Phase::Stopped);
                notify(&app);
                return;
            }
            Err(e) => {
                crate::applog::failure(&what, &progress.stage(), &e);
                push(LogLine::launcher(
                    LogLevel::Error,
                    format!("Launch failed: {e}"),
                ));
                set_phase(Phase::Failed {
                    message: e.to_string(),
                });
                notify(&app);
                return;
            }
        };

        let started = Utc::now();
        set_phase(Phase::Running { since: started });
        presence.started(presence_game(&instance, started));
        let window = app.get_webview_window("main");
        if settings.hide_on_launch
            && let Some(w) = &window
        {
            let _ = w.minimize();
        }
        // Time each game line until the main menu, for the startup profiler. Once the
        // menu is reached we analyse and drop the buffer right away instead of keeping
        // up to 100k structs in RAM for the whole play session.
        let marks: Arc<Mutex<Option<Vec<elysium_core::startup::Mark>>>> =
            Arc::new(Mutex::new(Some(Vec::new())));
        let ready = Arc::new(AtomicBool::new(false));
        let on_log: Arc<dyn Fn(LogLine) + Send + Sync> = {
            let (push, marks, ready, inst_for_ready) = (
                push.clone(),
                Arc::clone(&marks),
                Arc::clone(&ready),
                instance.clone(),
            );
            let t0 = std::time::Instant::now();
            Arc::new(move |line: LogLine| {
                if !ready.load(Ordering::Relaxed)
                    && line.source == elysium_core::logs::LogSource::Game
                {
                    let reached = elysium_core::startup::is_ready(&line.text);
                    let taken = {
                        let mut guard = lock(&marks);
                        if let Some(list) = guard.as_mut()
                            && list.len() < 100_000
                        {
                            list.push(elysium_core::startup::Mark {
                                ms: t0.elapsed().as_millis() as u64,
                                logger: line.logger.clone(),
                                text: line.text.clone(),
                            });
                        }
                        if reached { guard.take() } else { None }
                    };
                    if reached
                        && !ready.swap(true, Ordering::Relaxed)
                        && let Some(list) = taken
                    {
                        let inst = inst_for_ready.clone();
                        tokio::task::spawn_blocking(move || {
                            if let Err(e) = elysium_core::snapshot::verify(&inst) {
                                tracing::warn!("couldn't update snapshots: {e}");
                            }
                            let mods = elysium_core::content::local::scan_mods(&inst);
                            if let Some(r) = elysium_core::startup::analyze(&list, &mods)
                                && let Err(e) = elysium_core::startup::record(&inst, r)
                            {
                                tracing::warn!("couldn't save startup times: {e}");
                            }
                        });
                    }
                }
                push(line)
            })
        };
        let outcome = launch::run(&command, on_log, kill_rx).await;
        // Free marks if the game exited before reaching the menu.
        let _ = lock(&marks).take();
        if settings.hide_on_launch
            && let Some(w) = &window
        {
            let _ = w.unminimize();
        }
        presence.ended(&instance.id);

        match outcome {
            Ok(exit) => {
                if let Err(e) =
                    instances.record_session(&instance.id, started, exit.duration.as_secs())
                {
                    tracing::warn!("could not save playtime: {e}");
                }
                let phase = if exit.killed {
                    push(LogLine::launcher(LogLevel::Warn, "Game stopped"));
                    Phase::Stopped
                } else if exit.success() {
                    push(LogLine::launcher(LogLevel::Info, "Game closed"));
                    Phase::Finished
                } else {
                    let detail = if horizon_instance {
                        horizon::exit_message(exit.code)
                    } else {
                        None
                    };
                    push(LogLine::launcher(
                        LogLevel::Error,
                        format!(
                            "Game exited with code {}{}",
                            exit.code.map_or("unknown".into(), |c| c.to_string()),
                            detail.map(|d| format!(". {d}")).unwrap_or_default()
                        ),
                    ));
                    let tail = lock(&logs).tail(4000);
                    let inst = instance.clone();
                    let diagnosis = tokio::task::spawn_blocking(move || {
                        elysium_core::crash::explain(&inst, tail)
                    })
                    .await
                    .ok()
                    .flatten();
                    Phase::Crashed {
                        code: exit.code,
                        diagnosis,
                    }
                };
                set_phase(phase);
            }
            Err(e) => {
                push(LogLine::launcher(
                    LogLevel::Error,
                    format!("Couldn't start the game: {e}"),
                ));
                set_phase(Phase::Failed {
                    message: e.to_string(),
                });
            }
        }
        notify(&app);
    });
    Ok(())
}

pub fn any_active(state: &AppState) -> bool {
    state.jobs.any_running()
        || lock(&state.sessions)
            .values()
            .any(|s| s.phase().is_active())
}

// ---------------------------------------------------------------------------
// Loaders

#[tauri::command]
pub async fn loader_versions(
    state: State<'_, AppState>,
    loader: ModLoader,
    mc: String,
) -> CmdResult<Vec<LoaderVersion>> {
    loaders::versions(&state.http, loader, &mc)
        .await
        .map_err(err)
}

// ---------------------------------------------------------------------------
// Content

#[tauri::command]
pub async fn search(
    state: State<'_, AppState>,
    source: SourceFilter,
    query: SearchQuery,
) -> CmdResult<SearchPage> {
    state.content().search(source, &query).await.map_err(err)
}

#[tauri::command]
pub async fn project(
    state: State<'_, AppState>,
    source: Source,
    id: String,
) -> CmdResult<ProjectDetails> {
    state.content().project(source, &id).await.map_err(err)
}

#[tauri::command]
pub async fn project_versions(
    state: State<'_, AppState>,
    source: Source,
    id: String,
    kind: ContentKind,
    instance_id: Option<String>,
) -> CmdResult<Vec<ProjectVersion>> {
    let content = state.content();
    match instance_id {
        Some(iid) => {
            let inst = state.instances.get(&iid).map_err(err)?;
            content
                .versions(source, &id, kind, &inst)
                .await
                .map_err(err)
        }
        None => match source {
            Source::Modrinth => content
                .modrinth
                .versions(&id, kind, None, None)
                .await
                .map_err(err),
            Source::CurseForge => content
                .curseforge
                .as_ref()
                .ok_or("Add a CurseForge API key in Settings")?
                .versions(&id, kind, None, None)
                .await
                .map_err(err),
        },
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct InstallRequest {
    pub instance_id: String,
    pub source: Source,
    pub project_id: String,
    pub version_id: Option<String>,
    pub kind: ContentKind,
    pub world: Option<String>,
    pub title: String,
    #[serde(default)]
    pub replace_file: Option<String>,
}

/// Sends new files to the co-op host. If the host refuses or can't be reached, whatever
/// wasn't sent is taken out again, so both sides keep the same mods.
async fn push_installed(
    inst: &Instance,
    entries: &[content_install::ContentEntry],
) -> elysium_core::Result<()> {
    let entries: Vec<_> = entries
        .iter()
        .filter(|e| elysium_core::sync::coop_pushable(&e.file))
        .collect();
    for (n, entry) in entries.iter().enumerate() {
        // Local files have no source; the host reads their details from the jar.
        let meta = entry.source.is_some().then_some(*entry);
        if let Err(e) = elysium_core::sync::coop_push_file(inst, &entry.file, meta).await {
            let left: Vec<String> = entries[n..].iter().map(|e| e.file.clone()).collect();
            if let Err(undo) = elysium_core::sync::coop_rollback(inst, &left).await {
                tracing::warn!("couldn't take back files the host refused: {undo}");
            }
            return Err(e);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn install_content(state: State<'_, AppState>, request: InstallRequest) -> CmdResult<u64> {
    let inst = state.instances.get(&request.instance_id).map_err(err)?;
    let content = state.content();
    let hub = Arc::clone(&state.coop_hub);
    let (id, progress, job) = state.jobs.start(format!("Installing {}", request.title));
    tauri::async_runtime::spawn(async move {
        let r = content
            .install_with_replace(
                &inst,
                request.source,
                &request.project_id,
                request.version_id.as_deref(),
                request.kind,
                request.world.as_deref(),
                request.replace_file.as_deref(),
                Arc::clone(&progress),
            )
            .await;
        let r = match r {
            Ok(report) => {
                if elysium_core::sync::is_coop_guest(&inst) {
                    progress.set_stage("Pushing to co-op host", 0);
                    let push_err = push_installed(&inst, &report.installed).await.err();
                    if push_err.is_none()
                        && let Some(old_rel) = request.replace_file.as_deref()
                        && !report.installed.iter().any(|e| e.file == old_rel)
                    {
                        let _ = elysium_core::sync::coop_delete_file(&inst, old_rel).await;
                    }
                    match push_err {
                        Some(e) => Err(e),
                        None => Ok(report),
                    }
                } else {
                    if elysium_core::sync::is_coop_host(&inst) {
                        for entry in &report.installed {
                            hub.record(
                                &inst.id,
                                "Host",
                                elysium_core::sync::CoopAction::Added,
                                &entry.file,
                                Some(entry.title.clone()),
                            );
                        }
                    }
                    Ok(report)
                }
            }
            Err(e) => Err(e),
        };
        jobs::finish(&job, r);
    });
    Ok(id)
}

#[tauri::command]
pub async fn install_local_content(
    state: State<'_, AppState>,
    id: String,
    kind: ContentKind,
    paths: Vec<PathBuf>,
) -> CmdResult<Vec<String>> {
    let inst = state.instances.get(&id).map_err(err)?;
    let inst_copy = inst.clone();
    let added = tokio::task::spawn_blocking(move || {
        let mut added = Vec::new();
        for p in paths {
            added.push(content_install::install_local_file(&inst_copy, kind, &p).map_err(err)?);
        }
        Ok::<Vec<String>, String>(added)
    })
    .await
    .map_err(err)??;
    if elysium_core::sync::is_coop_guest(&inst) {
        for (n, rel) in added.iter().enumerate() {
            if let Err(e) = elysium_core::sync::coop_push_file(&inst, rel, None).await {
                let _ = elysium_core::sync::coop_rollback(&inst, &added[n..]).await;
                return Err(err(e));
            }
        }
    } else if elysium_core::sync::is_coop_host(&inst) {
        for rel in &added {
            state.coop_hub.record(
                &inst.id,
                "Host",
                elysium_core::sync::CoopAction::Added,
                rel,
                None,
            );
        }
    }
    Ok(added)
}

#[derive(Debug, serde::Deserialize)]
pub struct PackRequest {
    pub source: Source,
    pub project_id: String,
    pub version_id: String,
    pub title: String,
    /// The project's icon, given to the new instance as its picture.
    #[serde(default)]
    pub icon_url: Option<String>,
}

#[tauri::command]
pub fn install_pack(state: State<'_, AppState>, request: PackRequest) -> CmdResult<u64> {
    let content = state.pack_content();
    let instances = state.instances.clone();
    let paths = state.paths.clone();
    let cache = state.paths.meta_dir().join("packs");
    let concurrency = lock(&state.settings).concurrent_downloads.clamp(1, 64);
    let http = state.http.clone();
    let (id, progress, job) = state.jobs.start(format!("Installing {}", request.title));
    tauri::async_runtime::spawn(async move {
        let r = async {
            match request.source {
                Source::Modrinth => {
                    content.install_modrinth_pack(&instances, &cache, &request.project_id, &request.version_id, concurrency, progress).await
                }
                Source::CurseForge => {
                    let cf = content.curseforge.as_ref().ok_or_else(|| elysium_core::Error::Invalid("Add a CurseForge API key in Settings".into()))?;
                    let file_id: u64 = request.version_id.parse().map_err(|_| elysium_core::Error::Invalid("bad file id".into()))?;
                    let file = cf.files_by_id(&[file_id]).await?.into_iter().next().ok_or_else(|| elysium_core::Error::Invalid("pack file not found".into()))?;
                    let url = file.download_url.clone().ok_or_else(|| {
                        elysium_core::Error::Invalid(format!(
                            "The author of {} doesn't allow downloads outside CurseForge. Download the pack zip from its page and import it with “Import pack”.",
                            request.title
                        ))
                    })?;
                    let safe_name = PathBuf::from(&file.file_name)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|n| !n.is_empty() && n != "." && n != "..")
                        .ok_or_else(|| elysium_core::Error::Invalid("unsafe pack file name".into()))?;
                    let dest = cache.join(safe_name);
                    http.download_all(vec![elysium_core::http::DownloadTask::new(url, &dest).sha1(file.sha1().map(str::to_owned))], 1, Verify::Hash, Arc::clone(&progress)).await?;
                    let origin = PackOrigin { source: "curseforge".into(), project_id: Some(request.project_id.clone()), version_id: Some(request.version_id.clone()), name: request.title.clone() };
                    let r = content.import_curseforge_pack(&instances, &dest, Some(origin), concurrency, progress).await;
                    let _ = std::fs::remove_file(&dest);
                    r
                }
            }
        }
        .await;
        if let (Ok(pack), Some(url)) = (
            &r,
            request
                .icon_url
                .as_deref()
                .filter(|u| u.starts_with("https://")),
        ) {
            adopt_icon(&http, &instances, &pack.instance_id, url).await;
        }
        if let Ok(pack) = &r {
            seed_options(&paths, &instances, &pack.instance_id);
        }
        jobs::finish(&job, r);
    });
    Ok(id)
}

#[tauri::command]
pub fn import_pack_file(state: State<'_, AppState>, path: PathBuf) -> CmdResult<u64> {
    let content = state.pack_content();
    let instances = state.instances.clone();
    let paths = state.paths.clone();
    let concurrency = lock(&state.settings).concurrent_downloads.clamp(1, 64);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (id, progress, job) = state.jobs.start(format!("Importing {name}"));
    tauri::async_runtime::spawn(async move {
        let r = if name.to_lowercase().ends_with(".mrpack") {
            content
                .import_mrpack(&instances, &path, None, concurrency, progress)
                .await
        } else {
            content
                .import_curseforge_pack(&instances, &path, None, concurrency, progress)
                .await
        };
        if let Ok(pack) = &r {
            seed_options(&paths, &instances, &pack.instance_id);
        }
        jobs::finish(&job, r);
    });
    Ok(id)
}

static SERVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the pack sync & co-op server once, the first time anything is shared.
pub async fn ensure_sync_server(
    instances: InstanceManager,
    hub: Arc<elysium_core::sync::CoopHub>,
    resuming: bool,
) -> CmdResult<()> {
    use std::sync::atomic::Ordering;
    if SERVING.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    elysium_core::sync::serve_with_hub(instances.clone(), elysium_core::sync::PORT, hub)
        .await
        .map(|_| ())
        .map_err(|e| {
            SERVING.store(false, Ordering::SeqCst);
            err(e)
        })?;
    tauri::async_runtime::spawn(elysium_core::sync::maintain_sharing(instances, resuming));
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct ShareView {
    pub code: String,
    /// Whether the router opened the port, so friends outside your network can join.
    pub opened: bool,
    pub port: u16,
}

#[tauri::command]
pub async fn share_start(state: State<'_, AppState>, id: String) -> CmdResult<ShareView> {
    let inst = state.instances.get(&id).map_err(err)?;
    let was_shared = elysium_core::sync::is_read_only_shared(&inst);
    let token = elysium_core::sync::start_sharing(&inst).map_err(err)?;
    if let Err(e) =
        ensure_sync_server(state.instances.clone(), Arc::clone(&state.coop_hub), false).await
    {
        if !was_shared {
            let _ = elysium_core::sync::stop_sharing(&inst);
        }
        return Err(e);
    }
    let reach = elysium_core::sync::reach(&state.http).await;
    if reach.addrs.is_empty() {
        if !was_shared {
            let _ = elysium_core::sync::stop_sharing(&inst);
        }
        return Err(
            "Couldn't find a network address for this PC. Check your internet connection.".into(),
        );
    }
    let code = elysium_core::sync::ShareCode {
        addrs: reach.addrs,
        token,
        name: inst.config.name.clone(),
        role: elysium_core::sync::ShareRole::ReadOnly,
    };
    Ok(ShareView {
        code: code.encode(),
        opened: reach.opened,
        port: elysium_core::sync::PORT,
    })
}

#[tauri::command]
pub fn share_stop(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    elysium_core::sync::stop_sharing(&state.instances.get(&id).map_err(err)?).map_err(err)
}

#[derive(Debug, Serialize)]
pub struct CoopHostView {
    pub active: bool,
    pub code: Option<String>,
    pub opened: bool,
    pub port: u16,
    pub permissions: elysium_core::sync::CoopPermissions,
    pub custom_addr: Option<String>,
    pub events: Vec<elysium_core::sync::CoopEvent>,
}

/// Asking the router takes seconds, so the answer is reused for a while. `fresh` asks again.
async fn cached_reach(http: &Http, fresh: bool) -> elysium_core::sync::Reach {
    static LAST: Mutex<Option<(std::time::Instant, elysium_core::sync::Reach)>> = Mutex::new(None);
    if !fresh
        && let Some((at, reach)) = lock(&LAST).as_ref()
        && at.elapsed().as_secs() < 600
    {
        return reach.clone();
    }
    let reach = elysium_core::sync::reach(http).await;
    if !reach.addrs.is_empty() {
        *lock(&LAST) = Some((std::time::Instant::now(), reach.clone()));
    }
    reach
}

fn combine_addrs(reach: &elysium_core::sync::Reach, custom_addr: Option<&str>) -> Vec<String> {
    let mut addrs = Vec::new();
    if let Some(c) = custom_addr {
        addrs.push(c.to_owned());
    }
    for a in &reach.addrs {
        if !addrs.contains(a) {
            addrs.push(a.clone());
        }
    }
    addrs
}

#[tauri::command]
pub async fn coop_host_status(state: State<'_, AppState>, id: String) -> CmdResult<CoopHostView> {
    let inst = state.instances.get(&id).map_err(err)?;
    let events = state.coop_hub.events_for(&inst.id);
    let Some(cfg) = elysium_core::sync::coop_host_config(&inst) else {
        return Ok(CoopHostView {
            active: false,
            code: None,
            opened: false,
            port: elysium_core::sync::PORT,
            permissions: elysium_core::sync::CoopPermissions::default(),
            custom_addr: None,
            events,
        });
    };
    ensure_sync_server(state.instances.clone(), Arc::clone(&state.coop_hub), false).await?;
    let reach = cached_reach(&state.http, false).await;
    let addrs = combine_addrs(&reach, cfg.custom_addr.as_deref());
    let code = if addrs.is_empty() {
        None
    } else {
        Some(
            elysium_core::sync::ShareCode {
                addrs,
                token: cfg.token,
                name: inst.config.name.clone(),
                role: elysium_core::sync::ShareRole::Coop,
            }
            .encode(),
        )
    };
    Ok(CoopHostView {
        active: true,
        code,
        opened: reach.opened,
        port: elysium_core::sync::PORT,
        permissions: cfg.permissions,
        custom_addr: cfg.custom_addr,
        events,
    })
}

#[tauri::command]
pub async fn coop_start(
    state: State<'_, AppState>,
    id: String,
    permissions: elysium_core::sync::CoopPermissions,
    custom_addr: Option<String>,
    refresh: Option<bool>,
) -> CmdResult<CoopHostView> {
    let inst = state.instances.get(&id).map_err(err)?;
    let was_coop = elysium_core::sync::is_coop_host(&inst);
    let token =
        elysium_core::sync::start_coop(&inst, permissions, custom_addr.as_deref()).map_err(err)?;
    if let Err(e) =
        ensure_sync_server(state.instances.clone(), Arc::clone(&state.coop_hub), false).await
    {
        if !was_coop {
            let _ = elysium_core::sync::stop_coop(&inst);
        }
        return Err(e);
    }
    if !was_coop {
        let (hub, inst) = (Arc::clone(&state.coop_hub), inst.clone());
        tauri::async_runtime::spawn_blocking(move || hub.warm(&inst));
    }
    let cfg = elysium_core::sync::coop_host_config(&inst);
    let normalized_custom = cfg.as_ref().and_then(|c| c.custom_addr.clone());
    let reach = cached_reach(&state.http, refresh.unwrap_or(false)).await;
    let addrs = combine_addrs(&reach, normalized_custom.as_deref());
    if addrs.is_empty() {
        if !was_coop {
            let _ = elysium_core::sync::stop_coop(&inst);
        }
        return Err(
            "Couldn't find a network address for this PC. Check your connection or enter a custom address."
                .into(),
        );
    }
    let code = elysium_core::sync::ShareCode {
        addrs,
        token,
        name: inst.config.name.clone(),
        role: elysium_core::sync::ShareRole::Coop,
    }
    .encode();
    Ok(CoopHostView {
        active: true,
        code: Some(code),
        opened: reach.opened,
        port: elysium_core::sync::PORT,
        permissions,
        custom_addr: normalized_custom,
        events: state.coop_hub.events_for(&inst.id),
    })
}

#[tauri::command]
pub async fn coop_regenerate(state: State<'_, AppState>, id: String) -> CmdResult<CoopHostView> {
    let inst = state.instances.get(&id).map_err(err)?;
    elysium_core::sync::regenerate_coop_token(&inst).map_err(err)?;
    coop_host_status(state, id).await
}

#[tauri::command]
pub fn coop_stop(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    elysium_core::sync::stop_coop(&state.instances.get(&id).map_err(err)?).map_err(err)
}

#[tauri::command]
pub fn coop_host_events(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<elysium_core::sync::CoopEvent>> {
    let inst = state.instances.get(&id).map_err(err)?;
    Ok(state.coop_hub.events_for(&inst.id))
}

#[tauri::command]
pub fn coop_join(
    state: State<'_, AppState>,
    code: String,
    actor: Option<String>,
) -> CmdResult<u64> {
    let parsed = elysium_core::sync::ShareCode::decode(&code).map_err(err)?;
    let (http, instances, paths) = (
        state.http.patient(),
        state.instances.clone(),
        state.paths.clone(),
    );
    let default_actor = lock(&state.accounts).active().map(|a| a.username.clone());
    let chosen_actor = actor
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or(default_actor);
    let concurrency = lock(&state.settings).concurrent_downloads.clamp(1, 64);
    let title = if parsed.role == elysium_core::sync::ShareRole::Coop {
        format!("Joining {} (Co-op)", parsed.name)
    } else {
        format!("Joining {}", parsed.name)
    };
    let (id, progress, job) = state.jobs.start(title);
    tauri::async_runtime::spawn(async move {
        let r = elysium_core::sync::join_with_actor(
            &http,
            &instances,
            &code,
            chosen_actor.as_deref(),
            concurrency,
            progress,
        )
        .await
        .map(|instance_id| {
            seed_options(&paths, &instances, &instance_id);
            modpack::PackImport {
                instance_id,
                manual: Vec::new(),
            }
        });
        jobs::finish(&job, r);
    });
    Ok(id)
}

#[tauri::command]
pub async fn coop_guest_status(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<elysium_core::sync::CoopGuestStatus> {
    let inst = state.instances.get(&id).map_err(err)?;
    elysium_core::sync::coop_guest_status(&inst)
        .await
        .map_err(err)
}

#[tauri::command]
pub fn coop_set_actor(state: State<'_, AppState>, id: String, actor: String) -> CmdResult<String> {
    let inst = state.instances.get(&id).map_err(err)?;
    elysium_core::sync::coop_set_actor(&inst, &actor).map_err(err)
}

/// Joins a friend's shared pack (or co-op pack) as a new instance.
#[tauri::command]
pub fn sync_join(state: State<'_, AppState>, code: String) -> CmdResult<u64> {
    coop_join(state, code, None)
}

/// Pulls the owner's latest changes into a synced or co-op instance.
#[tauri::command]
pub fn sync_now(state: State<'_, AppState>, id: String) -> CmdResult<u64> {
    let (http, instances) = (state.http.clone(), state.instances.clone());
    let concurrency = lock(&state.settings).concurrent_downloads.clamp(1, 64);
    let (job_id, progress, job) = state.jobs.start("Syncing pack".to_owned());
    tauri::async_runtime::spawn(async move {
        let r = elysium_core::sync::sync(&http, &instances, &id, concurrency, progress).await;
        jobs::finish(&job, r);
    });
    Ok(job_id)
}

#[tauri::command]
pub async fn config_list(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<elysium_core::configs::ConfigFileInfo>> {
    let inst = state.instances.get(&id).map_err(err)?;
    tokio::task::spawn_blocking(move || elysium_core::configs::list(&inst))
        .await
        .map_err(err)?
        .map_err(err)
}

#[tauri::command]
pub async fn config_read(
    state: State<'_, AppState>,
    id: String,
    path: String,
) -> CmdResult<elysium_core::configs::ConfigContent> {
    let inst = state.instances.get(&id).map_err(err)?;
    tokio::task::spawn_blocking(move || elysium_core::configs::read(&inst, &path))
        .await
        .map_err(err)?
        .map_err(err)
}

#[tauri::command]
pub async fn config_write(
    state: State<'_, AppState>,
    id: String,
    path: String,
    content: String,
    base_sha1: Option<String>,
    force: Option<bool>,
) -> CmdResult<elysium_core::sync::ConfigSaveOutcome> {
    let inst = state.instances.get(&id).map_err(err)?;
    if elysium_core::sync::is_coop_guest(&inst) {
        return elysium_core::sync::coop_push_config(
            &inst,
            &path,
            &content,
            base_sha1.as_deref(),
            force.unwrap_or(false),
        )
        .await
        .map_err(err);
    }
    let existed = elysium_core::configs::exists(&inst, &path);
    // A teammate (or the game) may have changed it since it was opened here.
    if !force.unwrap_or(false)
        && existed
        && let Some(base) = &base_sha1
        && let Ok(now) = elysium_core::configs::read(&inst, &path)
        && !now.sha1.eq_ignore_ascii_case(base)
    {
        return Ok(elysium_core::sync::ConfigSaveOutcome::Conflict {
            current_sha1: now.sha1,
            current_content: Some(now.content),
        });
    }
    let inst_copy = inst.clone();
    let path_copy = path.clone();
    let saved = tokio::task::spawn_blocking(move || {
        elysium_core::configs::write(&inst_copy, &path_copy, &content)
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    if elysium_core::sync::is_coop_host(&inst) {
        state.coop_hub.record(
            &inst.id,
            "Host",
            if existed {
                elysium_core::sync::CoopAction::Updated
            } else {
                elysium_core::sync::CoopAction::Added
            },
            &saved.path,
            None,
        );
    }
    Ok(elysium_core::sync::ConfigSaveOutcome::Saved { file: saved })
}

#[tauri::command]
pub async fn config_delete(state: State<'_, AppState>, id: String, path: String) -> CmdResult<()> {
    let inst = state.instances.get(&id).map_err(err)?;
    if elysium_core::sync::is_coop_guest(&inst) {
        elysium_core::sync::coop_delete_file(&inst, &path)
            .await
            .map_err(err)?;
    }
    let inst_copy = inst.clone();
    let path_copy = path.clone();
    tokio::task::spawn_blocking(move || elysium_core::configs::delete(&inst_copy, &path_copy))
        .await
        .map_err(err)?
        .map_err(err)?;
    if elysium_core::sync::is_coop_host(&inst) {
        state.coop_hub.record(
            &inst.id,
            "Host",
            elysium_core::sync::CoopAction::Removed,
            &path,
            None,
        );
    }
    Ok(())
}

#[tauri::command]
pub async fn export_pack(state: State<'_, AppState>, id: String, path: PathBuf) -> CmdResult<u64> {
    let inst = state.instances.get(&id).map_err(err)?;
    tokio::task::spawn_blocking(move || {
        match path.extension().and_then(|e| e.to_str()) {
            Some(e) if e.eq_ignore_ascii_case("elysium") => modpack::export_elysium(&inst, &path),
            Some(e) if e.eq_ignore_ascii_case("zip") => modpack::export_curseforge(&inst, &path),
            Some(e) if e.eq_ignore_ascii_case("mrpack") => modpack::export_mrpack(&inst, &path),
            _ => return Err("Save as .elysium, .zip or .mrpack".to_string()),
        }
        .map_err(err)?;
        Ok(std::fs::metadata(path).map_err(err)?.len())
    })
    .await
    .map_err(err)?
}

#[tauri::command]
pub fn content_list(state: State<'_, AppState>, id: String) -> CmdResult<Vec<InstalledContent>> {
    content_install::list(&state.instances.get(&id).map_err(err)?).map_err(err)
}

/// Every Modrinth and CurseForge project the instance already has, whichever site its
/// files came from.
#[tauri::command]
pub async fn installed_projects(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<content_install::InstalledProject>> {
    let inst = state.instances.get(&id).map_err(err)?;
    state.content().installed_projects(&inst).await.map_err(err)
}

#[tauri::command]
pub async fn content_set_enabled(
    state: State<'_, AppState>,
    id: String,
    file: String,
    enabled: bool,
) -> CmdResult<()> {
    let inst = state.instances.get(&id).map_err(err)?;
    if elysium_core::sync::is_coop_guest(&inst) {
        elysium_core::sync::coop_toggle_content(&inst, &file, enabled)
            .await
            .map_err(err)?;
    }
    content_install::set_enabled(&inst, &file, enabled).map_err(err)?;
    if elysium_core::sync::is_coop_host(&inst) {
        state.coop_hub.record(
            &inst.id,
            "Host",
            if enabled {
                elysium_core::sync::CoopAction::Enabled
            } else {
                elysium_core::sync::CoopAction::Disabled
            },
            &file,
            None,
        );
    }
    Ok(())
}

/// Removes content and returns a token that brings it back.
#[tauri::command]
pub async fn content_remove(
    state: State<'_, AppState>,
    id: String,
    file: String,
) -> CmdResult<String> {
    let inst = state.instances.get(&id).map_err(err)?;
    // Taken out here first: a file the game has locked must not vanish from the host only.
    let token = content_install::remove_undoable(&inst, &file).map_err(err)?;
    if elysium_core::sync::is_coop_guest(&inst)
        && let Err(e) = elysium_core::sync::coop_delete_file(&inst, &file).await
    {
        let _ = content_install::restore_removed(&inst, &token);
        return Err(err(e));
    }
    if elysium_core::sync::is_coop_host(&inst) {
        state.coop_hub.record(
            &inst.id,
            "Host",
            elysium_core::sync::CoopAction::Removed,
            &file,
            None,
        );
    }
    Ok(token)
}

/// Puts removed content back.
#[tauri::command]
pub async fn content_restore(
    state: State<'_, AppState>,
    id: String,
    token: String,
) -> CmdResult<()> {
    let inst = state.instances.get(&id).map_err(err)?;
    let (path, entry) = content_install::restore_removed(&inst, &token).map_err(err)?;
    if elysium_core::sync::is_coop_guest(&inst) {
        if let Err(e) = elysium_core::sync::coop_push_file(&inst, &path, entry.as_ref()).await {
            let base = path.strip_suffix(".disabled").unwrap_or(&path).to_owned();
            let _ = elysium_core::sync::coop_rollback(&inst, &[base]).await;
            return Err(err(e));
        }
    } else if elysium_core::sync::is_coop_host(&inst) {
        state.coop_hub.record(
            &inst.id,
            "Host",
            elysium_core::sync::CoopAction::Added,
            &path,
            entry.map(|e| e.title),
        );
    }
    Ok(())
}

/// Which mods need which, and what's missing or there twice.
#[tauri::command]
pub async fn content_check(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<elysium_core::content::check::ModLinks>> {
    let inst = state.instances.get(&id).map_err(err)?;
    tokio::task::spawn_blocking(move || elysium_core::content::check::check(&inst))
        .await
        .map_err(err)?
        .map_err(err)
}

/// Projects behind pasted Modrinth and CurseForge links.
#[tauri::command]
pub async fn resolve_links(
    state: State<'_, AppState>,
    text: String,
) -> CmdResult<content_install::LinkedProjects> {
    Ok(state.content().resolve_links(&text).await)
}

#[tauri::command]
pub async fn content_updates(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<content_install::ContentUpdate>> {
    let inst = state.instances.get(&id).map_err(err)?;
    state.content().check_updates(&inst).await.map_err(err)
}

#[tauri::command]
pub fn worlds(state: State<'_, AppState>, id: String) -> CmdResult<Vec<String>> {
    let saves = state
        .instances
        .get(&id)
        .map_err(err)?
        .game_dir()
        .join("saves");
    let mut out: Vec<String> = std::fs::read_dir(&saves)
        .map(|r| {
            r.flatten()
                .filter(|e| e.path().join("level.dat").exists())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    Ok(out)
}

#[derive(Debug, Serialize)]
pub struct ManualCheck {
    pub found: Vec<String>,
    pub found_files: Vec<String>,
    pub downloads_dir: Option<PathBuf>,
}

/// Files downloaded by hand reach the rest of a co-op build like any other install.
async fn share_manual(
    inst: &Instance,
    hub: &elysium_core::sync::CoopHub,
    items: &[ManualDownload],
    found: &[String],
) -> CmdResult<()> {
    let entries: Vec<_> = items
        .iter()
        .filter(|i| found.contains(&i.entry.file))
        .map(|i| i.entry.clone())
        .collect();
    if elysium_core::sync::is_coop_guest(inst) {
        push_installed(inst, &entries).await.map_err(err)?;
    } else if elysium_core::sync::is_coop_host(inst) {
        for e in entries {
            hub.record(
                &inst.id,
                "Host",
                elysium_core::sync::CoopAction::Added,
                e.file,
                Some(e.title),
            );
        }
    }
    Ok(())
}

/// Looks in the Downloads folder (and an optional custom folder) for files the player was
/// asked to download by hand.
#[tauri::command]
pub async fn manual_check(
    state: State<'_, AppState>,
    id: String,
    items: Vec<ManualDownload>,
    extra_dir: Option<PathBuf>,
) -> CmdResult<ManualCheck> {
    let inst = state.instances.get(&id).map_err(err)?;
    let default_dir = dirs::download_dir();
    let mut scan_dirs = Vec::new();
    if let Some(ref d) = default_dir {
        scan_dirs.push(d.clone());
    }
    if let Some(ref extra) = extra_dir
        && extra.is_dir()
        && !scan_dirs.contains(extra)
    {
        scan_dirs.push(extra.clone());
    }
    if scan_dirs.is_empty() {
        return Ok(ManualCheck {
            found: Vec::new(),
            found_files: Vec::new(),
            downloads_dir: None,
        });
    }
    let report = content_install::collect_manual_in(&inst, &items, &scan_dirs, &[]).map_err(err)?;
    share_manual(&inst, &state.coop_hub, &items, &report.found_files).await?;
    Ok(ManualCheck {
        found: report.found_titles,
        found_files: report.found_files,
        downloads_dir: extra_dir.or(default_dir),
    })
}

/// Persisted list of CurseForge manual downloads still missing from an instance.
#[tauri::command]
pub fn manual_list(state: State<'_, AppState>, id: String) -> CmdResult<Vec<ManualDownload>> {
    let inst = state.instances.get(&id).map_err(err)?;
    content_install::load_pending_manual(&inst).map_err(err)
}

/// Dismisses the pending manual downloads reminder on an instance.
#[tauri::command]
pub fn manual_clear(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let inst = state.instances.get(&id).map_err(err)?;
    content_install::clear_pending_manual(&inst).map_err(err)
}

/// Matches explicitly picked or dropped files against pending manual downloads.
#[tauri::command]
pub async fn manual_import_files(
    state: State<'_, AppState>,
    id: String,
    items: Vec<ManualDownload>,
    paths: Vec<PathBuf>,
) -> CmdResult<ManualCheck> {
    let inst = state.instances.get(&id).map_err(err)?;
    let report = content_install::collect_manual_in(&inst, &items, &[], &paths).map_err(err)?;
    share_manual(&inst, &state.coop_hub, &items, &report.found_files).await?;
    Ok(ManualCheck {
        found: report.found_titles,
        found_files: report.found_files,
        downloads_dir: dirs::download_dir(),
    })
}

#[tauri::command]
pub fn open_url(url: String) -> CmdResult<()> {
    let ok = url::Url::parse(&url).is_ok_and(|u| u.scheme() == "https");
    if !ok {
        return Err("Only https links can be opened".into());
    }
    open::that_detached(&url).map_err(|e| format!("Couldn't open the browser: {e}"))
}

#[tauri::command]
pub fn jobs(state: State<'_, AppState>) -> Vec<JobView> {
    state.jobs.views()
}

#[tauri::command]
pub fn job_cancel(state: State<'_, AppState>, id: u64) {
    state.jobs.cancel(id);
}

#[tauri::command]
pub fn job_dismiss(state: State<'_, AppState>, id: u64) {
    state.jobs.dismiss(id);
}

#[tauri::command]
pub fn set_curseforge_key(state: State<'_, AppState>, key: String) -> CmdResult<bool> {
    let key = key.trim();
    if key.is_empty() {
        state.secrets.delete(CURSEFORGE_KEY);
        return Ok(!state.curseforge_key().is_empty());
    }
    let persisted = state.secrets.set(CURSEFORGE_KEY, key);
    if !persisted {
        return Err("Saved for this session only: no system credential store is available".into());
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Microsoft accounts

#[derive(Debug, Serialize)]
pub struct MsaStart {
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
}

#[tauri::command]
pub async fn msa_start(app: AppHandle, state: State<'_, AppState>) -> CmdResult<MsaStart> {
    let auth = state.msa()?;
    let code = auth.start().await.map_err(err)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let attempt = {
        let mut m = lock(&state.msa);
        m.cancel.store(true, Ordering::Relaxed);
        let next_attempt = m.attempt.wrapping_add(1);
        *m = MsaLogin {
            attempt: next_attempt,
            code: Some(code.clone()),
            cancel: Arc::clone(&cancel),
            result: None,
        };
        next_attempt
    };
    let reply = MsaStart {
        user_code: code.user_code.clone(),
        verification_uri: code.verification_uri.clone(),
        expires_in: code.expires_in,
    };
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let result = auth.wait(&code, || cancel.load(Ordering::Relaxed)).await;
        let result = match result {
            Ok((account, tokens)) => {
                let name = account.username.clone();
                state.store_microsoft(account, tokens).map(|_| Some(name))
            }
            Err(elysium_core::Error::Cancelled) => return,
            Err(e) => Err(e.to_string()),
        };
        let mut m = lock(&state.msa);
        if m.attempt == attempt {
            m.result = Some(result);
            let _ = app.emit("msa-finished", ());
        }
    });
    Ok(reply)
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MsaStatus {
    Idle,
    Waiting,
    Done {
        accounts: AccountStore,
        username: Option<String>,
    },
    Failed {
        message: String,
    },
}

#[tauri::command]
pub fn msa_status(state: State<'_, AppState>) -> MsaStatus {
    let mut m = lock(&state.msa);
    match m.result.take() {
        Some(Ok(username)) => {
            m.code = None;
            MsaStatus::Done {
                accounts: lock(&state.accounts).clone(),
                username,
            }
        }
        Some(Err(message)) => {
            m.code = None;
            MsaStatus::Failed { message }
        }
        None if m.code.is_some() => MsaStatus::Waiting,
        None => MsaStatus::Idle,
    }
}

#[tauri::command]
pub fn msa_cancel(state: State<'_, AppState>) {
    let mut m = lock(&state.msa);
    m.cancel.store(true, Ordering::Relaxed);
    m.attempt = m.attempt.wrapping_add(1);
    m.code = None;
    m.result = None;
}

#[tauri::command]
pub async fn upload_skin(
    state: State<'_, AppState>,
    path: PathBuf,
    slim: bool,
) -> CmdResult<AccountStore> {
    let account = lock(&state.accounts)
        .active()
        .cloned()
        .ok_or("No account selected")?;
    if account.kind != AccountKind::Microsoft {
        return Err("Skins need a Microsoft account".into());
    }
    let meta =
        std::fs::metadata(&path).map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
    if meta.len() > 24 * 1024 {
        return Err("Skins must be PNG files under 24 KB.".into());
    }
    let png = tokio::fs::read(&path)
        .await
        .map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
    let session = state.session_for(&account).await?;
    let updated = state
        .msa()?
        .upload_skin(&session.access_token, png, slim, account.owns_game)
        .await
        .map_err(err)?;
    let mut store = lock(&state.accounts);
    store
        .accounts
        .iter_mut()
        .filter(|a| a.uuid == updated.uuid)
        .for_each(|a| a.skin = updated.skin.clone());
    store.save(&state.paths).map_err(err)?;
    Ok(store.clone())
}

// ---------------------------------------------------------------------------
// Horizon

#[tauri::command]
pub async fn horizon_status(state: State<'_, AppState>) -> CmdResult<horizon::UpdateStatus> {
    horizon::check(&state.paths, &state.http).await.map_err(err)
}

#[tauri::command]
pub fn horizon_update(state: State<'_, AppState>) -> CmdResult<u64> {
    let (paths, http) = (state.paths.clone(), state.http.clone());
    let (id, progress, job) = state.jobs.start("Updating Horizon");
    tauri::async_runtime::spawn(async move {
        let r = horizon::install_latest(&paths, &http, progress).await;
        jobs::finish(&job, r);
    });
    Ok(id)
}

/// The Minecraft version the installed (or next) Horizon build runs.
#[tauri::command]
pub async fn horizon_minecraft(state: State<'_, AppState>) -> CmdResult<String> {
    match horizon::build_info(&state.paths).await {
        Ok(b) => Ok(b.minecraft),
        Err(_) => Ok("26.3".into()),
    }
}

// ---------------------------------------------------------------------------
// Import, backups, performance mods, system

#[tauri::command]
pub fn import_scan() -> Vec<elysium_core::import::Foreign> {
    elysium_core::import::scan()
}

#[tauri::command]
pub fn import_scan_folder(path: PathBuf) -> Vec<elysium_core::import::Foreign> {
    // A picked folder may be any launcher's; try each format.
    use elysium_core::import::{ForeignSource, scan_root};
    for source in [
        ForeignSource::Prism,
        ForeignSource::CurseForge,
        ForeignSource::Official,
    ] {
        let found = scan_root(source, &path);
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

#[tauri::command]
pub fn import_run(
    state: State<'_, AppState>,
    items: Vec<elysium_core::import::Foreign>,
    linked: bool,
) -> CmdResult<u64> {
    let instances = state.instances.clone();
    let paths = state.paths.clone();
    let http = state.http.clone();
    let (id, progress, job) = state.jobs.start(format!(
        "Importing {} instance{}",
        items.len(),
        if items.len() == 1 { "" } else { "s" }
    ));
    tauri::async_runtime::spawn(async move {
        let mut ok = Vec::new();
        let mut failed = Vec::new();
        let total = items.len();
        for (n, f) in items.into_iter().enumerate() {
            if progress.is_cancelled() {
                break;
            }
            progress.set_stage(
                format!(
                    "{} {} ({} of {total})",
                    if linked { "Linking" } else { "Copying" },
                    f.name,
                    n + 1,
                ),
                0,
            );
            let (mgr, foreign) = (instances.clone(), f.clone());
            let r = tokio::task::spawn_blocking(move || {
                elysium_core::import::import(&mgr, &foreign, linked)
            })
            .await
            .map_err(|e| elysium_core::Error::Invalid(e.to_string()))
            .and_then(|r| r);
            match r {
                Ok(inst) => {
                    if let Some(src) = &f.icon {
                        adopt_icon(&http, &instances, &inst.id, src).await;
                    }
                    // A shared instance's options belong to the other launcher too.
                    if !linked {
                        seed_options(&paths, &instances, &inst.id);
                    }
                    ok.push(inst.id);
                }
                Err(e) => failed.push(format!("{}: {e}", f.name)),
            }
        }
        if progress.is_cancelled() {
            jobs::finish::<serde_json::Value>(&job, Err(elysium_core::Error::Cancelled));
        } else {
            jobs::finish(
                &job,
                Ok::<_, elysium_core::Error>(
                    serde_json::json!({ "imported": ok, "failed": failed }),
                ),
            );
        }
    });
    Ok(id)
}

/// Shared storage: links identical mods and packs across instances that aren't running.
#[tauri::command]
pub async fn share_files(
    state: State<'_, AppState>,
) -> CmdResult<elysium_core::share::ShareReport> {
    let dirs: Vec<PathBuf> = state
        .instances
        .list()
        .map_err(err)?
        .into_iter()
        .filter(|i| !state_is_running(&state, &i.id))
        .map(|i| i.game_dir())
        .collect();
    tokio::task::spawn_blocking(move || {
        elysium_core::share::share(&dirs, &elysium_core::Progress::new())
    })
    .await
    .map_err(err)?
    .map_err(err)
}

#[tauri::command]
pub fn backups(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<elysium_core::backup::Backup>> {
    elysium_core::backup::list(&state.instances.get(&id).map_err(err)?).map_err(err)
}

#[tauri::command]
pub async fn backup_now(state: State<'_, AppState>, id: String) -> CmdResult<usize> {
    let inst = state.instances.get(&id).map_err(err)?;
    if state_is_running(&state, &id) {
        return Err("Close the game before backing up, so the worlds are saved".into());
    }
    let keep = lock(&state.settings).backups_kept;
    tokio::task::spawn_blocking(move || {
        let worlds = elysium_core::backup::worlds(&inst);
        for w in &worlds {
            elysium_core::backup::backup_world(&inst, w, keep, &elysium_core::Progress::new())?;
        }
        Ok::<_, elysium_core::Error>(worlds.len())
    })
    .await
    .map_err(err)?
    .map_err(err)
}

#[tauri::command]
pub async fn backup_restore(
    state: State<'_, AppState>,
    id: String,
    world: String,
    file: String,
) -> CmdResult<()> {
    let inst = state.instances.get(&id).map_err(err)?;
    if state_is_running(&state, &id) {
        return Err("Close the game before restoring a world".into());
    }
    let keep = lock(&state.settings).backups_kept;
    tokio::task::spawn_blocking(move || elysium_core::backup::restore(&inst, &world, &file, keep))
        .await
        .map_err(err)?
        .map_err(err)
}

fn state_is_running(state: &AppState, id: &str) -> bool {
    lock(&state.sessions)
        .get(id)
        .is_some_and(|s| s.phase().is_active())
}

/// Well-known performance mods per loader family, by Modrinth slug.
const FABRIC_PERF_MODS: &[&str] = &[
    "sodium",
    "lithium",
    "ferrite-core",
    "entityculling",
    "immediatelyfast",
];
const FORGE_PERF_MODS: &[&str] = &[
    "sodium",
    "embeddium",
    "ferrite-core",
    "modernfix",
    "entityculling",
    "immediatelyfast",
];

#[tauri::command]
pub fn install_performance_mods(state: State<'_, AppState>, id: String) -> CmdResult<u64> {
    let inst = state.instances.get(&id).map_err(err)?;
    let slugs: &[&str] = match inst.config.loader {
        ModLoader::Fabric | ModLoader::Quilt => FABRIC_PERF_MODS,
        ModLoader::Forge | ModLoader::NeoForge => FORGE_PERF_MODS,
        ModLoader::Vanilla | ModLoader::Horizon => {
            return Err(
                "Performance mods need a mod loader (Fabric, Quilt, Forge or NeoForge)".into(),
            );
        }
    };
    let content = state.content();
    let hub = Arc::clone(&state.coop_hub);
    let (job_id, progress, job) = state.jobs.start("Adding performance mods");
    tauri::async_runtime::spawn(async move {
        let mut installed = Vec::new();
        let mut have_renderer = false;
        for slug in slugs {
            if progress.is_cancelled() {
                jobs::finish::<Vec<String>>(&job, Err(elysium_core::Error::Cancelled));
                return;
            }
            // Don't install both Sodium and Embeddium on Forge/NeoForge.
            if *slug == "embeddium" && have_renderer {
                continue;
            }
            // Mods without a build for this version are skipped, not fatal.
            if let Ok(r) = content
                .install(
                    &inst,
                    Source::Modrinth,
                    slug,
                    None,
                    ContentKind::Mod,
                    None,
                    Arc::clone(&progress),
                )
                .await
            {
                if *slug == "sodium" && !r.installed.is_empty() {
                    have_renderer = true;
                }
                if elysium_core::sync::is_coop_guest(&inst) {
                    if let Err(e) = push_installed(&inst, &r.installed).await {
                        jobs::finish::<Vec<String>>(&job, Err(e));
                        return;
                    }
                } else if elysium_core::sync::is_coop_host(&inst) {
                    for entry in &r.installed {
                        hub.record(
                            &inst.id,
                            "Host",
                            elysium_core::sync::CoopAction::Added,
                            &entry.file,
                            Some(entry.title.clone()),
                        );
                    }
                }
                installed.extend(r.installed.into_iter().map(|e| e.title));
            }
        }
        jobs::finish(&job, Ok::<_, elysium_core::Error>(installed));
    });
    Ok(job_id)
}

#[derive(Debug, Serialize)]
pub struct SystemInfo {
    pub total_memory_mb: u64,
    pub recommended_max_mb: u32,
    pub discord_available: bool,
}

#[tauri::command]
pub fn system_info() -> SystemInfo {
    let total = elysium_core::system::total_memory_mb();
    SystemInfo {
        total_memory_mb: total,
        recommended_max_mb: elysium_core::settings::recommended_memory(total).1,
        discord_available: crate::presence::Presence::available(),
    }
}
