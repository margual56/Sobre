pub mod accounts;
pub mod actions;
pub mod commands;
pub mod db;
pub mod demo;
pub mod icons;
pub mod install;
pub mod mail;
pub mod memory;
pub mod net;
pub mod notify;
pub mod pgp;
pub mod private_file;
pub mod render;
pub mod state;
pub mod trust;
pub mod update;
pub mod wake;
pub mod window;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, RunEvent, Wry,
};

use db::key::{KeyConfig, KeyMode};
use state::{AppState, Event};

pub fn tray_available() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    [
        "/usr/lib",
        "/usr/lib64",
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/lib/x86_64-linux-gnu",
    ]
    .iter()
    .flat_map(|dir| {
        ["libayatana-appindicator3.so.1", "libappindicator3.so.1"].map(|lib| format!("{dir}/{lib}"))
    })
    .any(|path| std::path::Path::new(&path).exists())
}

/// The links that may be handed to the system.
pub(crate) const LINK_SCHEMES: [&str; 3] = ["http", "https", "mailto"];

fn is_own_page(token: &str, dev_url: Option<&url::Url>, url: &url::Url) -> bool {
    match url.scheme() {
        "tauri" | "about" => true,
        "mailbody" => url.path().starts_with(&format!("/{token}/")),
        "http" | "https" => {
            (cfg!(windows) && url.host_str() == Some("tauri.localhost"))
                || dev_url.is_some_and(|dev| dev.origin() == url.origin())
        }
        _ => false,
    }
}

/// WebKit asks this only about addresses that `frame-src` in tauri.conf.json
/// allows, so the policy lists the schemes of links even though none may load.
pub(crate) fn allow_navigation(app: &AppHandle, token: &str, url: &url::Url) -> bool {
    let dev_url = app.config().build.dev_url.as_ref();
    if is_own_page(token, dev_url.filter(|_| tauri::is_dev()), url) {
        return true;
    }
    if LINK_SCHEMES.contains(&url.scheme()) {
        app.emit("link-clicked", url.as_str()).ok();
    }
    false
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// The problem the tray shows, if any.
#[derive(Default)]
struct TrayProblem(Mutex<Option<String>>);

fn current_problem(state: &AppState) -> Option<String> {
    let troubles: Vec<i64> = state.troubles.lock().unwrap().keys().copied().collect();
    match troubles[..] {
        [] => {}
        [id] => {
            let account = state.with_db(|c| db::store::account(c, id)).ok()??;
            return Some(format!("No mail from {}", account.email));
        }
        _ => return Some(format!("No mail from {} accounts", troubles.len())),
    }
    if state.with_db(db::outbox::any_failed).ok()? {
        return Some("A message was not sent".into());
    }
    match state.with_db(db::store::stuck_count).ok()? {
        0 => None,
        1 => Some("A change did not reach the server".into()),
        n => Some(format!("{n} changes did not reach the server")),
    }
}

fn tray_icon(app: &AppHandle, problem: bool) -> tauri::Result<Image<'static>> {
    let icon = app
        .default_window_icon()
        .ok_or(tauri::Error::InvalidIcon(std::io::Error::other("no icon")))?;
    let (width, height) = (icon.width(), icon.height());
    let mut rgba = icon.rgba().to_vec();
    if problem {
        let radius = width as i64 * 2 / 9;
        let (x0, y0) = (width as i64 - radius - 1, height as i64 - radius - 1);
        for (i, pixel) in rgba.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i as i64 % width as i64, i as i64 / width as i64);
            if (x - x0).pow(2) + (y - y0).pow(2) <= radius.pow(2) {
                pixel.copy_from_slice(&[0xe0, 0x35, 0x35, 0xff]);
            }
        }
    }
    Ok(Image::new_owned(rgba, width, height))
}

