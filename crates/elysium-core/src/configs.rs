//! Reading and editing mod configuration files inside an instance (`config/`,
//! `defaultconfigs/`, `kubejs/`, `serverconfig/`).

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::error::{Error, IoContext, Result};
use crate::fsutil;
use crate::instance::Instance;
use crate::java::safe_join;

/// Top-level folders exposed in the Config Editor and writable by Co-op editors.
pub const CONFIG_ROOTS: &[&str] = &["config", "defaultconfigs", "kubejs", "serverconfig"];

/// Largest config file the built-in editor will open or write (2 MiB).
pub const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;

/// Extensions refused for config writes (prevents dropping executables or smuggling jars).
const BLOCKED_EXTENSIONS: &[&str] = &[
    "exe", "dll", "bat", "cmd", "ps1", "vbs", "msi", "scr", "com", "sh", "so", "dylib", "jar",
    "class", "app", "dmg", "pkg", "deb", "rpm",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileInfo {
    /// `/`-separated path relative to the game directory, e.g. `config/sodium-options.json`.
    pub path: String,
    pub size: u64,
    /// Last-modified time as Unix seconds.
    pub modified: u64,
    pub editable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigContent {
    pub path: String,
    pub content: String,
    pub sha1: String,
    pub size: u64,
}

/// Validates and normalizes a config path relative to the game folder.
pub fn validate_path(rel: &str) -> Result<String> {
    let rel = rel.trim();
    if rel.is_empty() || rel.starts_with('/') || rel.contains(['\\', ':', '\0']) {
        return Err(Error::Invalid(format!("invalid config path: {rel}")));
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || p.chars().any(char::is_control))
    {
        return Err(Error::Invalid(format!("invalid config path: {rel}")));
    }
    if !CONFIG_ROOTS
        .iter()
        .any(|root| root.eq_ignore_ascii_case(parts[0]))
    {
        return Err(Error::Invalid(
            "config files must live inside config/, defaultconfigs/, kubejs/ or serverconfig/"
                .into(),
        ));
    }
    let file_name = parts[parts.len() - 1];
    if file_name.to_ascii_lowercase().ends_with(".part") {
        return Err(Error::Invalid("cannot edit temporary .part files".into()));
    }
    if let Some(ext) = Path::new(file_name).extension().and_then(|e| e.to_str())
        && BLOCKED_EXTENSIONS
            .iter()
            .any(|b| b.eq_ignore_ascii_case(ext))
    {
        return Err(Error::Invalid(format!(
            "refusing to write .{ext} file inside config folders"
        )));
    }
    Ok(rel.to_owned())
}

/// Returns true if `rel` is a valid config path under one of [`CONFIG_ROOTS`].
pub fn is_config_path(rel: &str) -> bool {
    validate_path(rel).is_ok()
}

/// Returns true if the validated config file currently exists on disk.
pub fn exists(instance: &Instance, rel: &str) -> bool {
    validate_path(rel)
        .ok()
        .and_then(|r| resolve_safe(&instance.game_dir(), &r).ok())
        .is_some_and(|p| p.is_file())
}

/// Checks that no existing ancestor or target component inside `game_dir` is a symlink.
pub(crate) fn resolve_safe(game_dir: &Path, rel: &str) -> Result<PathBuf> {
    let dest = safe_join(game_dir, rel)?;
    let canon_root = std::fs::canonicalize(game_dir).unwrap_or_else(|_| game_dir.to_owned());
    let mut cur = game_dir.to_owned();
    for seg in rel.split('/') {
        cur.push(seg);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(Error::Invalid(
                    "refusing to follow symlink inside config folder".into(),
                ));
            }
            if let Ok(canon) = std::fs::canonicalize(&cur)
                && !canon.starts_with(&canon_root)
            {
                return Err(Error::Invalid(
                    "config path escapes the instance folder".into(),
                ));
            }
        }
    }
    Ok(dest)
}

fn looks_like_text(path: &Path, size: u64) -> bool {
    if size > MAX_CONFIG_BYTES {
        return false;
    }
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut sample = [0u8; 4096];
    let Ok(n) = f.read(&mut sample) else {
        return false;
    };
    !sample[..n].contains(&0)
}

