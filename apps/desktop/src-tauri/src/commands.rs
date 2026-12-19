use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use clipboard_rs::{Clipboard, ClipboardContext, RustImageData, common::RustImage};
use klip_core::config::{
    Config, DEFAULT_AUTO_SYNC_SECS, RetentionMode, prepare_sync_config, save_config,
};
use klip_core::model::{ClipDetail, ClipItem, ClipKind, ClipQuery, SyncReport};
use klip_core::storage::ClipStore;
use klip_core::sync::S3SyncClient;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

use crate::platform::{self, PreviousFocus};

pub struct AppState {
    pub data_dir: PathBuf,
    pub config: Mutex<Config>,
    pub store: Mutex<ClipStore>,
    pub previous_focus: Mutex<Option<PreviousFocus>>,
    /// Hash of the content we most recently wrote to the system clipboard so the watcher
    /// ignores our own echoes / remote-applied updates without uploading duplicates.
    pub suppress_hash: Mutex<Option<String>>,
    pub last_sync_error: Mutex<Option<String>>,
    /// Row offset in the current list for the sequential-paste hotkey.
    pub sequential_index: Mutex<usize>,
    /// FIFO channel to the serialized paste worker. Each job writes its own
    /// clipboard content and only then posts the paste keystroke, so a rapid
    /// sequential-paste burst queues back-to-back: every press pastes its own
    /// item, in order, with no fixed delay between presses.
    pub paste_tx: Sender<PasteJob>,
    /// Serializes whole sync cycles (background loop vs manual sync).
    /// Held across network phases instead of the store lock, which
    /// `sync_now` now only takes for short snapshot/mutation phases.
    pub sync_gate: Mutex<()>,
}

enum PasteContent {
    Text(String),
    Image(Vec<u8>),
}

/// A job with no target only writes the clipboard.
pub struct PasteJob {
    content: PasteContent,
    content_hash: String,
    target: Option<PreviousFocus>,
}

impl PasteJob {
    fn new(
        kind: ClipKind,
        content_hash: String,
        text: Option<String>,
        image_bytes: Option<Vec<u8>>,
    ) -> Result<Self, String> {
        let content = match kind {
            ClipKind::Image => PasteContent::Image(
                image_bytes
                    .filter(|bytes| !bytes.is_empty())
                    .ok_or("image blob missing on disk")?,
            ),
            _ => PasteContent::Text(text.filter(|t| !t.is_empty()).ok_or("clip text missing")?),
        };
        Ok(Self {
            content,
            content_hash,
            target: None,
        })
    }
}

fn enqueue_paste(state: &Arc<AppState>, job: PasteJob) -> Result<(), String> {
    state
        .paste_tx
        .send(job)
        .map_err(|_| "paste worker unavailable".to_string())
}

/// Runs the single paste worker thread for the app's lifetime. Jobs execute
/// strictly one at a time in enqueue order, keeping each clipboard write
/// paired with its optional focus restore and paste keystroke.
pub fn start_paste_worker(state: Arc<AppState>, rx: Receiver<PasteJob>) {
    std::thread::spawn(move || {
        for job in rx {
            if let Err(e) = execute_paste_job(&state, job) {
                eprintln!("[klip] paste job failed: {e}");
            }
        }
    });
}

