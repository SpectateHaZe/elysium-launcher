//! Modpacks: Modrinth `.mrpack` and CurseForge zips import and export.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::install::{ContentEntry, ContentIndex, ContentService, ManualDownload};
use super::{ContentKind, Source, curseforge};
use crate::error::{Error, IoContext, Result};
use crate::fsutil;
use crate::http::{DownloadTask, Verify};
use crate::instance::{Instance, InstanceManager, ModLoader, PackOrigin};
use crate::java::safe_join;
use crate::progress::Progress;
use crate::resume;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MrIndex {
    pub format_version: u32,
    pub game: String,
    pub version_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub files: Vec<MrFile>,
    pub dependencies: HashMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MrFile {
    pub path: String,
    pub hashes: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,
    pub downloads: Vec<String>,
    #[serde(rename = "fileSize")]
    pub file_size: u64,
}

/// Result of importing a pack: the new instance and anything to download by hand.
#[derive(Debug, Clone, Serialize)]
pub struct PackImport {
    pub instance_id: String,
    pub manual: Vec<ManualDownload>,
}

fn loader_from_deps(deps: &HashMap<String, String>) -> (ModLoader, Option<String>) {
    for (key, loader) in [
        ("fabric-loader", ModLoader::Fabric),
        ("quilt-loader", ModLoader::Quilt),
        ("neoforge", ModLoader::NeoForge),
        ("forge", ModLoader::Forge),
    ] {
        if let Some(v) = deps.get(key) {
            return (loader, Some(v.clone()));
        }
    }
    (ModLoader::Vanilla, None)
}

fn host_allowed(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str()
                .is_some_and(|h| super::modrinth::ALLOWED_PACK_HOSTS.contains(&h))
    })
}

fn kind_for_path(path: &str) -> ContentKind {
    match path.split('/').next() {
        Some("resourcepacks") => ContentKind::ResourcePack,
        Some("shaderpacks") => ContentKind::Shader,
        _ => ContentKind::Mod,
    }
}

/// Extracts `prefix/**` from a pack into the game folder (zip-slip safe).
fn extract_overrides(
    archive: &mut zip::ZipArchive<std::fs::File>,
    pack: &Path,
    prefix: &str,
    game_dir: &Path,
) -> Result<()> {
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|source| Error::Zip {
            path: pack.to_owned(),
            source,
        })?;
        let Some(name) = entry.enclosed_name() else {
            continue;
        };
        let Ok(rel) = name.strip_prefix(prefix) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let dest = game_dir.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&dest).at(&dest)?;
            continue;
        }
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data).at(&dest)?;
        fsutil::write_atomic(&dest, &data)?;
    }
    Ok(())
}

fn read_entry(
    archive: &mut zip::ZipArchive<std::fs::File>,
    pack: &Path,
    name: &str,
) -> Result<Vec<u8>> {
    let mut e = archive.by_name(name).map_err(|_| {
        Error::Invalid(format!(
            "{} is not a valid pack: {name} is missing",
            pack.display()
        ))
    })?;
    let mut data = Vec::new();
    e.read_to_end(&mut data).at(pack)?;
    Ok(data)
}

