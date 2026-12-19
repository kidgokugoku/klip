use tauri::AppHandle;

#[derive(Debug, Clone)]
pub struct PreviousFocus {
    #[cfg(target_os = "macos")]
    app: tauri_nspanel::objc2::rc::Retained<objc2_app_kit::NSRunningApplication>,
    #[cfg(target_os = "windows")]
    hwnd: isize,
    #[cfg(target_os = "windows")]
    pid: u32,
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub _unused: (),
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn wait_for_focus(
    timeout: std::time::Duration,
    mut focused: impl FnMut() -> bool,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    while !focused() {
        if std::time::Instant::now() >= deadline {
            return Err("Paste target is not active".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod imp {
    use std::thread;
    use std::time::Duration;

    use core_foundation::{
        base::TCFType,
        boolean::CFBoolean,
        dictionary::{CFDictionary, CFDictionaryRef},
        string::{CFString, CFStringRef},
    };
    use core_graphics::{
        event::{CGEvent, CGEventFlags, CGEventTapLocation, KeyCode},
        event_source::{CGEventSource, CGEventSourceStateID},
    };
    use objc2_app_kit::{NSApplicationActivationOptions, NSWorkspace};
    use tauri::{AppHandle, Emitter, Manager, WebviewUrl};
    use tauri_nspanel::{
        CollectionBehavior, ManagerExt, PanelBuilder, PanelLevel, StyleMask, tauri_panel,
    };

    use super::PreviousFocus;

    const SELF_BUNDLE_ID: &str = "xyz.444200.klip";

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
        static kAXTrustedCheckOptionPrompt: CFStringRef;
        fn CGEventSourceKeyState(state_id: CGEventSourceStateID, keycode: u16) -> bool;
    }

    pub fn ensure_accessibility(prompt: bool) -> bool {
        unsafe {
            let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
            let value = if prompt {
                CFBoolean::true_value()
            } else {
                CFBoolean::false_value()
            };
            let options = CFDictionary::from_CFType_pairs(&[(key, value)]);
            AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef())
        }
    }

    tauri_panel! {
        panel!(KlipPanel {
            config: {
                can_become_key_window: true,
                can_become_main_window: false,
                is_floating_panel: true
            }
        })

        panel_event!(KlipPanelEventHandler {
            window_did_resign_key(notification: &NSNotification) -> ()
        })
    }

    pub fn setup_main_window(app: &AppHandle) -> tauri::Result<()> {
        let panel = PanelBuilder::<_, KlipPanel>::new(app, "main")
            .url(WebviewUrl::App("index.html".into()))
            .title("Klip")
            .size(tauri::Size::Logical(tauri::LogicalSize::new(780.0, 500.0)))
            .with_window(|w| {
                w.decorations(false)
                    .transparent(true)
                    .visible(false)
                    .resizable(false)
                    .center()
            })
            .add_style_mask(StyleMask::empty().nonactivating_panel())
            .collection_behavior(
                CollectionBehavior::new()
                    .can_join_all_spaces()
                    .full_screen_auxiliary()
                    .ignores_cycle(),
            )
            .level(PanelLevel::Floating)
            .no_activate(true)
            .corner_radius(14.0)
            .has_shadow(true)
            .hides_on_deactivate(false)
            .build()?;

        let handler = KlipPanelEventHandler::new();
        let app_handle = app.clone();
        handler.window_did_resign_key(move |_notification| {
            if let Ok(p) = app_handle.get_webview_panel("main") {
                p.hide();
            }
        });
        panel.set_event_handler(Some(handler.as_ref()));
        Ok(())
    }

    pub fn is_panel_visible(app: &AppHandle) -> bool {
        app.get_webview_panel("main")
            .map(|p| p.is_visible())
            .unwrap_or(false)
    }

    pub fn show_main_panel(app: &AppHandle) {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.center();
        }
        if let Ok(panel) = app.get_webview_panel("main") {
            panel.show_and_make_key();
            let _ = app.emit("klip://shown", ());
        }
    }

    pub fn hide_main_panel(app: &AppHandle) {
        if let Ok(panel) = app.get_webview_panel("main") {
            panel.resign_key_window();
            panel.hide();
        }
    }

    pub fn active_app_name() -> Option<String> {
        let ws = NSWorkspace::sharedWorkspace();
        let app = ws.frontmostApplication()?;
        if app
            .bundleIdentifier()
            .is_some_and(|id| id.to_string() == SELF_BUNDLE_ID)
        {
            return None;
        }
        app.localizedName().map(|n| n.to_string())
    }

    pub fn capture_frontmost_app() -> Option<PreviousFocus> {
        let ws = NSWorkspace::sharedWorkspace();
        let app = ws.frontmostApplication()?;
        (app != objc2_app_kit::NSRunningApplication::currentApplication())
            .then_some(PreviousFocus { app })
    }

    pub fn restore_focus_and_paste(prev: PreviousFocus) -> Result<(), String> {
        // Retain the original app instance: two processes can share a bundle ID.
        let ws = NSWorkspace::sharedWorkspace();
        if prev.app.isTerminated() {
            return Err("Paste target has exited".into());
        }
        let _ = prev
            .app
            .activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
        let focused = || {
            ws.frontmostApplication()
                .is_some_and(|front| front == prev.app)
        };
        super::wait_for_focus(Duration::from_millis(300), focused)?;
        // The sequential-paste hotkey (Cmd+Shift+V) is typically still
        // physically held when we get here. A synthetic Cmd+V posted at
        // that moment inherits the live Shift state and target apps see
        // Cmd+Shift+V (no paste). Wait briefly for the physical V key
        // (virtual keycode 9) to be released; returns instantly when it
        // already is (e.g. the panel Enter path), capped at 400ms.
        let release_deadline = std::time::Instant::now() + Duration::from_millis(400);
        while unsafe { CGEventSourceKeyState(CGEventSourceStateID::CombinedSessionState, 9) }
            && std::time::Instant::now() < release_deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| "Could not create paste event source")?;
        let down = CGEvent::new_keyboard_event(source.clone(), KeyCode::ANSI_V, true)
            .map_err(|_| "Could not create paste key down event")?;
        let up = CGEvent::new_keyboard_event(source, KeyCode::ANSI_V, false)
            .map_err(|_| "Could not create paste key up event")?;
        down.set_flags(CGEventFlags::CGEventFlagCommand);
        up.set_flags(CGEventFlags::CGEventFlagCommand);
        // Focus can change while waiting for the physical hotkey release.
        super::wait_for_focus(Duration::ZERO, focused)?;
        down.post(CGEventTapLocation::HID);
        thread::sleep(Duration::from_millis(10));
        up.post(CGEventTapLocation::HID);
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::Path;
    use std::time::Duration;

    use enigo::{Direction, Enigo, Key, Keyboard, Settings};
    use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
    use windows::Win32::Foundation::{HWND, MAX_PATH};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
    };

    use super::PreviousFocus;

    pub fn ensure_accessibility(_prompt: bool) -> bool {
        true
    }

    pub fn setup_main_window(app: &AppHandle) -> tauri::Result<()> {
        let win = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
            .title("Klip")
            .inner_size(780.0, 500.0)
            .decorations(false)
            .transparent(true)
            // 无边框窗口仍带着 DWM 的阴影边框，透明窗口下会露成一圈白；关掉它
            .shadow(false)
            // 无边框窗口在 Windows 上仍会用窗口背景刷出一圈白边，铺成透明才和圆角面板贴合
            .background_color(tauri::window::Color(0, 0, 0, 0))
            .visible(false)
            .resizable(false)
            .skip_taskbar(true)
            .always_on_top(true)
            .center()
            .build()?;

        let app_handle = app.clone();
        win.on_window_event(move |event| {
            if let tauri::WindowEvent::Focused(false) = event
                && let Some(w) = app_handle.get_webview_window("main")
            {
                let _ = w.hide();
            }
        });
        Ok(())
    }

    pub fn is_panel_visible(app: &AppHandle) -> bool {
        app.get_webview_window("main")
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false)
    }

