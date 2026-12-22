//! Own the Java child outside the dialog. Closing the dialog never stops a server.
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
    sync::mpsc,
};

#[derive(Default)]
pub struct Host {
    previews: VecDeque<(String, Instance, Plan)>,
    view: Status,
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
    log: VecDeque<String>,
    error: Option<String>,
}

impl Host {
    pub fn active(&self) -> Option<&str> {
        self.input.as_ref().map(|_| self.view.id.as_str())
    }
    fn line(&mut self, line: String) {
        if self.view.log.len() >= 300 {
            self.view.log.pop_front();
        }
        self.view.log.push_back(line.chars().take(2048).collect());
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
pub fn server_status(state: State<'_, AppState>) -> Status {
    let host = state.host();
    let mut view = host.view.clone();
    view.stage = host.progress.stage();
    view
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
pub fn server_input(state: State<'_, AppState>, line: String) -> Result<(), String> {
    let mut h = state.host();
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
    h.view = Status {
        id: i.id.clone(),
        phase: "preparing".into(),
        port: settings.port,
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
        h.input = None;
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
    mut rx: mpsc::Receiver<String>,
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
    {
        let mut h = state.host();
        if p.is_cancelled() {
            return Ok(());
        }
        h.line(format!("Prepared {count} mods. Starting Minecraft..."));
        h.view.phase = "starting".into();
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(err)?;
    let mut input = child.stdin.take().unwrap();
    let (tx, mut logs) = mpsc::channel(128);
    tokio::spawn(read_lines(child.stdout.take().unwrap(), tx.clone()));
    tokio::spawn(read_lines(child.stderr.take().unwrap(), tx));
    let mut ready = false;
    let mut stopping = false;
    let mut client_error = false;
    loop {
        tokio::select! {
            line=logs.recv()=> {
                let Some(line)=line else{break};
                let mut h=state.host();
                if line.contains("Done (") && line.contains("For help") && !stopping && !ready {
                    ready=true;
                    h.view.phase="ready".into();
                    let _=app.emit("server-ready",h.view.port);
                }
                // RuntimeDistCleaner also logs optional client mixin targets during a healthy startup.
                if line.contains("Caused by:") && (line.contains("invalid dist DEDICATED_SERVER")
                    || line.contains("environment type SERVER") || line.contains("NoClassDefFoundError: net/minecraft/client/")) {
                    client_error=true;
                }
                h.line(line);
            },
            Some(line)=rx.recv()=>{
                stopping|=line=="stop";
                if let Err(e)=input.write_all(format!("{line}\n").as_bytes()).await {
                    state.host().line(format!("Couldn't send command: {e}"));
                }
            }
        }
    }
    let status = child.wait().await.map_err(err)?;
    if stopping || (ready && status.success()) {
        return Ok(());
    }
    if client_error {
        return Err("A mod loaded client code. Check the log for its name, then uncheck it in Server mods and retry.".into());
    }
    Err(format!(
        "Minecraft exited ({status}). Check the console or logs/latest.log in the server folder."
    ))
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
