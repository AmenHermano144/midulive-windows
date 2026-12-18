//! Inicialización de COM y de Media Foundation.

use std::cell::Cell;
use std::sync::OnceLock;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

thread_local! {
    static COM_READY: Cell<bool> = const { Cell::new(false) };
}

/// Une el hilo actual al apartamento multihilo (MTA) de COM, una vez por hilo.
/// Si el hilo ya estaba en un STA (el de la interfaz), se queda en él: las
/// APIs que se usan aquí son libres de hilo y funcionan desde ambos.
pub fn ensure_mta() {
    // Si el último hilo del MTA termina, COM destruye el apartamento y los
    // objetos cacheados (WIC, Media Foundation, WinRT) quedan colgando: se
    // mantiene vivo durante todo el proceso.
    static KEEP_ALIVE: OnceLock<()> = OnceLock::new();
    KEEP_ALIVE.get_or_init(|| {
        // SAFETY: sin punteros propios; la cookie no se libera nunca a propósito.
        if let Err(e) = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() } {
            log::warn!("COM: no se pudo mantener vivo el MTA: {e}");
        }
    });
    COM_READY.with(|ready| {
        if ready.get() {
            return;
        }
        // SAFETY: sin punteros; RPC_E_CHANGED_MODE (ya en STA) no es un error para nosotros.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        ready.set(true);
    });
}

/// Arranca Media Foundation una vez por proceso. `false` si no está disponible
/// (ediciones N de Windows sin el Media Feature Pack).
pub fn media_foundation() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    ensure_mta();
    *STARTED.get_or_init(|| {
        // SAFETY: sin punteros; se llama una sola vez y nunca se apaga (vive lo que el proceso).
        match unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            Ok(()) => true,
            Err(e) => {
                log::error!("Media Foundation no está disponible: {e}");
                false
            }
        }
    })
}