    pub fn show_main_panel(app: &AppHandle) {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.center();
            let _ = win.show();
            let _ = win.set_focus();
            let _ = app.emit("klip://shown", ());
        }
    }

    pub fn hide_main_panel(app: &AppHandle) {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.hide();
        }
    }

    pub fn active_app_name() -> Option<String> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == std::process::id() {
                return None;
            }
            let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return None;
            };
            let mut buf = [0u16; MAX_PATH as usize];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = windows::Win32::Foundation::CloseHandle(proc_handle);
            if !ok || len == 0 {
                return None;
            }
            let full = OsString::from_wide(&buf[..len as usize]);
            let name = Path::new(&full)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())?;
            Some(name)
        }
    }

    pub fn capture_frontmost_app() -> Option<PreviousFocus> {
        unsafe {
            let hwnd = GetForegroundWindow();
            let mut pid = 0u32;
            if hwnd.0.is_null()
                || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0
                || pid == std::process::id()
            {
                None
            } else {
                Some(PreviousFocus {
                    hwnd: hwnd.0 as isize,
                    pid,
                })
            }
        }
    }

    pub fn restore_focus_and_paste(prev: PreviousFocus) -> Result<(), String> {
        let mut enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
        unsafe {
            let hwnd = HWND(prev.hwnd as *mut core::ffi::c_void);
            let mut pid = 0u32;
            if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid != prev.pid {
                return Err("Paste target has exited".into());
            }
            let _ = SetForegroundWindow(hwnd);
        }
        super::wait_for_focus(Duration::from_millis(300), || {
            capture_frontmost_app().is_some_and(|app| app.hwnd == prev.hwnd && app.pid == prev.pid)
        })?;
        enigo
            .key(Key::Control, Direction::Press)
            .map_err(|e| e.to_string())?;
        let paste = enigo.key(Key::Other(0x56), Direction::Click);
        let release = enigo.key(Key::Control, Direction::Release);
        paste.and(release).map_err(|e| e.to_string())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

    use super::PreviousFocus;

    pub fn ensure_accessibility(_prompt: bool) -> bool {
        true
    }

    pub fn setup_main_window(app: &AppHandle) -> tauri::Result<()> {
        WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
            .title("Klip")
            .inner_size(780.0, 500.0)
            .decorations(false)
            .transparent(true)
            .visible(false)
            .resizable(false)
            .center()
            .build()?;
        Ok(())
    }

    pub fn is_panel_visible(app: &AppHandle) -> bool {
        app.get_webview_window("main")
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false)
    }

    pub fn show_main_panel(app: &AppHandle) {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.center();
            let _ = win.show();
            let _ = win.set_focus();
            let _ = app.emit("klip://shown", ());
        }
    }

    pub fn hide_main_panel(app: &AppHandle) {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.hide();
        }
    }

    pub fn active_app_name() -> Option<String> {
        None
    }

    pub fn capture_frontmost_app() -> Option<PreviousFocus> {
        None
    }

    pub fn restore_focus_and_paste(_prev: PreviousFocus) -> Result<(), String> {
        Err("Auto-paste is unsupported on this platform".into())
    }
}

