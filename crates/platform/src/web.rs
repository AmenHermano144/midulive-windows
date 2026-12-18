//! Páginas web fuera de pantalla con WebView2 (fuentes de navegador).
//!
//! Cada página vive en una ventana oculta de su propio hilo (WebView2 exige un
//! hilo STA con bucle de mensajes) y se captura a los fps pedidos con fondo
//! transparente.

use crate::frame::PixelBuffer;

/// WebView2 Runtime instalado (viene con Windows 11 y con Edge en Windows 10).
pub fn available() -> bool {
    false
}

/// Una página abierta. Al soltarla se cierra (y su proceso de render).
pub struct WebPage {
    _private: (),
}

impl WebPage {
    /// Abre `url` a `width`×`height` px con `css` inyectado en cada carga y
    /// entrega una captura BGRA premultiplicada por frame a `on_frame`.
    pub fn open(url: &str, width: u32, height: u32, css: &str, fps: u32, on_frame: impl Fn(PixelBuffer) + Send + Sync + 'static) -> Result<Self, String> {
        let _ = (url, width, height, css, fps, on_frame);
        Err("WebView2 no implementado".into())
    }

    /// Captura (o deja de capturar) frames: sin nadie que los use no se gasta GPU.
    pub fn set_awake(&self, awake: bool) {
        let _ = awake;
    }

    /// Vuelve a cargar la página.
    pub fn reload(&self) {}

    /// El proceso de render de la página murió.
    pub fn crashed(&self) -> bool {
        false
    }

    /// Frames entregados desde que se abrió.
    pub fn frames(&self) -> u64 {
        0
    }
}
