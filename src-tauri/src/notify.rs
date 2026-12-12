use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

use futures::StreamExt;
use tauri::AppHandle;
use tokio::sync::OnceCell;
use zbus::{zvariant::Value, Connection, Proxy, Result};

use crate::window;

const ICON: &str = "sobre";

static SERVICE: OnceCell<Proxy<'static>> = OnceCell::const_new();
/// What each visible notification opens: a message, or only the window.
static SHOWN: LazyLock<Mutex<HashMap<u32, Option<i64>>>> = LazyLock::new(Mutex::default);

pub fn show(app: &AppHandle, title: String, body: String, message: Option<i64>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = send(&app, &title, &body, message).await {
            log::warn!("showing a notification: {e}");
        }
    });
}

async fn send(app: &AppHandle, title: &str, body: &str, message: Option<i64>) -> Result<()> {
    let service = SERVICE.get_or_try_init(|| connect(app.clone())).await?;
    // Servers read the body as markup, and it is text a stranger wrote.
    let body = body
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let hints = HashMap::from([("desktop-entry", Value::from(ICON))]);
    let id: u32 = service
        .call(
            "Notify",
            &(
                "Sobre",
                0u32,
                ICON,
                title,
                body,
                ["default", "Open"].as_slice(),
                hints,
                -1i32,
            ),
        )
        .await?;
    SHOWN.lock().unwrap().insert(id, message);
    Ok(())
}

async fn connect(app: AppHandle) -> Result<Proxy<'static>> {
    let service = Proxy::new(
        &Connection::session().await?,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await?;
    let mut signals = service.receive_all_signals().await?;
    tauri::async_runtime::spawn(async move {
        let mut token = None;
        while let Some(signal) = signals.next().await {
            let header = signal.header();
            let body = signal.body();
            match header.member().map(|m| m.as_str()) {
                // Wayland only lets a window take the focus with this.
                Some("ActivationToken") => {
                    token = body.deserialize::<(u32, String)>().ok();
                }
                Some("ActionInvoked") => {
                    let Ok((id, _)) = body.deserialize::<(u32, String)>() else {
                        continue;
                    };
                    let Some(message) = SHOWN.lock().unwrap().remove(&id) else {
                        continue;
                    };
                    let token = token.take().filter(|(for_id, _)| *for_id == id);
                    window::open_message(&app, message, token.map(|(_, token)| token));
                }
                Some("NotificationClosed") => {
                    if let Ok((id, _)) = body.deserialize::<(u32, u32)>() {
                        SHOWN.lock().unwrap().remove(&id);
                    }
                }
                _ => {}
            }
        }
    });
    Ok(service)
}
