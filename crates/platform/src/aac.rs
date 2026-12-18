//! Codificador AAC-LC con el MFT de Media Foundation.

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos.
pub struct AacEncoder {
    _private: (),
}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    /// Si `output_rate` no es `sample_rate`, se convierte la frecuencia.
    pub fn new(sample_rate: u32, output_rate: u32, channels: u32, frames_per_packet: u32, bitrate_bps: u32) -> Result<Self, i32> {
        let _ = (sample_rate, output_rate, channels, frames_per_packet, bitrate_bps);
        Err(-1)
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        0
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve el paquete AAC crudo, o `None` si el codificador aún lo retiene.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let _ = pcm;
        Err(-1)
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {}
}
