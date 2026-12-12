use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use zbus::{Connection, Proxy};

use crate::state::{AppState, SyncCmd};

const NETWORK_CONNECTED: u32 = 70;

/// Reconnects after the computer wakes up or finds a network, because the old
/// connections are usually dead by then.
pub async fn watch(state: Arc<AppState>) -> Result<()> {
    let bus = Connection::system().await?;
    let login = Proxy::new(
        &bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let network = Proxy::new(
        &bus,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
    )
    .await?;
    let woke_up = login
        .receive_signal("PrepareForSleep")
        .await?
        .map(|signal| matches!(signal.body().deserialize(), Ok(false)));
    let got_online = network
        .receive_signal("StateChanged")
        .await?
        .map(|signal| matches!(signal.body().deserialize(), Ok(NETWORK_CONNECTED)));

    let mut signals = futures::stream::select(woke_up, got_online);
    while let Some(reconnect) = signals.next().await {
        if reconnect {
            state.send_to_all_syncers(|| SyncCmd::Reconnect);
        }
    }
    Ok(())
}
