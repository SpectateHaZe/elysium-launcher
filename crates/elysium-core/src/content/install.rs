//! Installing content into an instance, with dependencies, the CurseForge fallback
//! chain, and management of what's installed.
//!
//! Fallback for CurseForge files whose author disabled third-party downloads:
//! 1. the identical file on Modrinth, matched by SHA-1;
//! 2. otherwise a manual download: the player downloads it in the browser and the
//!    launcher picks it up from their Downloads folder, checking the hash.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::curseforge::{self, CurseForge};
use super::modrinth::Modrinth;
use super::{
    ContentKind, ProjectDetails, ProjectVersion, SearchPage, SearchQuery, Source, best_version,
    merge_results,
};
use crate::error::{Error, IoContext, Result};
use crate::fsutil;
use crate::http::{DownloadTask, Http, Verify};
use crate::instance::{Instance, ModLoader};
use crate::java::safe_join;
use crate::progress::Progress;

const INDEX_FILE: &str = "content.json";
const PENDING_MANUAL_FILE: &str = "pending_manual.json";
const DISABLED: &str = ".disabled";

/// Serialises `content.json` read-modify-write cycles so concurrent installs/updates
/// never clobber each other's index entries.
static INDEX_LOCK: Mutex<()> = Mutex::new(());

/// What the launcher knows about a file it installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentEntry {
    /// Path relative to the game folder, without any `.disabled` suffix.
    pub file: String,
    pub kind: ContentKind,
    pub source: Option<Source>,
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub title: String,
    pub version_number: Option<String>,
    pub sha1: Option<String>,
    pub url: Option<String>,
    pub icon_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContentIndex {
    #[serde(default)]
    pub entries: Vec<ContentEntry>,
}

impl ContentIndex {
    pub fn load(instance: &Instance) -> Result<Self> {
        Ok(fsutil::read_json(&instance.dir.join(INDEX_FILE))?.unwrap_or_default())
    }

    pub fn save(&self, instance: &Instance) -> Result<()> {
        fsutil::write_json_atomic(&instance.dir.join(INDEX_FILE), self)
    }

    fn upsert(&mut self, entry: ContentEntry) {
        self.entries.retain(|e| e.file != entry.file);
        self.entries.push(entry);
    }

    fn find_project(&self, source: Source, project_id: &str) -> Option<&ContentEntry> {
        self.entries
            .iter()
            .find(|e| e.source == Some(source) && e.project_id.as_deref() == Some(project_id))
    }
}

/// A file the player has to download in the browser.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualDownload {
    pub title: String,
    pub file_name: String,
    pub page_url: String,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub entry: ContentEntry,
}

/// Result of scanning folders or picked files for pending manual downloads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManualCollectReport {
    pub found_titles: Vec<String>,
    pub found_files: Vec<String>,
    pub remaining: Vec<ManualDownload>,
}

/// A Modrinth file that legitimately substitutes for a blocked CurseForge download.
#[derive(Debug, Clone)]
pub struct ModrinthMatch {
    pub url: String,
    pub sha1: Option<String>,
    pub filename: String,
    pub size: Option<u64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstallReport {
    pub installed: Vec<ContentEntry>,
    /// Installed from Modrinth because CurseForge doesn't allow the download.
    pub via_modrinth: Vec<String>,
    pub manual: Vec<ManualDownload>,
    /// Optional or unavailable dependencies that were left out.
    pub skipped: Vec<String>,
}

/// Content in an instance's folders, joined with what the launcher knows about it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledContent {
    pub entry: ContentEntry,
    pub enabled: bool,
    pub size: u64,
    /// When the file was put here, as Unix seconds.
    #[serde(default)]
    pub added: u64,
    /// Picture read from the file itself, for content without one from Modrinth or CurseForge.
    pub local_icon: Option<PathBuf>,
}

/// Projects found from pasted links.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkedProjects {
    pub hits: Vec<super::ProjectHit>,
    pub not_found: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Link {
    source: Source,
    kind: ContentKind,
    /// Slug or id.
    name: String,
}

fn parse_links(text: &str) -> Vec<Link> {
    let mut seen = HashSet::new();
    let words = text.split(|c: char| c.is_whitespace() || "<>()[]\"',".contains(c));
    words
        .filter_map(|w| {
            let w = w.trim();
            let full = if w.contains("://") {
                w.to_owned()
            } else {
                format!("https://{w}")
            };
            let url = url::Url::parse(&full).ok()?;
            let host = url.host_str()?.trim_start_matches("www.").to_owned();
            let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
            let link = |source, kind, name: &str| Link {
                source,
                kind,
                name: name.to_owned(),
            };
            match (host.as_str(), segs.as_slice()) {
                ("modrinth.com", [kind, name, ..]) => {
                    let kind = match *kind {
                        "mod" | "plugin" | "project" => ContentKind::Mod,
                        "modpack" => ContentKind::Modpack,
                        "resourcepack" => ContentKind::ResourcePack,
                        "shader" => ContentKind::Shader,
                        "datapack" => ContentKind::DataPack,
                        _ => return None,
                    };
                    Some(link(Source::Modrinth, kind, name))
                }
                ("curseforge.com", ["projects", id, ..]) => {
                    Some(link(Source::CurseForge, ContentKind::Mod, id))
                }
                ("curseforge.com", ["minecraft", section, name, ..]) => {
                    let kind = [
                        ContentKind::Mod,
                        ContentKind::Modpack,
                        ContentKind::ResourcePack,
                        ContentKind::Shader,
                        ContentKind::DataPack,
                    ]
                    .into_iter()
                    .find(|k| curseforge::site_segment(*k) == *section)?;
                    Some(link(Source::CurseForge, kind, name))
                }
                _ => None,
            }
        })
        .filter(|l| seen.insert(l.clone()))
        .collect()
}

/// A file in the instance and the projects it stands for on Modrinth and CurseForge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledProject {
    pub file: String,
    pub kind: ContentKind,
    pub modrinth: Option<String>,
    pub curseforge: Option<String>,
    /// Title without spacing, case or loader tags, for the site that isn't known.
    pub title: String,
    pub version_id: Option<String>,
    pub sha1: Option<String>,
}

