//! Elysium's own log file, so a failed install on someone else's PC can be explained.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysium_core::Paths;
use elysium_core::http::Http;

/// Past this size the log starts over at the next launch, keeping one older file.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

pub fn file(paths: &Paths) -> PathBuf {
    paths.root().join("logs").join("elysium.log")
}

/// Writes each event to the console and, with private parts removed, to the log file.
#[derive(Clone)]
struct Tee {
    file: Option<Arc<Mutex<std::fs::File>>>,
    home: Option<String>,
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // A window app has no console to write to, which isn't an error.
        let _ = std::io::stdout().write_all(buf);
        if let Some(f) = &self.file {
            let text = redact(&String::from_utf8_lossy(buf), self.home.as_deref());
            let _ = f
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write_all(text.as_bytes());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The log gets sent to other people: hide the Windows user name and pack share tokens.
fn redact(text: &str, home: Option<&str>) -> String {
    let mut text = text.to_owned();
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        text = text.replace(home, "~");
        // Debug output and JSON double the backslashes.
        text = text.replace(&home.replace('\\', "\\\\"), "~");
        text = text.replace(&home.replace('\\', "/"), "~");
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find("://") {
        let (before, url) = rest.split_at(at + 3);
        out.push_str(before);
        let end = url
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>'))
            .unwrap_or(url.len());
        let (url, after) = url.split_at(end);
        match url.split_once("/v1/") {
            // http://<owner's address>/v1/<token>/file?p=<file>
            Some((_, path)) => {
                out.push_str("<pack owner>");
                if let Some((_, path)) = path.split_once('/') {
                    out.push('/');
                    out.push_str(path);
                }
            }
            // Download links can carry signatures in their query.
            None => out.push_str(url.split('?').next().unwrap_or(url)),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        std::fs::rename(path, path.with_extension("old.log"))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

pub fn init() {
    let opened = Paths::from_env().ok().map(|p| open(&file(&p)));
    let tee = Tee {
        file: match &opened {
            Some(Ok(f)) => f.try_clone().ok().map(|f| Arc::new(Mutex::new(f))),
            _ => None,
        },
        home: dirs::home_dir().map(|h| h.to_string_lossy().into_owned()),
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,elysium_core=info,elysium_launcher=info".into()),
        )
        .with_ansi(false)
        .with_writer(move || tee.clone())
        .init();
    if let Some(Err(e)) = opened {
        tracing::warn!("couldn't open the log file: {e}");
    }
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("Elysium hit a bug: {info}");
        default(info);
    }));
    tracing::info!(
        "Elysium Launcher {} started on {} {}, {} MB of memory",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        elysium_core::system::total_memory_mb(),
    );
}

/// Records why `what` failed, then which download servers this PC can reach.
pub fn failure(what: &str, stage: &str, e: &elysium_core::Error) {
    tracing::error!("{what} failed during \"{stage}\": {}", e.detail());
    tauri::async_runtime::spawn(check_servers());
}

/// The proxy set in Windows, which VPNs and unblocking tools change and may leave behind.
#[cfg(windows)]
fn system_proxy() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let found: Vec<String> = text
        .lines()
        .filter(|l| {
            ["ProxyEnable", "ProxyServer", "AutoConfigURL"]
                .iter()
                .any(|k| l.trim_start().starts_with(k))
        })
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    (!found.is_empty()).then(|| found.join(", "))
}

async fn check_servers() {
    #[cfg(windows)]
    tracing::info!(
        "Windows proxy: {}",
        system_proxy().unwrap_or_else(|| "none".into())
    );
    const SERVERS: [&str; 6] = [
        "https://maven.neoforged.net/releases/",
        "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json",
        "https://libraries.minecraft.net/",
        "https://resources.download.minecraft.net/",
        "https://edge.forgecdn.net/",
        "https://api.modrinth.com/",
    ];
    let Ok(http) = Http::new() else { return };
    let tasks = SERVERS.map(|url| {
        let req = http
            .client()
            .head(url)
            .timeout(Duration::from_secs(10))
            .send();
        tauri::async_runtime::spawn(async move {
            let start = Instant::now();
            match req.await {
                // Any answer, even "not found", means the server can be reached.
                Ok(r) => format!(
                    "{url} answered {} in {} ms",
                    r.status().as_u16(),
                    start.elapsed().as_millis()
                ),
                Err(e) => format!(
                    "{url} NOT reachable: {}",
                    elysium_core::Error::Http(e).detail()
                ),
            }
        })
    });
    for task in tasks {
        if let Ok(line) = task.await {
            tracing::info!("connection check: {line}");
        }
    }
}

/// Opens the log's folder with the file selected, ready to drag into a chat.
pub fn reveal(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer wants the quotes around the path only, not around the whole argument.
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(windows))]
    {
        open::that_detached(path.parent().unwrap_or(path))
    }
}

#[cfg(test)]
mod tests {
    use super::{Tee, open, redact};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[test]
    fn writes_the_file() {
        let dir = std::env::temp_dir().join(format!("elysium-log-{}", std::process::id()));
        let path = dir.join("logs").join("elysium.log");
        for line in ["first\n", "second /home/me/x\n"] {
            let mut tee = Tee {
                file: Some(Arc::new(Mutex::new(open(&path).unwrap()))),
                home: Some("/home/me".into()),
            };
            tee.write_all(line.as_bytes()).unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(text, "first\nsecond ~/x\n");
    }

    #[test]
    fn hides_private_parts() {
        let home = Some(r"C:\Users\Someone");
        assert_eq!(
            redact(r"I/O error at C:\Users\Someone\AppData\a.jar", home),
            r"I/O error at ~\AppData\a.jar"
        );
        assert_eq!(
            redact(
                "error (http://1.2.3.4:25590/v1/secret/file?p=mods%2Fa.jar): reset",
                home
            ),
            "error (http://<pack owner>/file?p=mods%2Fa.jar): reset"
        );
        assert_eq!(
            redact("get https://cdn.example/a.jar?sig=abc failed", None),
            "get https://cdn.example/a.jar failed"
        );
    }
}
