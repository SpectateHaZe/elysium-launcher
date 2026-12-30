//! Dedicated server packs. Only the generated folder is ever modified.
use crate::{
    Error, Paths, Progress, Result,
    content::{check, modrinth::Modrinth},
    error::IoContext,
    fsutil,
    http::{DownloadTask, Http, Verify},
    install::{self, InstallOptions},
    instance::{Instance, ModLoader},
    loaders, versions,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::process::Command;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Settings {
    pub port: u16,
    pub memory: u32,
    pub players: u16,
    pub distance: u8,
    #[serde(default)]
    pub rules: Rules,
    pub difficulty: String,
    pub mode: String,
    pub seed: String,
    pub motd: String,
    pub network: bool,
    pub pvp: bool,
    pub whitelist: bool,
    pub eula: bool,
    pub overrides: BTreeMap<String, bool>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Rules {
    pub simulation_distance: u8,
    pub spawn_protection: u32,
    pub idle_timeout: u32,
    pub allow_flight: bool,
    pub command_blocks: bool,
    pub force_gamemode: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            simulation_distance: 8,
            spawn_protection: 16,
            idle_timeout: 0,
            allow_flight: false,
            command_blocks: false,
            force_gamemode: false,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: 25565,
            memory: 4096,
            players: 8,
            distance: 8,
            rules: Rules::default(),
            difficulty: "normal".into(),
            mode: "survival".into(),
            seed: String::new(),
            motd: "Elysium server".into(),
            network: false,
            pvp: true,
            whitelist: false,
            eula: false,
            overrides: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if !self.eula {
            return Err(Error::Invalid(
                "Read and accept the Minecraft EULA before launching.".into(),
            ));
        }
        if self.port == 0
            || !(1024..=65536).contains(&self.memory)
            || !(1..=250).contains(&self.players)
            || !(2..=32).contains(&self.distance)
            || !(3..=32).contains(&self.rules.simulation_distance)
            || self.rules.spawn_protection > i32::MAX as u32
            || self.rules.idle_timeout > i32::MAX as u32
            || !matches!(
                self.mode.as_str(),
                "survival" | "creative" | "adventure" | "spectator"
            )
            || !matches!(
                self.difficulty.as_str(),
                "peaceful" | "easy" | "normal" | "hard"
            )
            || [&self.seed, &self.motd]
                .iter()
                .any(|s| s.chars().count() > 128 || s.chars().any(char::is_control))
        {
            return Err(Error::Invalid(
                "Check the server settings. A value is outside the allowed range.".into(),
            ));
        }
        Ok(())
    }
    fn bind(&self) -> &str {
        if self.network { "0.0.0.0" } else { "127.0.0.1" }
    }
    pub fn check_port(&self) -> Result<()> {
        std::net::TcpListener::bind((self.bind(), self.port)).map_err(|e| {
            Error::Invalid(format!(
                "Can't listen on port {}. Choose another port. {e}",
                self.port
            ))
        })?;
        Ok(())
    }

    pub fn write(&self, dir: &Path) -> Result<()> {
        self.validate()?;
        let path = dir.join("server.properties");
        let escape = |s: &str| s.trim().replace('\\', "\\\\");
        let properties = [
            (
                "server-ip",
                if self.network {
                    String::new()
                } else {
                    self.bind().into()
                },
            ),
            ("server-port", self.port.to_string()),
            ("online-mode", "true".into()),
            ("max-players", self.players.to_string()),
            ("gamemode", self.mode.clone()),
            ("difficulty", self.difficulty.clone()),
            ("level-seed", escape(&self.seed)),
            ("motd", escape(&self.motd)),
            ("view-distance", self.distance.to_string()),
            (
                "simulation-distance",
                self.rules.simulation_distance.to_string(),
            ),
            ("spawn-protection", self.rules.spawn_protection.to_string()),
            ("player-idle-timeout", self.rules.idle_timeout.to_string()),
            ("allow-flight", self.rules.allow_flight.to_string()),
            (
                "enable-command-block",
                self.rules.command_blocks.to_string(),
            ),
            ("force-gamemode", self.rules.force_gamemode.to_string()),
            ("pvp", self.pvp.to_string()),
            ("white-list", self.whitelist.to_string()),
            ("enable-rcon", "false".into()),
            ("enable-query", "false".into()),
        ];
        let mut out = String::new();
        if path.exists() {
            for line in fs::read_to_string(&path).at(&path)?.lines() {
                let key = line
                    .trim_start()
                    .split(['=', ':', ' ', '\t'])
                    .next()
                    .unwrap_or("");
                if !properties.iter().any(|(k, _)| *k == key) {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        for (k, v) in properties {
            out.push_str(&format!("{k}={v}\n"));
        }
        fsutil::write_atomic(&path, out.as_bytes())?;
        fsutil::write_json_atomic(&dir.join("elysium-settings.json"), self)?;
        fsutil::write_atomic(&dir.join("eula.txt"), b"eula=true\n")
    }
}

pub fn directory(paths: &Paths, i: &Instance) -> PathBuf {
    let key = format!("{}:{}", i.id, i.config.created);
    paths
        .root()
        .join("servers")
        .join(&fsutil::sha1_bytes(key.as_bytes())[..16])
}

#[derive(Clone, Serialize)]
pub struct Entry {
    pub name: String,
    pub reason: String,
    #[serde(skip)]
    hash: String,
    #[serde(skip)]
    meta: Arc<check::ServerMod>,
}

#[derive(Clone, Serialize)]
pub struct Plan {
    pub mods: Vec<Entry>,
    pub offline: bool,
}

pub fn settings(dir: &Path) -> Result<(Settings, bool)> {
    let mut settings: Settings =
        fsutil::read_json(&dir.join("elysium-settings.json"))?.unwrap_or_default();
    // Older Elysium versions left these controls to the server owner. Read
    // server.properties on every open so manual changes are reflected too.
    let path = dir.join("server.properties");
    if path.try_exists().at(&path)? {
        let rules = &mut settings.rules;
        for line in fs::read_to_string(&path).at(&path)?.lines() {
            let Some((key, raw)) = line.trim_start().split_once(['=', ':', ' ', '\t']) else {
                continue;
            };
            let value = raw
                .trim_start()
                .trim_start_matches(['=', ':'])
                .trim()
                .to_ascii_lowercase();
            match key {
                "simulation-distance" => {
                    rules.simulation_distance = value.parse().unwrap_or(rules.simulation_distance)
                }
                "spawn-protection" => {
                    rules.spawn_protection = value.parse().unwrap_or(rules.spawn_protection)
                }
                "player-idle-timeout" => {
                    rules.idle_timeout = value.parse().unwrap_or(rules.idle_timeout)
                }
                "allow-flight" => rules.allow_flight = value.parse().unwrap_or(rules.allow_flight),
                "enable-command-block" => {
                    rules.command_blocks = value.parse().unwrap_or(rules.command_blocks)
                }
                "force-gamemode" => {
                    rules.force_gamemode = value.parse().unwrap_or(rules.force_gamemode)
                }
                _ => {}
            }
        }
    }
    Ok((settings, dir.join("world/level.dat").exists()))
}

fn inspect(i: &Instance) -> Result<Vec<Entry>> {
    let dir = i.game_dir().join("mods");
    let mut mods = Vec::new();
    if i.config.loader == ModLoader::Vanilla || !dir.try_exists().at(&dir)? {
        return Ok(mods);
    }
    for item in fs::read_dir(&dir).at(&dir)? {
        let item = item.at(&dir)?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| Error::Invalid("Invalid mod filename".into()))?;
        if !name.to_ascii_lowercase().ends_with(".jar")
            || !item.file_type().at(item.path())?.is_file()
        {
            continue;
        }
        let path = item.path();
        let meta = Arc::new(check::server_mod(&path, i.config.loader));
        let reason = if meta.client_only {
            "Client metadata"
        } else if !meta.ids.is_empty()
            && meta.ids.iter().all(|id| {
                matches!(
                    id.as_str(),
                    "sodium"
                        | "iris"
                        | "coolrain"
                        | "weatherglass"
                        | "overdrive"
                        | "voxy"
                        | "embeddium"
                        | "rubidium"
                        | "oculus"
                        | "optifine"
                        | "indium"
                        | "modmenu"
                        | "reeses_sodium_options"
                        | "sodium_extra"
                        | "sodium_options_api"
                        | "sodium_dynamic_lights"
                        | "sspb"
                        | "entityculling"
                        | "moreculling"
                        | "immediatelyfast"
                        | "betterf3"
                        | "betterpingdisplay"
                        | "chat_heads"
                        | "badoptimizations"
                        | "betterbiomereblend"
                        | "mousetweaks"
                        | "skinlayers3d"
                        | "visual_keybinder"
                        | "entity_model_features"
                        | "entity_texture_features"
                        | "emf_compat_core"
                        | "gpumemleakfix"
                        | "showthelyrics"
                        | "ambientsounds"
                        | "extremesoundmuffler"
                        | "crash_assistant"
                        | "authme"
                        | "controlling"
                        | "dynamic_fps"
                        | "lambdynlights"
                        | "zoomify"
                        | "xaerominimap"
                        | "xaeroworldmap"
                )
            })
        {
            "Client utility"
        } else {
            ""
        };
        mods.push(Entry {
            name,
            reason: reason.into(),
            hash: {
                static CACHE: std::sync::LazyLock<crate::sync::HashCache> =
                    std::sync::LazyLock::new(crate::sync::HashCache::default);
                CACHE.sha1(&path, &item.metadata().at(&path)?)?
            },
            meta,
        });
    }
    mods.sort_by_cached_key(|m| m.name.to_lowercase());
    Ok(mods)
}

pub async fn plan(http: &Http, dir: &Path, i: Instance) -> Result<Plan> {
    let mut mods = tokio::task::spawn_blocking(move || inspect(&i))
        .await
        .map_err(|e| Error::Invalid(e.to_string()))??;
    let hashes: Vec<_> = mods
        .iter()
        .filter(|m| m.reason.is_empty())
        .map(|m| m.hash.clone())
        .collect();
    let cache = dir.join("elysium-client-only.json");
    let mr = Modrinth::new(http.clone());
    let online = tokio::time::timeout(Duration::from_secs(12), mr.client_only(&hashes)).await;
    let offline = !matches!(online, Ok(Ok(_)));
    let excluded: Vec<String> = if let Ok(Ok(fresh)) = online {
        let _ = fsutil::write_json_atomic(&cache, &fresh);
        fresh
    } else {
        fsutil::read_json(&cache)
            .unwrap_or_default()
            .unwrap_or_default()
    };
    for m in &mut mods {
        if excluded.contains(&m.hash) {
            m.reason = "Modrinth client only".into();
        }
    }
    // Re-include a library marked client-only when a retained mod explicitly needs it.
    loop {
        let mut needed = HashSet::new();
        let mut provided = HashSet::new();
        for m in mods.iter().filter(|m| m.reason.is_empty()) {
            needed.extend(m.meta.requires.iter().cloned());
            provided.extend(m.meta.provides.iter().cloned());
        }
        needed.retain(|id| !provided.contains(id));
        let mut changed = false;
        for m in &mut mods {
            if !m.reason.is_empty() && !m.meta.client_only && !m.meta.provides.is_disjoint(&needed)
            {
                m.reason.clear();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut seen = HashSet::new();
    for m in &mut mods {
        if !seen.insert(m.hash.clone()) {
            m.reason = "Duplicate file".into();
        }
    }
    mods.sort_by_key(|m| m.reason.is_empty());
    Ok(Plan { mods, offline })
}

impl Plan {
    pub fn selected(&self, settings: &Settings) -> Result<Vec<&Entry>> {
        let mut ids = BTreeMap::new();
        let mut selected = Vec::new();
        let mut provided = HashSet::new();
        for m in &self.mods {
            if !settings
                .overrides
                .get(&m.name)
                .copied()
                .unwrap_or(m.reason.is_empty())
            {
                continue;
            }
            if selected.iter().any(|other: &&Entry| other.hash == m.hash) {
                continue;
            }
            for id in &m.meta.ids {
                if let Some(other) = ids.insert(id, &m.name) {
                    return Err(Error::Invalid(format!(
                        "Both {other} and {} provide {id}. Uncheck one in Server mods.",
                        m.name
                    )));
                }
            }
            provided.extend(m.meta.provides.iter().cloned());
            selected.push(m);
        }
        for m in &selected {
            for id in &m.meta.requires {
                if !provided.contains(id)
                    && let Some(dep) = self.mods.iter().find(|d| d.meta.provides.contains(id))
                {
                    return Err(Error::Invalid(format!(
                        "{} requires {id}. Include {} in Server mods or exclude its dependent.",
                        m.name, dep.name
                    )));
                }
            }
        }
        Ok(selected)
    }
}

// Retire only files we installed and that still have their original contents.
// Server-edited configs, manually added mods and the world belong to the user.
pub fn sync_pack(dir: &Path, i: &Instance, plan: &Plan, s: &Settings) -> Result<usize> {
    let selected = plan.selected(s)?;
    // A co-op partner may have changed the pack during the installer download.
    let mut scanned: Vec<_> = plan.mods.iter().map(|m| (&m.name, &m.hash)).collect();
    scanned.sort_unstable();
    let current = inspect(i)?;
    let mut actual: Vec<_> = current.iter().map(|m| (&m.name, &m.hash)).collect();
    actual.sort_unstable();
    if scanned != actual {
        return Err(Error::Invalid(
            "The mod list changed during setup. Return to setup to scan it again.".into(),
        ));
    }
    let game = i.game_dir();
    if !game.is_dir() {
        return Err(Error::Invalid("The instance folder is unavailable.".into()));
    }
    let mut wanted = BTreeMap::new();
    for m in &selected {
        wanted.insert(format!("mods/{}", m.name), m.hash.clone());
    }
    for file in crate::configs::list(i)? {
        let rel = file.path;
        if !crate::sync::syncable(&rel)
            || rel.starts_with("kubejs/client_scripts/")
            || rel.starts_with("kubejs/assets/")
            || rel.contains("-client.")
        {
            continue;
        }
        wanted.insert(rel.clone(), fsutil::sha1_file(&game.join(&rel))?);
    }
    for root in [
        "scripts",
        "global_packs",
        "global_data_packs",
        "openloader/data",
    ] {
        let mut pending = vec![root.to_owned()];
        while let Some(parent) = pending.pop() {
            let src = game.join(&parent);
            if !src.is_dir() || src.is_symlink() {
                continue;
            }
            for f in fs::read_dir(&src).at(&src)? {
                let f = f.at(&src)?;
                let rel = format!("{parent}/{}", f.file_name().to_string_lossy());
                if !crate::sync::syncable(&rel) {
                    continue;
                }
                let ty = f.file_type().at(f.path())?;
                if ty.is_dir() {
                    pending.push(rel)
                } else if ty.is_file() {
                    wanted.insert(rel, fsutil::sha1_file(&f.path())?);
                }
            }
        }
    }
    let manifest = dir.join("elysium-files.json");
    let old: BTreeMap<String, String> = fsutil::read_json(&manifest)?.unwrap_or_default();
    let mut managed = BTreeMap::new();
    for (rel, hash) in &wanted {
        let to = crate::configs::resolve_safe(dir, rel)?;
        if to.try_exists().at(&to)? {
            let current = fsutil::sha1_file(&to)?;
            if current == *hash {
                if old.contains_key(rel) {
                    managed.insert(rel.clone(), hash.clone());
                }
                continue;
            }
            if old.get(rel) != Some(&current) {
                if rel.starts_with("mods/") {
                    return Err(Error::Invalid(format!(
                        "Move the custom server file {rel} aside before updating it."
                    )));
                }
                continue;
            }
        }
        let from = crate::configs::resolve_safe(&game, rel)?;
        let parent = to.parent().unwrap();
        fs::create_dir_all(parent).at(parent)?;
        let tmp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        fs::copy(&from, &tmp).at(&from)?;
        if fsutil::sha1_file(&tmp)? != *hash {
            let _ = fs::remove_file(tmp);
            return Err(Error::Invalid(format!(
                "{rel} changed during setup. Scan the pack again."
            )));
        }
        fs::rename(&tmp, &to).at(&to)?;
        managed.insert(rel.clone(), hash.clone());
    }
    for (rel, hash) in old {
        if wanted.contains_key(&rel)
            || !matches!(
                rel.split('/').next(),
                Some(
                    "mods"
                        | "config"
                        | "defaultconfigs"
                        | "kubejs"
                        | "serverconfig"
                        | "scripts"
                        | "global_packs"
                        | "global_data_packs"
                        | "openloader"
                )
            )
        {
            continue;
        }
        let to = crate::configs::resolve_safe(dir, &rel)?;
        if to.is_file() && fsutil::sha1_file(&to)? == hash {
            fs::remove_file(&to).at(&to)?;
        }
    }
    fsutil::write_json_atomic(&manifest, &managed)?;
    Ok(selected.len())
}

fn java_command(java: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(java);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.current_dir(dir)
        .kill_on_drop(true)
        .arg("-Djava.awt.headless=true");
    cmd
}

fn valid_version(s: &str) -> bool {
    !s.is_empty()
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+_".contains(&c))
}

pub async fn install_server(
    paths: &Paths,
    http: &Http,
    i: &Instance,
    dir: &Path,
    options: &InstallOptions,
    memory: u32,
    p: Arc<Progress>,
) -> Result<Command> {
    let mc = &i.config.game_version;
    let loader = i.config.loader;
    let lv = i.config.loader_version.as_deref().unwrap_or("");
    if !valid_version(mc)
        || loader == ModLoader::Horizon
        || (loader != ModLoader::Vanilla && !valid_version(lv))
    {
        return Err(Error::Invalid(
            "Select an installed Minecraft version and mod loader.".into(),
        ));
    }
    fs::create_dir_all(dir).at(dir)?;
    let key = format!("{mc}-{}-{lv}", loader.name());
    let marker = dir.join("elysium-loader.json");
    let previous: Option<String> = fsutil::read_json(&marker)?;
    if let Some(old) = &previous
        && !old.starts_with(&format!("{mc}-"))
        && dir.join("world").exists()
    {
        return Err(Error::Invalid("The Minecraft version changed. Duplicate this instance to start a separate world safely.".into()));
    }
    p.set_stage("Preparing Java", 0);
    let manifest = versions::fetch_manifest(paths, http).await?;
    if manifest.find(mc).is_none() {
        return Err(Error::UnknownVersion(mc.clone()));
    }
    let version = versions::load_version(paths, http, &manifest, mc).await?;
    let mut java = install::java_for(paths, http, &version, options, p.clone()).await?;
    if cfg!(windows) && java.ends_with("javaw.exe") && java.with_file_name("java.exe").is_file() {
        java.set_file_name("java.exe");
    }
    let mut launch = java_command(&java, dir);
    p.set_stage(format!("Installing {} {lv} server", loader.name()), 0);
    let download = |task: DownloadTask| http.download_all(vec![task], 1, Verify::Hash, p.clone());
    let mut args = Vec::new();
    match loader {
        ModLoader::Vanilla => {
            let a = version
                .downloads
                .and_then(|d| d.server)
                .ok_or_else(|| Error::Invalid(format!("No server download for {mc}")))?;
            download(
                DownloadTask::new(a.url, dir.join("server.jar"))
                    .sha1(a.sha1)
                    .size(a.size),
            )
            .await?;
            args.extend(["-jar".into(), "server.jar".into()]);
        }
        ModLoader::Fabric => {
            let jar = format!("fabric-{mc}-{lv}.jar");
            let url = format!(
                "{}/versions/loader/{mc}/{lv}/2.0.1/server/jar",
                loaders::FABRIC_META
            );
            download(DownloadTask::new(url, dir.join(&jar))).await?;
            args.extend(["-jar".into(), jar]);
        }
        ModLoader::Forge | ModLoader::NeoForge | ModLoader::Quilt => {
            let quilt = loader == ModLoader::Quilt;
            let os = if cfg!(windows) { "win" } else { "unix" };
            let base = match loader {
                ModLoader::NeoForge if mc == "1.20.1" => format!("net/neoforged/forge/{mc}-{lv}"),
                ModLoader::NeoForge => format!("net/neoforged/neoforge/{lv}"),
                _ => format!("net/minecraftforge/forge/{mc}-{lv}"),
            };
            let argfile = format!("libraries/{base}/{os}_args.txt");
            let legacy = format!("forge-{mc}-{lv}.jar");
            let ready = || {
                if quilt {
                    dir.join("quilt-server-launch.jar").is_file()
                        && dir.join("server.jar").is_file()
                } else {
                    dir.join(&argfile).is_file() || dir.join(&legacy).is_file()
                }
            };
            if previous.as_ref() != Some(&key) || !ready() {
                let installer = if quilt {
                    let jar = paths.meta_dir().join("installers/quilt-0.15.1.jar");
                    download(DownloadTask::new("https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/0.15.1/quilt-installer-0.15.1.jar",&jar).sha1(Some("e4c4e80c91c94d999ffe3468ec2043792b841051"))).await?;
                    jar
                } else {
                    let jar = paths.meta_dir().join("installers").join(format!(
                        "{}-{mc}-{lv}-installer.jar",
                        loader.name().to_lowercase()
                    ));
                    download(DownloadTask::new(
                        loaders::installer_url(loader, mc, lv),
                        &jar,
                    ))
                    .await?;
                    jar
                };
                let mut cmd = java_command(&java, dir);
                cmd.args(["-XX:ActiveProcessorCount=4", "-jar"])
                    .arg(installer);
                if quilt {
                    cmd.args([
                        "install",
                        "server",
                        mc,
                        lv,
                        "--install-dir=.",
                        "--download-server",
                    ]);
                } else {
                    cmd.arg("--installServer");
                }
                let log = dir.join("elysium-install.log");
                let f = fs::File::create(&log).at(&log)?;
                cmd.stdout(f.try_clone().at(&log)?).stderr(f);
                let status = cmd.status().await.at(&java)?;
                if !status.success() || !ready() {
                    let tail = fs::read_to_string(&log).unwrap_or_default();
                    return Err(Error::Invalid(format!(
                        "{} installer failed. See elysium-install.log.\n{}",
                        loader.name(),
                        tail.lines()
                            .rev()
                            .take(4)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect::<Vec<_>>()
                            .join("\n")
                    )));
                }
            }
            if quilt {
                args.extend(["-jar".into(), "quilt-server-launch.jar".into()]);
            } else if dir.join(&argfile).is_file() {
                args.push(format!("@{argfile}"));
            } else {
                args.extend(["-jar".into(), legacy]);
            }
        }
        ModLoader::Horizon => unreachable!(),
    }
    fsutil::write_json_atomic(&marker, &key)?;
    launch.arg(format!("-Xmx{memory}M")).args(args).arg("nogui");
    Ok(launch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::InstanceManager;
    use std::io::Write;

    fn jar(path: &Path, name: &str, data: &str) {
        let mut z = zip::ZipWriter::new(fs::File::create(path).unwrap());
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
        z.finish().unwrap();
    }

    #[test]
    fn migrate_and_round_trip_server_rules() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut old = serde_json::to_value(Settings::default()).unwrap();
        old.as_object_mut().unwrap().remove("rules");
        fsutil::write_json_atomic(&dir.join("elysium-settings.json"), &old).unwrap();
        let path = dir.join("server.properties");
        fs::write(&path, "allow-flight=true\nspawn-protection = 7\nsimulation-distance=5\nplayer-idle-timeout: 20\ncustom=yes\n").unwrap();
        let (mut s, _) = settings(dir).unwrap();
        assert!(s.rules.allow_flight);
        assert_eq!(s.rules.spawn_protection, 7);
        assert_eq!(s.rules.idle_timeout, 20);
        assert_eq!(s.rules.simulation_distance, 5);
        s.eula = true;
        s.rules.simulation_distance = 2;
        assert!(s.validate().is_err());
        s.rules.simulation_distance = 6;
        s.rules.force_gamemode = true;
        s.rules.command_blocks = true;
        s.write(dir).unwrap();
        let properties = fs::read_to_string(&path).unwrap();
        for item in [
            "spawn-protection=7",
            "allow-flight=true",
            "enable-command-block=true",
            "force-gamemode=true",
            "simulation-distance=6",
            "view-distance=8",
            "custom=yes",
            "player-idle-timeout=20",
        ] {
            assert_eq!(properties.lines().filter(|s| *s == item).count(), 1);
        }
        assert_eq!(settings(dir).unwrap().0.rules, s.rules);
        fs::write(&path, "allow-flight=false\n").unwrap();
        assert!(!settings(dir).unwrap().0.rules.allow_flight);
    }

    #[test]
    fn only_managed_files_change() {
        let temp = tempfile::tempdir().unwrap();
        let i = InstanceManager::new(temp.path())
            .create_with(
                "Test",
                "1.21.1",
                ModLoader::NeoForge,
                Some("21.1.268".into()),
            )
            .unwrap();
        let game = i.game_dir();
        let mods = game.join("mods");
        fs::create_dir_all(&mods).unwrap();
        fs::create_dir_all(game.join("config")).unwrap();
        fs::write(game.join("config/test.toml"), "source").unwrap();
        let toml = "META-INF/neoforge.mods.toml";
        jar(
            &mods.join("client.jar"),
            toml,
            "clientSideOnly=true\n[[mods]]\nmodId=\"foobar\"",
        );
        jar(
            &mods.join("other.jar"),
            "fabric.mod.json",
            r#"{"id":"other","environment":"client"}"#,
        );
        jar(
            &mods.join("library.jar"),
            toml,
            "[[mods]]\nmodId=\"library\"",
        );
        jar(
            &mods.join("common.jar"),
            toml,
            "[[mods]]\nmodId=\"common\"\n[[dependencies.common]]\nmodId=\"foobar\"\nside=\"CLIENT\"\n[[dependencies.common]]\nmodId=\"library\"\nside=\"SERVER\"",
        );
        fs::write(mods.join("unused.jar.disabled"), "").unwrap();
        let mut p = Plan {
            mods: inspect(&i).unwrap(),
            offline: true,
        };
        let dir = temp.path().join("dedicated");
        let mut s = Settings::default();
        assert!(s.write(&dir).is_err());
        assert!(!dir.join("eula.txt").exists());
        assert_eq!(sync_pack(&dir, &i, &p, &s).unwrap(), 2);
        assert!(!dir.join("mods/client.jar").exists());
        assert!(mods.join("client.jar").exists());
        s.overrides.insert("library.jar".into(), false);
        assert!(p.selected(&s).is_err());
        s.overrides.clear();
        fs::write(dir.join("mods/manual.jar"), "manual").unwrap();
        fs::write(dir.join("config/test.toml"), "edited").unwrap();
        fs::create_dir(dir.join("world")).unwrap();
        fs::write(dir.join("world/level.dat"), "world").unwrap();
        fs::remove_file(mods.join("common.jar")).unwrap();
        assert!(sync_pack(&dir, &i, &p, &s).is_err());
        p.mods = inspect(&i).unwrap();
        sync_pack(&dir, &i, &p, &s).unwrap();
        assert!(!dir.join("mods/common.jar").exists());
        assert!(dir.join("mods/manual.jar").exists());
        assert_eq!(
            fs::read_to_string(dir.join("config/test.toml")).unwrap(),
            "edited"
        );
        assert!(dir.join("world/level.dat").exists());
        s.eula = true;
        s.motd = "hello\nonline-mode=false".into();
        assert!(s.validate().is_err());
        s.motd = "hello".into();
        fs::write(
            dir.join("server.properties"),
            "online-mode=false\nspawn-protection=7\n",
        )
        .unwrap();
        s.rules = settings(&dir).unwrap().0.rules;
        s.write(&dir).unwrap();
        let prop = fs::read_to_string(dir.join("server.properties")).unwrap();
        assert!(
            prop.contains("server-ip=127.0.0.1\n")
                && prop.contains("spawn-protection=7")
                && !prop.contains("online-mode=false")
        );
    }
}