impl InstalledProject {
    fn id(&self, source: Source) -> Option<&str> {
        match source {
            Source::Modrinth => self.modrinth.as_deref(),
            Source::CurseForge => self.curseforge.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentUpdate {
    pub file: String,
    pub current: Option<String>,
    pub latest: ProjectVersion,
}

#[derive(Debug, Clone)]
pub struct ContentService {
    http: Http,
    pub modrinth: Modrinth,
    pub curseforge: Option<CurseForge>,
}

/// Which source(s) to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceFilter {
    All,
    Modrinth,
    CurseForge,
}

impl ContentService {
    pub fn new(http: Http, curseforge_key: &str) -> Self {
        Self {
            modrinth: Modrinth::new(http.clone()),
            curseforge: CurseForge::new(http.clone(), curseforge_key),
            http,
        }
    }

    pub fn with_clients(http: Http, modrinth: Modrinth, curseforge: Option<CurseForge>) -> Self {
        Self {
            http,
            modrinth,
            curseforge,
        }
    }

    pub(crate) fn http_ref(&self) -> &Http {
        &self.http
    }

    fn cf(&self) -> Result<&CurseForge> {
        self.curseforge.as_ref().ok_or_else(|| {
            Error::Invalid("add a CurseForge API key in Settings to use CurseForge".into())
        })
    }

    /// Searches one or both sources. With `All`, a CurseForge failure (e.g. no key)
    /// still returns Modrinth's results.
    pub async fn search(&self, filter: SourceFilter, q: &SearchQuery) -> Result<SearchPage> {
        match filter {
            SourceFilter::Modrinth => self.modrinth.search(q).await,
            SourceFilter::CurseForge => self.cf()?.search(q).await,
            SourceFilter::All => {
                let cf = async {
                    match &self.curseforge {
                        Some(c) => c.search(q).await.ok(),
                        None => None,
                    }
                };
                let (m, c) = tokio::join!(self.modrinth.search(q), cf);
                let m = m?;
                let (c_hits, c_total) = c.map(|p| (p.hits, p.total)).unwrap_or_default();
                Ok(SearchPage {
                    total: m.total + c_total,
                    hits: merge_results(m.hits, c_hits),
                })
            }
        }
    }

    /// Projects behind Modrinth and CurseForge links found in `text`, in order.
    pub async fn resolve_links(&self, text: &str) -> LinkedProjects {
        use futures::StreamExt;
        let mut out = LinkedProjects::default();
        let links = parse_links(text);
        let mut found = futures::stream::iter(links.into_iter().take(60).map(|l| async move {
            let hit = match l.source {
                Source::Modrinth => self.modrinth.project(&l.name).await.ok().map(|d| d.hit),
                Source::CurseForge => match &self.curseforge {
                    Some(cf) if l.name.bytes().all(|b| b.is_ascii_digit()) => {
                        cf.project(&l.name).await.ok().map(|d| d.hit)
                    }
                    Some(cf) => cf.by_slug(l.kind, &l.name).await.ok().flatten(),
                    None => None,
                },
            };
            (l.name, hit)
        }))
        .buffered(6);
        while let Some((name, hit)) = found.next().await {
            match hit {
                Some(h) => out.hits.push(h),
                None => out.not_found.push(name),
            }
        }
        out
    }

    pub async fn project(&self, source: Source, id: &str) -> Result<ProjectDetails> {
        match source {
            Source::Modrinth => self.modrinth.project(id).await,
            Source::CurseForge => self.cf()?.project(id).await,
        }
    }

    /// Versions compatible with the instance (game version, and loader for mods).
    pub async fn versions(
        &self,
        source: Source,
        id: &str,
        kind: ContentKind,
        instance: &Instance,
    ) -> Result<Vec<ProjectVersion>> {
        let gv = Some(instance.config.game_version.as_str());
        let loader = Some(instance.config.loader);
        match source {
            Source::Modrinth => self.modrinth.versions(id, kind, gv, loader).await,
            Source::CurseForge => self.cf()?.versions(id, kind, gv, loader).await,
        }
    }

    /// Installs a project (and its required dependencies) into `instance`.
    /// Data packs need the `world` they go into.
    #[allow(clippy::too_many_arguments)]
    pub async fn install(
        &self,
        instance: &Instance,
        source: Source,
        project_id: &str,
        version_id: Option<&str>,
        kind: ContentKind,
        world: Option<&str>,
        progress: Arc<Progress>,
    ) -> Result<InstallReport> {
        self.install_with_replace(
            instance, source, project_id, version_id, kind, world, None, progress,
        )
        .await
    }

    /// Same as [`Self::install`], additionally removing `replace_file` (e.g. when updating
    /// an untracked or CurseForge-sourced mod via a Modrinth hash match) so duplicate JARs
    /// are never left behind.
    #[allow(clippy::too_many_arguments)]
    pub async fn install_with_replace(
        &self,
        instance: &Instance,
        source: Source,
        project_id: &str,
        version_id: Option<&str>,
        kind: ContentKind,
        world: Option<&str>,
        replace_file: Option<&str>,
        progress: Arc<Progress>,
    ) -> Result<InstallReport> {
        if kind == ContentKind::Modpack {
            return Err(Error::Invalid(
                "modpacks are installed as new instances".into(),
            ));
        }
        let folder = match kind {
            ContentKind::DataPack => {
                let world = world
                    .ok_or_else(|| Error::Invalid("choose a world for the data pack".into()))?;
                if world.is_empty()
                    || world.contains(['/', '\\', ':'])
                    || world == "."
                    || world == ".."
                {
                    return Err(Error::Invalid("invalid world name".into()));
                }
                format!("saves/{world}/datapacks")
            }
            k => k.folder().to_owned(),
        };

        // Mods from the other site count too, or a dependency would be installed twice.
        let have = self.installed_projects(instance).await.unwrap_or_default();
        let mut report = InstallReport::default();
        let mut queue: VecDeque<(String, Option<String>, bool)> =
            VecDeque::from([(project_id.to_owned(), version_id.map(str::to_owned), true)]);
        let mut seen = HashSet::new();

        while let Some((pid, vid, top)) = queue.pop_front() {
            progress.check()?;
            if !seen.insert(pid.clone()) {
                continue;
            }
            // Dependencies already present on disk are left alone.
            if !top && have.iter().any(|h| h.id(source) == Some(&pid)) {
                continue;
            }
            if !top {
                let index = ContentIndex::load(instance)?;
                if let Some(existing) = index.find_project(source, &pid) {
                    let on = instance.game_dir().join(&existing.file);
                    let off = instance
                        .game_dir()
                        .join(format!("{}{DISABLED}", existing.file));
                    if on.exists() || off.exists() {
                        continue;
                    }
                }
            }
            let version = match &vid {
                Some(v) => match source {
                    Source::Modrinth => Some(self.modrinth.version(v).await?),
                    Source::CurseForge => {
                        let id: u64 = v
                            .parse()
                            .map_err(|_| Error::Invalid(format!("bad file id {v}")))?;
                        self.cf()?
                            .files_by_id(&[id])
                            .await?
                            .first()
                            .map(|f| f.version())
                    }
                },
                None => {
                    let dep_kind = if top { kind } else { ContentKind::Mod };
                    let list = self.versions(source, &pid, dep_kind, instance).await?;
                    best_version(&list).cloned()
                }
            };
            let Some(version) = version else {
                if top {
                    return Err(Error::Invalid(format!(
                        "no version for Minecraft {} {}",
                        instance.config.game_version,
                        if kind.uses_loader() {
                            instance.config.loader.name()
                        } else {
                            ""
                        }
                    )));
                }
                report.skipped.push(pid);
                continue;
            };
            let details = self.project(source, &pid).await.ok();
            let title = details
                .as_ref()
                .map_or_else(|| pid.clone(), |d| d.hit.title.clone());
            if !top && have.iter().any(|h| same_title(h, source, &title)) {
                continue;
            }
            let file = version
                .primary_file()
                .ok_or_else(|| Error::Invalid(format!("{title} has no files")))?
                .clone();
            let dest_folder = if top {
                folder.clone()
            } else {
                ContentKind::Mod.folder().to_owned()
            };
            let rel = format!("{dest_folder}/{}", sanitize_file_name(&file.filename)?);
            let entry = ContentEntry {
                file: rel.clone(),
                kind: if top { kind } else { ContentKind::Mod },
                source: Some(source),
                project_id: Some(pid.clone()),
                version_id: Some(version.id.clone()),
                title: title.clone(),
                version_number: Some(version.version_number.clone()),
                sha1: file.sha1.clone(),
                url: file.url.clone(),
                icon_url: details.as_ref().and_then(|d| d.hit.icon_url.clone()),
            };

            progress.set_stage(format!("Downloading {title}"), file.size.unwrap_or(0));
            let resolved: Option<(String, Option<String>, Option<u64>)> = match &file.url {
                Some(u) => Some((u.clone(), file.sha1.clone(), file.size)),
                None => {
                    if let Some(alt) = self.modrinth_mirror(file.sha1.as_deref()).await {
                        report.via_modrinth.push(title.clone());
                        Some((alt, file.sha1.clone(), file.size))
                    } else if let Some(d) = details.as_ref()
                        && let Some(m) = self
                            .modrinth_slug_fallback(
                                &d.hit.slug,
                                &title,
                                &file.filename,
                                &version.name,
                                entry.kind,
                                &instance.config.game_version,
                                instance.config.loader,
                            )
                            .await
                    {
                        report.via_modrinth.push(title.clone());
                        Some((m.url, m.sha1, m.size))
                    } else {
                        None
                    }
                }
            };
            match resolved {
                Some((url, dl_sha1, dl_size)) => {
                    let dest = instance.game_dir().join(&rel);
                    let task = DownloadTask::new(&url, &dest)
                        .sha1(dl_sha1.clone())
                        .size(dl_size);
                    self.http
                        .download_all(vec![task], 1, Verify::Hash, Arc::clone(&progress))
                        .await?;
                    let mut entry = entry;
                    entry.url = Some(url);
                    entry.sha1 = dl_sha1;
                    {
                        let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                        let mut index = ContentIndex::load(instance)?;
                        replace_previous(instance, &mut index, source, &pid, &rel)?;
                        // The same project installed from the other site.
                        for old in have
                            .iter()
                            .filter(|h| top && h.id(source) == Some(&pid) && h.file != rel)
                        {
                            remove_files(instance, &old.file)?;
                            index.entries.retain(|e| e.file != old.file);
                        }
                        if top
                            && let Some(old_rel) = replace_file
                            && old_rel != rel
                            && let Ok(old_rel) = checked_rel(old_rel)
                        {
                            for path in [
                                instance.game_dir().join(old_rel),
                                instance.game_dir().join(format!("{old_rel}{DISABLED}")),
                            ] {
                                if path.is_file() {
                                    let _ = std::fs::remove_file(&path);
                                }
                            }
                            index.entries.retain(|e| e.file != old_rel);
                        }
                        index.upsert(entry.clone());
                        index.save(instance)?;
                    }
                    report.installed.push(entry);
                }
                None => {
                    let slug = details.as_ref().map_or("", |d| d.hit.slug.as_str());
                    let mod_id_num = pid.parse::<u64>().unwrap_or(0);
                    report.manual.push(ManualDownload {
                        title: title.clone(),
                        file_name: file.filename.clone(),
                        page_url: curseforge::manual_download_url_for(
                            entry.kind,
                            mod_id_num,
                            slug,
                            &version.id,
                        ),
                        sha1: file.sha1.clone(),
                        size: file.size,
                        entry,
                    });
                }
            }
            for dep in version.dependencies.iter().filter(|d| d.required) {
                match (&dep.project_id, &dep.version_id) {
                    (Some(p), v) => queue.push_back((p.clone(), v.clone(), false)),
                    (None, Some(v)) if source == Source::Modrinth => {
                        if let Ok(dv) = self.modrinth.version(v).await {
                            queue.push_back((dv.project_id, Some(dv.id), false));
                        }
                    }
                    _ => {}
                }
            }
        }
        if !report.manual.is_empty() {
            let _ = merge_pending_manual(instance, &report.manual);
        }
        Ok(report)
    }

    /// What the instance has, recognised on both sites. A pack imported from CurseForge only
    /// records CurseForge ids, so its files are also looked up on Modrinth by hash.
    /// Works offline with what is already known.
    pub async fn installed_projects(&self, instance: &Instance) -> Result<Vec<InstalledProject>> {
        // Answers don't change for a given hash, so each is asked for once per run.
        static KNOWN: Mutex<Option<HashMap<String, Option<String>>>> = Mutex::new(None);
        let inst = instance.clone();
        let items = tokio::task::spawn_blocking(move || list(&inst))
            .await
            .map_err(|e| Error::Invalid(format!("couldn't read the mods: {e}")))??;
        let sha = |i: &InstalledContent| {
            i.entry
                .sha1
                .as_ref()
                .filter(|_| i.entry.source != Some(Source::Modrinth))
                .map(|s| s.to_ascii_lowercase())
        };
        let mut unknown: Vec<String> = {
            let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
            let known = known.get_or_insert_default();
            items
                .iter()
                .filter_map(sha)
                .filter(|s| !known.contains_key(s))
                .collect()
        };
        unknown.sort();
        unknown.dedup();
        for chunk in unknown.chunks(500) {
            match self.modrinth.versions_by_hash(chunk).await {
                Ok(found) => {
                    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
                    let known = known.get_or_insert_default();
                    for s in chunk {
                        known.insert(s.clone(), found.get(s).map(|v| v.project_id.clone()));
                    }
                }
                Err(e) => tracing::warn!("couldn't match installed mods on Modrinth: {e}"),
            }
        }
        let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        Ok(items
            .iter()
            .map(|i| {
                let own = |s| {
                    (i.entry.source == Some(s))
                        .then(|| i.entry.project_id.clone())
                        .flatten()
                };
                InstalledProject {
                    file: i.entry.file.clone(),
                    kind: i.entry.kind,
                    modrinth: own(Source::Modrinth).or_else(|| {
                        known
                            .as_ref()
                            .and_then(|k| k.get(&sha(i)?).cloned())
                            .flatten()
                    }),
                    curseforge: own(Source::CurseForge),
                    title: title_key(&i.entry.title),
                    version_id: i.entry.version_id.clone(),
                    sha1: i.entry.sha1.clone(),
                }
            })
            .collect())
    }

    /// The same file on Modrinth, by SHA-1, if it exists there.
    pub async fn modrinth_mirror(&self, sha1: Option<&str>) -> Option<String> {
        let sha1 = sha1?.to_lowercase();
        let found = self
            .modrinth
            .versions_by_hash(std::slice::from_ref(&sha1))
            .await
            .ok()?;
        found
            .get(&sha1)?
            .files
            .iter()
            .find(|f| f.sha1.as_deref().map(str::to_lowercase).as_deref() == Some(sha1.as_str()))
            .and_then(|f| f.url.clone())
    }

    /// Second-stage Modrinth fallback when a CurseForge mod is published on Modrinth
    /// under the same slug, but its jar has a different SHA-1 (e.g. separate CF/Modrinth
    /// build metadata). Matches only on high-confidence filename or title + version match.
    #[allow(clippy::too_many_arguments)]
    pub async fn modrinth_slug_fallback(
        &self,
        slug: &str,
        title: &str,
        cf_file_name: &str,
        cf_display_name: &str,
        kind: ContentKind,
        game_version: &str,
        loader: ModLoader,
    ) -> Option<ModrinthMatch> {
        let slug = slug.trim();
        if slug.is_empty() || kind == ContentKind::Modpack {
            return None;
        }
        let project = self.modrinth.project(slug).await.ok()?;
        if project.hit.kind != kind {
            return None;
        }
        let versions = self
            .modrinth
            .versions(&project.hit.id, kind, Some(game_version), Some(loader))
            .await
            .ok()?;
        if versions.is_empty() {
            return None;
        }

        // Tier 1: exact normalized filename match on a compatible version.
        let want_file = normalize_file_name(cf_file_name);
        if !want_file.is_empty() {
            for v in &versions {
                if let Some(f) = v.primary_file()
                    && let Some(url) = f.url.as_ref()
                    && normalize_file_name(&f.filename) == want_file
                {
                    return Some(ModrinthMatch {
                        url: url.clone(),
                        sha1: f.sha1.clone(),
                        filename: f.filename.clone(),
                        size: f.size,
                    });
                }
            }
        }

        // Tier 2: exact project title match + matching mod version token.
        let same_title = normalize_title(&project.hit.title) == normalize_title(title)
            && !normalize_title(title).is_empty();
        if !same_title {
            return None;
        }
        let tokens = extract_version_tokens(cf_file_name, cf_display_name, game_version);
        if tokens.is_empty() {
            return None;
        }
        let matching: Vec<ProjectVersion> = versions
            .into_iter()
            .filter(|v| {
                let fname = v
                    .primary_file()
                    .map(|f| f.filename.as_str())
                    .unwrap_or_default();
                tokens.iter().any(|tok| {
                    contains_version_token(&v.version_number, tok)
                        || contains_version_token(fname, tok)
                })
            })
            .collect();
        let best = best_version(&matching)?;
        let f = best.primary_file()?;
        Some(ModrinthMatch {
            url: f.url.clone()?,
            sha1: f.sha1.clone(),
            filename: f.filename.clone(),
            size: f.size,
        })
    }

    /// Newer versions (from Modrinth, plus CurseForge for CurseForge-tracked content)
    /// of the instance's installed files.
    pub async fn check_updates(&self, instance: &Instance) -> Result<Vec<ContentUpdate>> {
        let inst = instance.clone();
        let (items, by_hash) = tokio::task::spawn_blocking(move || -> Result<_> {
            let items = list(&inst)?;
            let mut by_hash = Vec::new();
            for (idx, item) in items.iter().enumerate() {
                if !matches!(
                    item.entry.kind,
                    ContentKind::Mod | ContentKind::ResourcePack | ContentKind::Shader
                ) {
                    continue;
                }
                let sha1 = match &item.entry.sha1 {
                    Some(s) => s.to_ascii_lowercase(),
                    None => {
                        let path = current_path(&inst, &item.entry.file, item.enabled);
                        if path.is_dir() {
                            continue;
                        }
                        match fsutil::sha1_file(&path) {
                            Ok(s) => s.to_ascii_lowercase(),
                            Err(e) => {
                                tracing::warn!("skipping {} in update check: {e}", item.entry.file);
                                continue;
                            }
                        }
                    }
                };
                by_hash.push((sha1, idx));
            }
            Ok((items, by_hash))
        })
        .await
        .map_err(|e| Error::Invalid(format!("update check failed: {e}")))??;

        let mut updates = Vec::new();
        let mut updated_files = HashSet::new();
        let mod_loaders: Vec<&str> = match instance.config.loader {
            ModLoader::Quilt => vec!["quilt", "fabric"],
            l => l.modrinth_id().into_iter().collect(),
        };
        let groups: [(ContentKind, Vec<&str>); 3] = [
            (ContentKind::Mod, mod_loaders),
            (ContentKind::ResourcePack, vec!["minecraft"]),
            (
                ContentKind::Shader,
                vec!["iris", "optifine", "canvas", "vanilla"],
            ),
        ];
        for (kind, loaders) in groups {
            let hashes: Vec<String> = by_hash
                .iter()
                .filter(|(_, idx)| items[*idx].entry.kind == kind)
                .map(|(h, _)| h.clone())
                .collect();
            if hashes.is_empty() || loaders.is_empty() {
                continue;
            }
            let latest = self
                .modrinth
                .updates_by_hash(&hashes, &instance.config.game_version, &loaders)
                .await?;
            for (hash, idx) in by_hash
                .iter()
                .filter(|(_, idx)| items[*idx].entry.kind == kind)
            {
                let item = &items[*idx];
                if let Some(v) = latest.get(hash)
                    && !v
                        .primary_file()
                        .and_then(|f| f.sha1.as_deref())
                        .is_some_and(|s| s.eq_ignore_ascii_case(hash))
                {
                    updated_files.insert(item.entry.file.clone());
                    updates.push(ContentUpdate {
                        file: item.entry.file.clone(),
                        current: item.entry.version_number.clone(),
                        latest: v.clone(),
                    });
                }
            }
        }
        // Also check CurseForge-tracked items that didn't get a Modrinth update.
        if let Some(cf) = &self.curseforge {
            for item in &items {
                if updated_files.contains(&item.entry.file)
                    || item.entry.source != Some(Source::CurseForge)
                {
                    continue;
                }
                let Some(pid) = item.entry.project_id.as_deref() else {
                    continue;
                };
                let Ok(versions) = cf
                    .versions(
                        pid,
                        item.entry.kind,
                        Some(&instance.config.game_version),
                        Some(instance.config.loader),
                    )
                    .await
                else {
                    continue;
                };
                if let Some(best) = best_version(&versions)
                    && item.entry.version_id.as_deref() != Some(best.id.as_str())
                    && !best
                        .primary_file()
                        .and_then(|f| f.sha1.as_deref())
                        .is_some_and(|s| {
                            item.entry
                                .sha1
                                .as_deref()
                                .is_some_and(|cur| cur.eq_ignore_ascii_case(s))
                        })
                {
                    updates.push(ContentUpdate {
                        file: item.entry.file.clone(),
                        current: item.entry.version_number.clone(),
                        latest: best.clone(),
                    });
                }
            }
        }
        Ok(updates)
    }
}

/// Copies a local `.jar` or `.zip` file into the instance's matching content folder.
pub fn install_local_file(instance: &Instance, kind: ContentKind, src: &Path) -> Result<String> {
    if !matches!(
        kind,
        ContentKind::Mod | ContentKind::ResourcePack | ContentKind::Shader
    ) {
        return Err(Error::Invalid("unsupported content type".into()));
    }
    if !src.is_file() {
        return Err(Error::Invalid("that file doesn't exist".into()));
    }
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::Invalid("invalid file name".into()))?;
    let name = sanitize_file_name(name)?;
    let ok_ext = match kind {
        ContentKind::Mod => name.to_ascii_lowercase().ends_with(".jar"),
        _ => name.to_ascii_lowercase().ends_with(".zip"),
    };
    if !ok_ext {
        return Err(Error::Invalid(match kind {
            ContentKind::Mod => "Mods must be .jar files".into(),
            _ => "Packs must be .zip files".into(),
        }));
    }
    let rel = format!("{}/{name}", kind.folder());
    let dest = instance.game_dir().join(&rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).at(parent)?;
    }
    std::fs::copy(src, &dest).at(src)?;
    Ok(rel)
}

