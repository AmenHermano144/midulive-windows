//! Lo común a las cuentas de Twitch y YouTube en la interfaz.

use crate::i18n::tr;
use anyhow::anyhow;
use gpui_kit::*;

/// Ejecuta `f` en un hilo propio llamado `name` (las peticiones HTTP bloquean)
/// y espera su resultado.
pub(super) async fn blocking_named<T: Send + 'static>(
    name: &'static str,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new().name(name.into()).spawn(move || {
        let _ = tx.send_blocking(f());
    })?;
    rx.recv().await.map_err(|_| anyhow!(tr("La petición se interrumpió", "The request was interrupted")))?
}

/// Aviso para `set_on_refresh`: guarda en la configuración los tokens que
/// renueva un hilo de fondo mientras `alive` diga que la sesión es la misma.
/// Se guardan enseguida porque en Twitch el refresh token sólo vale una vez.
pub(super) fn store_refreshes<T: 'static>(
    cx: &mut Context<T>,
    alive: impl Fn(&T) -> bool + 'static,
    store: fn(&T, &mut App, String, String),
) -> impl Fn(String, String) + Send + Sync + 'static {
    let (refresh_tx, refresh_rx) = async_channel::bounded::<(String, String)>(8);
    cx.spawn(async move |this, cx| {
        while let Ok((access, refresh)) = refresh_rx.recv().await {
            let stored = this
                .update(cx, |this, cx| {
                    if !alive(this) {
                        return false;
                    }
                    store(this, cx, access, refresh);
                    true
                })
                .unwrap_or(false);
            if !stored {
                break;
            }
        }
    })
    .detach();
    move |access, refresh| {
        let _ = refresh_tx.try_send((access, refresh));
    }
}
