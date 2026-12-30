//! Own the Java child outside the dialog. Closing the dialog never stops a server.
mod activity;
use crate::commands::AppState;
use elysium_core::{
    Progress,
    http::Verify,
    instance::Instance,
    server::{self, Plan, Settings},
};
use std::{
    collections::VecDeque,
    process::Stdio,
    sync::{Arc, MutexGuard},
};
use tauri::{AppHandle, Emitter, State};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

const LOG_LIMIT: usize = 1000;
type ForceReply = oneshot::Sender<Result<(), String>>;

#[derive(Default)]
pub struct Host {
    previews: VecDeque<(String, Instance, Plan)>,
    view: Status,
    log: VecDeque<String>,
    activity: activity::Activity,
    pid: Option<u32>,
    force: Option<mpsc::Sender<ForceReply>>,
    stop_requested: bool,
    input: Option<mpsc::Sender<String>>,
    progress: Arc<Progress>,
}

#[derive(Clone, Default, serde::Serialize)]
pub struct Status {
    id: String,
    phase: String,
    stage: String,
    port: u16,
    network: bool,
    lan: Option<String>,
    run: String,
    lines: u64,
    max_players: u16,
    mods: Option<usize>,
    error: Option<String>,
}

#[derive(serde::Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    status: Status,
    can_force: bool,
    log: Vec<String>,
    #[serde(flatten)]
    summary: activity::Summary,
    ram_mb: Option<u64>,
    chat: Vec<activity::Event>,
}

impl Host {
    fn snapshot(&self, run: Option<&str>, after: Option<u64>) -> Snapshot {
        let mut status = self.view.clone();
        status.stage = self.progress.stage();
        let first = status.lines - self.log.len() as u64;
        let skip = after
            .filter(|n| run == Some(status.run.as_str()) && (first..=status.lines).contains(n))
            .map_or(0, |n| (n - first) as usize);
        let cursor = after
            .filter(|n| run == Some(status.run.as_str()) && *n <= status.lines)
            .unwrap_or(0);
        Snapshot {
            summary: self.activity.summary(),
            ram_mb: None,
            chat: self
                .activity
                .chat
                .iter()
                .filter(|e| e.id > cursor)
                .cloned()
                .collect(),
            status,
            can_force: self.force.is_some(),
            log: self.log.iter().skip(skip).cloned().collect(),
        }
    }

    fn request_force(&self, run: &str) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        if run != self.view.run {
            return Err("The server session changed. Reopen the console.".into());
        }
        let (reply, result) = oneshot::channel();
        self.force
            .as_ref()
            .ok_or("No running server process.")?
            .try_send(reply)
            .map_err(|_| "Server is already exiting.")?;
        Ok(result)
    }

    pub fn active(&self) -> Option<&str> {
        self.input.as_ref().map(|_| self.view.id.as_str())
    }
    fn line(&mut self, line: String) {
        if self.log.len() >= LOG_LIMIT {
            self.log.pop_front();
        }
        self.view.lines += 1;
        if self.view.phase == "ready"
            && let Some(message) = server_thread_message(&plain_text(&line))
        {
            self.activity.observe(self.view.lines, message);
        }
        self.log.push_back(line.chars().take(2048).collect());
    }
}

impl AppState {
    pub fn host(&self) -> MutexGuard<'_, Host> {
        self.server.lock().unwrap_or_else(|e| e.into_inner())
    }
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
pub fn server_status(
    state: State<'_, AppState>,
    run: Option<String>,
    after: Option<u64>,
) -> Snapshot {
    let h = state.host();
    let mut snapshot = h.snapshot(run.as_deref(), after);
    let pid = h.pid;
    drop(h);
    // Read memory only while the console is open, outside the server lock.
    snapshot.ram_mb = pid.and_then(elysium_core::system::process_memory_mb);
    snapshot
}

#[tauri::command]
pub async fn server_force_quit(state: State<'_, AppState>, run: String) -> Result<(), String> {
    let result = state.host().request_force(&run)?;
    result.await.map_err(|_| "Server already exited.")?
}

#[tauri::command]
pub fn server_folder(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let i = state.instances.get(&id).map_err(err)?;
    let dir = server::directory(&state.paths, &i);
    std::fs::create_dir_all(&dir).map_err(err)?;
    open::that_detached(dir).map_err(err)
}

#[tauri::command]
pub fn server_settings(state: State<'_, AppState>, id: String) -> Result<(Settings, bool), String> {
    let i = state.instances.get(&id).map_err(err)?;
    server::settings(&server::directory(&state.paths, &i)).map_err(err)
}