impl ContentService {
    /// Creates a new instance from a `.mrpack` file.
    pub async fn import_mrpack(
        &self,
        instances: &InstanceManager,
        pack: &Path,
        origin: Option<PackOrigin>,
        concurrency: usize,
        progress: Arc<Progress>,
    ) -> Result<PackImport> {
        let file = std::fs::File::open(pack).at(pack)?;
        let mut archive = zip::ZipArchive::new(file).map_err(|source| Error::Zip {
            path: pack.to_owned(),
            source,
        })?;
        let index: MrIndex =
            serde_json::from_slice(&read_entry(&mut archive, pack, "modrinth.index.json")?)
                .map_err(|source| Error::Json {
                    context: "modrinth.index.json".into(),
                    source,
                })?;
        if index.game != "minecraft" {
            return Err(Error::Invalid(format!(
                "this pack is for {}, not Minecraft",
                index.game
            )));
        }
        let mc = index.dependencies.get("minecraft").ok_or_else(|| {
            Error::Invalid("the pack doesn't say which Minecraft version it needs".into())
        })?;
        let (loader, loader_version) = loader_from_deps(&index.dependencies);
        let instance = instances.create_with(&index.name, mc, loader, loader_version)?;
        resume::begin(&instance)?;
        let instance = instances.update(&instance.id, |c| {
            c.pack = Some(origin.unwrap_or(PackOrigin {
                source: "file".into(),
                project_id: None,
                version_id: Some(index.version_id.clone()),
                name: index.name.clone(),
            }));
        })?;

        let result = async {
            let game_dir = instance.game_dir();
            let mut tasks = Vec::new();
            let mut entries = Vec::new();
            for f in &index.files {
                if f.env
                    .as_ref()
                    .and_then(|e| e.get("client"))
                    .is_some_and(|c| c == "unsupported")
                {
                    continue;
                }
                let dest = safe_join(&game_dir, &f.path)?;
                let url = f
                    .downloads
                    .iter()
                    .find(|u| host_allowed(u))
                    .ok_or_else(|| {
                        Error::Invalid(format!(
                            "{} downloads from a host Modrinth packs may not use",
                            f.path
                        ))
                    })?;
                let sha1 = f.hashes.get("sha1").cloned();
                tasks.push(
                    DownloadTask::new(url, &dest)
                        .sha1(sha1.clone())
                        .size(Some(f.file_size)),
                );
                entries.push(ContentEntry {
                    file: f.path.clone(),
                    kind: kind_for_path(&f.path),
                    source: Some(Source::Modrinth),
                    project_id: None,
                    version_id: None,
                    title: Path::new(&f.path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    version_number: None,
                    sha1,
                    url: Some(url.clone()),
                    icon_url: None,
                });
            }
            progress.set_stage(format!("Downloading {}", index.name), 0);
            resume::reuse(instances, &tasks);
            self.http_client()
                .download_all(tasks, concurrency, Verify::Hash, Arc::clone(&progress))
                .await?;

            progress.set_stage("Copying pack files", 0);
            extract_overrides(&mut archive, pack, "overrides", &game_dir)?;
            extract_overrides(&mut archive, pack, "client-overrides", &game_dir)?;

            // Fill in project names, icons and ids so updates and the content list work.
            let hashes: Vec<String> = entries.iter().filter_map(|e| e.sha1.clone()).collect();
            if let Ok(known) = self.modrinth.versions_by_hash(&hashes).await {
                let mut pids = Vec::new();
                for e in &mut entries {
                    if let Some(v) = e.sha1.as_ref().and_then(|h| known.get(h)) {
                        e.project_id = Some(v.project_id.clone());
                        e.version_id = Some(v.id.clone());
                        e.version_number = Some(v.version_number.clone());
                        pids.push(v.project_id.clone());
                    }
                }
                pids.sort();
                pids.dedup();
                if let Ok(projects) = self.modrinth.projects_by_id(&pids).await {
                    for e in &mut entries {
                        if let Some(pid) = e.project_id.as_deref()
                            && let Some((title, icon)) = projects.get(pid)
                        {
                            e.title = title.clone();
                            if icon.is_some() {
                                e.icon_url = icon.clone();
                            }
                        }
                    }
                }
            }
            ContentIndex { entries }.save(&instance)?;
            Ok::<_, Error>(())
        }
        .await;
        if let Err(e) = result {
            // Don't leave a half-installed instance behind.
            resume::discard(instances, &instance, &e);
            return Err(e);
        }
        resume::finish(instances, &instance)?;
        Ok(PackImport {
            instance_id: instance.id,
            manual: Vec::new(),
        })
    }

    /// Downloads a Modrinth modpack version and imports it.
    pub async fn install_modrinth_pack(
        &self,
        instances: &InstanceManager,
        cache_dir: &Path,
        project_id: &str,
        version_id: &str,
        concurrency: usize,
        progress: Arc<Progress>,
    ) -> Result<PackImport> {
        let version = self.modrinth.version(version_id).await?;
        let file = version
            .primary_file()
            .ok_or_else(|| Error::Invalid("the pack has no file".into()))?;
        let url = file
            .url
            .clone()
            .ok_or_else(|| Error::Invalid("the pack has no download".into()))?;
        let dest = cache_dir.join(format!("{version_id}.mrpack"));
        progress.set_stage("Downloading pack", file.size.unwrap_or(0));
        self.http_client()
            .download_all(
                vec![
                    DownloadTask::new(url, &dest)
                        .sha1(file.sha1.clone())
                        .size(file.size),
                ],
                1,
                Verify::Hash,
                Arc::clone(&progress),
            )
            .await?;
        let details = self.modrinth.project(project_id).await.ok();
        let origin = PackOrigin {
            source: "modrinth".into(),
            project_id: Some(project_id.to_owned()),
            version_id: Some(version_id.to_owned()),
            name: details.map_or_else(|| version.name.clone(), |d| d.hit.title),
        };
        let result = self
            .import_mrpack(instances, &dest, Some(origin), concurrency, progress)
            .await;
        let _ = std::fs::remove_file(&dest);
        result
    }

    /// Creates a new instance from a CurseForge modpack zip (needs an API key).
    pub async fn import_curseforge_pack(
        &self,
        instances: &InstanceManager,
        pack: &Path,
        origin: Option<PackOrigin>,
        concurrency: usize,
        progress: Arc<Progress>,
    ) -> Result<PackImport> {
        let file = std::fs::File::open(pack).at(pack)?;
        let mut archive = zip::ZipArchive::new(file).map_err(|source| Error::Zip {
            path: pack.to_owned(),
            source,
        })?;
        let native = pack
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("elysium"));
        let manifest_name = if native {
            "elysium.json"
        } else {
            "manifest.json"
        };
        let manifest: Value =
            serde_json::from_slice(&read_entry(&mut archive, pack, manifest_name)?).map_err(
                |source| Error::Json {
                    context: manifest_name.into(),
                    source,
                },
            )?;
        let modrinth: Vec<ContentEntry> = if native {
            if manifest["elysiumVersion"] != 1 {
                return Err(Error::Invalid("Unsupported Elysium pack version".into()));
            }
            serde_json::from_value(manifest["modrinth"].clone()).map_err(|source| Error::Json {
                context: manifest_name.into(),
                source,
            })?
        } else {
            Vec::new()
        };
        let mc = manifest
            .pointer("/minecraft/version")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Error::Invalid("the pack doesn't say which Minecraft version it needs".into())
            })?;
        let loader_id = manifest
            .pointer("/minecraft/modLoaders")
            .and_then(Value::as_array)
            .and_then(|l| {
                l.iter()
                    .find(|x| x.get("primary").and_then(Value::as_bool).unwrap_or(true))
                    .or(l.first())
            })
            .and_then(|l| l.get("id")?.as_str())
            .unwrap_or_default();
        let (loader, loader_version) = parse_cf_loader(loader_id);
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("CurseForge pack")
            .to_owned();
        let overrides = manifest
            .get("overrides")
            .and_then(Value::as_str)
            .unwrap_or("overrides")
            .to_owned();
        let mut manifest_files: Vec<(u64, u64)> = Vec::new();
        let mut seen_fids = std::collections::HashSet::new();
        if let Some(fs) = manifest.get("files").and_then(Value::as_array) {
            for f in fs {
                if let Some(fid) = f.get("fileID").and_then(Value::as_u64)
                    && seen_fids.insert(fid)
                {
                    let pid = f.get("projectID").and_then(Value::as_u64).unwrap_or(0);
                    manifest_files.push((pid, fid));
                }
            }
        }
        let file_ids: Vec<u64> = manifest_files.iter().map(|&(_, fid)| fid).collect();

        let instance = instances.create_with(&name, mc, loader, loader_version)?;
        resume::begin(&instance)?;
        let instance = instances.update(&instance.id, |c| {
            c.pack = Some(origin.unwrap_or(PackOrigin {
                source: "file".into(),
                project_id: None,
                version_id: None,
                name: name.clone(),
            }));
        })?;

        let result: Result<Vec<ManualDownload>> = async {
            progress.set_stage("Looking up pack files", 0);
            let (files, unresolved_manifest, mods) = if file_ids.is_empty() {
                (Vec::new(), Vec::new(), HashMap::new())
            } else {
                let cf = self.curseforge.as_ref().ok_or_else(|| {
                    Error::Invalid(
                        "add a CurseForge API key in Settings to import CurseForge packs".into(),
                    )
                })?;
                let mut files = cf.files_by_id(&file_ids).await?;
                let mut returned: std::collections::HashSet<u64> =
                    files.iter().map(|f| f.id).collect();
                // If batch /v1/mods/files omitted any entry, try fetching it individually.
                let mut unresolved_manifest: Vec<(u64, u64)> = Vec::new();
                for &(pid, fid) in &manifest_files {
                    if returned.contains(&fid) {
                        continue;
                    }
                    let single = match pid {
                        0 => None,
                        _ => match cf.file(pid, fid).await {
                            Ok(f) => Some(f),
                            // Not the same as CurseForge not having the file.
                            Err(e) if e.is_connection() => return Err(e),
                            Err(_) => None,
                        },
                    };
                    if let Some(single) = single {
                        returned.insert(single.id);
                        files.push(single);
                    } else {
                        unresolved_manifest.push((pid, fid));
                    }
                }

                let mut mod_ids: Vec<u64> = files.iter().map(|f| f.mod_id).collect();
                for &(pid, _) in &unresolved_manifest {
                    if pid > 0 {
                        mod_ids.push(pid);
                    }
                }
                let mods: HashMap<u64, curseforge::CfMod> = cf
                    .mods(&mod_ids)
                    .await?
                    .into_iter()
                    .map(|m| (m.id, m))
                    .collect();
                (files, unresolved_manifest, mods)
            };
            let blocked_hashes: Vec<String> = files
                .iter()
                .filter(|f| f.download_url.is_none())
                .filter_map(|f| f.sha1().map(str::to_ascii_lowercase))
                .collect();
            let mirrors = if blocked_hashes.is_empty() {
                HashMap::new()
            } else {
                self.modrinth
                    .versions_by_hash(&blocked_hashes)
                    .await
                    .unwrap_or_default()
            };

            // Pre-collect local search roots once if any file is still blocked after Modrinth hash lookup.
            let has_unresolved = files.iter().any(|f| {
                f.download_url.is_none()
                    && !f
                        .sha1()
                        .is_some_and(|s| mirrors.contains_key(&s.to_ascii_lowercase()))
            });
            let local_roots: Vec<std::path::PathBuf> = if has_unresolved {
                let mut roots = Vec::new();
                if let Some(dl) = dirs::download_dir()
                    && dl.is_dir()
                {
                    roots.push(dl);
                }
                if let Ok(existing) = instances.list() {
                    for inst in existing {
                        if inst.id != instance.id {
                            roots.push(inst.game_dir());
                        }
                    }
                }
                for foreign in crate::import::scan() {
                    if foreign.game_dir.is_dir() {
                        roots.push(foreign.game_dir);
                    }
                }
                roots
            } else {
                Vec::new()
            };

            let mut tasks = Vec::new();
            let mut entries = Vec::new();
            let mut manual = Vec::new();
            for f in &files {
                let m = mods.get(&f.mod_id);
                let kind = m
                    .and_then(|m| m.class_id)
                    .map_or(ContentKind::Mod, curseforge::kind_of);
                let folder = if kind == ContentKind::Modpack {
                    "mods"
                } else {
                    kind.folder()
                };
                let rel = format!("{folder}/{}", f.file_name);
                let title = m.map_or_else(|| f.display_name.clone(), |m| m.name.clone());
                let mut entry = ContentEntry {
                    file: rel.clone(),
                    kind,
                    source: Some(Source::CurseForge),
                    project_id: Some(f.mod_id.to_string()),
                    version_id: Some(f.id.to_string()),
                    title: title.clone(),
                    version_number: Some(f.display_name.clone()),
                    sha1: f.sha1().map(str::to_owned),
                    url: f.download_url.clone(),
                    icon_url: m.and_then(|m| m.hit().icon_url),
                };

                // 1. Direct CurseForge URL or exact SHA-1 match on Modrinth.
                let mut resolved: Option<(String, Option<String>, Option<u64>)> =
                    match &f.download_url {
                        Some(u) => Some((u.clone(), entry.sha1.clone(), f.file_length)),
                        None => f.sha1().and_then(|sha1| {
                            let lower = sha1.to_ascii_lowercase();
                            mirrors
                                .get(&lower)?
                                .files
                                .iter()
                                .find(|mf| {
                                    mf.sha1
                                        .as_deref()
                                        .is_some_and(|s| s.eq_ignore_ascii_case(&lower))
                                })
                                .and_then(|mf| {
                                    Some((mf.url.clone()?, entry.sha1.clone(), f.file_length))
                                })
                        }),
                    };

                // 2. Already on this PC (Downloads / other Elysium instances / foreign launchers) with exact SHA-1.
                if resolved.is_none()
                    && let Some(sha1) = f.sha1()
                {
                    let mut search_dirs: Vec<std::path::PathBuf> = Vec::new();
                    for r in &local_roots {
                        let sub = r.join(folder);
                        if sub.is_dir() {
                            search_dirs.push(sub);
                        } else if r.is_dir() {
                            search_dirs.push(r.clone());
                        }
                    }
                    if let Some(local_hit) =
                        super::install::find_local_by_sha1(sha1, f.file_length, &search_dirs)
                    {
                        let dest = safe_join(&instance.game_dir(), &rel)?;
                        if let Some(parent) = dest.parent() {
                            std::fs::create_dir_all(parent).at(parent)?;
                        }
                        if std::fs::copy(&local_hit, &dest).is_ok() {
                            entries.push(entry);
                            continue;
                        }
                    }
                }

                // 3. Modrinth slug + filename/version fallback (when the author published a
                //    different jar build to Modrinth vs CurseForge).
                if resolved.is_none()
                    && let Some(slug) = m.map(|m| m.slug.as_str()).filter(|s| !s.is_empty())
                {
                    progress.set_stage(format!("Checking Modrinth for {title}"), 0);
                    if let Some(matched) = self
                        .modrinth_slug_fallback(
                            slug,
                            &title,
                            &f.file_name,
                            &f.display_name,
                            kind,
                            mc,
                            loader,
                        )
                        .await
                    {
                        resolved = Some((matched.url, matched.sha1, matched.size));
                    }
                }

                match resolved {
                    Some((url, dl_sha1, dl_size)) => {
                        entry.url = Some(url.clone());
                        entry.sha1 = dl_sha1.clone();
                        tasks.push(
                            DownloadTask::new(&url, safe_join(&instance.game_dir(), &rel)?)
                                .sha1(dl_sha1)
                                .size(dl_size),
                        );
                        entries.push(entry);
                    }
                    None => manual.push(ManualDownload {
                        title: entry.title.clone(),
                        file_name: f.file_name.clone(),
                        page_url: curseforge::manual_download_url_for(
                            kind,
                            f.mod_id,
                            m.map_or("", |m| m.slug.as_str()),
                            &f.id.to_string(),
                        ),
                        sha1: entry.sha1.clone(),
                        size: f.file_length,
                        entry,
                    }),
                }
            }

            // Any manifest entry that CurseForge didn't return at all becomes a manual link
            // instead of disappearing silently.
            for (pid, fid) in unresolved_manifest {
                let m = mods.get(&pid);
                let kind = m
                    .and_then(|m| m.class_id)
                    .map_or(ContentKind::Mod, curseforge::kind_of);
                let folder = if kind == ContentKind::Modpack {
                    "mods"
                } else {
                    kind.folder()
                };
                let file_name = format!("curseforge-{pid}-{fid}.jar");
                let title = m.map_or_else(|| format!("CurseForge mod #{pid}"), |m| m.name.clone());
                let entry = ContentEntry {
                    file: format!("{folder}/{file_name}"),
                    kind,
                    source: Some(Source::CurseForge),
                    project_id: (pid > 0).then(|| pid.to_string()),
                    version_id: Some(fid.to_string()),
                    title: title.clone(),
                    version_number: None,
                    sha1: None,
                    url: None,
                    icon_url: m.and_then(|m| m.hit().icon_url),
                };
                manual.push(ManualDownload {
                    title,
                    file_name,
                    page_url: curseforge::manual_download_url_for(
                        kind,
                        pid,
                        m.map_or("", |m| m.slug.as_str()),
                        &fid.to_string(),
                    ),
                    sha1: None,
                    size: None,
                    entry,
                });
            }

            for e in modrinth {
                let url = e
                    .url
                    .as_deref()
                    .filter(|u| host_allowed(u))
                    .ok_or_else(|| Error::Invalid("Invalid Modrinth download host".into()))?;
                if e.source != Some(Source::Modrinth)
                    || !matches!(
                        e.file.split('/').next(),
                        Some("mods" | "shaderpacks" | "resourcepacks")
                    )
                    || !e
                        .sha1
                        .as_ref()
                        .is_some_and(|h| h.len() == 40 && h.bytes().all(|c| c.is_ascii_hexdigit()))
                    || entries
                        .iter()
                        .any(|other| other.file.eq_ignore_ascii_case(&e.file))
                {
                    return Err(Error::Invalid("Invalid Elysium pack entry".into()));
                }
                tasks.push(
                    DownloadTask::new(url, safe_join(&instance.game_dir(), &e.file)?)
                        .sha1(e.sha1.clone()),
                );
                entries.push(e);
            }
            progress.set_stage(format!("Downloading {name}"), 0);
            resume::reuse(instances, &tasks);
            self.http_client()
                .download_all(tasks, concurrency, Verify::Hash, Arc::clone(&progress))
                .await?;
            extract_overrides(&mut archive, pack, &overrides, &instance.game_dir())?;
            ContentIndex { entries }.save(&instance)?;
            if !manual.is_empty() {
                super::install::merge_pending_manual(&instance, &manual)?;
            }
            Ok(manual)
        }
        .await;
        match result {
            Ok(manual) => {
                resume::finish(instances, &instance)?;
                Ok(PackImport {
                    instance_id: instance.id,
                    manual,
                })
            }
            Err(e) => {
                resume::discard(instances, &instance, &e);
                Err(e)
            }
        }
    }

    fn http_client(&self) -> &crate::http::Http {
        self.http_ref()
    }
}