fn sanitize_file_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.contains(['/', '\\', ':']) || name == "." || name == ".." {
        return Err(Error::Invalid(format!(
            "refusing unsafe file name {name:?}"
        )));
    }
    Ok(name.to_owned())
}

/// A title reduced to what both sites agree on: "Boat Break Fix [Neo/Forge]" and
/// "Boat Break Fix" are the same mod.
pub fn title_key(title: &str) -> String {
    let mut depth = 0usize;
    let mut out = String::new();
    for c in title.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            c if depth == 0 && c.is_alphanumeric() => out.extend(c.to_lowercase()),
            _ => {}
        }
    }
    if out.is_empty() {
        normalize_title(title)
    } else {
        out
    }
}

/// Whether `have` looks like the project called `title` on `source`. Only used when its id
/// there isn't known; a known, different id means a different project.
fn same_title(have: &InstalledProject, source: Source, title: &str) -> bool {
    have.kind == ContentKind::Mod && have.id(source).is_none() && have.title == title_key(title)
}

fn remove_files(instance: &Instance, rel: &str) -> Result<()> {
    for path in [
        instance.game_dir().join(rel),
        instance.game_dir().join(format!("{rel}{DISABLED}")),
    ] {
        if path.is_file() {
            std::fs::remove_file(&path).at(&path)?;
        }
    }
    Ok(())
}

