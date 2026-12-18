//! Fuente de navegador: una página web (WebView2) fuera de pantalla cuya
//! imagen se captura en la GPU, con transparencia, a los fps de la fuente.
//!
//! Sólo existe mientras alguna escena que se ve la usa (la sesión de captura se
//! crea y se suelta como las demás) y la página sólo se despierta mientras algo
//! consume frames: el preview está visible o hay emisión o grabación. Windows
//! sólo entrega un frame cuando la página cambia, así que una quieta no cuesta
//! nada ni hace recomponer la escena.

use super::capture::FrameSlot;
use crate::config::BrowserSource;
use platform::web::WebPage;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Entre dos reaperturas de una página cuyo proceso murió; si tras rehacerla
/// sigue sin dibujarse, cada vez se espera el doble (hasta `RECREATE_MAX`).
const RECREATE_EVERY: Duration = Duration::from_secs(2);
const RECREATE_MAX: Duration = Duration::from_secs(300);

/// Sesión de captura de una página. Al soltarla se cierra la página.
pub struct BrowserCapture {
    stop: Arc<AtomicBool>,
}

impl BrowserCapture {
    /// `active`: hay alguien consumiendo frames (preview visible o emisión).
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (source, stop2) = (source.clone(), stop.clone());
        let spawned = std::thread::Builder::new().name("midulive-browser".into()).spawn(move || {
            run(&source, &slot, &active, &stop2);
        });
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo de la fuente de navegador: {e}");
        }
        Self { stop }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        // El hilo cierra la página al verlo (cerrarla puede tardar un poco).
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(source: &BrowserSource, slot: &Arc<FrameSlot>, active: &AtomicBool, stop: &AtomicBool) {
    let host = host_of(&source.url).to_string();
    let Some(url) = source.resolved_url() else {
        log::warn!("URL no válida en una fuente de navegador de {host}");
        return;
    };
    let (w, h) = (source.width.clamp(16, 4096), source.height.clamp(16, 4096));
    let fps = source.fps.clamp(1, 60);
    let mut wait = RECREATE_EVERY;
    let mut drawn_before = None;
    while !stop.load(Ordering::Relaxed) {
        let publish = slot.clone();
        let page = match WebPage::open(&url, w, h, &source.css, fps, move |frame| publish.publish(frame)) {
            Ok(page) => page,
            Err(e) => {
                log::warn!("No se pudo abrir la fuente de navegador de {host}: {e}");
                if !super::sys::sleep_unless(stop, wait) {
                    return;
                }
                wait = (wait * 2).min(RECREATE_MAX);
                continue;
            }
        };
        let opened = Instant::now();
        let mut awake = true;
        while !stop.load(Ordering::Relaxed) && !page.crashed() {
            std::thread::sleep(Duration::from_millis(100));
            // Sin consumidores (ventana oculta y sin emisión) la página se duerme.
            let consuming = active.load(Ordering::Relaxed);
            if consuming != awake {
                awake = consuming;
                page.set_awake(consuming);
            }
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Si la anterior tampoco llegó a dibujar nada, se espera más antes de reintentar.
        let drawn = page.frames();
        wait = if drawn_before == Some(0) && drawn == 0 { (wait * 2).min(RECREATE_MAX) } else { RECREATE_EVERY };
        drawn_before = Some(drawn);
        log::warn!(
            "La fuente de navegador de {host} cerró su proceso web tras {:.0} s: se vuelve a abrir",
            opened.elapsed().as_secs_f64()
        );
        drop(page);
        if !super::sys::sleep_unless(stop, wait) {
            return;
        }
    }
}

/// Sólo el servidor de una URL: las de los overlays llevan su clave en la ruta
/// o en los parámetros, y el registro no debe guardarla.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::host_of;

    #[test]
    fn logs_never_keep_an_overlay_key() {
        assert_eq!(host_of("https://streamlabs.com/alert-box/v3/SECRET?x=1"), "streamlabs.com");
        assert_eq!(host_of("file:///C:/Users/me/chat.html"), "");
        assert_eq!(host_of("localhost:3000/overlay#k"), "localhost:3000");
    }
}
