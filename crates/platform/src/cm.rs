//! CoreMedia: tiempos y lectura segura de `CMSampleBuffer`.

use crate::cf::string_keyed;
use crate::cv::PixelBuffer;
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved,
    kAudioFormatFlagIsSignedInteger,
};
use objc2_core_foundation::{CFArray, CFBoolean, CFData, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMClock, CMSampleBuffer, CMSyncConvertTime,
    CMTime, CMTimeFlags, kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use std::ffi::c_void;
use std::ptr::NonNull;

/// `CMTimeGetSeconds` en Rust: NaN si no es válido o es indefinido, ±∞ en los infinitos.
pub fn seconds(t: CMTime) -> f64 {
    if !t.flags.contains(CMTimeFlags::Valid) || t.flags.contains(CMTimeFlags::Indefinite) {
        f64::NAN
    } else if t.flags.contains(CMTimeFlags::PositiveInfinity) {
        f64::INFINITY
    } else if t.flags.contains(CMTimeFlags::NegativeInfinity) {
        f64::NEG_INFINITY
    } else if t.timescale == 0 {
        f64::NAN
    } else {
        t.value as f64 / t.timescale as f64
    }
}

/// Segundos que han pasado desde `time` (en el reloj `clock`) según el reloj del sistema.
pub fn host_age_secs(time: CMTime, clock: &CMClock) -> f64 {
    // SAFETY: relojes válidos; las funciones sólo leen y restan tiempos.
    unsafe {
        let host = CMClock::host_time_clock();
        let converted = CMSyncConvertTime(time, clock, &host);
        seconds(host.time().subtract(converted))
    }
}

/// Audio PCM de una muestra, prestado mientras dura la llamada.
pub enum Pcm<'a> {
    /// Float32 en dos planos (izquierda, derecha).
    F32Planar(&'a [f32], &'a [f32]),
    /// Float32 intercalado con `channels` canales.
    F32Interleaved(&'a [f32], usize),
    /// Int16 intercalado con `channels` canales.
    I16Interleaved(&'a [i16], usize),
}

/// Audio PCM de una muestra y su formato.
pub struct AudioPcm<'a> {
    pub frames: usize,
    /// Frecuencia de muestreo (0 si no la declara).
    pub rate: u32,
    pub data: Pcm<'a>,
}

/// No se pudo leer la lista de buffers de audio (CoreMedia `status`, tamaño pedido).
#[derive(Clone, Copy, Debug)]
pub struct AudioReadError {
    pub status: i32,
    pub needed: usize,
}

/// Pide datos alineados a 16 bytes (CoreMedia los copia si no lo están), así
/// que siempre se pueden leer como `f32`/`i16`.
const ALIGN: u32 = kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment;

#[repr(C)]
struct BufferList8 {
    count: u32,
    buffers: [AudioBuffer; 8],
}

/// Lectura segura de `CMSampleBuffer`.
pub trait SampleBufferExt {
    /// Tiempo de presentación.
    fn pts(&self) -> CMTime;
    /// Tiempo de decodificación.
    fn dts(&self) -> CMTime;
    /// Duración.
    fn duration_time(&self) -> CMTime;
    /// Número de muestras.
    fn sample_count(&self) -> usize;
    /// Imagen (vídeo).
    fn image(&self) -> Option<PixelBuffer>;
    /// Bytes de datos (vídeo comprimido o PCM).
    fn data_len(&self) -> usize;
    /// Añade los primeros `len` bytes de datos al final de `out`, sin
    /// inicializar antes la memoria (un fotograma clave puede ocupar cientos de KB).
    fn append_data(&self, out: &mut Vec<u8>, len: usize) -> bool;
    /// Copia todos los datos como float32 (PCM) en `out`.
    fn copy_f32(&self, out: &mut Vec<f32>) -> bool;
    /// ¿Es un fotograma clave? (Sin adjuntos, sí.)
    fn is_keyframe(&self) -> bool;
    /// Átomo de la descripción de formato (`avcC`, `hvcC`…).
    fn format_atom(&self, name: &str) -> Option<Vec<u8>>;
    /// PCM de una muestra de audio en float32 o int16. `Ok(None)` si no hay nada
    /// que leer (sin formato, sin muestras o en un formato no admitido).
    fn audio_pcm<R>(&self, f: impl FnOnce(AudioPcm<'_>) -> R) -> Result<Option<R>, AudioReadError>;
}

impl SampleBufferExt for CMSampleBuffer {
    fn pts(&self) -> CMTime {
        // SAFETY: muestra válida; sólo lee.
        unsafe { self.presentation_time_stamp() }
    }

    fn dts(&self) -> CMTime {
        // SAFETY: muestra válida; sólo lee.
        unsafe { self.decode_time_stamp() }
    }

    fn duration_time(&self) -> CMTime {
        // SAFETY: muestra válida; sólo lee.
        unsafe { self.duration() }
    }

    fn sample_count(&self) -> usize {
        // SAFETY: muestra válida; sólo lee.
        unsafe { self.num_samples() }.max(0) as usize
    }

    fn image(&self) -> Option<PixelBuffer> {
        // SAFETY: muestra válida; devuelve la imagen retenida.
        unsafe { self.image_buffer() }.map(PixelBuffer)
    }

    fn data_len(&self) -> usize {
        // SAFETY: muestra y bloque válidos; sólo leen.
        unsafe { self.data_buffer() }.map_or(0, |block| unsafe { block.data_length() })
    }

    fn append_data(&self, out: &mut Vec<u8>, len: usize) -> bool {
        // SAFETY: muestra válida.
        let Some(block) = (unsafe { self.data_buffer() }) else { return false };
        // SAFETY: bloque válido; se comprueba antes de `reserve` para que una
        // longitud dañada nunca pida memoria absurda.
        if len > unsafe { block.data_length() } {
            return false;
        }
        out.reserve(len);
        let start = out.len();
        if !copy_block(&block, out.spare_capacity_mut().as_mut_ptr().cast(), len) {
            return false;
        }
        // SAFETY: `reserve` garantiza `len` bytes libres tras `start`, y
        // CMBlockBufferCopyDataBytes los ha escrito todos (devolvió éxito).
        unsafe { out.set_len(start + len) };
        true
    }

    fn copy_f32(&self, out: &mut Vec<f32>) -> bool {
        out.clear();
        // SAFETY: muestra válida.
        let Some(block) = (unsafe { self.data_buffer() }) else { return false };
        // SAFETY: bloque válido; sólo lee.
        let count = unsafe { block.data_length() } / 4;
        if count == 0 {
            return true;
        }
        out.reserve(count);
        if !copy_block(&block, out.spare_capacity_mut().as_mut_ptr().cast(), count * 4) {
            return false;
        }
        // SAFETY: `reserve` garantiza `count` elementos `f32` libres desde 0, y
        // `copy_block` ha escrito `count * 4` bytes.
        unsafe { out.set_len(count) };
        true
    }

    fn is_keyframe(&self) -> bool {
        // SAFETY: muestra válida; no crea el array si no existe.
        let Some(array) = (unsafe { self.sample_attachments_array(false) }) else { return true };
        // SAFETY: misma representación; `CFType` admite cualquier elemento y se
        // comprueba su tipo con `downcast`.
        let array = unsafe { &*(&*array as *const CFArray as *const CFArray<CFType>) };
        let Some(first) = array.get(0) else { return true };
        let Ok(attachments) = first.downcast::<CFDictionary>() else { return true };
        match string_keyed(&attachments).get(crate::consts::kCMSampleAttachmentKey_NotSync()) {
            Some(value) => value.downcast_ref::<CFBoolean>().is_some_and(|b| !b.as_bool()),
            None => true,
        }
    }

    fn format_atom(&self, name: &str) -> Option<Vec<u8>> {
        // SAFETY: muestra válida; la descripción se devuelve retenida.
        let desc = unsafe { self.format_description() }?;
        // SAFETY: descripción válida y clave constante del framework.
        let atoms = unsafe { desc.extension(kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms) }?;
        let atoms = atoms.downcast::<CFDictionary>().ok()?;
        let key = CFString::from_str(name);
        let data = string_keyed(&atoms).get(&key)?.downcast::<CFData>().ok()?;
        Some(data.to_vec())
    }

    fn audio_pcm<R>(&self, f: impl FnOnce(AudioPcm<'_>) -> R) -> Result<Option<R>, AudioReadError> {
        // SAFETY: muestra válida; la descripción se devuelve retenida.
        let Some(format) = (unsafe { self.format_description() }) else { return Ok(None) };
        // SAFETY: descripción válida; el puntero devuelto vive lo que ella.
        let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref() };
        let Some(asbd) = asbd.copied() else { return Ok(None) };
        let frames = self.sample_count();
        if frames == 0 {
            return Ok(None);
        }
        let channels = asbd.mChannelsPerFrame as usize;
        let is_float = asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0;
        let is_int = asbd.mFormatFlags & kAudioFormatFlagIsSignedInteger != 0;
        let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
        let bits = asbd.mBitsPerChannel;
        let rate = asbd.mSampleRate as u32;

        // CoreMedia exige que el tamaño indicado sea exactamente el que necesita la
        // lista (con uno mayor devuelve kCMSampleBufferError_ArrayTooSmall, -12737):
        // se consulta primero y se usa ese.
        let mut needed = 0usize;
        // SAFETY: sólo se pide el tamaño (sin lista ni bloque de salida).
        let status = unsafe {
            self.audio_buffer_list_with_retained_block_buffer(
                &mut needed,
                std::ptr::null_mut(),
                0,
                None,
                None,
                ALIGN,
                std::ptr::null_mut(),
            )
        };
        if status != 0 || needed == 0 || needed > size_of::<BufferList8>() {
            return Err(AudioReadError { status, needed });
        }
        let mut list = BufferList8 {
            count: 0,
            buffers: [AudioBuffer { mNumberChannels: 0, mDataByteSize: 0, mData: std::ptr::null_mut() }; 8],
        };
        let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
        // SAFETY: `list` tiene sitio para `needed` bytes (comprobado arriba) y
        // `block` recibe el bloque retenido que mantiene vivos los datos.
        let status = unsafe {
            self.audio_buffer_list_with_retained_block_buffer(
                std::ptr::null_mut(),
                (&raw mut list).cast::<AudioBufferList>(),
                needed,
                None,
                None,
                ALIGN,
                &mut block,
            )
        };
        // SAFETY: con éxito, `block` llega retenido (+1); se suelta al salir.
        let _keep = NonNull::new(block).map(|b| unsafe { CFRetained::from_raw(b) });
        if status != 0 {
            return Err(AudioReadError { status, needed });
        }
        let buffers = &list.buffers[..(list.count as usize).min(8)];
        let Some(first) = buffers.first() else { return Ok(None) };

        // Cada buffer como slice de `T`, con como mucho `max` elementos (`None`
        // si no hay datos o, pese a `ALIGN`, no están alineados).
        fn slice<T>(buffer: &AudioBuffer, max: usize) -> Option<&[T]> {
            let ptr = NonNull::new(buffer.mData.cast::<T>())?;
            if ptr.as_ptr().align_offset(align_of::<T>()) != 0 {
                return None;
            }
            let len = (buffer.mDataByteSize as usize / size_of::<T>()).min(max);
            // SAFETY: CoreMedia da `mDataByteSize` bytes válidos en `mData`, que
            // mantiene vivos `_keep` (y la muestra) mientras dura el préstamo.
            Some(unsafe { std::slice::from_raw_parts(ptr.as_ptr(), len) })
        }

        if is_float && bits == 32 {
            if planar && buffers.len() >= 2 && !buffers[1].mData.is_null() {
                let (Some(left), Some(right)) = (slice::<f32>(first, frames), slice::<f32>(&buffers[1], frames)) else {
                    return Ok(None);
                };
                let frames = left.len().min(right.len());
                let data = Pcm::F32Planar(&left[..frames], &right[..frames]);
                return Ok(Some(f(AudioPcm { frames, rate, data })));
            }
            let ch = if planar { 1 } else { channels.max(1) };
            let Some(data) = slice::<f32>(first, frames.saturating_mul(ch)) else { return Ok(None) };
            let frames = data.len() / ch;
            let data = Pcm::F32Interleaved(&data[..frames * ch], ch);
            Ok(Some(f(AudioPcm { frames, rate, data })))
        } else if is_int && bits == 16 {
            let ch = if planar { 1 } else { channels.max(1) };
            let Some(data) = slice::<i16>(first, frames.saturating_mul(ch)) else { return Ok(None) };
            let frames = data.len() / ch;
            let data = Pcm::I16Interleaved(&data[..frames * ch], ch);
            Ok(Some(f(AudioPcm { frames, rate, data })))
        } else {
            Ok(None)
        }
    }
}

/// Copia `len` bytes desde el principio del bloque a `dst`.
fn copy_block(block: &CMBlockBuffer, dst: *mut c_void, len: usize) -> bool {
    let Some(dst) = NonNull::new(dst) else { return len == 0 };
    // SAFETY: bloque válido; sólo lee.
    if len > unsafe { block.data_length() } {
        return false;
    }
    // SAFETY: `dst` apunta a `len` bytes escribibles (lo garantiza el que
    // llama con un slice de ese tamaño) y el bloque tiene al menos `len`.
    unsafe { block.copy_data_bytes(0, len, dst) == 0 }
}
