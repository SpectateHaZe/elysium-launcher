//! Which mods need which: read from the jars themselves, so it covers every mod however it
//! was added. Finds missing and duplicate mods before the game trips over them.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::instance::{Instance, ModLoader};

const DISABLED: &str = ".disabled";
/// Bundled jars bigger than this aren't opened.
const NESTED_MAX: u64 = 64 * 1024 * 1024;
/// Ids the game and the loaders provide themselves.
const BUILT_IN: &[&str] = &[
    "minecraft",
    "java",
    "neoforge",
    "forge",
    "fml",
    "fabricloader",
    "fabric_loader",
    "quilt_loader",
    "mixinextras",
];

static RE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*(modId|type|mandatory|side)\s*=\s*["']?([^"'#\s]+)"#).expect("valid regex")
});

/// What one mod file relates to in the instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModLinks {
    pub file: String,
    /// Installed files this one can't run without.
    pub needs: Vec<String>,
    /// Enabled files that can't run without this one.
    pub needed_by: Vec<String>,
    pub missing: Vec<MissingMod>,
    /// Other enabled files containing the same mod.
    pub duplicates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingMod {
    pub id: String,
    /// It's in the instance, but turned off.
    pub disabled_file: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Parsed {
    /// Mods the file itself is.
    ids: Vec<String>,
    /// Those, plus mods bundled inside it.
    provides: HashSet<String>,
    requires: Vec<String>,
    /// A Fabric mod: on Forge it runs through Connector, which has its own rules.
    fabric: bool,
    client_only: bool,
    server_requires: Vec<String>,
}

/// Loaders treat `fabric-api` and `fabric_api` alike once translated.
fn norm(id: &str) -> String {
    id.trim().to_ascii_lowercase().replace('-', "_")
}

fn text<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Option<String> {
    let mut out = Vec::new();
    zip.by_name(name)
        .ok()?
        .take(1024 * 1024)
        .read_to_end(&mut out)
        .ok()?;
    Some(
        String::from_utf8_lossy(&out)
            .trim_start_matches('\u{feff}')
            .to_owned(),
    )
}

fn parse_toml(src: &str, out: &mut Parsed) {
    #[derive(Default)]
    struct Dep {
        id: Option<String>,
        optional: bool,
        side: String,
    }
    fn flush(dep: &mut Dep, out: &mut Parsed) {
        let dep = std::mem::take(dep);
        if let Some(id) = dep.id.filter(|_| !dep.optional) {
            if !dep.side.eq_ignore_ascii_case("CLIENT") {
                out.server_requires.push(id.clone());
            }
            if !dep.side.eq_ignore_ascii_case("SERVER") {
                out.requires.push(id);
            }
        }
    }
    let mut section = String::new();
    let mut dep = Dep::default();
    for line in src.lines() {
        let t = line.trim();
        if t.starts_with("[[") || (t.starts_with('[') && t.contains(']')) {
            flush(&mut dep, out);
            section = t.to_owned();
            continue;
        }
        if section.is_empty()
            && t.split_once('=').is_some_and(|(k, v)| {
                k.trim() == "clientSideOnly" && v.split('#').next().unwrap_or("").trim() == "true"
            })
        {
            out.client_only = true;
        }
        let Some(c) = RE_KEY.captures(line) else {
            continue;
        };
        let (key, value) = (&c[1], c[2].to_owned());
        if section.starts_with("[[mods]]") {
            if key == "modId" {
                out.ids.push(norm(&value));
            }
        } else if section.starts_with("[[dependencies") {
            match key {
                "modId" => dep.id = Some(norm(&value)),
                "type" if !value.eq_ignore_ascii_case("required") => dep.optional = true,
                "mandatory" if value == "false" => dep.optional = true,
                "side" => dep.side = value,
                _ => {}
            }
        }
    }
    flush(&mut dep, out);
}

fn parse_fabric(v: &Value, out: &mut Parsed) {
    out.fabric = true;
    out.client_only = v["environment"] == "client" || v["side"] == "client";
    out.ids.extend(v["id"].as_str().map(norm));
    if let Some(list) = v["provides"].as_array() {
        out.provides
            .extend(list.iter().filter_map(Value::as_str).map(norm));
    }
    if let Some(deps) = v["depends"].as_object() {
        out.requires.extend(deps.keys().map(|k| norm(k)));
    }
}

fn parse_quilt(v: &Value, out: &mut Parsed) {
    out.fabric = true;
    out.client_only = v["minecraft"]["environment"] == "client";
    let q = &v["quilt_loader"];
    let id = |v: &Value| v.as_str().or_else(|| v["id"].as_str()).map(norm);
    out.ids.extend(q["id"].as_str().map(norm));
    if let Some(list) = q["provides"].as_array() {
        out.provides.extend(list.iter().filter_map(id));
    }
    if let Some(list) = q["depends"].as_array() {
        out.requires.extend(
            list.iter()
                .filter(|d| d["optional"].as_bool() != Some(true))
                .filter_map(id),
        );
    }
}

fn parse<R: Read + Seek>(reader: R, loader: ModLoader, depth: u8) -> Parsed {
    let mut out = Parsed::default();
    let Ok(mut zip) = zip::ZipArchive::new(reader) else {
        return out;
    };
    let json = |t: String| serde_json::from_str::<Value>(&t).ok();
    // Jars for several loaders carry one description per loader; use the right one.
    let toml = match loader {
        ModLoader::NeoForge => text(&mut zip, "META-INF/neoforge.mods.toml")
            .or_else(|| text(&mut zip, "META-INF/mods.toml")),
        ModLoader::Forge => text(&mut zip, "META-INF/mods.toml"),
        _ => None,
    };
    if let Some(t) = toml {
        parse_toml(&t, &mut out);
    } else if loader == ModLoader::Quilt
        && let Some(v) = text(&mut zip, "quilt.mod.json").and_then(json)
    {
        parse_quilt(&v, &mut out);
    } else if let Some(v) = text(&mut zip, "fabric.mod.json").and_then(json) {
        parse_fabric(&v, &mut out);
    }
    if out.fabric {
        out.server_requires.clone_from(&out.requires);
    }
    out.ids.retain(|i| !i.is_empty() && !i.contains("${"));
    out.provides.extend(out.ids.iter().cloned());
    if depth < 3 {
        let nested: Vec<String> = zip
            .file_names()
            .filter_map(std::result::Result::ok)
            .filter(|n| {
                n.ends_with(".jar")
                    && (n.starts_with("META-INF/jarjar/") || n.starts_with("META-INF/jars/"))
            })
            .map(|n| n.to_string())
            .collect();
        for name in nested {
            let mut bytes = Vec::new();
            let read = zip.by_name(&name).ok().filter(|f| f.size() <= NESTED_MAX);
            if read.is_some_and(|mut f| f.read_to_end(&mut bytes).is_ok()) {
                out.provides
                    .extend(parse(Cursor::new(bytes), loader, depth + 1).provides);
            }
        }
    }
    out
}

type Key = (u64, SystemTime, ModLoader);

fn parsed(path: &Path, loader: ModLoader) -> Parsed {
    static CACHE: Mutex<Option<HashMap<PathBuf, (Key, Parsed)>>> = Mutex::new(None);
    let Ok(meta) = std::fs::metadata(path) else {
        return Parsed::default();
    };
    let key = (
        meta.len(),
        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        loader,
    );
    if let Some((k, p)) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default()
        .get(path)
        && *k == key
    {
        return p.clone();
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Parsed::default();
    };
    let p = parse(std::io::BufReader::new(file), loader, 0);
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default()
        .insert(path.to_owned(), (key, p.clone()));
    p
}

/// Server metadata comes from the loader-specific descriptor, never a filename substring.
pub(crate) struct ServerMod {
    pub ids: Vec<String>,
    pub client_only: bool,
    pub requires: Vec<String>,
    pub provides: HashSet<String>,
}

pub(crate) fn server_mod(path: &Path, loader: ModLoader) -> ServerMod {
    let p = parsed(path, loader);
    ServerMod {
        ids: p.ids,
        client_only: p.client_only,
        provides: p.provides,
        requires: p
            .server_requires
            .into_iter()
            .filter(|i| !BUILT_IN.contains(&i.as_str()))
            .collect(),
    }
}

/// Checks every mod in the instance against the others.
pub fn check(instance: &Instance) -> Result<Vec<ModLinks>> {
    let loader = instance.config.loader;
    let dir = instance.game_dir().join("mods");
    let mut mods: Vec<(String, bool, Parsed)> = Vec::new();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let (base, on) = match name.strip_suffix(DISABLED) {
            Some(b) => (b, false),
            None => (name.as_str(), true),
        };
        if base.ends_with(".jar") {
            mods.push((format!("mods/{base}"), on, parsed(&e.path(), loader)));
        }
    }
    mods.sort_by(|a, b| a.0.cmp(&b.0));
    let forge = matches!(loader, ModLoader::Forge | ModLoader::NeoForge);

    let mut out: Vec<ModLinks> = mods
        .iter()
        .map(|(file, _, _)| ModLinks {
            file: file.clone(),
            ..ModLinks::default()
        })
        .collect();
    for (i, (file, on, p)) in mods.iter().enumerate() {
        if !on {
            continue;
        }
        let mut seen = HashSet::new();
        for id in &p.requires {
            if BUILT_IN.contains(&id.as_str()) || p.provides.contains(id) || !seen.insert(id) {
                continue;
            }
            let has = |want: bool| {
                mods.iter()
                    .enumerate()
                    .filter(move |(j, (_, on, o))| {
                        *j != i && *on == want && o.provides.contains(id)
                    })
                    .map(|(j, _)| j)
            };
            let found: Vec<usize> = has(true).collect();
            if found.is_empty() {
                if !(forge && p.fabric) {
                    let disabled_file = has(false).next().map(|j| mods[j].0.clone());
                    out[i].missing.push(MissingMod {
                        id: id.clone(),
                        disabled_file,
                    });
                }
                continue;
            }
            // Something several mods bundle isn't lost when one of them goes.
            if let [only] = found[..] {
                if !out[i].needs.contains(&mods[only].0) {
                    out[i].needs.push(mods[only].0.clone());
                }
                if !out[only].needed_by.contains(file) {
                    out[only].needed_by.push(file.clone());
                }
            }
        }
        for (j, (_, other_on, o)) in mods.iter().enumerate() {
            if j != i && *other_on && p.ids.iter().any(|id| o.ids.contains(id)) {
                out[i].duplicates.push(mods[j].0.clone());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn jar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (n, b) in files {
            z.start_file(*n, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(b).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    fn neo(id: &str, deps: &str) -> Vec<u8> {
        jar(&[(
            "META-INF/neoforge.mods.toml",
            format!("[[mods]] #mandatory\nmodId=\"{id}\"\n{deps}").as_bytes(),
        )])
    }

    #[test]
    fn finds_links_missing_and_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let inst = crate::instance::InstanceManager::new(dir.path())
            .create_with("P", "1.21.1", ModLoader::NeoForge, Some("21.1.268".into()))
            .unwrap();
        let mods = inst.game_dir().join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let put = |n: &str, b: Vec<u8>| std::fs::write(mods.join(n), b).unwrap();
        let addon = "[[dependencies.addon]]\n modId = \"create\"\n side=\"BOTH\"\n\
            [[dependencies.addon]]\nmodId=\"atmosphere\" #x\ntype = \"required\" #mandatory\n\
            [[dependencies.addon]]\nmodId=\"jei\"\ntype=\"optional\"\n\
            [[dependencies.addon]]\nmodId=\"minecraft\"\n\
            [[dependencies.addon]]\nmodId=\"curios\"\n\
            [[dependencies.addon]]\nmodId=\"nowhere\"\n";
        put("addon.jar", neo("addon", addon));
        put("create-1.jar", neo("create", ""));
        put("curios.jar.disabled", neo("curios", ""));
        let inner = neo("atmosphere", "");
        put(
            "lib.jar",
            jar(&[
                (
                    "META-INF/neoforge.mods.toml",
                    b"[[mods]]\nmodId='lib'\n".as_slice(),
                ),
                ("META-INF/jarjar/atmosphere.jar", &inner),
            ]),
        );

        let get = |f: &str| {
            check(&inst)
                .unwrap()
                .into_iter()
                .find(|m| m.file == f)
                .unwrap()
        };
        let a = get("mods/addon.jar");
        assert_eq!(a.needs, ["mods/create-1.jar", "mods/lib.jar"]);
        assert_eq!(
            a.missing,
            [
                MissingMod {
                    id: "curios".into(),
                    disabled_file: Some("mods/curios.jar".into())
                },
                MissingMod {
                    id: "nowhere".into(),
                    disabled_file: None
                },
            ]
        );
        assert_eq!(get("mods/create-1.jar").needed_by, ["mods/addon.jar"]);

        put("create-2.jar", neo("create", ""));
        assert_eq!(get("mods/create-1.jar").duplicates, ["mods/create-2.jar"]);
    }
}