/// Makes room for a file arriving at `rel` from a co-op teammate: removes the other
/// enabled/disabled copy, and older versions of the same project.
pub fn clear_replaced(instance: &Instance, rel: &str, meta: Option<&ContentEntry>) -> Result<()> {
    let base = checked_rel(rel.strip_suffix(DISABLED).unwrap_or(rel))?;
    let twin = if rel.ends_with(DISABLED) {
        base.to_owned()
    } else {
        format!("{base}{DISABLED}")
    };
    let twin = instance.game_dir().join(twin);
    if twin.is_file() {
        std::fs::remove_file(&twin).at(&twin)?;
    }
    if let Some(e) = meta
        && let (Some(source), Some(pid)) = (e.source, e.project_id.as_deref())
    {
        let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut index = ContentIndex::load(instance)?;
        replace_previous(instance, &mut index, source, pid, base)?;
        index.save(instance)?;
    }
    Ok(())
}

/// Removes the file of an older version of the same project.
fn replace_previous(
    instance: &Instance,
    index: &mut ContentIndex,
    source: Source,
    project_id: &str,
    new_rel: &str,
) -> Result<()> {
    let old: Vec<String> = index
        .entries
        .iter()
        .filter(|e| {
            e.source == Some(source)
                && e.project_id.as_deref() == Some(project_id)
                && e.file != new_rel
        })
        .map(|e| e.file.clone())
        .collect();
    for rel in old {
        for path in [
            instance.game_dir().join(&rel),
            instance.game_dir().join(format!("{rel}{DISABLED}")),
        ] {
            if path.exists() {
                std::fs::remove_file(&path).at(&path)?;
            }
        }
        index.entries.retain(|e| e.file != rel);
    }
    Ok(())
}