pub fn setup_main_window(app: &AppHandle) -> tauri::Result<()> {
    imp::setup_main_window(app)
}

pub fn toggle_main_panel(app: &AppHandle, state: &crate::commands::AppState) {
    if imp::is_panel_visible(app) {
        imp::hide_main_panel(app);
    } else {
        let prev = imp::capture_frontmost_app();
        if let Ok(mut guard) = state.previous_focus.lock() {
            *guard = prev;
        }
        imp::show_main_panel(app);
    }
}

pub fn show_main_panel(app: &AppHandle, state: &crate::commands::AppState) {
    if !imp::is_panel_visible(app) {
        let prev = imp::capture_frontmost_app();
        if let Ok(mut guard) = state.previous_focus.lock() {
            *guard = prev;
        }
    }
    imp::show_main_panel(app);
}

pub fn hide_main_panel(app: &AppHandle) {
    imp::hide_main_panel(app);
}

pub fn is_panel_visible(app: &AppHandle) -> bool {
    imp::is_panel_visible(app)
}

pub fn active_app_name() -> Option<String> {
    imp::active_app_name()
}

pub fn capture_frontmost_app() -> Option<PreviousFocus> {
    imp::capture_frontmost_app()
}

pub fn ensure_accessibility(prompt: bool) -> bool {
    imp::ensure_accessibility(prompt)
}

pub fn restore_focus_and_paste(prev: PreviousFocus) -> Result<(), String> {
    imp::restore_focus_and_paste(prev)
}

#[cfg(test)]
mod tests {
    use super::wait_for_focus;
    use std::time::Duration;

    #[test]
    fn focus_is_required_even_after_activation_succeeds() {
        let mut states = [false, true, false].into_iter();
        let mut focused = || states.next().unwrap();
        assert!(wait_for_focus(Duration::from_secs(1), &mut focused).is_ok());
        assert!(wait_for_focus(Duration::ZERO, focused).is_err());
    }
}
