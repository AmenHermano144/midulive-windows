//! Audio con WASAPI: micrófonos (captura) y el sonido del ordenador (loopback
//! del dispositivo de salida predeterminado).
//!
//! Las muestras se entregan siempre como PCM float32 intercalado a la
//! frecuencia y canales pedidos (WASAPI convierte con
//! `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`), con el instante en que se capturaron.

use std::sync::Arc;
use std::time::Instant;

/// Un dispositivo de captura. `id` es el id de endpoint de WASAPI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// Un bloque de audio capturado.
pub struct AudioPacket<'a> {
    /// PCM float32 intercalado (`frames * channels` muestras).
    pub data: &'a [f32],
    pub frames: usize,
    pub channels: usize,
    pub rate: u32,
    /// Cuándo se capturó la primera muestra (reloj de `Instant`).
    pub captured: Instant,
    /// WASAPI marcó el bloque como silencio (`AUDCLNT_BUFFERFLAGS_SILENT`).
    pub silent: bool,
    /// Hubo un hueco antes de este bloque (`AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`).
    pub discontinuity: bool,
}

/// Quien recibe el audio, en el hilo de captura: debe volver enseguida.
pub trait AudioSink: Send + Sync + 'static {
    fn audio(&self, packet: &AudioPacket<'_>);
}

/// Micrófonos activos.
pub fn list_inputs() -> Vec<Device> {
    Vec::new()
}

/// El micrófono predeterminado de Windows (rol de comunicaciones no: consola).
pub fn default_input() -> Option<Device> {
    None
}

/// El id de `id` si está conectado; con `None`, el del predeterminado.
pub fn connected_input_id(id: Option<&str>) -> Option<String> {
    let _ = id;
    None
}

/// Captura en marcha. Al soltarla se detiene (y espera a su hilo).
pub struct AudioCapture {
    _private: (),
}

impl AudioCapture {
    /// Abre el micrófono `id` (o el predeterminado) a `rate` Hz y `channels` canales.
    pub fn microphone(id: Option<&str>, rate: u32, channels: u32, sink: Arc<dyn AudioSink>) -> Result<Self, String> {
        let _ = (id, rate, channels, sink);
        Err("WASAPI no implementado".into())
    }

    /// Captura lo que suena en la salida predeterminada (loopback). Sigue al
    /// predeterminado si cambia.
    pub fn loopback(rate: u32, channels: u32, sink: Arc<dyn AudioSink>) -> Result<Self, String> {
        let _ = (rate, channels, sink);
        Err("WASAPI no implementado".into())
    }

    /// El hilo de captura sigue vivo y sin error.
    pub fn is_running(&self) -> bool {
        false
    }

    /// El dispositivo abierto sigue presente y activo.
    pub fn device_connected(&self) -> bool {
        false
    }

    /// Id del endpoint abierto.
    pub fn device_id(&self) -> String {
        String::new()
    }
}
