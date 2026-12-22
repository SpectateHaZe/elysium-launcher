//! Elysium Launcher desktop app (Tauri shell around `elysium-core`).

// Don't open a console window next to the app on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod commands;
mod jobs;
mod presence;
mod server;
mod sessions;
mod watch;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use elysium_core::Paths;
use elysium_core::account::AccountStore;
use elysium_core::http::Http;
use elysium_core::instance::InstanceManager;
use elysium_core::settings::Settings;
use tauri::{Emitter, Manager};

use crate::commands::AppState;

/// Set once the user confirmed quitting while a game is running.
static QUIT_CONFIRMED: AtomicBool = AtomicBool::new(false);

/// Gives the window its taskbar icon. Tauri only sets the title bar one, and without this
/// the taskbar shows whatever it cached for the exe's path, so an update that changes the
/// logo keeps the old one.
#[cfg(windows)]
fn set_taskbar_icon(hwnd: *mut std::ffi::c_void) {
    use std::ffi::c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn LoadImageW(
            module: *mut c_void,
            name: *const u16,
            kind: u32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> *mut c_void;
        fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }
    /// The icon tauri-build puts in the exe.
    const APP_ICON: usize = 32512;
    const IMAGE_ICON: u32 = 1;
    const WM_SETICON: u32 = 0x80;
    const ICON_BIG: usize = 1;
    // SAFETY: `hwnd` is our own live window, and the icon is meant to last as long as the app.
    unsafe {
        let icon = LoadImageW(
            GetModuleHandleW(std::ptr::null()),
            APP_ICON as *const u16,
            IMAGE_ICON,
            64,
            64,
            0,
        );
        if !icon.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG, icon as isize);
        }
    }
}

#[tauri::command]
fn quit(app: tauri::AppHandle) {
    if app.state::<AppState>().host().active().is_some() {
        return;
    }
    QUIT_CONFIRMED.store(true, Ordering::SeqCst);
    app.exit(0);
}

