//! Keeps what a failed pack install already downloaded, so trying again only fetches the
//! rest. Files are stored by SHA-1 and checked again before they're used.

use std::path::{Path, PathBuf};

use crate::error::{Error, IoContext, Result};
use crate::fsutil;
use crate::http::DownloadTask;
use crate::instance::{Instance, InstanceManager};

fn dir(instances: &InstanceManager) -> PathBuf {
    // Next to the instances so files can be moved instead of copied.
    instances.root().join(".unfinished")
}

/// In an instance's folder while its pack is being installed. Such an instance isn't
/// listed: without its mods it would start as an empty game.
pub(crate) const INSTALLING: &str = "installing";

/// Marks a new instance as unfinished, until [`finish`] or [`discard`].
pub fn begin(instance: &Instance) -> Result<()> {
    let path = instance.dir.join(INSTALLING);
    std::fs::write(&path, std::process::id().to_string()).at(&path)
}

/// The pack is complete: shows its instance and drops what earlier tries left behind.
pub fn finish(instances: &InstanceManager, instance: &Instance) -> Result<()> {
    let path = instance.dir.join(INSTALLING);
    std::fs::remove_file(&path).at(&path)?;
    clear(instances);
    Ok(())
}

/// Removes installs that were cut short because Elysium closed, keeping their files for
/// the next try. Only call this before any install starts.
pub fn sweep(instances: &InstanceManager) {
    let Ok(entries) = std::fs::read_dir(instances.root()) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(owner) = std::fs::read_to_string(e.path().join(INSTALLING)) else {
            continue;
        };
        // A second Elysium may be open and still installing it.
        if let Ok(pid) = owner.trim().parse()
            && pid != std::process::id()
            && crate::system::elysium_is_running(pid)
        {
            continue;
        }
        if let Ok(instance) = instances.get(&e.file_name().to_string_lossy()) {
            tracing::warn!("removing the unfinished install {}", instance.id);
            keep(&instance.game_dir(), &dir(instances));
            if let Err(e) = instances.delete(&instance.id) {
                tracing::warn!("couldn't remove it: {}", e.detail());
            }
        }
    }
}

/// Removes the instance of an install that failed. Its files are kept for the next try
/// unless the player cancelled.
pub fn discard(instances: &InstanceManager, instance: &Instance, why: &Error) {
    if !matches!(why, Error::Cancelled) {
        keep(&instance.game_dir(), &dir(instances));
    }
    if let Err(e) = instances.delete(&instance.id) {
        tracing::warn!("couldn't remove the failed install yet: {}", e.detail());
        // Deleting may have got as far as the marker. The next start tries again.
        if instance.dir.is_dir() {
            let _ = begin(instance);
        }
    }
}

fn keep(from: &Path, store: &Path) {
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    if std::fs::create_dir_all(store).is_err() {
        return;
    }
    for e in entries.flatten() {
        let path = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => keep(&path, store),
            Ok(t) if t.is_file() && !e.file_name().to_string_lossy().contains(".part.") => {
                if let Ok(sha1) = fsutil::sha1_file(&path) {
                    let _ = std::fs::rename(&path, store.join(sha1.to_ascii_lowercase()));
                }
            }
            _ => {}
        }
    }
}

/// Moves files kept from an earlier try to where `tasks` want them.
pub fn reuse(instances: &InstanceManager, tasks: &[DownloadTask]) {
    let store = dir(instances);
    if !store.is_dir() {
        return;
    }
    for t in tasks {
        let Some(sha1) = t.sha1.as_ref().filter(|h| {
            h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) && !t.path.exists()
        }) else {
            continue;
        };
        let kept = store.join(sha1.to_ascii_lowercase());
        if kept.is_file()
            && let Some(parent) = t.path.parent()
            && std::fs::create_dir_all(parent).is_ok()
        {
            let _ = std::fs::rename(&kept, &t.path);
        }
    }
}

fn clear(instances: &InstanceManager) {
    let _ = std::fs::remove_dir_all(dir(instances));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::ModLoader;

    #[test]
    fn unfinished_installs_are_hidden_then_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let instances = InstanceManager::new(tmp.path().join("instances"));
        let done = instances.create("Done", "1.21.1").unwrap();
        begin(&done).unwrap();
        assert!(instances.list().unwrap().is_empty());
        finish(&instances, &done).unwrap();
        let cut = instances.create("Cut", "1.21.1").unwrap();
        begin(&cut).unwrap();
        std::fs::create_dir_all(cut.game_dir().join("mods")).unwrap();
        std::fs::write(cut.game_dir().join("mods/a.jar"), "abc").unwrap();
        assert_eq!(instances.list().unwrap().len(), 1);

        // Elysium was closed here.
        sweep(&instances);
        assert!(!cut.dir.exists());
        assert_eq!(instances.list().unwrap()[0].id, done.id);
        assert_eq!(std::fs::read_dir(dir(&instances)).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_second_try_keeps_finished_files() {
        let tmp = tempfile::tempdir().unwrap();
        let instances = InstanceManager::new(tmp.path().join("instances"));
        let make = || {
            instances
                .create_with("Pack", "1.21.1", ModLoader::Vanilla, None)
                .unwrap()
        };
        let task = |i: &Instance| {
            DownloadTask::new("http://127.0.0.1:9/a", i.game_dir().join("mods/a.jar"))
                .sha1(Some("A9993E364706816ABA3E25717850C26C9CD0D89D"))
        };
        let fill = |i: &Instance| {
            std::fs::create_dir_all(i.game_dir().join("mods")).unwrap();
            std::fs::write(i.game_dir().join("mods/a.jar"), "abc").unwrap();
            std::fs::write(i.game_dir().join("mods/b.jar.part.7"), "half").unwrap();
        };
        let dropped = Error::Http(
            reqwest::Client::new()
                .get("http://127.0.0.1:9/")
                .send()
                .await
                .unwrap_err(),
        );
        assert!(dropped.is_connection());

        let first = make();
        fill(&first);
        discard(&instances, &first, &dropped);
        assert!(!first.dir.exists());
        assert!(instances.list().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir(&instances)).unwrap().count(), 1);

        let second = make();
        let t = task(&second);
        reuse(&instances, std::slice::from_ref(&t));
        assert_eq!(std::fs::read(&t.path).unwrap(), b"abc");
        clear(&instances);
        assert!(!dir(&instances).exists());

        // Cancelling means the files aren't wanted.
        discard(&instances, &second, &Error::Cancelled);
        assert!(!dir(&instances).exists());
    }
}