/// Lists all files under [`CONFIG_ROOTS`] in `instance`, sorted by path.
pub fn list(instance: &Instance) -> Result<Vec<ConfigFileInfo>> {
    let game_dir = instance.game_dir();
    let mut out = Vec::new();
    for root in CONFIG_ROOTS {
        let dir = game_dir.join(root);
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let mut stack = vec![dir];
        while let Some(cur) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&cur) else {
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
                if ft.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !ft.is_file() {
                    continue;
                }
                let rel = path
                    .strip_prefix(&game_dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if validate_path(&rel).is_err() {
                    continue;
                }
                let Ok(m) = entry.metadata() else { continue };
                let modified = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                out.push(ConfigFileInfo {
                    editable: looks_like_text(&path, m.len()),
                    path: rel,
                    size: m.len(),
                    modified,
                });
            }
        }
    }
    out.sort_by_key(|a| a.path.to_lowercase());
    Ok(out)
}

/// Reads a text config file from `instance`.
pub fn read(instance: &Instance, rel: &str) -> Result<ConfigContent> {
    let rel = validate_path(rel)?;
    let path = resolve_safe(&instance.game_dir(), &rel)?;
    let meta = std::fs::metadata(&path).at(&path)?;
    if !meta.is_file() {
        return Err(Error::Invalid(format!("not a file: {rel}")));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(Error::Invalid(
            "this file is larger than 2 MB and can't be opened in the editor".into(),
        ));
    }
    let bytes = std::fs::read(&path).at(&path)?;
    if bytes.contains(&0) {
        return Err(Error::Invalid(
            "this is a binary file and can't be edited as text".into(),
        ));
    }
    let content = String::from_utf8(bytes).map_err(|_| {
        Error::Invalid("this file isn't UTF-8 text and can't be edited here".into())
    })?;
    let sha1 = fsutil::sha1_bytes(content.as_bytes());
    let size = content.len() as u64;
    Ok(ConfigContent {
        path: rel,
        content,
        sha1,
        size,
    })
}

/// Creates or overwrites a text config file atomically inside `instance`.
pub fn write(instance: &Instance, rel: &str, content: &str) -> Result<ConfigContent> {
    let rel = validate_path(rel)?;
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
    let path = resolve_safe(&instance.game_dir(), &rel)?;
    fsutil::write_atomic(&path, bytes)?;
    Ok(ConfigContent {
        path: rel,
        content: content.to_owned(),
        sha1: fsutil::sha1_bytes(bytes),
        size: bytes.len() as u64,
    })
}

/// Deletes a config file inside `instance`.
pub fn delete(instance: &Instance, rel: &str) -> Result<()> {
    let rel = validate_path(rel)?;
    let path = resolve_safe(&instance.game_dir(), &rel)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).at(&path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::InstanceManager;

    #[test]
    fn validates_config_paths() {
        assert!(validate_path("config/sodium-options.json").is_ok());
        assert!(validate_path("config/create/client.toml").is_ok());
        assert!(validate_path("defaultconfigs/forge-server.toml").is_ok());
        assert!(validate_path("kubejs/server_scripts/recipes.js").is_ok());
        assert!(validate_path("serverconfig/mod.toml").is_ok());

        assert!(validate_path("options.txt").is_err());
        assert!(validate_path("mods/sodium.jar").is_err());
        assert!(validate_path("config/").is_err());
        assert!(validate_path("config/../options.txt").is_err());
        assert!(validate_path("config\\foo.toml").is_err());
        assert!(validate_path("config/evil.exe").is_err());
        assert!(validate_path("config/smuggled.jar").is_err());
        assert!(validate_path("config/script.ps1").is_err());
        assert!(validate_path("config/file.part").is_err());
    }

    #[test]
    fn crud_configs_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let inst = InstanceManager::new(dir.path())
            .create("DevPack", "1.21.1")
            .unwrap();

        let written = write(&inst, "config/nested/mod.toml", "enabled = true\n").unwrap();
        assert_eq!(written.path, "config/nested/mod.toml");
        assert_eq!(written.size, 15);

        let files = list(&inst).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "config/nested/mod.toml");
        assert!(files[0].editable);

        let loaded = read(&inst, "config/nested/mod.toml").unwrap();
        assert_eq!(loaded, written);

        // Binary file is listed as non-editable and refused on read.
        std::fs::write(inst.game_dir().join("config/data.bin"), b"\x00\x01\x02").unwrap();
        let files = list(&inst).unwrap();
        let bin = files.iter().find(|f| f.path == "config/data.bin").unwrap();
        assert!(!bin.editable);
        assert!(read(&inst, "config/data.bin").is_err());

        delete(&inst, "config/nested/mod.toml").unwrap();
        assert!(!inst.game_dir().join("config/nested/mod.toml").exists());
    }
}