fn current_path(instance: &Instance, rel: &str, enabled: bool) -> PathBuf {
    let rel = if enabled {
        rel.to_owned()
    } else {
        format!("{rel}{DISABLED}")
    };
    instance.game_dir().join(rel)
}

/// Mods, resource packs and shaders in the instance, known or not.
pub fn list(instance: &Instance) -> Result<Vec<InstalledContent>> {
    let index = ContentIndex::load(instance)?;
    let mut icons = super::local::IconCache::open(instance);
    let mut out = Vec::new();
    for kind in [
        ContentKind::Mod,
        ContentKind::ResourcePack,
        ContentKind::Shader,
    ] {
        let dir = instance.game_dir().join(kind.folder());
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let (base, enabled) = match name.strip_suffix(DISABLED) {
                Some(b) => (b.to_owned(), false),
                None => (name.clone(), true),
            };
            let wanted = match kind {
                ContentKind::Mod => base.ends_with(".jar"),
                // Shader packs and resource packs can be folders or zips.
                _ => meta.is_dir() || base.ends_with(".zip"),
            };
            if !wanted {
                continue;
            }
            let rel = format!("{}/{base}", kind.folder());
            let known = index.entries.iter().find(|e| e.file == rel).cloned();
            let (local_name, local_icon) = if known.as_ref().is_some_and(|k| k.icon_url.is_some()) {
                (None, None)
            } else {
                icons.get(&entry.path(), kind, &meta)
            };
            out.push(InstalledContent {
                local_icon,
                entry: known.unwrap_or(ContentEntry {
                    file: rel,
                    kind,
                    source: None,
                    project_id: None,
                    version_id: None,
                    title: local_name.unwrap_or_else(|| {
                        base.trim_end_matches(".jar")
                            .trim_end_matches(".zip")
                            .to_owned()
                    }),
                    version_number: None,
                    sha1: None,
                    url: None,
                    icon_url: None,
                }),
                enabled,
                added: meta
                    .created()
                    .or_else(|_| meta.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs()),
                size: meta.len(),
            });
        }
    }
    icons.finish();
    out.sort_by_key(|a| a.entry.title.to_lowercase());
    Ok(out)
}

fn checked_rel(rel: &str) -> Result<&str> {
    let Some(rest) = ["mods/", "resourcepacks/", "shaderpacks/"]
        .iter()
        .find_map(|p| rel.strip_prefix(p))
    else {
        return Err(Error::Invalid(format!("not a content file: {rel}")));
    };
    if rest.is_empty() || rest == "." || rest == ".." || rest.contains(['/', '\\', ':', '\0']) {
        return Err(Error::Invalid(format!("not a content file: {rel}")));
    }
    Ok(rel)
}

/// Enables or disables a file by adding/removing the `.disabled` suffix.
pub fn set_enabled(instance: &Instance, rel: &str, enabled: bool) -> Result<()> {
    let rel = checked_rel(rel)?;
    let on = instance.game_dir().join(rel);
    let off = instance.game_dir().join(format!("{rel}{DISABLED}"));
    let (from, to) = if enabled { (off, on) } else { (on, off) };
    if from.exists() {
        std::fs::rename(&from, &to).at(&from)?;
    }
    Ok(())
}

