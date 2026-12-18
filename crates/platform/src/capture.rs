//! Captura de pantallas y ventanas con Windows.Graphics.Capture.
//!
//! Los frames llegan como texturas BGRA del dispositivo D3D11 compartido; se
//! copian en la GPU a una reserva propia (así el frame de WGC vuelve enseguida
//! a su pool) y se entregan como [`PixelBuffer`] de la GPU.

use crate::frame::PixelBuffer;
use std::time::Instant;

/// Una pantalla. `uuid` identifica el monitor aunque cambie su posición o su
/// handle (ruta del dispositivo); `id` es un número derivado de ella.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub id: u32,
    pub uuid: String,
    /// Nombre del monitor («DELL U2723QE»).
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Una ventana de nivel superior visible.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// El HWND (cabe en 32 bits en Windows de 64).
    pub id: u32,
    pub title: String,
    /// Nombre de la aplicación (descripción del ejecutable o su nombre).
    pub app: String,
    pub pid: u32,
    pub width: u32,
    pub height: u32,
}

/// Windows.Graphics.Capture está disponible (Windows 10 1903 o posterior).
pub fn supported() -> bool {
    false
}

/// Pantallas conectadas, la principal primero.
pub fn displays() -> Vec<Display> {
    Vec::new()
}

/// Ventanas que se pueden capturar (visibles, no herramientas ni la propia app).
pub fn windows() -> Vec<Window> {
    Vec::new()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Display { id: u32, cursor: bool },
    Window { id: u32, cursor: bool },
}

/// Captura en marcha. Al soltarla se cierra la sesión.
pub struct ScreenStream {
    _private: (),
}

impl ScreenStream {
    /// Empieza a capturar `target` (como mucho `max_fps` frames por segundo:
    /// los demás se descartan). `on_frame` recibe cada frame y su instante, en
    /// un hilo del sistema.
    pub fn start(target: &Target, max_fps: u32, on_frame: impl Fn(PixelBuffer, Instant) + Send + Sync + 'static) -> Result<Self, String> {
        let _ = (target, max_fps, on_frame);
        Err("Windows.Graphics.Capture no implementado".into())
    }

    /// Cambia el límite de frames por segundo.
    pub fn set_max_fps(&self, fps: u32) {
        let _ = fps;
    }

    /// El sistema cerró la captura (ventana cerrada, pantalla desconectada).
    pub fn closed(&self) -> bool {
        true
    }

    /// Cuándo llegó el último frame (WGC sólo entrega frames cuando cambia la
    /// imagen: una pantalla quieta no manda nada). `None` si aún no ha llegado ninguno.
    pub fn last_frame(&self) -> Option<Instant> {
        None
    }
}