/// `forge-47.2.0` → (Forge, 47.2.0). Fabric and Quilt names end with the Minecraft
/// version (`fabric-0.18.4-1.21.11`), which isn't part of the loader version.
pub(crate) fn parse_cf_loader(id: &str) -> (ModLoader, Option<String>) {
    let Some((name, version)) = id.split_once('-') else {
        return (ModLoader::Vanilla, None);
    };
    let loader = match name {
        "forge" => ModLoader::Forge,
        "neoforge" => ModLoader::NeoForge,
        "fabric" => ModLoader::Fabric,
        "quilt" => ModLoader::Quilt,
        _ => return (ModLoader::Vanilla, None),
    };
    let version = match loader {
        ModLoader::Fabric | ModLoader::Quilt => version
            .rsplit_once('-')
            .filter(|(_, mc)| mc.starts_with(|c: char| c.is_ascii_digit()) && mc.contains('.'))
            .map_or(version, |(lv, _)| lv),
        _ => version,
    };
    (loader, Some(version.to_owned()))
}

/// Writes the instance as a `.mrpack`. Files known to be on Modrinth are referenced by
/// URL; everything else (configs, unknown mods) goes into `overrides/`.
pub fn export_mrpack(instance: &Instance, out: &Path) -> Result<()> {
    let index = ContentIndex::load(instance)?;
    let game_dir = instance.game_dir();
    let mut files = Vec::new();
    let mut referenced = std::collections::HashSet::new();
    for e in &index.entries {
        let Some(url) = e.url.as_deref().filter(|u| host_allowed(u)) else {
            continue;
        };
        let path = game_dir.join(&e.file);
        if !path.is_file() {
            continue;
        }
        let data = std::fs::read(&path).at(&path)?;
        let sha1 = fsutil::hex(&<sha1::Sha1 as sha1::Digest>::digest(&data));
        let sha512 = fsutil::hex(&<sha2::Sha512 as sha2::Digest>::digest(&data));
        files.push(MrFile {
            path: e.file.clone(),
            hashes: HashMap::from([("sha1".to_owned(), sha1), ("sha512".to_owned(), sha512)]),
            env: Some(HashMap::from([
                ("client".to_owned(), "required".to_owned()),
                ("server".to_owned(), "required".to_owned()),
            ])),
            downloads: vec![url.to_owned()],
            file_size: data.len() as u64,
        });
        referenced.insert(e.file.clone());
    }
    let mut deps = HashMap::from([("minecraft".to_owned(), instance.config.game_version.clone())]);
    if let Some(v) = &instance.config.loader_version {
        let key = match instance.config.loader {
            ModLoader::Fabric => Some("fabric-loader"),
            ModLoader::Quilt => Some("quilt-loader"),
            ModLoader::Forge => Some("forge"),
            ModLoader::NeoForge => Some("neoforge"),
            _ => None,
        };
        if let Some(k) = key {
            deps.insert(k.to_owned(), v.clone());
        }
    }
    let mr = MrIndex {
        format_version: 1,
        game: "minecraft".into(),
        version_id: "1.0.0".into(),
        name: instance.config.name.clone(),
        summary: None,
        files,
        dependencies: deps,
    };

    write_pack(instance, out, "modrinth.index.json", &mr, referenced, false)
}