/// Upserts a single entry into `content.json` under the process index lock.
pub fn upsert_entry(instance: &Instance, entry: ContentEntry) -> Result<()> {
    let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut index = ContentIndex::load(instance)?;
    index.upsert(entry);
    index.save(instance)
}

#[derive(Debug, Serialize, Deserialize)]
struct Removed {
    /// Path it was at, with any `.disabled` suffix.
    path: String,
    entry: Option<ContentEntry>,
}

/// How many removed files can still be brought back.
const KEEP_REMOVED: usize = 40;

/// Takes a content file out of the instance but keeps it for [`restore_removed`].
/// Returns the token to restore it with.
pub fn remove_undoable(instance: &Instance, rel: &str) -> Result<String> {
    let rel = checked_rel(rel)?;
    let off = format!("{rel}{DISABLED}");
    let path = [rel, off.as_str()]
        .into_iter()
        .find(|p| instance.game_dir().join(p).exists())
        .ok_or_else(|| Error::Invalid(format!("{rel} is already gone")))?;
    let entry = ContentIndex::load(instance)?
        .entries
        .into_iter()
        .find(|e| e.file == rel);
    let root = instance.dir.join("removed");
    let token = format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%d%H%M%S%3f"),
        uuid::Uuid::new_v4().simple()
    );
    let dir = root.join(&token);
    fsutil::write_json_atomic(
        &dir.join("removed.json"),
        &Removed {
            path: path.to_owned(),
            entry,
        },
    )?;
    let from = instance.game_dir().join(path);
    let to = dir.join("file");
    // A linked instance can be on another drive, where only copying works.
    let moved = std::fs::rename(&from, &to).or_else(|e| {
        if from.is_dir() {
            return Err(e);
        }
        std::fs::copy(&from, &to)?;
        std::fs::remove_file(&from)
    });
    if let Err(e) = moved.at(&from) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    remove(instance, rel)?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(&root)
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    old.sort();
    for p in &old[..old.len().saturating_sub(KEEP_REMOVED)] {
        let _ = std::fs::remove_dir_all(p);
    }
    Ok(token)
}

/// Puts back a file taken out by [`remove_undoable`]. Returns its path on disk (with any
/// `.disabled` suffix) and what was known about it.
pub fn restore_removed(instance: &Instance, token: &str) -> Result<(String, Option<ContentEntry>)> {
    let gone = || Error::Invalid("that file can't be restored anymore".into());
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(gone());
    }
    let dir = instance.dir.join("removed").join(token);
    let r: Removed = fsutil::read_json(&dir.join("removed.json"))?.ok_or_else(gone)?;
    let base = checked_rel(r.path.strip_suffix(DISABLED).unwrap_or(&r.path))?;
    let to = instance.game_dir().join(&r.path);
    if instance.game_dir().join(base).exists() || to.exists() {
        return Err(Error::Invalid(format!("{base} is already there")));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).at(parent)?;
    }
    let from = dir.join("file");
    std::fs::rename(&from, &to)
        .or_else(|_| std::fs::copy(&from, &to).map(|_| ()))
        .at(&to)?;
    if let Some(e) = &r.entry {
        upsert_entry(instance, e.clone())?;
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok((r.path, r.entry))
}

/// Deletes a content file and forgets it.
pub fn remove(instance: &Instance, rel: &str) -> Result<()> {
    let rel = checked_rel(rel)?;
    for path in [
        instance.game_dir().join(rel),
        instance.game_dir().join(format!("{rel}{DISABLED}")),
    ] {
        if path.is_dir() {
            std::fs::remove_dir_all(&path).at(&path)?;
        } else if path.exists() {
            std::fs::remove_file(&path).at(&path)?;
        }
    }
    let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut index = ContentIndex::load(instance)?;
    index.entries.retain(|e| e.file != rel);
    index.save(instance)
}

/// Normalizes a content filename so `+` / `%20` / case differences between CurseForge
/// metadata and browser downloads still match.
pub(crate) fn normalize_file_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push((v as char).to_ascii_lowercase());
            i += 3;
            continue;
        }
        let ch = bytes[i] as char;
        if ch == '+' {
            out.push(' ');
        } else {
            out.push(ch.to_ascii_lowercase());
        }
        i += 1;
    }
    out.trim().to_owned()
}

fn normalize_title(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Extracts dot-separated version tokens (e.g. `1.0.5`, `2.3.1-beta.1`) from a CurseForge
/// filename or display name, excluding the Minecraft version itself.
fn extract_version_tokens(file_name: &str, display_name: &str, game_version: &str) -> Vec<String> {
    let gv_short = game_version
        .rsplit_once('.')
        .map(|(a, _)| a)
        .unwrap_or(game_version);
    let mut out = Vec::new();
    for raw in [file_name, display_name] {
        let stripped = raw
            .trim_end_matches(".jar")
            .trim_end_matches(".zip")
            .trim_end_matches(".mrpack");
        for part in stripped.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
            let trimmed = part.trim_start_matches(['v', 'V']);
            if !trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                continue;
            }
            if !trimmed.contains('.') {
                continue;
            }
            if trimmed == game_version || trimmed == gv_short {
                continue;
            }
            if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(trimmed)) {
                out.push(trimmed.to_ascii_lowercase());
            }
        }
    }
    out
}

