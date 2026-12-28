//! Desk-Remote operator desktop management panel entry point.

// Release builds run as a GUI app without a console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod commands;
mod idle;
pub mod incoming;
#[cfg(feature = "demo")]
mod incoming_demo;
mod popout;
mod relay;
mod sessions;
mod shell_menu;
mod tailnet;
#[cfg(not(feature = "demo"))]
mod transfer;
#[cfg(feature = "demo")]
mod transfer_demo;
mod update;
mod window_state;

use commands::AppState;
use desk_config::{ConfigManager, PanelConfig};
use shell_menu::PickCollector;
use std::sync::{Arc, Mutex};
use tauri::Manager;

fn main() -> Result<std::process::ExitCode, Box<dyn std::error::Error>> {
    // The panel-in-app host starts this very executable as its session helper (`helper ...`);
    // that must run the shared helper, not a second panel (DAPP-105 C2).
    if let Some(code) = desk_session_helper::run_if_requested() {
        return Ok(code);
    }
    let args: Vec<String> = std::env::args().collect();
    let config = desk_logger::LoggerConfig {
        file_name_prefix: "desk-panel".to_string(),
        ..Default::default()
    };
    let _guard = desk_logger::init(&config)?;

    if shell_menu::handle_cli_removal(&args) || shell_menu::handle_cli_enable(&args) {
        return Ok(std::process::ExitCode::SUCCESS);
    }

    let paths = desk_paths::DeskPaths::default();
    let config_path = paths.panel_config_path();
    let mut panel_config: PanelConfig = ConfigManager::load_or_default(&config_path)?;
    panel_config.sanitize();
    tracing::info!(path = %config_path.display(), "panel configuration loaded");

    let loopback = std::env::args().any(|arg| arg == "--loopback");
    let incoming = Arc::new(incoming::IncomingManager::new(paths, loopback));
    incoming.set_max_upload_mb(panel_config.max_upload_mb);
    let picks = PickCollector::new();
    let (menu_enabled, menu_language) = (panel_config.shell_menu, panel_config.language.clone());

    let sessions = Arc::<sessions::Sessions>::default();
    let updates = Arc::new(
        update::UpdateManager::new(
            panel_config.update_feed_url.clone(),
            Arc::clone(&sessions),
            Arc::clone(&incoming),
        )
        .ok_or("the running version is not a version")?,
    );
    let auto_update = panel_config.auto_update;
    let setup_updates = Arc::clone(&updates);

    let state = AppState {
        backend: backend::select(),
        config_path,
        config: Mutex::new(panel_config),
        sessions,
        relays: relay::Relays::default(),
        key_grab: Mutex::default(),
        updates,
        incoming,
        picks: Arc::clone(&picks),
        #[cfg(not(feature = "demo"))]
        transfers: Arc::default(),
    };

    // One panel only: a second `--send` start hands its paths to the running panel and exits.
    let single_picks = Arc::clone(&picks);
    let builder = tauri::Builder::default()
        // The panel reads no raw device events; registering for them would also stop the key
        // grab's low-level hook from seeing keys while our own window is focused.
        .device_event_filter(tauri::DeviceEventFilter::Always)
        .plugin(tauri_plugin_single_instance::init(
            move |app, argv, _cwd| match shell_menu::parse_send_args(&argv) {
                Some(paths) => single_picks.push(app, paths),
                None => shell_menu::bring_to_front(app),
            },
        ))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .on_page_load({
            let picks = Arc::clone(&picks);
            move |webview, payload| {
                if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                    picks.claim_after_grace(webview.app_handle());
                }
            }
        })
        .on_window_event(window_state::watcher())
        .on_window_event(popout::watcher)
        .setup(move |app| {
            window_state::restore(app);
            if let Some(paths) = shell_menu::parse_send_args(&args) {
                picks.push(app.handle(), paths);
            }
            std::thread::spawn(move || shell_menu::sync(menu_enabled, &menu_language));
            #[cfg(not(feature = "demo"))]
            tailnet::start_if_signed_in();
            setup_updates.attach(app.handle().clone());
            if auto_update {
                setup_updates.run(app.handle().clone(), true);
            }
            Ok(())
        })
        .manage(state);
    #[cfg(feature = "demo")]
    let builder = builder
        .manage(incoming_demo::DemoIncoming::new())
        .manage(transfer_demo::DemoTransfer::new());

    #[cfg(feature = "demo")]
    let builder = builder.invoke_handler(tauri::generate_handler![
        commands::app_info,
        commands::get_catalog,
        commands::get_settings,
        commands::update_settings,
        commands::get_theme,
        commands::update_state,
        commands::update_check,
        commands::update_apply,
        commands::shell_menu_status,
        commands::shell_menu_set,
        commands::shell_pick_take,
        commands::palette_previews,
        commands::list_pcs,
        commands::discover_pcs,
        commands::pair_pc,
        commands::pc_unpair,
        commands::pc_rename,
        commands::viewer_connect,
        commands::viewer_attach,
        commands::pc_set_meta,
        popout::popout_open,
        popout::set_transfer_busy,
        popout::app_quit,
        commands::viewer_disconnect,
        commands::viewer_input,
        commands::viewer_request_keyframe,
        commands::viewer_set_active,
        commands::viewer_set_clipboard,
        commands::viewer_select_monitor,
        commands::viewer_system_action,
        commands::viewer_grab_keys,
        commands::viewer_sessions,
        commands::viewer_idle,
        commands::viewer_keep_alive,
        commands::tailscale_status,
        commands::tailscale_connect,
        commands::tailscale_disconnect,
        commands::demo_drop,
        commands::demo_notice,
        commands::demo_status,
        commands::demo_connect_failure,
        incoming_demo::incoming_get_state,
        incoming_demo::incoming_set_enabled,
        incoming_demo::incoming_new_code,
        incoming_demo::incoming_answer,
        incoming_demo::incoming_disconnect,
        incoming_demo::incoming_set_mode,
        incoming_demo::demo_incoming_request,
        incoming_demo::demo_incoming_peer_left,
        transfer_demo::transfer_inspect,
        transfer_demo::transfer_pick_files,
        transfer_demo::transfer_limits,
        transfer_demo::transfer_set_limit,
        transfer_demo::transfer_send,
        transfer_demo::transfer_fetch,
        transfer_demo::remote_list,
        transfer_demo::transfer_cancel,
        transfer_demo::transfer_answer,
        transfer_demo::demo_transfer_pick,
        transfer_demo::demo_transfer_offer,
    ]);
    #[cfg(not(feature = "demo"))]
    let builder = builder.invoke_handler(tauri::generate_handler![
        commands::app_info,
        commands::get_catalog,
        commands::get_settings,
        commands::update_settings,
        commands::get_theme,
        commands::update_state,
        commands::update_check,
        commands::update_apply,
        commands::shell_menu_status,
        commands::shell_menu_set,
        commands::shell_pick_take,
        commands::palette_previews,
        commands::list_pcs,
        commands::discover_pcs,
        commands::pair_pc,
        commands::pc_unpair,
        commands::pc_rename,
        commands::viewer_connect,
        commands::viewer_attach,
        commands::pc_set_meta,
        popout::popout_open,
        popout::set_transfer_busy,
        popout::app_quit,
        commands::viewer_disconnect,
        commands::viewer_input,
        commands::viewer_request_keyframe,
        commands::viewer_set_active,
        commands::viewer_set_clipboard,
        commands::viewer_select_monitor,
        commands::viewer_system_action,
        commands::viewer_grab_keys,
        commands::viewer_sessions,
        commands::viewer_idle,
        commands::viewer_keep_alive,
        commands::tailscale_status,
        commands::tailscale_connect,
        commands::tailscale_disconnect,
        commands::demo_drop,
        commands::demo_notice,
        commands::demo_status,
        commands::demo_connect_failure,
        commands::incoming_get_state,
        commands::incoming_set_enabled,
        commands::incoming_new_code,
        commands::incoming_answer,
        commands::incoming_disconnect,
        commands::incoming_set_mode,
        commands::transfer_send,
        commands::transfer_fetch,
        commands::remote_list,
        commands::transfer_cancel,
        commands::transfer_limits,
        commands::transfer_set_limit,
        commands::transfer_inspect,
        commands::transfer_pick_files,
        commands::transfer_answer,
    ]);

    builder.run(tauri::generate_context!())?;
    Ok(std::process::ExitCode::SUCCESS)
}