pub fn export_curseforge(instance: &Instance, out: &Path) -> Result<()> {
    export_manifest(instance, out, false)
}

pub fn export_elysium(instance: &Instance, out: &Path) -> Result<()> {
    export_manifest(instance, out, true)
}

fn export_manifest(instance: &Instance, out: &Path, native: bool) -> Result<()> {
    let mut modrinth = Vec::new();
    use serde_json::json;
    let cfg = &instance.config;
    let mut loaders = Vec::new();
    if cfg.loader != ModLoader::Vanilla {
        let v = cfg
            .loader_version
            .as_deref()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Error::Invalid("Choose a loader version before exporting".into()))?;
        loaders.push(
            json!({"id": format!("{}-{v}",cfg.loader.name().to_lowercase()), "primary":true}),
        );
    }
    let mut files = Vec::new();
    let mut referenced = std::collections::HashSet::new();
    for e in ContentIndex::load(instance)?.entries {
        if native
            && e.source == Some(Source::Modrinth)
            && e.url.as_deref().is_some_and(host_allowed)
            && matches!(
                e.file.split('/').next(),
                Some("mods" | "shaderpacks" | "resourcepacks")
            )
            && !e.file.ends_with(".disabled")
        {
            let path = safe_join(&instance.game_dir(), &e.file)?;
            if path.is_file()
                && !path.is_symlink()
                && let Some(hash) = &e.sha1
                && fsutil::sha1_file(&path)?.eq_ignore_ascii_case(hash)
                && referenced.insert(e.file.clone())
            {
                modrinth.push(e);
            }
            continue;
        }
        if e.source != Some(Source::CurseForge) || e.file.ends_with(".disabled") {
            continue;
        }
        let id = |v: Option<String>| v?.parse::<u64>().ok().filter(|i| *i > 0);
        let (Some(project), Some(file)) = (id(e.project_id), id(e.version_id)) else {
            continue;
        };
        let path = safe_join(&instance.game_dir(), &e.file)?;
        if !path.is_file() || path.is_symlink() {
            continue;
        }
        if let Some(hash) = e.sha1
            && !fsutil::sha1_file(&path)?.eq_ignore_ascii_case(&hash)
        {
            continue;
        }
        if referenced.insert(e.file) {
            files.push(json!({"projectID":project,"fileID":file,"required":true}));
        }
    }
    let mut manifest = json!({
        "minecraft":{"version":cfg.game_version,"modLoaders":loaders},
        "manifestType":"minecraftModpack","manifestVersion":1,"name":cfg.name,
        "version":"1.0.0","author":"","files":files,"overrides":"overrides"
    });
    if native {
        manifest["elysiumVersion"] = json!(1);
        manifest["modrinth"] = json!(modrinth);
        return write_pack(instance, out, "elysium.json", &manifest, referenced, true);
    }
    write_pack(instance, out, "manifest.json", &manifest, referenced, true)
}

