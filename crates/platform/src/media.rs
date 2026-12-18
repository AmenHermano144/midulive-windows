//! Lectura de archivos de vídeo con Media Foundation (`IMFSourceReader`):
//! imagen NV12 decodificada (por hardware si se puede) y audio PCM float32.

use crate::frame::PixelBuffer;
use std::time::Duration;

/// Un archivo de vídeo abierto (sólo metadatos).
pub struct MediaFile {
    _private: (),
}

/// Un frame decodificado y su tiempo de presentación en el archivo.
pub struct VideoSample {
    pub pts: Duration,
    pub frame: PixelBuffer,
}

/// Un bloque de audio decodificado: PCM float32 intercalado.
pub struct AudioSample {
    pub pts: Duration,
    pub frames: usize,
    pub data: Vec<f32>,
}

impl MediaFile {
    pub fn open(path: &str) -> Result<Self, String> {
        let _ = path;
        Err("Media Foundation no implementado".into())
    }

    /// Duración en segundos (0 si no se conoce).
    pub fn duration_secs(&self) -> f64 {
        0.0
    }

    pub fn has_audio(&self) -> bool {
        false
    }

    /// Tamaño de la imagen tal como se ve (ya girada) y giro en grados (0, 90, 180, 270).
    pub fn video_geometry(&self) -> Option<((u32, u32), u32)> {
        None
    }

    /// Lector desde `start`, con imagen sólo si `with_video`, y el audio a
    /// `audio_rate` Hz y `channels` canales.
    pub fn reader(&self, start: Duration, with_video: bool, audio_rate: u32, channels: u32) -> Result<Reader, String> {
        let _ = (start, with_video, audio_rate, channels);
        Err("Media Foundation no implementado".into())
    }
}

/// Una pasada por el archivo.
pub struct Reader {
    _private: (),
}

impl Reader {
    pub fn has_audio(&self) -> bool {
        false
    }

    /// El siguiente frame (bloquea hasta decodificarlo); `None` al acabar.
    pub fn next_video(&self) -> Option<VideoSample> {
        None
    }

    /// El siguiente bloque de audio; `None` al acabar.
    pub fn next_audio(&self) -> Option<AudioSample> {
        None
    }

    /// El error de lectura, si lo hubo.
    pub fn finish(&self) -> Option<String> {
        None
    }
}
