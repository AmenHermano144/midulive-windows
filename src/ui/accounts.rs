//! Lo común a las cuentas de Twitch y YouTube en la interfaz.

use crate::i18n::tr;
use anyhow::anyhow;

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
