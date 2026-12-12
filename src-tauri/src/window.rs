use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};

use tauri::{
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

use crate::{allow_navigation, memory, state::AppState};

pub const MAIN_PAGE: &str = "index.html";
const UNLOAD_AFTER: Duration = Duration::from_secs(30);

pub fn show_main(app: &AppHandle) {
    if !focus_main(app) {
        create_main(app, MAIN_PAGE)
            .map_err(|e| log::error!("opening the window: {e}"))
            .ok();
    }
}

pub fn compose(app: &AppHandle) {
    if focus_main(app) {
        app.emit("compose", ()).ok();
    } else {
        create_main(app, "?compose")
            .map_err(|e| log::error!("opening the window: {e}"))
            .ok();
    }
}

pub fn open_message(app: &AppHandle, id: Option<i64>, activation_token: Option<String>) {
    if app.get_webview_window("main").is_none() {
        let page = id.map_or(MAIN_PAGE.to_string(), |id| format!("?message={id}"));
        create_main(app, &page)
            .map_err(|e| log::error!("opening the window: {e}"))
            .ok();
    } else if let Some(id) = id {
        app.emit("open-message", id).ok();
    }
    if let Some((window, token)) = app.get_webview_window("main").zip(activation_token) {
        allow_focus(&window, token);
    }
    focus_main(app);
}

#[cfg(target_os = "linux")]
fn allow_focus(window: &WebviewWindow, token: String) {
    use gtk::prelude::GtkWindowExt;
    let shown = window.clone();
    window
        .run_on_main_thread(move || {
            if let Ok(window) = shown.gtk_window() {
                window.set_startup_id(&token);
            }
        })
        .ok();
}

#[cfg(not(target_os = "linux"))]
fn allow_focus(_window: &WebviewWindow, _token: String) {}

fn focus_main(app: &AppHandle) -> bool {
    let Some(window) = app.get_webview_window("main") else {
        return false;
    };
    window.show().ok();
    window.unminimize().ok();
    window.set_focus().ok();
    true
}

fn build(
    app: &AppHandle,
    label: &str,
    page: &str,
    title: &str,
    (width, height): (f64, f64),
    (min_width, min_height): (f64, f64),
) -> tauri::Result<WebviewWindow> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let state = app.state::<Arc<AppState>>();
    // Tauri registers its page protocols once per data directory, but every
    // incognito window starts without them.
    let own_dir = state
        .webkit_dir()
        .join(COUNT.fetch_add(1, Ordering::Relaxed).to_string());
    let token = state.token.clone();
    let nav_app = app.clone();
    let window = WebviewWindowBuilder::new(app, label, WebviewUrl::App(page.into()))
        .title(title)
        .inner_size(width, height)
        .min_inner_size(min_width, min_height)
        .incognito(true)
        .data_directory(own_dir)
        .on_navigation(move |url| allow_navigation(&nav_app, &token, url))
        .build()?;
    webkit::set_up(&window);
    let app = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Destroyed = event {
            tauri::async_runtime::spawn(free_webkit(app.clone()));
        }
    });
    Ok(window)
}

pub fn create_main(app: &AppHandle, page: &str) -> tauri::Result<()> {
    let state = app.state::<Arc<AppState>>().inner().clone();
    state.window_busy.store(false, Ordering::Relaxed);
    let window = build(app, "main", page, "Sobre", (1180.0, 760.0), (720.0, 420.0))?;
    let closing = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            if state.has_tray() {
                api.prevent_close();
                closing.hide().ok();
                unload_when_idle(closing.app_handle().clone());
            }
        }
    });
    Ok(())
}

fn unload_when_idle(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Arc<AppState>>().inner().clone();
        loop {
            tokio::time::sleep(UNLOAD_AFTER).await;
            let Some(window) = app.get_webview_window("main") else {
                return;
            };
            if window.is_visible().unwrap_or(true) {
                return;
            }
            if !state.window_busy.load(Ordering::Relaxed) {
                window.destroy().ok();
                state.opened_pgp.lock().unwrap().clear();
                return;
            }
        }
    });
}

async fn free_webkit(app: AppHandle) {
    tokio::time::sleep(Duration::from_secs(2)).await;
    if app.webview_windows().is_empty() {
        webkit::stop_network_process();
        let dir = app.state::<Arc<AppState>>().webkit_dir();
        std::fs::remove_dir_all(dir).ok();
    }
    memory::return_unused();
}

pub fn create_compose(app: &AppHandle, id: u32) -> tauri::Result<()> {
    let label = format!("compose-{id}");
    let page = format!("compose?draft={id}");
    build(
        app,
        &label,
        &page,
        "New message",
        (760.0, 640.0),
        (480.0, 360.0),
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
mod webkit {
    use tauri::WebviewWindow;
    use webkit2gtk::{
        glib::{gobject_ffi, object::ObjectExt, translate::ToGlibPtr},
        HardwareAccelerationPolicy, SettingsExt, WebView, WebViewExt,
    };

    pub fn set_up(window: &WebviewWindow) {
        window
            .with_webview(|webview| {
                let view = webview.inner();
                if let Some(settings) = WebViewExt::settings(&view) {
                    settings.set_hardware_acceleration_policy(HardwareAccelerationPolicy::Never);
                }
                view.connect_local("destroy", false, |args| {
                    if let Ok(view) = args[0].get::<WebView>() {
                        release(&view);
                    }
                    None
                });
            })
            .ok();
    }

    // wry's message handler holds a reference to its own web view, so without
    // this every closed window leaves a web process running.
    fn release(view: &WebView) {
        view.terminate_web_process();
        if let Some(manager) = view.user_content_manager() {
            let manager: *mut webkit2gtk::ffi::WebKitUserContentManager = manager.to_glib_none().0;
            unsafe { gobject_ffi::g_signal_handlers_destroy(manager.cast()) };
        }
    }

    /// WebKit starts a new one for the next window.
    pub fn stop_network_process() {
        let own_pid = std::process::id().to_string();
        for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
            let Some((name, fields)) = stat.rsplit_once(") ") else {
                continue;
            };
            let is_child = fields.split(' ').nth(1) == Some(own_pid.as_str());
            if is_child && name.ends_with("(WebKitNetworkPr") {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod webkit {
    pub fn set_up(_window: &tauri::WebviewWindow) {}
    pub fn stop_network_process() {}
}