fn write_pack(
    instance: &Instance,
    out: &Path,
    index_name: &str,
    index: &impl serde::Serialize,
    referenced: std::collections::HashSet<String>,
    compact: bool,
) -> Result<()> {
    let game_dir = instance.game_dir();
    let tmp = out.with_extension(format!("{}.partial", uuid::Uuid::new_v4()));
    let write_res = (|| -> Result<()> {
        let file = std::fs::File::create(&tmp).at(&tmp)?;
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let zerr = |e: zip::result::ZipError| Error::Zip {
            path: out.to_owned(),
            source: e,
        };
        zip.start_file(index_name, opts).map_err(zerr)?;
        zip.write_all(
            &serde_json::to_vec_pretty(index).map_err(|source| Error::Json {
                context: "index".into(),
                source,
            })?,
        )
        .at(&tmp)?;
        // Overrides: player content and configs, never worlds, personal settings, or caches.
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
        ];
        const SKIP_FILES: &[&str] = &[
            "options.txt",
            "optionsof.txt",
            "optionsshaders.txt",
            "servers.dat",
            "usercache.json",
            "usernamecache.json",
            "realms_persistence.json",
            "command_history.txt",
            "launcher_profiles.json",
        ];
        let out_canon = std::fs::canonicalize(out).ok();
        let tmp_canon = std::fs::canonicalize(&tmp).ok();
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
                if let Ok(canon) = std::fs::canonicalize(&path)
                    && (out_canon.as_ref() == Some(&canon) || tmp_canon.as_ref() == Some(&canon))
                {
                    continue;
                }
                let rel = path
                    .strip_prefix(&game_dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let top = rel.split('/').next().unwrap_or("");
                if compact
                    && !matches!(
                        top,
                        "mods"
                            | "config"
                            | "defaultconfigs"
                            | "serverconfig"
                            | "kubejs"
                            | "scripts"
                            | "resourcepacks"
                            | "shaderpacks"
                            | "global_packs"
                            | "openloader"
                    )
                {
                    continue;
                }
                if SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(top))
                    || (!rel.contains('/')
                        && SKIP_FILES.iter().any(|s| s.eq_ignore_ascii_case(top)))
                    || referenced.contains(&rel)
                {
                    continue;
                }
                if ft.is_dir() {
                    stack.push(path);
                } else if ft.is_file() {
                    zip.start_file(format!("overrides/{rel}"), opts)
                        .map_err(zerr)?;
                    let mut f = std::fs::File::open(&path).at(&path)?;
                    std::io::copy(&mut f, &mut zip).at(&tmp)?;
                }
            }
        }
        zip.finish().map_err(zerr)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, out).at(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaders_from_pack_metadata() {
        let deps = HashMap::from([
            ("minecraft".into(), "1.21.1".into()),
            ("fabric-loader".into(), "0.16.9".into()),
        ]);
        assert_eq!(
            loader_from_deps(&deps),
            (ModLoader::Fabric, Some("0.16.9".into()))
        );
        assert_eq!(
            parse_cf_loader("neoforge-21.1.77"),
            (ModLoader::NeoForge, Some("21.1.77".into()))
        );
        assert_eq!(
            parse_cf_loader("forge-47.2.0"),
            (ModLoader::Forge, Some("47.2.0".into()))
        );
        assert_eq!(parse_cf_loader("weird"), (ModLoader::Vanilla, None));
        // CurseForge's Fabric names carry the Minecraft version after the loader's.
        assert_eq!(
            parse_cf_loader("fabric-0.18.4-1.21.11"),
            (ModLoader::Fabric, Some("0.18.4".into()))
        );
        assert_eq!(
            parse_cf_loader("fabric-0.15.0-beta.1-1.20.1"),
            (ModLoader::Fabric, Some("0.15.0-beta.1".into()))
        );
        assert_eq!(
            parse_cf_loader("fabric-0.16.9"),
            (ModLoader::Fabric, Some("0.16.9".into()))
        );
    }

    #[test]
    fn pack_hosts() {
        assert!(host_allowed("https://cdn.modrinth.com/data/a/b.jar"));
        assert!(!host_allowed("http://cdn.modrinth.com/data/a/b.jar"));
        assert!(!host_allowed("https://evil.example/x.jar"));
    }

    #[test]
    fn export_then_reimport_index() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = InstanceManager::new(dir.path());
        let inst = mgr
            .create_with("Mine", "1.21.1", ModLoader::Fabric, Some("0.16.9".into()))
            .unwrap();
        let mods = inst.game_dir().join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("a.jar"), b"abc").unwrap();
        std::fs::create_dir_all(inst.game_dir().join("config")).unwrap();
        std::fs::write(inst.game_dir().join("config/a.toml"), b"x=1").unwrap();
        std::fs::create_dir_all(inst.game_dir().join("saves/w")).unwrap();
        std::fs::write(inst.game_dir().join("saves/w/level.dat"), b"lvl").unwrap();
        ContentIndex {
            entries: vec![ContentEntry {
                file: "mods/a.jar".into(),
                kind: ContentKind::Mod,
                source: Some(Source::Modrinth),
                project_id: Some("p".into()),
                version_id: Some("v".into()),
                title: "A".into(),
                version_number: None,
                sha1: None,
                url: Some("https://cdn.modrinth.com/data/p/versions/v/a.jar".into()),
                icon_url: None,
            }],
        }
        .save(&inst)
        .unwrap();
        let out = dir.path().join("pack.mrpack");
        export_mrpack(&inst, &out).unwrap();

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let idx: MrIndex =
            serde_json::from_slice(&read_entry(&mut archive, &out, "modrinth.index.json").unwrap())
                .unwrap();
        assert_eq!(idx.files.len(), 1);
        assert_eq!(
            idx.files[0].hashes["sha1"],
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(idx.dependencies["fabric-loader"], "0.16.9");
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        assert!(names.contains(&"overrides/config/a.toml".to_string()));
        assert!(!names.iter().any(|n| n.contains("saves")));
        assert!(
            !names.iter().any(|n| n.contains("mods/a.jar")),
            "referenced files are not duplicated"
        );

        let mut index = ContentIndex::load(&inst).unwrap();
        let e = &mut index.entries[0];
        e.source = Some(Source::CurseForge);
        e.project_id = Some("123".into());
        e.version_id = Some("456".into());
        e.url = None;
        e.sha1 = Some(fsutil::sha1_file(&mods.join("a.jar")).unwrap());
        index.save(&inst).unwrap();
        std::fs::write(mods.join("local.jar"), b"dev").unwrap();
        std::fs::write(inst.game_dir().join("private.txt"), b"private").unwrap();
        let out = dir.path().join("pack.zip");
        export_curseforge(&inst, &out).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let manifest: Value =
            serde_json::from_slice(&read_entry(&mut zip, &out, "manifest.json").unwrap()).unwrap();
        assert_eq!(
            manifest["files"],
            serde_json::json!([{"projectID":123,"fileID":456,"required":true}])
        );
        assert_eq!(
            manifest["minecraft"]["modLoaders"][0]["id"],
            "fabric-0.16.9"
        );
        assert!(zip.by_name("overrides/config/a.toml").is_ok());
        assert!(zip.by_name("overrides/mods/local.jar").is_ok());
        assert_eq!(zip.len(), 3);

        let mut mr = index.entries[0].clone();
        mr.source = Some(Source::Modrinth);
        mr.file = "mods/b.jar".into();
        mr.url = Some("https://cdn.modrinth.com/data/p/versions/v/b.jar".into());
        std::fs::write(mods.join("b.jar"), b"abc").unwrap();
        index.entries.push(mr);
        index.save(&inst).unwrap();
        let out = dir.path().join("mixed.elysium");
        export_elysium(&inst, &out).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let native: Value =
            serde_json::from_slice(&read_entry(&mut zip, &out, "elysium.json").unwrap()).unwrap();
        assert_eq!(native["files"], manifest["files"]);
        assert_eq!(native["modrinth"][0]["file"], "mods/b.jar");
        assert!(zip.by_name("overrides/mods/local.jar").is_ok());
        assert!(zip.by_name("overrides/mods/a.jar").is_err());
        assert!(zip.by_name("overrides/mods/b.jar").is_err());
    }
    #[tokio::test]
    async fn native_roundtrip_without_curseforge() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = InstanceManager::new(dir.path());
        let inst = mgr
            .create_with("Local", "1.21.1", ModLoader::Fabric, Some("0.16.9".into()))
            .unwrap();
        std::fs::create_dir_all(inst.game_dir().join("config")).unwrap();
        std::fs::write(inst.game_dir().join("config/test.toml"), "x=1").unwrap();
        let out = dir.path().join("test.elysium");
        export_elysium(&inst, &out).unwrap();
        let svc = ContentService::new(crate::http::Http::new().unwrap(), "");
        let result = svc
            .import_curseforge_pack(&mgr, &out, None, 2, Arc::new(Progress::new()))
            .await
            .unwrap();
        let copy = mgr.get(&result.instance_id).unwrap();
        assert_ne!(copy.id, inst.id);
        assert_eq!(copy.config.loader, ModLoader::Fabric);
        assert_eq!(
            std::fs::read_to_string(copy.game_dir().join("config/test.toml")).unwrap(),
            "x=1"
        );
    }
}