#[tauri::command]
pub async fn server_plan(state: State<'_, AppState>, id: String) -> Result<(String, Plan), String> {
    let i = state.instances.get(&id).map_err(err)?;
    let dir = server::directory(&state.paths, &i);
    let plan = server::plan(&state.http, &dir, i.clone())
        .await
        .map_err(err)?;
    let token = uuid::Uuid::new_v4().to_string();
    // Switching the selected pack can leave another scan in flight.
    let mut h = state.host();
    if h.previews.len() >= 4 {
        h.previews.pop_front();
    }
    h.previews.push_back((token.clone(), i, plan.clone()));
    Ok((token, plan))
}

#[tauri::command]
pub fn server_input(state: State<'_, AppState>, run: String, line: String) -> Result<(), String> {
    let mut h = state.host();
    if h.view.run != run || h.view.phase == "stopping" {
        return Err("Server stopped or shutting down.".into());
    }
    let line = line.trim().trim_start_matches('/');
    if line.is_empty() || line.len() > 2048 || line.chars().any(char::is_control) {
        return Err("Enter one server command.".into());
    }
    let tx = h.input.as_ref().ok_or("Server stopped.")?;
    if line == "stop" {
        if h.view.phase == "preparing" {
            h.progress.cancel();
        } else {
            tx.try_send("stop".into()).map_err(err)?;
        }
        h.stop_requested = true;
        h.view.phase = "stopping".into();
    } else if h.view.phase == "ready" {
        tx.try_send(line.to_owned()).map_err(err)?;
    } else {
        return Err("Wait for the server to finish starting.".into());
    }
    Ok(())
}

#[tauri::command]
pub fn server_start(
    app: AppHandle,
    state: State<'_, AppState>,
    token: String,
    settings: Settings,
) -> Result<(), String> {
    settings.validate().map_err(err)?;
    let (tx, rx) = mpsc::channel(16);
    let mut h = state.host();
    if h.active().is_some() {
        return Err("Stop the current server first.".into());
    }
    let (_, i, plan) = h
        .previews
        .iter()
        .find(|p| p.0 == token)
        .cloned()
        .ok_or("Scan the pack again.")?;
    let current = state.instances.get(&i.id).map_err(err)?;
    if current.config.created != i.config.created
        || current.config.game_version != i.config.game_version
        || current.config.loader != i.config.loader
        || current.config.loader_version != i.config.loader_version
        || current.game_dir() != i.game_dir()
    {
        return Err("The instance changed. Scan the pack again.".into());
    }
    settings.check_port().map_err(err)?;
    plan.selected(&settings).map_err(err)?;
    h.log.clear();
    h.activity = activity::Activity::default();
    h.stop_requested = false;
    h.view = Status {
        run: uuid::Uuid::new_v4().to_string(),
        id: i.id.clone(),
        phase: "preparing".into(),
        port: settings.port,
        max_players: settings.players,
        network: settings.network,
        lan: if settings.network {
            elysium_core::sync::local_ip().map(|ip| format!("{ip}:{}", settings.port))
        } else {
            None
        },
        ..Default::default()
    };
    h.input = Some(tx);
    let p = Arc::new(Progress::new());
    h.progress = p.clone();
    drop(h);
    let _ = app.emit("server-active", Some(&i.id));
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let state = app.state::<AppState>();
        let result = run(&app, &state, i, plan, settings, p, rx).await;
        let mut h = state.host();
        let cancelled = h.progress.is_cancelled();
        h.pid = None;
        h.activity.finish();
        h.input = None;
        h.force = None;
        h.view.phase = "stopped".into();
        if !cancelled {
            h.view.error = result.err();
        }
        let _ = app.emit("server-active", Option::<String>::None);
    });
    Ok(())
}

