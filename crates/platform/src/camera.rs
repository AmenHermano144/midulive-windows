//! Cámaras con Media Foundation (`IMFSourceReader` sobre el dispositivo).
//!
//! Cada frame llega como un [`PixelBuffer`] NV12 en memoria (rango vídeo),
//! convertido por Media Foundation si la cámara entrega YUY2 o MJPEG.

use crate::frame::PixelBuffer;
use std::time::Instant;

pub use crate::audio::Device;

/// Cámaras conectadas. `id` es el enlace simbólico del dispositivo.
pub fn list_cameras() -> Vec<Device> {
    Vec::new()
}

/// El id de `id` si está conectada; con `None`, el de la primera cámara.
pub fn connected_camera_id(id: Option<&str>) -> Option<String> {
    let _ = id;
    None
}

/// Captura de una cámara. Al soltarla se detiene y se cierra el dispositivo.
pub struct CameraCapture {
    _private: (),
}

impl CameraCapture {
    /// Abre la cámara `id` (o la primera). Elige el modo más cercano a
    /// `max_height` líneas y `fps` sin pasarse (como mucho 1080p si no se pide
    /// más) y llama a `on_frame` con cada frame y su instante de captura, en
    /// el hilo de lectura.
    pub fn open(
        id: Option<&str>,
        max_height: u32,
        fps: u32,
        on_frame: impl Fn(PixelBuffer, Instant) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let _ = (id, max_height, fps, on_frame);
        Err("cámara no implementada".into())
    }

    /// Reanuda la lectura (tras `stop`).
    pub fn start(&self) {}

    /// Deja de leer frames sin cerrar el dispositivo.
    pub fn stop(&self) {}

    pub fn is_running(&self) -> bool {
        false
    }

    pub fn device_connected(&self) -> bool {
        false
    }

    pub fn device_id(&self) -> String {
        String::new()
    }
}
