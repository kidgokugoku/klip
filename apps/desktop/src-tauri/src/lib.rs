mod commands;
mod platform;
mod updater;

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use clipboard_rs::{
    Clipboard, ClipboardContext, ClipboardHandler, ClipboardWatcher, ClipboardWatcherContext,
    ContentFormat, common::RustImage,
};
use klip_core::config::{DEFAULT_AUTO_SYNC_SECS, default_data_dir, load_or_create_config};
use klip_core::model::{ClipKind, NewClipInput};
use klip_core::privacy::{has_sensitive_marker, is_ignored_app};
use klip_core::storage::{ClipStore, sha256_hex};
use tauri::{
    AppHandle, Emitter, Manager,
    menu::{MenuBuilder, MenuItemBuilder},
    tray::TrayIconBuilder,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::commands::AppState;

struct WatcherHandler {
    app: AppHandle,
    state: Arc<AppState>,
    ctx: ClipboardContext,
}

fn can_capture(formats: Option<&[String]>) -> bool {
    // An empty list can mean the platform couldn't enumerate the clipboard.
    formats.is_some_and(|f| !f.is_empty() && !has_sensitive_marker(f))
}

impl ClipboardHandler for WatcherHandler {
    fn on_clipboard_change(&mut self) {
        if !can_capture(self.ctx.available_formats().as_deref().ok()) {
            return;
        }

        let source_app = platform::active_app_name();
        let cfg = {
            let Ok(g) = self.state.config.lock() else {
                return;
            };
            g.clone()
        };
        if is_ignored_app(source_app.as_deref(), &cfg.ignored_apps) {
            return;
        }

        let (input, hash) = if self.ctx.has(ContentFormat::Text) {
            let Ok(text) = self.ctx.get_text() else {
                return;
            };
            if text.trim().is_empty() {
                return;
            }
            let hash = sha256_hex(text.as_bytes());
            if is_suppressed(&self.state, &hash) {
                return;
            }
            (
                NewClipInput {
                    kind: ClipKind::Text,
                    text: Some(text),
                    png_bytes: None,
                    source_app,
                    copied_at_ms: None,
                    pinned: false,
                    copy_count: None,
                },
                hash,
            )
        } else if self.ctx.has(ContentFormat::Image) {
            let Ok(img) = self.ctx.get_image() else {
                return;
            };
            let Ok(png) = img.to_png() else {
                return;
            };
            let bytes = png.get_bytes();
            if bytes.is_empty() || bytes.len() > cfg.max_image_bytes {
                return;
            }
            let hash = sha256_hex(bytes);
            if is_suppressed(&self.state, &hash) {
                return;
            }
            (
                NewClipInput {
                    kind: ClipKind::Image,
                    text: None,
                    png_bytes: Some(bytes.to_vec()),
                    source_app,
                    copied_at_ms: None,
                    pinned: false,
                    copy_count: None,
                },
                hash,
            )
        } else {
            return;
        };

        let saved = {
            let Ok(mut store) = self.state.store.lock() else {
                return;
            };
            let res = store.capture_local_hashed(
                input,
                &cfg.device_id,
                &cfg.device_name,
                cfg.sync.is_some(),
                hash,
            );
            let _ = store.prune_batched(
                cfg.retention_mode,
                cfg.max_history_items,
                cfg.max_history_days,
            );
            res
        };

        if let Ok(Some(_)) = &saved {
            commands::reset_sequential_index(&self.state);
            let _ = self.app.emit("klip://updated", ());
        }
    }
}

fn is_suppressed(state: &AppState, hash: &str) -> bool {
    let Ok(mut guard) = state.suppress_hash.lock() else {
        return false;
    };
    if guard.as_deref() == Some(hash) {
        *guard = None;
        true
    } else {
        false
    }
}

fn start_clipboard_watcher(app: AppHandle, state: Arc<AppState>) {
    std::thread::spawn(move || {
        let Ok(ctx) = ClipboardContext::new() else {
            return;
        };
        // 100ms poll (library default is 500ms): copying something new must
        // reset the sequential-paste cursor promptly, and changeCount polls
        // are cheap. Windows ignores the interval (event-driven watcher).
        let Ok(mut watcher) =
            ClipboardWatcherContext::new_with_interval(Duration::from_millis(100))
        else {
            return;
        };
        watcher.add_handler(WatcherHandler { app, state, ctx });
        watcher.start_watch();
    });
}

fn start_sync_loop(app: AppHandle, state: Arc<AppState>) {
    std::thread::spawn(move || {
        loop {
            let interval_secs = {
                let guard = state.config.lock().ok();
                guard
                    .and_then(|c| c.sync.as_ref().map(|s| s.auto_sync_secs.max(5)))
                    .unwrap_or(DEFAULT_AUTO_SYNC_SECS)
            };
            let enabled = state.config.lock().ok().is_some_and(|c| c.sync.is_some());
            if enabled {
                let _ = commands::run_sync_cycle(&app, &state);
            }
            std::thread::sleep(Duration::from_secs(interval_secs));
        }
    });
}

fn setup_tray(
    app: &AppHandle,
    state: Arc<AppState>,
    updater_state: Arc<updater::UpdaterState>,
    visible: bool,
) -> tauri::Result<()> {
    let show_item = MenuItemBuilder::with_id("show", "Open Klip").build(app)?;
    let update_item =
        MenuItemBuilder::with_id("check-updates", "Check for Updates...").build(app)?;
    let quit_item = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
    let menu = MenuBuilder::new(app)
        .items(&[&show_item, &update_item, &quit_item])
        .build()?;

    let mut builder = TrayIconBuilder::with_id("klip-tray")
        .menu(&menu)
        .tooltip("Klip");
    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    let tray = builder
        .on_menu_event(move |app_handle, event| match event.id().as_ref() {
            "show" => platform::show_main_panel(app_handle, &state),
            "check-updates" => {
                let st = state.clone();
                let us = updater_state.clone();
                let ah = app_handle.clone();
                platform::show_main_panel(&ah, &st);
                tauri::async_runtime::spawn(async move {
                    let res = updater::check_updates(&ah, &us, false).await;
                    let _ = ah.emit("klip://update-checked", res);
                });
            }
            "quit" => app_handle.exit(0),
            _ => {}
        })
        .build(app)?;

    let _ = tray.set_visible(visible);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let data_dir = default_data_dir().expect("failed to resolve klip data dir");
    let config = load_or_create_config(&data_dir).expect("failed to load klip config");
    let mut store = ClipStore::open(&data_dir).expect("failed to open klip sqlite");
    let _ = store.prune(
        config.retention_mode,
        config.max_history_items,
        config.max_history_days,
    );

    #[cfg(target_os = "macos")]
    let hotkey_str = config.hotkey_macos.clone();
    #[cfg(not(target_os = "macos"))]
    let hotkey_str = config.hotkey_windows.clone();

    #[cfg(target_os = "macos")]
    let sequential_hotkey_str = config.sequential_hotkey_macos.clone();
    #[cfg(not(target_os = "macos"))]
    let sequential_hotkey_str = config.sequential_hotkey_windows.clone();

    let show_tray_icon = config.show_tray_icon;

    let (paste_tx, paste_rx) = mpsc::channel();

    let state = Arc::new(AppState {
        data_dir,
        config: Mutex::new(config),
        store: Mutex::new(store),
        previous_focus: Mutex::new(None),
        suppress_hash: Mutex::new(None),
        last_sync_error: Mutex::new(None),
        sequential_index: Mutex::new(0),
        paste_tx,
        sync_gate: Mutex::new(()),
    });
    commands::start_paste_worker(state.clone(), paste_rx);

    let updater_state = Arc::new(updater::UpdaterState::new());
    let state_for_setup = state.clone();
    let updater_for_setup = updater_state.clone();

    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default()
        .manage(state)
        .manage(updater_state)
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state != ShortcutState::Pressed {
                        return;
                    }
                    let state = app.state::<Arc<AppState>>().inner().clone();
                    let (toggle_key, sequential_key) = {
                        let Ok(cfg) = state.config.lock() else {
                            return;
                        };
                        #[cfg(target_os = "macos")]
                        {
                            (
                                cfg.hotkey_macos.clone(),
                                cfg.sequential_hotkey_macos.clone(),
                            )
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            (
                                cfg.hotkey_windows.clone(),
                                cfg.sequential_hotkey_windows.clone(),
                            )
                        }
                    };
                    if toggle_key.parse::<Shortcut>().ok().as_ref() == Some(shortcut) {
                        platform::toggle_main_panel(app, &state);
                    } else if sequential_key.parse::<Shortcut>().ok().as_ref() == Some(shortcut) {
                        commands::handle_sequential_hotkey(app);
                    }
                })
                .build(),
        );

    #[cfg(target_os = "macos")]
    {
        builder = builder.plugin(tauri_nspanel::init());
    }

    builder
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::update_settings,
            commands::query_items,
            commands::get_item_detail,
            commands::get_item_image,
            commands::hide_panel,
            commands::copy_item,
            commands::sequential_paste,
            commands::toggle_pin,
            commands::delete_item,
            commands::clear_unpinned,
            commands::get_sync_status,
            commands::setup_sync,
            commands::sync_now,
            updater::get_update_status,
            updater::check_for_update,
            updater::install_update,
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            platform::setup_main_window(app.handle())?;
            setup_tray(
                app.handle(),
                state_for_setup.clone(),
                updater_for_setup.clone(),
                show_tray_icon,
            )?;

            match hotkey_str.parse::<Shortcut>() {
                Ok(shortcut) => {
                    if let Err(e) = app.global_shortcut().register(shortcut) {
                        eprintln!("[klip] failed to register toggle hotkey {hotkey_str:?}: {e}");
                    } else {
                        eprintln!("[klip] registered toggle hotkey {hotkey_str:?}");
                    }
                }
                Err(e) => eprintln!("[klip] failed to parse toggle hotkey {hotkey_str:?}: {e}"),
            }
            match sequential_hotkey_str.parse::<Shortcut>() {
                Ok(shortcut) => {
                    if let Err(e) = app.global_shortcut().register(shortcut) {
                        eprintln!(
                            "[klip] failed to register sequential hotkey {sequential_hotkey_str:?}: {e}"
                        );
                    } else {
                        eprintln!("[klip] registered sequential hotkey {sequential_hotkey_str:?}");
                    }
                }
                Err(e) => {
                    eprintln!("[klip] failed to parse sequential hotkey {sequential_hotkey_str:?}: {e}")
                }
            }

            start_clipboard_watcher(app.handle().clone(), state_for_setup.clone());
            start_sync_loop(app.handle().clone(), state_for_setup.clone());
            updater::start_update_loop(app.handle().clone(), updater_for_setup);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running klip");
}

#[cfg(test)]
mod tests {
    use super::can_capture;

    #[test]
    fn capture_requires_readable_non_sensitive_formats() {
        assert!(!can_capture(None));
        assert!(!can_capture(Some(&[])));
        assert!(!can_capture(Some(&[
            "public.utf8-plain-text".into(),
            "org.nspasteboard.ConcealedType".into(),
        ])));
        assert!(can_capture(Some(&["public.utf8-plain-text".into()])));
    }
}