/// Checks whether `haystack` contains `token` as a bounded version token (so `1.0.5`
/// matches `foo-1.0.5.jar` and `foo-1.0.5+mc1.21.1`, not `1.0.50`).
fn contains_version_token(haystack: &str, token: &str) -> bool {
    let hay = haystack.to_ascii_lowercase();
    let tok = token.to_ascii_lowercase();
    if tok.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = hay[start..].find(&tok) {
        let abs = start + pos;
        let before = hay[..abs].chars().next_back();
        let after = hay[abs + tok.len()..].chars().next();
        let before_ok = before.is_none_or(|c| !c.is_ascii_digit() && c != '.');
        let after_ok = after.is_none_or(|c| !c.is_ascii_digit() && c != '.');
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_temp_download(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    [".crdownload", ".part", ".tmp", ".opdownload", ".download"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

fn is_transient_lock(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(32 | 33)) {
        return true;
    }
    false
}

/// Searches local folders (other instances, Downloads, foreign launchers) for an already
/// downloaded file with the exact expected SHA-1 (size-prefiltered when size is known).
pub fn find_local_by_sha1(
    sha1: &str,
    expected_size: Option<u64>,
    dirs: &[PathBuf],
) -> Option<PathBuf> {
    for dir in dirs {
        let Ok(read) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if is_temp_download(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if let Some(sz) = expected_size
                && meta.len() != sz
            {
                continue;
            }
            if fsutil::sha1_file(&path).is_ok_and(|h| h.eq_ignore_ascii_case(sha1)) {
                return Some(path);
            }
        }
    }
    None
}

fn pending_file_exists(instance: &Instance, item: &ManualDownload) -> bool {
    let Ok(dest) = safe_join(&instance.game_dir(), &item.entry.file) else {
        return false;
    };
    if dest.exists() {
        return true;
    }
    let disabled = instance
        .game_dir()
        .join(format!("{}{DISABLED}", item.entry.file));
    disabled.exists()
}

fn write_pending_locked(instance: &Instance, items: &[ManualDownload]) -> Result<()> {
    let path = instance.dir.join(PENDING_MANUAL_FILE);
    if items.is_empty() {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return Ok(());
    }
    fsutil::write_json_atomic(&path, &items)
}

/// Pending CurseForge manual downloads persisted on `instance`, pruning any that are
/// already installed on disk.
pub fn load_pending_manual(instance: &Instance) -> Result<Vec<ManualDownload>> {
    let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = instance.dir.join(PENDING_MANUAL_FILE);
    let stored: Vec<ManualDownload> = fsutil::read_json(&path)?.unwrap_or_default();
    if stored.is_empty() {
        return Ok(Vec::new());
    }
    let orig_len = stored.len();
    let remaining: Vec<ManualDownload> = stored
        .into_iter()
        .filter(|item| !pending_file_exists(instance, item))
        .collect();
    if remaining.len() != orig_len {
        let _ = write_pending_locked(instance, &remaining);
    }
    Ok(remaining)
}

/// Fast count of pending manual downloads on `instance` for UI badges/banners.
pub fn pending_manual_count(instance: &Instance) -> usize {
    let path = instance.dir.join(PENDING_MANUAL_FILE);
    if !path.is_file() {
        return 0;
    }
    let Ok(Some(stored)) = fsutil::read_json::<Vec<ManualDownload>>(&path) else {
        return 0;
    };
    stored
        .iter()
        .filter(|item| !pending_file_exists(instance, item))
        .count()
}

/// Merges new manual downloads into the instance's `pending_manual.json`.
pub fn merge_pending_manual(
    instance: &Instance,
    items: &[ManualDownload],
) -> Result<Vec<ManualDownload>> {
    let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = instance.dir.join(PENDING_MANUAL_FILE);
    let mut stored: Vec<ManualDownload> = fsutil::read_json(&path)?.unwrap_or_default();
    for item in items {
        if pending_file_exists(instance, item) {
            continue;
        }
        if !stored.iter().any(|x| x.entry.file == item.entry.file) {
            stored.push(item.clone());
        }
    }
    write_pending_locked(instance, &stored)?;
    Ok(stored)
}

/// Clears the instance's pending manual downloads list.
pub fn clear_pending_manual(instance: &Instance) -> Result<()> {
    let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    write_pending_locked(instance, &[])
}

/// Picks up manual downloads from `downloads_dir` (by name, then by hash), moving them
/// into place. Returns the titles that were found.
pub fn collect_manual(
    instance: &Instance,
    items: &[ManualDownload],
    downloads_dir: &Path,
) -> Result<Vec<String>> {
    let report = collect_manual_in(instance, items, &[downloads_dir.to_path_buf()], &[])?;
    Ok(report.found_titles)
}

/// Scans `dirs` (moving matches) and `explicit_files` (copying matches) for pending manual
/// downloads, updating `content.json` and `pending_manual.json`.
pub fn collect_manual_in(
    instance: &Instance,
    items: &[ManualDownload],
    dirs: &[PathBuf],
    explicit_files: &[PathBuf],
) -> Result<ManualCollectReport> {
    let mut found_titles = Vec::new();
    let mut found_files = Vec::new();
    let mut remaining = Vec::new();

    let _guard = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut index = ContentIndex::load(instance)?;

    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    for p in explicit_files {
        if p.is_file() && !is_temp_download(p) && seen_paths.insert(p.clone()) {
            candidates.push((p.clone(), false)); // explicit file: copy, don't delete source
        }
    }
    for dir in dirs {
        if let Ok(read) = std::fs::read_dir(dir) {
            for entry in read.flatten() {
                let p = entry.path();
                if p.is_file() && !is_temp_download(&p) && seen_paths.insert(p.clone()) {
                    candidates.push((p, true)); // watched download dir: move
                }
            }
        }
    }

    let mut consumed: HashSet<PathBuf> = HashSet::new();
    for item in items {
        let allowed_prefix = ["mods/", "resourcepacks/", "shaderpacks/", "saves/"]
            .iter()
            .any(|p| item.entry.file.starts_with(p));
        if !allowed_prefix || item.entry.file.contains(['\\', ':']) {
            continue;
        }
        let Ok(dest) = safe_join(&instance.game_dir(), &item.entry.file) else {
            continue;
        };
        if dest.exists()
            || instance
                .game_dir()
                .join(format!("{}{DISABLED}", item.entry.file))
                .exists()
        {
            found_titles.push(item.title.clone());
            found_files.push(item.entry.file.clone());
            continue;
        }

        let want_norm = normalize_file_name(&item.file_name);
        let want_ext = Path::new(&item.file_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let matching = |p: &Path| match &item.sha1 {
            Some(h) => fsutil::sha1_file(p).is_ok_and(|s| s.eq_ignore_ascii_case(h)),
            None => true,
        };

        let by_name = candidates.iter().find(|(p, _)| {
            !consumed.contains(p)
                && p.file_name().is_some_and(|n| {
                    let s = n.to_string_lossy();
                    s == item.file_name || normalize_file_name(&s) == want_norm
                })
        });
        let hit = by_name
            .filter(|(p, _)| matching(p))
            .or_else(|| {
                // Browsers may rename duplicates ("file (1).jar"); fall back to size + hash.
                item.sha1.as_ref()?;
                candidates
                    .iter()
                    .filter(|(p, _)| {
                        !consumed.contains(p)
                            && item
                                .size
                                .is_none_or(|s| p.metadata().is_ok_and(|m| m.len() == s))
                    })
                    .find(|(p, _)| matching(p))
            })
            .or_else(|| {
                // If size metadata was absent or slightly off, still match SHA-1 on same extension.
                item.sha1.as_ref()?;
                item.size?;
                candidates
                    .iter()
                    .filter(|(p, _)| {
                        !consumed.contains(p)
                            && want_ext.as_ref().is_none_or(|ext| {
                                p.extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                            })
                    })
                    .find(|(p, _)| matching(p))
            });

        if let Some((src, should_move)) = hit {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).at(parent)?;
            }
            let transfer_res = if *should_move {
                match std::fs::rename(src, &dest) {
                    Ok(()) => Ok(()),
                    Err(e) if is_transient_lock(&e) => Err(e),
                    Err(_) => std::fs::copy(src, &dest).map(|_| {
                        let _ = std::fs::remove_file(src);
                    }),
                }
            } else {
                std::fs::copy(src, &dest).map(|_| ())
            };
            match transfer_res {
                Ok(()) => {
                    consumed.insert(src.clone());
                    index.upsert(item.entry.clone());
                    found_titles.push(item.title.clone());
                    found_files.push(item.entry.file.clone());
                }
                Err(e) if is_transient_lock(&e) => {
                    // Browser or antivirus still finalizing the file; pick it up next tick.
                    tracing::debug!(
                        "skipping temporarily locked download {}: {e}",
                        src.display()
                    );
                    remaining.push(item.clone());
                }
                Err(e) => {
                    return Err(Error::Io {
                        path: src.clone(),
                        source: e,
                    });
                }
            }
        } else {
            remaining.push(item.clone());
        }
    }
    index.save(instance)?;

    // Keep pending_manual.json synchronized by pruning any found items.
    let pending_path = instance.dir.join(PENDING_MANUAL_FILE);
    if pending_path.is_file()
        && let Ok(Some(mut stored)) = fsutil::read_json::<Vec<ManualDownload>>(&pending_path)
    {
        let found_set: HashSet<&str> = found_files.iter().map(String::as_str).collect();
        let before = stored.len();
        stored.retain(|x| {
            !found_set.contains(x.entry.file.as_str()) && !pending_file_exists(instance, x)
        });
        if stored.len() != before {
            let _ = write_pending_locked(instance, &stored);
        }
    }

    Ok(ManualCollectReport {
        found_titles,
        found_files,
        remaining,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::InstanceManager;

    #[test]
    fn reads_pasted_links() {
        let l = parse_links(
            "https://modrinth.com/mod/create?x=1, www.curseforge.com/minecraft/mc-mods/jei/files \n\
             <https://modrinth.com/mod/create> https://evil.com/mod/x just words",
        );
        let names: Vec<_> = l.iter().map(|l| (l.source, l.name.as_str())).collect();
        assert_eq!(
            names,
            [(Source::Modrinth, "create"), (Source::CurseForge, "jei")]
        );
    }

    #[test]
    fn removed_mods_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let inst = crate::instance::InstanceManager::new(dir.path())
            .create("P", "1.21.1")
            .unwrap();
        let mods = inst.game_dir().join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("a.jar.disabled"), b"a").unwrap();
        let token = remove_undoable(&inst, "mods/a.jar").unwrap();
        assert!(list(&inst).unwrap().is_empty());
        let (path, _) = restore_removed(&inst, &token).unwrap();
        assert_eq!(path, "mods/a.jar.disabled");
        assert_eq!(std::fs::read(mods.join("a.jar.disabled")).unwrap(), b"a");
        assert!(restore_removed(&inst, &token).is_err());
        assert!(restore_removed(&inst, "../x").is_err());
    }

    #[test]
    fn recognises_a_mod_from_the_other_site() {
        assert_eq!(
            title_key("Boat Break Fix [Neo/Forge/Fabric]"),
            title_key("BoatBreakFix")
        );
        assert_eq!(title_key("(JEI)"), "jei");
        let from_cf = |modrinth: Option<&str>| InstalledProject {
            file: "mods/create.jar".into(),
            kind: ContentKind::Mod,
            modrinth: modrinth.map(str::to_owned),
            curseforge: Some("328085".into()),
            title: title_key("Create"),
            version_id: None,
            sha1: None,
        };
        assert!(same_title(&from_cf(None), Source::Modrinth, "Create"));
        assert!(!same_title(&from_cf(None), Source::Modrinth, "Create Deco"));
        // Ids decide whenever they're known.
        assert!(!same_title(
            &from_cf(Some("LNytGWDc")),
            Source::Modrinth,
            "Create"
        ));
        assert!(!same_title(&from_cf(None), Source::CurseForge, "Create"));
    }

    #[test]
    fn list_toggle_remove_and_manual_pickup() {
        let dir = tempfile::tempdir().unwrap();
        let inst = InstanceManager::new(dir.path().join("instances"))
            .create("Pack", "1.21.1")
            .unwrap();
        let mods = inst.game_dir().join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("sodium.jar"), b"abc").unwrap();
        std::fs::write(mods.join("readme.txt"), b"x").unwrap();

        let items = list(&inst).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].enabled);

        set_enabled(&inst, "mods/sodium.jar", false).unwrap();
        assert!(mods.join("sodium.jar.disabled").exists());
        assert!(!list(&inst).unwrap()[0].enabled);
        set_enabled(&inst, "mods/sodium.jar", true).unwrap();
        assert!(set_enabled(&inst, "../evil.jar", true).is_err());
        assert!(remove(&inst, "mods/../../x").is_err());
        assert!(remove(&inst, "mods/").is_err());
        assert!(remove(&inst, "mods/.").is_err());
        assert!(mods.is_dir(), "refusing empty/dot target keeps mods folder");

        // Manual pickup: a renamed duplicate is still found by hash, and .crdownload is ignored.
        let downloads = dir.path().join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("jei.jar.crdownload"), b"abc").unwrap();
        let entry = ContentEntry {
            file: "mods/jei.jar".into(),
            kind: ContentKind::Mod,
            source: Some(Source::CurseForge),
            project_id: Some("238222".into()),
            version_id: Some("1".into()),
            title: "JEI".into(),
            version_number: None,
            sha1: Some("a9993e364706816aba3e25717850c26c9cd0d89d".into()),
            url: None,
            icon_url: None,
        };
        let manual = ManualDownload {
            title: "JEI".into(),
            file_name: "jei.jar".into(),
            page_url: String::new(),
            sha1: entry.sha1.clone(),
            size: Some(3),
            entry,
        };
        merge_pending_manual(&inst, std::slice::from_ref(&manual)).unwrap();
        assert_eq!(pending_manual_count(&inst), 1);
        assert!(
            collect_manual(&inst, std::slice::from_ref(&manual), &downloads)
                .unwrap()
                .is_empty()
        );

        std::fs::write(downloads.join("jei (1).jar"), b"abc").unwrap();
        assert_eq!(
            collect_manual(&inst, &[manual], &downloads).unwrap(),
            ["JEI"]
        );
        assert_eq!(pending_manual_count(&inst), 0);
        assert!(mods.join("jei.jar").exists());
        let listed = list(&inst).unwrap();
        assert_eq!(
            listed
                .iter()
                .find(|i| i.entry.file == "mods/jei.jar")
                .unwrap()
                .entry
                .source,
            Some(Source::CurseForge)
        );

        remove(&inst, "mods/sodium.jar").unwrap();
        assert!(!mods.join("sodium.jar").exists());
    }

    #[test]
    fn filename_and_version_token_matching() {
        assert_eq!(normalize_file_name("My+Mod%201.0.jar"), "my mod 1.0.jar");
        let toks = extract_version_tokens(
            "insight-chests-neoforge-1.21.1-1.0.5.jar",
            "InSight Chests 1.0.5",
            "1.21.1",
        );
        assert_eq!(toks, ["1.0.5"]);
        assert!(contains_version_token(
            "insightchests-1.21.1-1.0.5",
            "1.0.5"
        ));
        assert!(!contains_version_token(
            "insightchests-1.21.1-1.0.50",
            "1.0.5"
        ));
    }
}
