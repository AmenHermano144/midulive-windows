//! Segmentación de personas (quitar el fondo de la cámara) con Windows ML.

use crate::frame::PixelBuffer;

/// Calcula la máscara de la persona de cada frame.
pub struct PersonSegmenter {
    _private: (),
}

impl PersonSegmenter {
    /// `fast`: modelo ligero (en directo); si no, el de más calidad.
    pub fn new(fast: bool) -> Option<Self> {
        let _ = fast;
        None
    }

    /// Máscara (`GRAY8`, 255 = persona) de `frame`, a la resolución del modelo.
    pub fn segment(&self, frame: &PixelBuffer) -> Result<Option<PixelBuffer>, String> {
        let _ = frame;
        Err("Windows ML no implementado".into())
    }
}

/// Hay modelo y Windows ML para quitar el fondo.
pub fn available() -> bool {
    false
}
