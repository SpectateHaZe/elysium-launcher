//! Facts about this computer.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// A running Minecraft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameProcess {
    pid: Pid,
    /// Unix time it started.
    pub started: u64,
    game_dir: PathBuf,
}

impl GameProcess {
    pub fn plays_in(&self, dir: &Path) -> bool {
        same_file::is_same_file(&self.game_dir, dir).unwrap_or(false)
    }
}

/// Finds running games by their `--gameDir`, whichever launcher started them.
pub struct GameWatcher {
    sys: System,
}

impl GameWatcher {
    pub fn new() -> Option<Self> {
        System::new().ok().map(|sys| Self { sys })
    }

    pub fn running(&mut self) -> Vec<GameProcess> {
        // Names only for everything; command lines only for Java, and only once each.
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().without_tasks(),
        );
        let java: Vec<Pid> = self
            .sys
            .processes()
            .iter()
            .filter(|(_, p)| {
                let name = p.name().to_string_lossy().to_ascii_lowercase();
                matches!(name.trim_end_matches(".exe"), "java" | "javaw")
            })
            .map(|(pid, _)| *pid)
            .collect();
        if java.is_empty() {
            return Vec::new();
        }
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&java),
            false,
            ProcessRefreshKind::nothing()
                .with_cmd(UpdateKind::OnlyIfNotSet)
                .without_tasks(),
        );
        java.into_iter()
            .filter_map(|pid| {
                let p = self.sys.process(pid)?;
                Some(GameProcess {
                    pid,
                    started: p.start_time(),
                    game_dir: game_dir(p.cmd())?,
                })
            })
            .collect()
    }
}

fn game_dir(cmd: &[OsString]) -> Option<PathBuf> {
    let at = cmd.iter().position(|a| a == "--gameDir")?;
    cmd.get(at + 1).map(PathBuf::from)
}

/// Whether process `pid` exists and is an Elysium Launcher.
pub fn elysium_is_running(pid: u32) -> bool {
    let pid = Pid::from_u32(pid);
    System::new().is_ok_and(|mut sys| {
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().without_tasks(),
        );
        sys.process(pid).is_some_and(|p| {
            p.name()
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("elysium")
        })
    })
}

/// Resident memory for a single process, in MiB. No command line or task scan.
pub fn process_memory_mb(pid: u32) -> Option<u64> {
    let mut sys = System::new().ok()?;
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().without_tasks().with_memory(),
    );
    Some(sys.process(pid)?.memory() / (1024 * 1024))
}

/// Total physical memory in MB, or 0 if it can't be read.
pub fn total_memory_mb() -> u64 {
    match sysinfo::System::new() {
        Ok(mut sys) => {
            sys.refresh_memory();
            sys.total_memory() / (1024 * 1024)
        }
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_the_game_folder() {
        let cmd = |a: &[&str]| a.iter().map(Into::into).collect::<Vec<_>>();
        assert_eq!(
            super::game_dir(&cmd(&["javaw", "Main", "--gameDir", "C:/a b/.minecraft"])),
            Some("C:/a b/.minecraft".into())
        );
        assert_eq!(super::game_dir(&cmd(&["java", "-jar", "x.jar"])), None);
        assert_eq!(super::game_dir(&cmd(&["java", "--gameDir"])), None);
    }

    #[test]
    fn reads_memory() {
        assert!(super::total_memory_mb() > 0);
        assert!(super::process_memory_mb(std::process::id()).unwrap() > 0);
    }
}