async fn run(
    app: &AppHandle,
    state: &AppState,
    i: Instance,
    plan: Plan,
    s: Settings,
    p: Arc<Progress>,
    rx: mpsc::Receiver<String>,
) -> Result<(), String> {
    let dir = server::directory(&state.paths, &i);
    let java = state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .effective(&i.config.overrides)
        .java_path;
    let options = state.install_options(java, Verify::Hash);
    let mut cmd = tokio::select! {
        result=server::install_server(&state.paths,&state.http,&i,&dir,&options,s.memory,p.clone())=>result.map_err(err)?,
        _=async {while !p.is_cancelled(){tokio::time::sleep(std::time::Duration::from_millis(200)).await;}}=>return Ok(()),
    };
    p.set_stage("Building server pack", 0);
    let count = tokio::task::spawn_blocking(move || {
        let count = server::sync_pack(&dir, &i, &plan, &s)?;
        s.write(&dir)?;
        Ok::<_, elysium_core::Error>(count)
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    let (kill, force) = mpsc::channel(1);
    {
        let mut h = state.host();
        if p.is_cancelled() {
            return Ok(());
        }
        h.view.mods = Some(count);
        h.line(format!("Prepared {count} mods. Starting Minecraft..."));
        h.view.phase = "starting".into();
        h.force = Some(kill);
    }
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(err)?;
    state.host().pid = child.id();
    let mut ready = false;
    let mut client_error = false;
    let mut crashed = false;
    let (status, forced) = supervise(child, rx, force, |line| {
        let mut h = state.host();
        if h.view.phase == "starting" && line.contains("Done (") && line.contains("For help") {
            ready = true;
            h.activity.start();
            h.view.phase = "ready".into();
            let _ = app.emit("server-ready", h.view.port);
        }
        if let Some(message) = server_thread_message(&plain_text(&line)) {
            if message.starts_with("This crash report has been saved to:")
                || message.starts_with("Encountered an unexpected exception")
            {
                crashed = true;
                h.view.error =
                    Some("Minecraft crashed. Check crash-reports in the server folder.".into());
                h.view.phase = "stopping".into();
            } else if message == "Stopping server" {
                h.view.phase = "stopping".into();
            }
        }
        // RuntimeDistCleaner also logs optional client mixin targets during a healthy startup.
        if line.contains("Caused by:")
            && (line.contains("invalid dist DEDICATED_SERVER")
                || line.contains("environment type SERVER")
                || line.contains("NoClassDefFoundError: net/minecraft/client/"))
        {
            client_error = true;
        }
        h.line(line);
    })
    .await?;
    if forced {
        state
            .host()
            .line("Server forced to quit. Recent changes may not have been saved.".into());
    }
    if crashed {
        return Err("Minecraft crashed. Check crash-reports in the server folder.".into());
    }
    if forced || state.host().stop_requested || (ready && status.success()) {
        return Ok(());
    }
    if client_error {
        return Err("A mod loaded client code. Check the log for its name, then uncheck it in Server mods and retry.".into());
    }
    Err(format!(
        "Minecraft exited ({status}). Check the console or logs/latest.log in the server folder."
    ))
}

// Some loaders color the timestamp, thread name and level on stdout.
// Preserve the original log for copying, strip SGR codes only for detection.
fn plain_text(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains("\x1b[") {
        return line.into();
    }
    let mut pieces = line.split("\x1b[");
    let mut clean = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        if let Some((style, rest)) = piece.split_once('m')
            && style.bytes().all(|b| b.is_ascii_digit() || b == b';')
        {
            clean.push_str(rest);
        } else {
            clean.push_str("\x1b[");
            clean.push_str(piece);
        }
    }
    clean.into()
}

// Match the beginning of Minecraft's message, never text quoted in chat.
fn server_thread_message(line: &str) -> Option<&str> {
    let (prefix, message) = line.split_once("]: ")?;
    let (_, thread) = prefix.split_once("] [")?;
    thread.starts_with("Server thread/").then_some(message)
}

// Keep process control independent from Minecraft's stdin and log pipes. A frozen
// JVM may stop reading commands or close both output streams before it exits.
async fn supervise(
    mut child: tokio::process::Child,
    mut rx: mpsc::Receiver<String>,
    mut force: mpsc::Receiver<ForceReply>,
    mut line: impl FnMut(String),
) -> Result<(std::process::ExitStatus, bool), String> {
    let mut input = child.stdin.take().unwrap();
    let (tx, mut logs) = mpsc::channel(128);
    tokio::spawn(read_lines(child.stdout.take().unwrap(), tx.clone()));
    tokio::spawn(read_lines(child.stderr.take().unwrap(), tx.clone()));
    let writer = tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            if let Err(e) = input.write_all(format!("{command}\n").as_bytes()).await {
                let _ = tx.send(format!("Couldn't send command: {e}")).await;
                break;
            }
        }
    });
    let mut forced = false;
    let status = loop {
        tokio::select! {
            biased;
            result = child.wait() => break result,
            Some(reply) = force.recv(), if !forced => {
                let result = child.start_kill().map_err(|e| format!("Couldn't force quit the server: {e}"));
                forced = result.is_ok();
                let _ = reply.send(result);
            }
            Some(text) = logs.recv() => line(text),
        }
    };
    writer.abort();
    // Drain the last crash lines, but don't wait forever on an inherited pipe.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        while let Some(text) = logs.recv().await {
            line(text);
        }
    })
    .await;
    Ok((status.map_err(err)?, forced))
}