fn init_state() -> Result<AppState, String> {
    let paths = Paths::from_env().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(paths.root())
        .map_err(|e| format!("Couldn't create {}: {e}", paths.root().display()))?;
    let settings = Settings::load(&paths).unwrap_or_else(|e| {
        tracing::warn!("settings unreadable, using defaults: {e}");
        Settings::default()
    });
    let accounts = AccountStore::load(&paths).unwrap_or_else(|e| {
        tracing::warn!("accounts unreadable: {e}");
        AccountStore::default()
    });
    Ok(AppState {
        http: Http::new().map_err(|e| e.to_string())?,
        instances: InstanceManager::new(paths.instances_dir()),
        presence: crate::presence::Presence::new(settings.discord_presence),
        settings: Mutex::new(settings),
        accounts: Mutex::new(accounts),
        server: Mutex::default(),
        sessions: Mutex::default(),
        secrets: elysium_core::secrets::SecretStore::new(),
        tokens: Mutex::default(),
        jobs: crate::jobs::Jobs::default(),
        msa: Mutex::default(),
        coop_hub: Arc::new(elysium_core::sync::CoopHub::new()),
        paths,
    })
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,elysium_core=info,elysium_launcher=info".into()),
        )
        .init();

    let state = match init_state() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Elysium Launcher couldn't start: {e}");
            std::process::exit(1);
        }
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            #[cfg(windows)]
            for window in app.webview_windows().values() {
                if let Ok(hwnd) = window.hwnd() {
                    set_taskbar_icon(hwnd.0);
                }
            }
            // Instance pictures are the only local files the window may load.
            let paths = &app.state::<AppState>().paths;
            app.asset_protocol_scope()
                .allow_directory(paths.instances_dir(), true)?;
            // So is the custom theme's background picture.
            let backgrounds = commands::backgrounds_dir(paths);
            std::fs::create_dir_all(&backgrounds)?;
            app.asset_protocol_scope()
                .allow_directory(&backgrounds, false)?;
            watch::start(app.handle().clone());
            // Keep serving packs shared or co-op hosted in an earlier session.
            let state = app.state::<AppState>();
            let mut coop_rx = state.coop_hub.subscribe();
            let emit_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    match coop_rx.recv().await {
                        Ok(event) => {
                            let _ = emit_handle.emit("coop-changed", &event);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            if state
                .instances
                .list()
                .unwrap_or_default()
                .iter()
                .any(elysium_core::sync::is_shared)
            {
                let instances = state.instances.clone();
                let hub = Arc::clone(&state.coop_hub);
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = commands::ensure_sync_server(instances, hub).await {
                        tracing::warn!("couldn't start pack sharing: {e}");
                    }
                });
            }
            Ok(())
        })
        .manage(state)
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                if let Some(id) = state.host().active() {
                    api.prevent_close();
                    let _ = window.emit("server-close", id);
                    return;
                }
                if !QUIT_CONFIRMED.load(Ordering::SeqCst) && commands::any_active(&state) {
                    api.prevent_close();
                    let _ = window.emit("confirm-quit", ());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            quit,
            server::server_settings,
            server::server_plan,
            server::server_start,
            server::server_status,
            server::server_folder,
            server::server_input,
            commands::bootstrap,
            commands::instances,
            commands::versions,
            commands::create_instance,
            commands::update_instance,
            commands::set_instance_pinned,
            commands::duplicate_instance,
            commands::change_instance_version,
            commands::set_instance_icon,
            commands::import_background,
            commands::instance_overview,
            commands::list_screenshots,
            commands::open_screenshot,
            commands::delete_screenshot,
            commands::use_screenshot_as_icon,
            commands::upload_log,
            commands::startup_report,
            commands::snapshot_take,
            commands::snapshot_pending,
            commands::snapshot_restore,
            commands::clear_instance_icon,
            commands::delete_instance,
            commands::save_settings,
            commands::add_offline_account,
            commands::remove_account,
            commands::set_active_account,
            commands::discover_javas,
            commands::probe_java,
            commands::open_folder,
            commands::sessions,
            commands::logs,
            commands::clear_logs,
            commands::stop,
            commands::launch,
            commands::loader_versions,
            commands::search,
            commands::project,
            commands::project_versions,
            commands::install_content,
            commands::install_local_content,
            commands::install_pack,
            commands::import_pack_file,
            commands::share_start,
            commands::share_stop,
            commands::sync_join,
            commands::sync_now,
            commands::coop_host_status,
            commands::coop_start,
            commands::coop_regenerate,
            commands::coop_stop,
            commands::coop_join,
            commands::coop_guest_status,
            commands::coop_set_actor,
            commands::coop_host_events,
            commands::config_list,
            commands::config_read,
            commands::config_write,
            commands::config_delete,
            commands::export_pack,
            commands::content_list,
            commands::installed_projects,
            commands::content_set_enabled,
            commands::content_remove,
            commands::content_restore,
            commands::content_check,
            commands::resolve_links,
            commands::content_updates,
            commands::worlds,
            commands::manual_check,
            commands::manual_list,
            commands::manual_clear,
            commands::manual_import_files,
            commands::open_url,
            commands::jobs,
            commands::job_cancel,
            commands::job_dismiss,
            commands::set_curseforge_key,
            commands::msa_start,
            commands::msa_status,
            commands::msa_cancel,
            commands::upload_skin,
            commands::horizon_status,
            commands::horizon_update,
            commands::horizon_minecraft,
            commands::import_scan,
            commands::import_scan_folder,
            commands::import_run,
            commands::share_files,
            commands::set_presence,
            commands::game_options,
            commands::save_game_options,
            commands::game_options_from,
            commands::backups,
            commands::backup_now,
            commands::backup_restore,
            commands::install_performance_mods,
            commands::system_info,
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|e| {
            eprintln!("Elysium Launcher stopped unexpectedly: {e}");
            std::process::exit(1);
        });
}