fn execute_paste_job(state: &Arc<AppState>, job: PasteJob) -> Result<(), String> {
    let ctx = ClipboardContext::new().map_err(|e| e.to_string())?;
    // Avoid holding the watcher's lock during image decoding or OS calls.
    {
        let mut guard = state.suppress_hash.lock().map_err(|e| e.to_string())?;
        *guard = Some(job.content_hash);
    }
    let written = match job.content {
        PasteContent::Image(bytes) => {
            RustImageData::from_bytes(&bytes).and_then(|img| ctx.set_image(img))
        }
        PasteContent::Text(text) => ctx.set_text(text),
    };
    if let Err(error) = written {
        *state.suppress_hash.lock().map_err(|e| e.to_string())? = None;
        return Err(error.to_string());
    }

    if let Some(target) = job.target {
        platform::restore_focus_and_paste(target)?;
    }
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatusInfo {
    pub enabled: bool,
    pub bucket: Option<String>,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub prefix: Option<String>,
    pub access_key_id: Option<String>,
    pub has_secret_access_key: bool,
    pub has_passphrase: bool,
    pub auto_sync_secs: u64,
    pub push_latest_to_clipboard: bool,
    pub total_items: usize,
    pub pending_events: usize,
    pub last_synced_at: Option<i64>,
    pub last_error: Option<String>,
    pub hotkey: String,
    pub device_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupSyncRequest {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub passphrase: String,
    pub auto_sync_secs: u64,
    pub push_latest_to_clipboard: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    pub paste_on_enter: bool,
    pub show_tray_icon: bool,
    pub retention_mode: RetentionMode,
    pub max_history_items: usize,
    pub max_history_days: u32,
    pub max_image_mb: usize,
    pub hotkey: String,
    pub sequential_hotkey: String,
    pub ignored_apps: Vec<String>,
}

fn settings_from_config(cfg: &Config) -> AppSettings {
    #[cfg(target_os = "macos")]
    let hotkey = cfg.hotkey_macos.clone();
    #[cfg(not(target_os = "macos"))]
    let hotkey = cfg.hotkey_windows.clone();

    #[cfg(target_os = "macos")]
    let sequential_hotkey = cfg.sequential_hotkey_macos.clone();
    #[cfg(not(target_os = "macos"))]
    let sequential_hotkey = cfg.sequential_hotkey_windows.clone();

    AppSettings {
        paste_on_enter: cfg.paste_on_enter,
        show_tray_icon: cfg.show_tray_icon,
        retention_mode: cfg.retention_mode,
        max_history_items: cfg.max_history_items,
        max_history_days: cfg.max_history_days,
        max_image_mb: (cfg.max_image_bytes / (1024 * 1024)).max(1),
        hotkey,
        sequential_hotkey,
        ignored_apps: cfg.ignored_apps.clone(),
    }
}

#[tauri::command]
pub fn get_settings(state: State<'_, Arc<AppState>>) -> Result<AppSettings, String> {
    let cfg = state.config.lock().map_err(|e| e.to_string())?;
    Ok(settings_from_config(&cfg))
}

#[tauri::command]
pub fn update_settings(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    settings: AppSettings,
) -> Result<AppSettings, String> {
    let new_hotkey = settings.hotkey.trim().to_string();
    let new_shortcut = new_hotkey
        .parse::<Shortcut>()
        .map_err(|e| format!("invalid hotkey '{new_hotkey}': {e}"))?;
    let new_sequential_hotkey = settings.sequential_hotkey.trim().to_string();
    let new_sequential_shortcut = new_sequential_hotkey
        .parse::<Shortcut>()
        .map_err(|e| format!("invalid sequential hotkey '{new_sequential_hotkey}': {e}"))?;
    if new_shortcut == new_sequential_shortcut {
        return Err("toggle and sequential paste hotkeys must be different".into());
    }

    let (old_hotkey, old_sequential_hotkey, retention_mode, max_items, max_days, updated) = {
        let mut cfg = state.config.lock().map_err(|e| e.to_string())?;

        #[cfg(target_os = "macos")]
        let old_hotkey = std::mem::replace(&mut cfg.hotkey_macos, new_hotkey.clone());
        #[cfg(not(target_os = "macos"))]
        let old_hotkey = std::mem::replace(&mut cfg.hotkey_windows, new_hotkey.clone());

        #[cfg(target_os = "macos")]
        let old_sequential_hotkey = std::mem::replace(
            &mut cfg.sequential_hotkey_macos,
            new_sequential_hotkey.clone(),
        );
        #[cfg(not(target_os = "macos"))]
        let old_sequential_hotkey = std::mem::replace(
            &mut cfg.sequential_hotkey_windows,
            new_sequential_hotkey.clone(),
        );

        cfg.paste_on_enter = settings.paste_on_enter;
        cfg.show_tray_icon = settings.show_tray_icon;
        cfg.retention_mode = settings.retention_mode;
        cfg.max_history_items = settings.max_history_items.max(1);
        cfg.max_history_days = settings.max_history_days.max(1);
        cfg.max_image_bytes = settings.max_image_mb.clamp(1, 100) * 1024 * 1024;
        cfg.ignored_apps = settings
            .ignored_apps
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        save_config(&state.data_dir, &cfg).map_err(|e| e.to_string())?;
        (
            old_hotkey,
            old_sequential_hotkey,
            cfg.retention_mode,
            cfg.max_history_items,
            cfg.max_history_days,
            settings_from_config(&cfg),
        )
    };

    if let Some(tray) = app.tray_by_id("klip-tray") {
        let _ = tray.set_visible(updated.show_tray_icon);
    }

    if old_hotkey != new_hotkey {
        let gs = app.global_shortcut();
        if let Ok(old_sc) = old_hotkey.parse::<Shortcut>() {
            let _ = gs.unregister(old_sc);
        }
        gs.register(new_shortcut)
            .map_err(|e| format!("failed to register hotkey '{new_hotkey}': {e}"))?;
    }

    if old_sequential_hotkey != new_sequential_hotkey {
        let gs = app.global_shortcut();
        if let Ok(old_sc) = old_sequential_hotkey.parse::<Shortcut>() {
            let _ = gs.unregister(old_sc);
        }
        gs.register(new_sequential_shortcut).map_err(|e| {
            format!("failed to register sequential hotkey '{new_sequential_hotkey}': {e}")
        })?;
    }

    {
        let mut store = state.store.lock().map_err(|e| e.to_string())?;
        store
            .prune(retention_mode, max_items, max_days)
            .map_err(|e| e.to_string())?;
    }
    reset_sequential_index(state.inner());
    let _ = app.emit("klip://updated", ());
    Ok(updated)
}

// Keep SQLite searches, image reads and blocking HTTP off the window thread.
async fn run_blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn query_items(
    state: State<'_, Arc<AppState>>,
    query: ClipQuery,
) -> Result<Vec<ClipItem>, String> {
    let state = state.inner().clone();
    run_blocking(move || {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        store.query_items(&query).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn get_item_detail(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<Option<ClipDetail>, String> {
    let state = state.inner().clone();
    run_blocking(move || {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        store.get_detail(&id).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn get_item_image(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<Option<String>, String> {
    let state = state.inner().clone();
    run_blocking(move || {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        store.get_image_data_url(&id).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub fn hide_panel(app: AppHandle) -> Result<(), String> {
    platform::hide_main_panel(&app);
    Ok(())
}

#[tauri::command]
pub fn copy_item(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
    paste_after: bool,
) -> Result<(), String> {
    let mut job = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        load_item_for_paste(&store, &id)?
    };
    if paste_after {
        job.target = Some(paste_target(state.inner(), true)?);
    }
    {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        if !store.mark_used(&id).map_err(|e| e.to_string())? {
            return Err(format!("item not found: {id}"));
        }
    }
    reset_sequential_index(state.inner());
    let _ = app.emit("klip://updated", ());
    platform::hide_main_panel(&app);
    enqueue_paste(state.inner(), job)
}

pub(crate) fn reset_sequential_index(state: &AppState) {
    if let Ok(mut index) = state.sequential_index.lock() {
        *index = 0;
    }
}

fn paste_target(state: &AppState, panel_visible: bool) -> Result<PreviousFocus, String> {
    if !platform::ensure_accessibility(true) {
        return Err(
            "Grant Accessibility permission to Klip in System Settings → Privacy & Security → Accessibility"
                .into(),
        );
    }
    let target = if panel_visible {
        state
            .previous_focus
            .lock()
            .map_err(|e| e.to_string())?
            .clone()
    } else {
        platform::capture_frontmost_app()
    };
    target.ok_or_else(|| "No paste target available".into())
}

fn load_item_for_paste(store: &ClipStore, id: &str) -> Result<PasteJob, String> {
    let Some((item, text_content)) = store.get_by_id(id).map_err(|e| e.to_string())? else {
        return Err(format!("item not found: {id}"));
    };
    let image_bytes = if item.kind == ClipKind::Image {
        store.read_image_bytes(&item).map_err(|e| e.to_string())?
    } else {
        None
    };
    PasteJob::new(item.kind, item.content_hash, text_content, image_bytes)
}

#[tauri::command]
pub fn sequential_paste(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    sequential_paste_impl(&app, state.inner())
}

pub fn handle_sequential_hotkey(app: &AppHandle) {
    let state = app.state::<Arc<AppState>>().inner().clone();
    if let Err(msg) = sequential_paste_impl(app, &state) {
        platform::show_main_panel(app, &state);
        let _ = app.emit("klip://flash", msg);
    }
}

fn sequential_paste_impl(app: &AppHandle, state: &Arc<AppState>) -> Result<(), String> {
    // Claim the next slot atomically: hold sequential_index across lookup and
    // enqueue so concurrent hotkey/command invocations can neither claim the
    // same row nor enqueue out of order. Lock order index -> store is safe:
    // every reset_sequential_index call site drops the store lock first.
    let mut index_guard = state.sequential_index.lock().map_err(|e| e.to_string())?;
    let index = *index_guard;

    // Snapshot the intended recipient before waiting on storage or image I/O.
    let was_visible = platform::is_panel_visible(app);
    let target = paste_target(state, was_visible)?;
    let mut job = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        let Some(next) = store
            .query_items(&ClipQuery {
                limit: Some(1),
                offset: Some(index),
                ..Default::default()
            })
            .map_err(|e| e.to_string())?
            .into_iter()
            .next()
        else {
            *index_guard = 0;
            return Err("End of clipboard history".into());
        };
        load_item_for_paste(&store, &next.id)?
    };

    job.target = Some(target);
    if was_visible {
        platform::hide_main_panel(app);
    }

    if let Err(e) = enqueue_paste(state, job) {
        *index_guard = 0;
        return Err(e);
    }
    *index_guard = index + 1;
    Ok(())
}

#[tauri::command]
pub fn toggle_pin(state: State<'_, Arc<AppState>>, id: String) -> Result<bool, String> {
    let cfg = state.config.lock().map_err(|e| e.to_string())?.clone();
    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    let pinned = store
        .toggle_pin(&id, &cfg.device_id, &cfg.device_name, cfg.sync.is_some())
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("item not found: {id}"))?;
    drop(store);
    reset_sequential_index(state.inner());
    Ok(pinned)
}

#[tauri::command]
pub fn delete_item(state: State<'_, Arc<AppState>>, id: String) -> Result<bool, String> {
    let cfg = state.config.lock().map_err(|e| e.to_string())?.clone();
    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    let deleted = store
        .delete_item(&id, &cfg.device_id, &cfg.device_name, cfg.sync.is_some())
        .map_err(|e| e.to_string())?;
    drop(store);
    reset_sequential_index(state.inner());
    Ok(deleted)
}

#[tauri::command]
pub fn clear_unpinned(state: State<'_, Arc<AppState>>) -> Result<usize, String> {
    let cfg = state.config.lock().map_err(|e| e.to_string())?.clone();
    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    let cleared = store
        .clear_unpinned(&cfg.device_id, &cfg.device_name, cfg.sync.is_some())
        .map_err(|e| e.to_string())?;
    drop(store);
    reset_sequential_index(state.inner());
    Ok(cleared)
}

#[tauri::command]
pub fn get_sync_status(state: State<'_, Arc<AppState>>) -> Result<SyncStatusInfo, String> {
    let cfg = state.config.lock().map_err(|e| e.to_string())?.clone();
    let store = state.store.lock().map_err(|e| e.to_string())?;
    let (total_items, pending_events) = store.stats().map_err(|e| e.to_string())?;
    let last_synced_at = store
        .get_meta("last_synced_at")
        .map_err(|e| e.to_string())?
        .and_then(|s| s.parse::<i64>().ok());
    let last_error = state.last_sync_error.lock().ok().and_then(|g| g.clone());

    #[cfg(target_os = "macos")]
    let hotkey = cfg.hotkey_macos.clone();
    #[cfg(not(target_os = "macos"))]
    let hotkey = cfg.hotkey_windows.clone();

    Ok(SyncStatusInfo {
        enabled: cfg.sync.is_some(),
        bucket: cfg.sync.as_ref().map(|s| s.bucket.clone()),
        endpoint: cfg.sync.as_ref().map(|s| s.endpoint.clone()),
        region: cfg.sync.as_ref().map(|s| s.region.clone()),
        prefix: cfg.sync.as_ref().map(|s| s.prefix.clone()),
        access_key_id: cfg.sync.as_ref().map(|s| s.access_key_id.clone()),
        has_secret_access_key: cfg
            .sync
            .as_ref()
            .is_some_and(|s| !s.secret_access_key.is_empty()),
        has_passphrase: cfg
            .sync
            .as_ref()
            .is_some_and(|s| s.derived_key_b64.as_ref().is_some_and(|k| !k.is_empty())),
        auto_sync_secs: cfg
            .sync
            .as_ref()
            .map(|s| s.auto_sync_secs)
            .unwrap_or(DEFAULT_AUTO_SYNC_SECS),
        push_latest_to_clipboard: cfg
            .sync
            .as_ref()
            .map(|s| s.push_latest_to_clipboard)
            .unwrap_or(true),
        total_items,
        pending_events,
        last_synced_at,
        last_error,
        hotkey,
        device_name: cfg.device_name,
    })
}

#[tauri::command]
pub async fn setup_sync(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: SetupSyncRequest,
) -> Result<SyncReport, String> {
    let state = state.inner().clone();
    run_blocking(move || setup_sync_blocking(app, state, req)).await
}

fn setup_sync_blocking(
    app: AppHandle,
    state: Arc<AppState>,
    req: SetupSyncRequest,
) -> Result<SyncReport, String> {
    let (existing_sync, device_id) = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        (cfg.sync.clone(), cfg.device_id.clone())
    };

    let sync_cfg = prepare_sync_config(
        existing_sync.as_ref(),
        &req.endpoint,
        &req.bucket,
        &req.region,
        &req.prefix,
        &req.access_key_id,
        &req.secret_access_key,
        &req.passphrase,
        req.auto_sync_secs.max(5),
        req.push_latest_to_clipboard,
    )?;

    let client = S3SyncClient::from_config(&sync_cfg, None).map_err(|e| e.to_string())?;

    let _sync_gate = state.sync_gate.lock().map_err(|e| e.to_string())?;
    let report = client
        .sync_now(&state.store, &device_id)
        .map_err(|e| e.to_string())?;

    {
        let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.sync = Some(sync_cfg);
        save_config(&state.data_dir, &cfg).map_err(|e| e.to_string())?;
    }
    if let Ok(mut err) = state.last_sync_error.lock() {
        *err = None;
    }
    if report.downloaded_events > 0 {
        reset_sequential_index(&state);
    }
    let _ = app.emit("klip://updated", ());
    Ok(report)
}

#[tauri::command]
pub async fn sync_now(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<SyncReport, String> {
    let state = state.inner().clone();
    run_blocking(move || run_sync_cycle(&app, &state)).await
}

pub fn run_sync_cycle(app: &AppHandle, state: &Arc<AppState>) -> Result<SyncReport, String> {
    // Serialize whole cycles (sync loop vs manual sync) without holding the
    // store lock: sync_now only locks the store for short phases.
    let _sync_gate = state.sync_gate.lock().map_err(|e| e.to_string())?;
    let (sync_cfg, device_id) = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        let Some(sync) = cfg.sync.clone() else {
            return Err("sync not configured".into());
        };
        (sync, cfg.device_id.clone())
    };

    let client = S3SyncClient::from_config(&sync_cfg, None).map_err(|e| e.to_string())?;
    let report = client.sync_now(&state.store, &device_id);

    match report {
        Ok(rep) => {
            if let Ok(mut err) = state.last_sync_error.lock() {
                *err = None;
            }
            if sync_cfg.push_latest_to_clipboard
                && let Some(hash) = rep.latest_remote_hash.as_deref()
            {
                let _ = push_hash_to_clipboard(state, hash);
            }
            if rep.downloaded_events > 0 {
                reset_sequential_index(state);
                let _ = app.emit("klip://updated", ());
            }
            Ok(rep)
        }
        Err(e) => {
            let msg = e.to_string();
            if let Ok(mut err) = state.last_sync_error.lock() {
                *err = Some(msg.clone());
            }
            Err(msg)
        }
    }
}

fn push_hash_to_clipboard(state: &Arc<AppState>, content_hash: &str) -> Result<(), String> {
    let job = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        let Some(id) = store.id_by_hash(content_hash).map_err(|e| e.to_string())? else {
            return Ok(());
        };
        load_item_for_paste(&store, &id)?
    };
    enqueue_paste(state, job)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_items_are_rejected_before_enqueue() {
        for image in [None, Some(Vec::new())] {
            let job = PasteJob::new(ClipKind::Image, "hash".into(), None, image);
            assert!(job.is_err());
        }
        assert!(PasteJob::new(ClipKind::Text, "hash".into(), None, None).is_err());
        let job = PasteJob::new(ClipKind::Text, "hash".into(), Some("hello".into()), None).unwrap();
        assert!(job.target.is_none());
        assert!(matches!(job.content, PasteContent::Text(text) if text == "hello"));
    }
}
