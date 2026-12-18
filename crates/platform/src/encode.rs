//! Codificador de vídeo H.264 / HEVC con Media Foundation.
//!
//! Por hardware usa el MFT del fabricante (NVENC, AMF, Quick Sync) con el
//! dispositivo D3D11 compartido: las salidas NV12 del compositor entran sin
//! copias. Por software, el codificador H.264 de Microsoft (lee el frame a memoria).
//!
//! Los paquetes salen en formato AVCC/HVCC (NAL con longitud de 4 bytes, sin
//! los conjuntos de parámetros) y, en cada keyframe, el registro
//! `avcC`/`hvcC` con los SPS/PPS(/VPS) vigentes, listos para FLV y MP4.

use crate::frame::PixelBuffer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Baseline,
    Main,
    High,
}

#[derive(Clone, Debug)]
pub struct EncoderOptions {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub codec: Codec,
    /// Exige el codificador de la GPU (si no hay, falla); `false`: el de software.
    pub hardware: bool,
    /// Perfil H.264 (HEVC siempre Main).
    pub profile: Profile,
    /// Bitrate constante; si no, medio con pico `peak_factor` × bitrate.
    pub cbr: bool,
    pub peak_factor: f32,
    /// Calidad constante (0.0..=1.0) en vez de bitrate, si el codificador la admite.
    pub quality: Option<f32>,
    /// Baja latencia (directo): sin frames B ni anticipación.
    pub real_time: bool,
    /// Keyframe como mucho cada tantos frames si no se pide ninguno antes.
    pub max_keyframe_interval: u32,
}

/// Un frame codificado.
pub struct Packet<'a> {
    /// NAL en formato AVCC/HVCC (longitud big-endian de 4 bytes).
    pub data: &'a [u8],
    pub pts_ms: i64,
    pub dts_ms: i64,
    pub keyframe: bool,
    /// Registro `avcC` / `hvcC` (en los keyframes).
    pub config: Option<&'a [u8]>,
}

/// ¿Hay codificador para `codec` (por hardware si `hardware`)?
pub fn available(codec: Codec, hardware: bool) -> bool {
    let _ = (codec, hardware);
    false
}

/// Una sesión de codificación. Al soltarla se vacía (entrega lo pendiente) y se cierra.
pub struct VideoEncoder {
    _private: (),
}

impl VideoEncoder {
    /// `output` recibe cada paquete (o el HRESULT de un fallo) en el hilo del
    /// codificador, en orden de decodificación.
    pub fn new(options: &EncoderOptions, output: impl Fn(Result<Packet<'_>, i32>) + Send + Sync + 'static) -> Result<Self, String> {
        let _ = (options, output);
        Err("Media Foundation no implementado".into())
    }

    /// Envía un frame NV12 (de cualquier tamaño: se escala en la GPU al de la
    /// sesión). Devuelve el HRESULT si el codificador lo rechaza.
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64, keyframe: bool) -> Result<(), i32> {
        let _ = (frame, pts_ms, duration_ms, keyframe);
        Err(-1)
    }

    /// Cambia el bitrate en marcha.
    pub fn set_bitrate(&self, bps: u32) -> bool {
        let _ = bps;
        false
    }

    /// ¿Codifica la GPU? (`None`: no se sabe).
    pub fn hardware(&self) -> Option<bool> {
        None
    }

    /// Nombre del MFT («NVIDIA H.264 Encoder MFT»).
    pub fn name(&self) -> &str {
        ""
    }

    /// Simula que el sistema pierde la sesión (pruebas): los envíos siguientes fallan.
    pub fn invalidate(&self) {}
}
