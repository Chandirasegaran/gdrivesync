//! Desktop notifications and the metered-network check.

use std::collections::HashMap;

use zbus::zvariant::Value;

pub async fn notify(summary: &str, body: &str) {
    let result = async {
        let bus = zbus::Connection::session().await?;
        let hints: HashMap<&str, Value> = HashMap::new();
        bus.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &("gdrive", 0u32, gds_core::APP_ID, summary, body, Vec::<&str>::new(), hints, -1i32),
        )
        .await?;
        zbus::Result::Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::debug!("notification not shown: {e}");
    }
}

/// False when NetworkManager is absent.
pub async fn network_is_metered() -> bool {
    let value = async {
        let bus = zbus::Connection::system().await?;
        let proxy = zbus::Proxy::new(
            &bus,
            "org.freedesktop.NetworkManager",
            "/org/freedesktop/NetworkManager",
            "org.freedesktop.NetworkManager",
        )
        .await?;
        proxy.get_property::<u32>("Metered").await
    }
    .await;
    // 1 = yes, 3 = guessed yes.
    matches!(value, Ok(1 | 3))
}