fn tray_menu(app: &AppHandle, problem: Option<&str>) -> tauri::Result<Menu<Wry>> {
    let menu = Menu::new(app)?;
    if let Some(problem) = problem {
        menu.append(&MenuItem::with_id(
            app,
            "problem",
            problem,
            true,
            None::<&str>,
        )?)?;
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    }
    for (id, text) in [
        ("open", "Open"),
        ("check", "Check now"),
        ("compose", "New message"),
        ("lock", "Lock now"),
        ("quit", "Quit"),
    ] {
        menu.append(&MenuItem::with_id(app, id, text, true, None::<&str>)?)?;
    }
    Ok(menu)
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    TrayIconBuilder::with_id("main")
        .icon(tray_icon(app, false)?)
        .tooltip("Sobre")
        .menu(&tray_menu(app, None)?)
        .on_menu_event(|app, event| {
            let state = app.state::<Arc<AppState>>();
            match event.id().as_ref() {
                "open" | "problem" => window::show_main(app),
                "check" => state.poke_all(),
                "compose" => window::compose(app),
                "lock" => {
                    if state.mode() == Some(KeyMode::Passphrase) {
                        state.lock();
                    }
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .build(app)?;
    Ok(())
}

fn update_tray(app: &AppHandle, state: &AppState) -> tauri::Result<()> {
    let Some(tray) = app.tray_by_id("main") else {
        return Ok(());
    };
    let tip = match state.with_db(db::store::unread_count) {
        Ok(0) => "Sobre".to_string(),
        Ok(n) => format!("Sobre: {n} unread"),
        Err(_) => "Sobre (locked)".to_string(),
    };
    tray.set_tooltip(Some(tip))?;

    let problem = current_problem(state);
    let shown = app.state::<TrayProblem>();
    if std::mem::replace(&mut *shown.0.lock().unwrap(), problem.clone()) != problem {
        tray.set_icon(Some(tray_icon(app, problem.is_some())?))?;
        tray.set_menu(Some(tray_menu(app, problem.as_deref())?))?;
    }
    Ok(())
}

fn on_event(app: &AppHandle, state: &AppState, event: Event) {
    match &event {
        Event::NewMail {
            from,
            subject,
            count,
            message_id,
            ..
        } => {
            let enabled = state
                .with_db(|c| db::get_setting(c, "notifications"))
                .ok()
                .flatten()
                .as_deref()
                != Some("0");
            if enabled {
                let title = if *count > 1 {
                    format!("{count} new messages")
                } else {
                    from.clone()
                };
                notify::show(app, title, subject.clone(), Some(*message_id));
            }
        }
        Event::Trouble {
            account_id,
            problem: Some(problem),
            sign_in: true,
        } => {
            let account = state.with_db(|c| db::store::account(c, *account_id));
            if let Ok(Some(account)) = account {
                notify::show(
                    app,
                    format!("Cannot sign in to {}", account.email),
                    format!("New mail will not arrive until this is fixed. {problem}"),
                    None,
                );
            }
        }
        Event::NotSent { error } => {
            notify::show(app, "Your message was not sent".into(), error.clone(), None)
        }
        Event::Locked => {
            // Compose windows hold decrypted text.
            for (label, window) in app.webview_windows() {
                if label.starts_with("compose-") {
                    window.destroy().ok();
                }
            }
        }
        _ => {}
    }
    if let Event::MailChanged { .. }
    | Event::Trouble { .. }
    | Event::StuckChanged
    | Event::OutboxChanged
    | Event::NotSent { .. }
    | Event::Locked
    | Event::Reset = event
    {
        update_tray(app, state)
            .map_err(|e| log::warn!("updating the tray: {e}"))
            .ok();
    }
    app.emit("backend", &event).ok();
}

/// Returns whether quitting has to wait.
fn finish_sending(app: &AppHandle) -> bool {
    static TRIED: AtomicBool = AtomicBool::new(false);
    let state = app.state::<Arc<AppState>>().inner().clone();
    if !mail::outbox::has_untried(&state) || TRIED.swap(true, Ordering::Relaxed) {
        return false;
    }
    for window in app.webview_windows().into_values() {
        window.hide().ok();
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        mail::outbox::finish(&state).await;
        app.exit(0);
    });
    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    memory::limit_heap();
    // Passing frames through shared memory keeps the GPU driver out of WebKit.
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("the async runtime starts");
    tauri::async_runtime::set(runtime.handle().clone());

    // Several dependencies bring their own TLS backends; pick one for the process.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .ok();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|a| a == "--demo") {
                let state = app.state::<Arc<AppState>>();
                if !state.is_demo() {
                    state
                        .enter_demo()
                        .map_err(|e| log::error!("demo mailbox: {e:#}"))
                        .ok();
                }
            }
            window::show_main(app)
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .register_asynchronous_uri_scheme_protocol("mailbody", |ctx, request, responder| {
            let state = ctx.app_handle().state::<Arc<AppState>>().inner().clone();
            let uri = request.uri().to_string();
            tauri::async_runtime::spawn(async move {
                responder.respond(render::protocol::handle(state, uri).await);
            });
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_status,
            commands::create_store,
            commands::unlock,
            commands::lock,
            commands::set_key_mode,
            commands::discover_account,
            commands::add_account,
            commands::list_accounts,
            commands::remove_account,
            commands::set_signature,
            commands::get_oauth_client,
            commands::set_oauth_client,
            commands::list_folders,
            commands::list_messages,
            commands::unread_count,
            commands::get_conversation,
            commands::conversation_ids,
            commands::get_message,
            commands::sender_icon,
            commands::quote_text,
            commands::unsubscribe,
            commands::set_flag,
            commands::move_messages,
            commands::undo_move,
            commands::block_sender,
            commands::unblock_sender,
            commands::list_blocked,
            commands::trust_images,
            commands::sync_now,
            commands::search_server,
            commands::account_troubles,
            commands::stuck_changes,
            commands::retry_change,
            commands::dismiss_change,
            commands::open_link,
            commands::save_attachment,
            commands::open_attachment,
            commands::pick_files,
            commands::send_message,
            commands::list_outbox,
            commands::send_now,
            commands::withdraw_message,
            commands::pgp_status,
            commands::pgp_create_key,
            commands::pgp_import_file,
            commands::pgp_import_attachment,
            commands::pgp_export_key,
            commands::pgp_mark_verified,
            commands::pgp_retry,
            commands::save_draft,
            commands::discard_draft,
            commands::open_draft,
            commands::open_compose_window,
            commands::take_compose_draft,
            commands::close_window,
            commands::set_window_busy,
            commands::get_stats,
            commands::clear_storage,
            commands::check_update,
            commands::install_update,
            commands::restart_app,
            commands::enter_demo,
            commands::leave_demo,
            commands::install_status,
            commands::install_app,
            commands::uninstall_app,
            commands::get_settings,
            commands::set_settings,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            let state = Arc::new(AppState::new(app.path().app_data_dir()?)?);
            let sink_state = Arc::downgrade(&state);
            let sink_app = handle.clone();
            state.set_sink(Arc::new(move |event| {
                if let Some(state) = sink_state.upgrade() {
                    on_event(&sink_app, &state, event);
                }
            }));
            app.manage(state.clone());
            app.manage(TrayProblem::default());

            let demo = std::env::args().any(|a| a == "--demo");
            if demo {
                state
                    .enter_demo()
                    .map_err(|e| log::error!("demo mailbox: {e:#}"))
                    .ok();
            }
            if demo {
            } else if let Ok(Some(KeyConfig {
                mode: KeyMode::Wallet,
                ..
            })) = KeyConfig::load(&state.data_dir)
            {
                match state.unlock(None) {
                    Ok(()) => {
                        let state = state.clone();
                        tauri::async_runtime::spawn(async move { mail::sync::start_all(&state) });
                    }
                    Err(e) => log::error!("could not open the mail store: {e:#}"),
                }
            }

            tauri::async_runtime::spawn(mail::outbox::run(state.clone()));
            let woken = state.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = wake::watch(woken).await {
                    log::warn!("cannot tell when the computer wakes up: {e:#}");
                }
            });

            let tray_problem = if !tray_available() {
                Some("missing-library".to_string())
            } else {
                build_tray(&handle).err().map(|e| e.to_string())
            };
            if let Some(problem) = &tray_problem {
                log::warn!("no tray icon: {problem}");
            }
            let has_tray = tray_problem.is_none();
            *state.tray_problem.lock().unwrap() = tray_problem;
            if !(has_tray && std::env::args().any(|a| a == "--minimized")) {
                window::create_main(&handle, window::MAIN_PAGE)?;
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building the application");

    app.run(|app, event| match event {
        RunEvent::Exit => app.state::<Arc<AppState>>().remove_temp_files(),
        // Without a code, the last window closed and the tray keeps running.
        RunEvent::ExitRequested {
            code: None, api, ..
        } if app.state::<Arc<AppState>>().has_tray() => api.prevent_exit(),
        RunEvent::ExitRequested { api, code, .. }
            if code != Some(tauri::RESTART_EXIT_CODE) && finish_sending(app) =>
        {
            api.prevent_exit()
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_in_mail_are_not_own_pages() {
        let own = |url: &str| is_own_page("secret", None, &url::Url::parse(url).unwrap());
        assert!(own("tauri://localhost/index.html"));
        assert!(own("mailbody://localhost/secret/1/doc"));
        assert!(!own("mailbody://localhost/guess/1/doc"));
        for link in [
            "https://example.com/",
            "http://localhost/",
            "http://localhost:8080/admin",
            "http://localhost:1420/",
            "mailto:a@example.com",
            "file:///etc/passwd",
        ] {
            assert!(!own(link), "{link}");
        }

        let dev = url::Url::parse("http://localhost:1420").unwrap();
        assert!(is_own_page(
            "secret",
            Some(&dev),
            &dev.join("/compose").unwrap()
        ));
        let other = url::Url::parse("http://localhost:8080/").unwrap();
        assert!(!is_own_page("secret", Some(&dev), &other));
    }

    #[test]
    fn page_policy_lets_link_clicks_reach_the_app() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = config["app"]["security"]["csp"].as_str().unwrap();
        let frames = csp
            .split(';')
            .find_map(|rule| rule.trim().strip_prefix("frame-src "))
            .unwrap();
        for scheme in LINK_SCHEMES {
            assert!(
                frames.split(' ').any(|s| s == format!("{scheme}:")),
                "{scheme}"
            );
        }
    }
}
