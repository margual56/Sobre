use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use tauri::{
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

use crate::{allow_navigation, memory, state::AppState};

const UNLOAD_AFTER: Duration = Duration::from_secs(30);

pub fn show_main(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        if let Err(e) = create_main(app) {
            log::error!("opening the window: {e}");
        }
        return;
    };
    window.show().ok();
    window.unminimize().ok();
    window.set_focus().ok();
}

pub fn compose(app: &AppHandle) {
    if app.get_webview_window("main").is_some() {
        app.emit("compose", ()).ok();
    } else {
        let state = app.state::<Arc<AppState>>();
        state.compose_when_loaded.store(true, Ordering::Relaxed);
    }
    show_main(app);
}

pub fn create_main(app: &AppHandle) -> tauri::Result<()> {
    let state = app.state::<Arc<AppState>>().inner().clone();
    state.window_busy.store(false, Ordering::Relaxed);
    let token = state.token.clone();
    let nav_app = app.clone();
    let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
        .title("Sobre")
        .inner_size(1180.0, 760.0)
        .min_inner_size(720.0, 420.0)
        .incognito(true)
        .on_navigation(move |url| allow_navigation(&nav_app, &token, url))
        .build()?;
    webkit::draw_in_software(&window);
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
                destroy(&window);
                state.opened_pgp.lock().unwrap().clear();
                break;
            }
        }
        free_webkit(app).await;
    });
}

async fn free_webkit(app: AppHandle) {
    tokio::time::sleep(Duration::from_secs(2)).await;
    if app.webview_windows().is_empty() {
        webkit::stop_network_process();
    }
    memory::return_unused();
}

pub fn destroy(window: &WebviewWindow) {
    webkit::release(window);
    window.destroy().ok();
}

pub fn create_compose(app: &AppHandle, id: u32) -> tauri::Result<()> {
    let token = app.state::<Arc<AppState>>().token.clone();
    let nav_app = app.clone();
    let window = WebviewWindowBuilder::new(
        app,
        format!("compose-{id}"),
        WebviewUrl::App(format!("compose?draft={id}").into()),
    )
    .title("New message")
    .inner_size(760.0, 640.0)
    .min_inner_size(480.0, 360.0)
    .incognito(true)
    .on_navigation(move |url| allow_navigation(&nav_app, &token, url))
    .build()?;
    webkit::draw_in_software(&window);
    let closing = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { .. } = event {
            webkit::release(&closing);
            tauri::async_runtime::spawn(free_webkit(closing.app_handle().clone()));
        }
    });
    Ok(())
}

#[cfg(target_os = "linux")]
mod webkit {
    use tauri::WebviewWindow;
    use webkit2gtk::{
        glib::{gobject_ffi, translate::ToGlibPtr},
        HardwareAccelerationPolicy, SettingsExt, WebViewExt,
    };

    pub fn draw_in_software(window: &WebviewWindow) {
        window
            .with_webview(|webview| {
                if let Some(settings) = WebViewExt::settings(&webview.inner()) {
                    settings.set_hardware_acceleration_policy(HardwareAccelerationPolicy::Never);
                }
            })
            .ok();
    }

    /// wry's message handler holds a reference to its own web view, so without
    /// this every closed window leaves a web process running.
    pub fn release(window: &WebviewWindow) {
        window
            .with_webview(|webview| {
                let view = webview.inner();
                view.terminate_web_process();
                if let Some(manager) = view.user_content_manager() {
                    let manager: *mut webkit2gtk::ffi::WebKitUserContentManager =
                        manager.to_glib_none().0;
                    unsafe { gobject_ffi::g_signal_handlers_destroy(manager.cast()) };
                }
            })
            .ok();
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
    pub fn draw_in_software(_window: &tauri::WebviewWindow) {}
    pub fn release(_window: &tauri::WebviewWindow) {}
    pub fn stop_network_process() {}
}