async fn read_lines(stream: impl AsyncRead + Unpin, tx: mpsc::Sender<String>) {
    let mut lines = BufReader::new(stream).split(b'\n');
    while let Ok(Some(bytes)) = lines.next_segment().await {
        if tx
            .send(String::from_utf8_lossy(&bytes).trim_end().to_owned())
            .await
            .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn shutdown_messages_are_distinct_from_chat() {
        let crash = "[27Dec2026 19:09:12.221] [Server thread/ERROR] [net.minecraft.server.MinecraftServer/]: Encountered an unexpected exception";
        assert_eq!(
            server_thread_message(crash),
            Some("Encountered an unexpected exception")
        );
        assert_eq!(
            server_thread_message("[19:09:13] [Server thread/INFO]: Stopping server"),
            Some("Stopping server")
        );
        let chat = "[19:09:13] [Server thread/INFO]: <Steve> Encountered an unexpected exception";
        assert_eq!(
            server_thread_message(chat),
            Some("<Steve> Encountered an unexpected exception")
        );
    }

    #[test]
    fn chat_and_players_survive_log_rotation_and_reopening() {
        let mut h = Host::default();
        h.view.run = "one".into();
        h.view.phase = "ready".into();
        h.line("[30Dec2026 05:00:38.902] [Server thread/INFO] [net.minecraft.server.MinecraftServer/]: Steve joined the game".into());
        h.line("[05:00:39] [\x1b[32mServer thread/INFO\x1b[0m]: <Steve> merhaba!\x1b[m".into());
        h.line("[05:00:40] [worker/INFO]: Alex joined the game".into());
        for _ in 0..LOG_LIMIT {
            h.line("loading".into());
        }
        assert_eq!(h.snapshot(None, None).chat.len(), 2);
        assert_eq!(h.snapshot(Some("one"), Some(1)).chat.len(), 1);
        assert!(h.snapshot(Some("one"), Some(2)).chat.is_empty());
        assert_eq!(h.snapshot(Some("old"), Some(2)).chat.len(), 2);
        let status = serde_json::to_value(h.snapshot(None, None)).unwrap();
        assert_eq!(status["peak"], 1);
        assert_eq!(status["chat"][1]["text"], "merhaba!");
        assert!(status["players"]["Steve"].is_number());
    }

    #[test]
    fn console_only_sends_new_lines_for_same_run() {
        let mut h = Host::default();
        h.view.run = "new".into();
        for n in 0..=LOG_LIMIT {
            h.line(n.to_string());
        }
        assert_eq!(h.snapshot(None, None).log.len(), LOG_LIMIT);
        assert_eq!(h.snapshot(Some("old"), Some(1000)).log.len(), LOG_LIMIT);
        assert_eq!(h.snapshot(Some("new"), Some(1000)).log, ["1000"]);
        assert!(h.snapshot(Some("new"), Some(1001)).log.is_empty());
    }

    // Reuse the test executable as an isolated server that never reads stdin.
    #[test]
    fn stalled_process() {
        if std::env::var_os("ELYSIUM_STALL_TEST").is_some() {
            std::thread::sleep(Duration::from_secs(20));
        }
    }

    #[tokio::test]
    async fn force_quit_only_targets_active_child_even_if_stopping() {
        let mut h = Host::default();
        h.view.run = "current".into();
        h.view.phase = "stopping".into();
        assert!(h.request_force("current").is_err());
        let (force, requests) = mpsc::channel(1);
        h.force = Some(force);
        assert!(h.request_force("previous").is_err());
        let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let child = cmd
            .args(["--exact", "server::tests::stalled_process"])
            .env("ELYSIUM_STALL_TEST", "1")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, rx) = mpsc::channel(1);
        tx.send("x".repeat(256 * 1024)).await.unwrap();
        let task = tokio::spawn(supervise(child, rx, requests, |_| {}));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let reply = h.request_force("current").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            reply.await.unwrap().unwrap();
            let (exit, forced) = task.await.unwrap().unwrap();
            assert!(forced && !exit.success());
        })
        .await
        .unwrap();
    }
}
