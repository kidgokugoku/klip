use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_updater::UpdaterExt;

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const STARTUP_DELAY: Duration = Duration::from_secs(8);
const PROGRESS_EMIT_STEP_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub current_version: String,
    pub checking: bool,
    pub available: bool,
    pub version: Option<String>,
    pub notes: Option<String>,
    pub downloading: bool,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub error: Option<String>,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            checking: false,
            available: false,
            version: None,
            notes: None,
            downloading: false,
            downloaded_bytes: 0,
            total_bytes: None,
            error: None,
        }
    }
}

pub struct UpdaterState {
    pub status: Mutex<UpdateStatus>,
    in_flight: AtomicBool,
}

impl UpdaterState {
    pub fn new() -> Self {
        Self {
            status: Mutex::new(UpdateStatus::default()),
            in_flight: AtomicBool::new(false),
        }
    }

    fn try_acquire(&self) -> Result<InFlightGuard<'_>, String> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("update operation already in progress".into());
        }
        Ok(InFlightGuard(&self.in_flight))
    }

    fn snapshot(&self) -> UpdateStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn update_and_emit(&self, app: &AppHandle, f: impl FnOnce(&mut UpdateStatus)) -> UpdateStatus {
        let snap = if let Ok(mut g) = self.status.lock() {
            f(&mut g);
            g.clone()
        } else {
            UpdateStatus::default()
        };
        let _ = app.emit("klip://update-status", snap.clone());
        snap
    }
}

struct InFlightGuard<'a>(&'a AtomicBool);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub async fn check_updates(
    app: &AppHandle,
    state: &UpdaterState,
    silent: bool,
) -> Result<UpdateStatus, String> {
    let _guard = match state.try_acquire() {
        Ok(g) => g,
        Err(e) => {
            if silent {
                return Ok(state.snapshot());
            }
            return Err(e);
        }
    };

    state.update_and_emit(app, |s| {
        s.checking = true;
        if !silent {
            s.error = None;
        }
    });

    let updater = match app.updater() {
        Ok(u) => u,
        Err(e) => {
            let msg = e.to_string();
            let snap = state.update_and_emit(app, |s| {
                s.checking = false;
                if !silent {
                    s.error = Some(msg.clone());
                }
            });
            return if silent { Ok(snap) } else { Err(msg) };
        }
    };

    match updater.check().await {
        Ok(Some(update)) => {
            let version = update.version.clone();
            let notes = update.body.clone();
            let snap = state.update_and_emit(app, |s| {
                s.checking = false;
                s.available = true;
                s.version = Some(version);
                s.notes = notes;
                s.error = None;
            });
            Ok(snap)
        }
        Ok(None) => {
            let snap = state.update_and_emit(app, |s| {
                s.checking = false;
                s.available = false;
                s.version = None;
                s.notes = None;
                s.error = None;
            });
            Ok(snap)
        }
        Err(e) => {
            let msg = e.to_string();
            let snap = state.update_and_emit(app, |s| {
                s.checking = false;
                if !silent {
                    s.error = Some(msg.clone());
                }
            });
            if silent { Ok(snap) } else { Err(msg) }
        }
    }
}

#[tauri::command]
pub fn get_update_status(state: State<'_, Arc<UpdaterState>>) -> Result<UpdateStatus, String> {
    Ok(state.snapshot())
}

#[tauri::command]
pub async fn check_for_update(
    app: AppHandle,
    state: State<'_, Arc<UpdaterState>>,
) -> Result<UpdateStatus, String> {
    check_updates(&app, &state, false).await
}

#[tauri::command]
pub async fn install_update(
    app: AppHandle,
    state: State<'_, Arc<UpdaterState>>,
) -> Result<(), String> {
    let _guard = state.try_acquire()?;

    let update = match app.updater().map_err(|e| e.to_string())?.check().await {
        Ok(Some(u)) => u,
        Ok(None) => {
            state.update_and_emit(&app, |s| {
                s.available = false;
                s.version = None;
                s.notes = None;
                s.downloading = false;
                s.error = None;
            });
            return Err("already on the latest version".into());
        }
        Err(e) => {
            let msg = e.to_string();
            state.update_and_emit(&app, |s| {
                s.downloading = false;
                s.error = Some(msg.clone());
            });
            return Err(msg);
        }
    };

    state.update_and_emit(&app, |s| {
        s.downloading = true;
        s.downloaded_bytes = 0;
        s.total_bytes = None;
        s.error = None;
    });

    let downloaded = Arc::new(AtomicU64::new(0));
    let last_emitted = Arc::new(AtomicU64::new(0));
    let downloaded_cb = downloaded.clone();
    let last_emitted_cb = last_emitted.clone();
    let app_cb = app.clone();
    let state_cb = state.inner().clone();
    let app_done = app.clone();
    let state_done = state.inner().clone();
    let downloaded_done = downloaded.clone();

    let res = update
        .download_and_install(
            move |chunk_len, content_len| {
                let total_dl =
                    downloaded_cb.fetch_add(chunk_len as u64, Ordering::Relaxed) + chunk_len as u64;
                let prev_emit = last_emitted_cb.load(Ordering::Relaxed);
                if total_dl.saturating_sub(prev_emit) >= PROGRESS_EMIT_STEP_BYTES
                    || content_len.is_some_and(|t| total_dl >= t)
                {
                    last_emitted_cb.store(total_dl, Ordering::Relaxed);
                    state_cb.update_and_emit(&app_cb, |s| {
                        s.downloaded_bytes = total_dl;
                        s.total_bytes = content_len;
                    });
                }
            },
            move || {
                let total_dl = downloaded_done.load(Ordering::Relaxed);
                state_done.update_and_emit(&app_done, |s| {
                    s.downloaded_bytes = total_dl;
                });
            },
        )
        .await;

    if let Err(e) = res {
        let msg = e.to_string();
        state.update_and_emit(&app, |s| {
            s.downloading = false;
            s.error = Some(msg.clone());
        });
        return Err(msg);
    }

    app.restart();
}

pub fn start_update_loop(app: AppHandle, state: Arc<UpdaterState>) {
    std::thread::spawn(move || {
        std::thread::sleep(STARTUP_DELAY);
        loop {
            let _ = tauri::async_runtime::block_on(check_updates(&app, &state, true));
            std::thread::sleep(CHECK_INTERVAL);
        }
    });
}
