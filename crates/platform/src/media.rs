//! Lectura de archivos de vídeo con Media Foundation (`IMFSourceReader`):
//! imagen NV12 decodificada (por hardware si se puede) y audio PCM float32.
//!
//! Cada pasada usa dos lectores, uno por pista: así leer una nunca obliga a
//! acumular sin límite las muestras de la otra. La imagen sale tal como la
//! entrega el decodificador (sin girar): el giro lo indica
//! [`MediaFile::video_geometry`] y lo aplica quien la dibuja.

use crate::d3d::{Gpu, Surface, gpu};
use crate::frame::{BufferPool, ColorMatrix, NV12_FULL, NV12_VIDEO, PixelBuffer, PixelBufferMut};
use parking_lot::Mutex;
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows_core::{GUID, HSTRING, Interface};

const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO_STREAM: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
/// Unidades de los tiempos de Media Foundation por segundo (100 ns).
const TICKS_PER_SEC: i64 = 10_000_000;

/// Un archivo de vídeo abierto (sólo metadatos).
pub struct MediaFile {
    path: String,
    duration: f64,
    has_audio: bool,
    geometry: Option<((u32, u32), u32)>,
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

fn mf_error(context: &str, e: &windows_core::Error) -> String {
    format!("Media Foundation ({context}): {}", e.message())
}

fn started() -> Result<(), String> {
    crate::com::ensure_mta();
    if crate::com::media_foundation() { Ok(()) } else { Err("Media Foundation no está disponible en este sistema".into()) }
}

fn ticks_to_duration(ticks: i64) -> Duration {
    Duration::from_nanos(u64::try_from(ticks).unwrap_or(0).saturating_mul(100))
}

fn duration_to_ticks(time: Duration) -> i64 {
    i64::try_from(time.as_nanos() / 100).unwrap_or(i64::MAX)
}

/// Un atributo de 64 bits con dos mitades de 32 (tamaños, fracciones).
fn pair(attributes: &IMFAttributes, key: &GUID) -> Option<(u32, u32)> {
    // SAFETY: lectura de un atributo con una clave válida.
    let packed = unsafe { attributes.GetUINT64(key) }.ok()?;
    Some(((packed >> 32) as u32, packed as u32))
}

fn uint32(attributes: &IMFAttributes, key: &GUID) -> Option<u32> {
    // SAFETY: lectura de un atributo con una clave válida.
    unsafe { attributes.GetUINT32(key) }.ok()
}

/// Zona visible (x, y, ancho, alto) de un tipo de vídeo, dentro del tamaño del frame.
fn aperture(media_type: &IMFAttributes, frame: (u32, u32)) -> (u32, u32, u32, u32) {
    for key in [&MF_MT_MINIMUM_DISPLAY_APERTURE, &MF_MT_GEOMETRIC_APERTURE] {
        let mut area = MFVideoArea::default();
        // SAFETY: el búfer es una `MFVideoArea` propia y la llamada no escribe
        // más de su tamaño (falla si el blob es mayor).
        let ok = unsafe {
            let bytes = std::slice::from_raw_parts_mut(std::ptr::from_mut(&mut area).cast::<u8>(), size_of::<MFVideoArea>());
            media_type.GetBlob(key, bytes, None).is_ok()
        };
        let (x, y) = (i32::from(area.OffsetX.value), i32::from(area.OffsetY.value));
        let (w, h) = (area.Area.cx, area.Area.cy);
        if !ok || x < 0 || y < 0 || w <= 0 || h <= 0 {
            continue;
        }
        let (x, y, w, h) = (x as u32, y as u32, w as u32, h as u32);
        if x.saturating_add(w) <= frame.0 && y.saturating_add(h) <= frame.1 {
            return (x, y, w, h);
        }
    }
    (0, 0, frame.0, frame.1)
}

/// Un `PROPVARIANT` con una posición (VT_I8) para `SetCurrentPosition`.
fn position(ticks: i64) -> PROPVARIANT {
    let mut value = PROPVARIANT::default();
    // SAFETY: se escribe la variante VT_I8 de una unión recién puesta a cero;
    // no tiene recursos que liberar.
    unsafe {
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_I8;
        inner.Anonymous.hVal = ticks;
    }
    value
}

fn source_reader(path: &str, attributes: Option<&IMFAttributes>) -> windows_core::Result<IMFSourceReader> {
    let url = HSTRING::from(path);
    // SAFETY: la ruta y los atributos viven toda la llamada.
    unsafe { MFCreateSourceReaderFromURL(&url, attributes) }
}

impl MediaFile {
    pub fn open(path: &str) -> Result<Self, String> {
        if path.is_empty() {
            return Err("Ruta vacía".into());
        }
        started()?;
        let reader = source_reader(path, None).map_err(|e| mf_error("abrir el archivo", &e))?;
        // SAFETY: lectura de un atributo de la fuente; el PROPVARIANT es propio,
        // se lee según su tipo y se libera después.
        let duration = unsafe {
            match reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) {
                Ok(mut value) => {
                    let inner = &*value.Anonymous.Anonymous;
                    let ticks = if inner.vt == VT_UI8 { inner.Anonymous.uhVal } else { 0 };
                    let _ = PropVariantClear(&mut value);
                    ticks as f64 / TICKS_PER_SEC as f64
                }
                Err(_) => 0.0,
            }
        };
        // SAFETY: consultas de los tipos nativos de las pistas; fallan si no existen.
        let (video, audio) = unsafe { (reader.GetNativeMediaType(VIDEO_STREAM, 0).ok(), reader.GetNativeMediaType(AUDIO_STREAM, 0).ok()) };
        let geometry = video.and_then(|t| Self::geometry(&t));
        Ok(Self { path: path.to_owned(), duration, has_audio: audio.is_some(), geometry })
    }

    fn geometry(media_type: &IMFMediaType) -> Option<((u32, u32), u32)> {
        let frame = pair(media_type, &MF_MT_FRAME_SIZE).filter(|&(w, h)| w > 0 && h > 0)?;
        let (_, _, w, h) = aperture(media_type, frame);
        let (w, h) = ((w & !1).max(2), (h & !1).max(2));
        let w = match pair(media_type, &MF_MT_PIXEL_ASPECT_RATIO) {
            Some((num, den)) if num > 0 && den > 0 && num != den => {
                ((u64::from(w) * u64::from(num) / u64::from(den)) as u32).clamp(2, 16384) & !1
            }
            _ => w,
        };
        let rotation = uint32(media_type, &MF_MT_VIDEO_ROTATION).map(|r| r % 360).filter(|r| r % 90 == 0).unwrap_or(0);
        let size = if rotation % 180 == 90 { (h, w) } else { (w, h) };
        Some((size, rotation))
    }

    /// Duración en segundos (0 si no se conoce).
    pub fn duration_secs(&self) -> f64 {
        self.duration
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    /// Tamaño de la imagen tal como se ve (ya girada) y giro en grados (0, 90, 180, 270).
    pub fn video_geometry(&self) -> Option<((u32, u32), u32)> {
        self.geometry
    }

    /// Lector desde `start`, con imagen sólo si `with_video`, y el audio a
    /// `audio_rate` Hz y `channels` canales.
    pub fn reader(&self, start: Duration, with_video: bool, audio_rate: u32, channels: u32) -> Result<Reader, String> {
        self.reader_with(start, with_video, audio_rate, channels, true)
    }

    fn reader_with(&self, start: Duration, with_video: bool, audio_rate: u32, channels: u32, hardware: bool) -> Result<Reader, String> {
        if !(8_000..=384_000).contains(&audio_rate) || !(1..=32).contains(&channels) {
            return Err("Formato PCM fuera de rango".into());
        }
        started()?;
        let start = duration_to_ticks(start);
        let video = if with_video && self.geometry.is_some() {
            Some(VideoStream::open(&self.path, start, hardware)?)
        } else {
            None
        };
        let audio = if self.has_audio { Some(AudioStream::open(&self.path, start, audio_rate, channels)?) } else { None };
        if video.is_none() && audio.is_none() {
            return Err("El archivo no tiene pistas de vídeo ni de audio".into());
        }
        Ok(Reader { has_audio: audio.is_some(), video: Mutex::new(video), audio: Mutex::new(audio), error: Mutex::new(None) })
    }
}

/// Lee la siguiente muestra de la pista `stream`. `None` al acabar; el segundo
/// valor indica si cambió el tipo de salida (la muestra ya viene en el nuevo).
fn read_sample(reader: &IMFSourceReader, stream: u32) -> Result<Option<(i64, IMFSample, bool)>, String> {
    let mut changed = false;
    loop {
        let mut flags = 0u32;
        let mut timestamp = 0i64;
        let mut sample = None;
        // SAFETY: lectura síncrona con punteros de salida locales.
        unsafe { reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample)) }
            .map_err(|e| mf_error("leer una muestra", &e))?;
        let flags = flags as i32;
        if flags & MF_SOURCE_READERF_ERROR.0 != 0 {
            return Err("Media Foundation: error al decodificar el archivo".into());
        }
        changed |= flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0;
        if let Some(sample) = sample {
            return Ok(Some((timestamp, sample, changed)));
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
            return Ok(None);
        }
    }
}

fn seek(reader: &IMFSourceReader, start: i64) -> Result<(), String> {
    if start <= 0 {
        return Ok(());
    }
    let value = position(start);
    // SAFETY: formato de tiempo nulo (100 ns) y un PROPVARIANT propio que vive toda la llamada.
    unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &value) }.map_err(|e| mf_error("saltar a la posición", &e))
}

/// Datos de un búfer bloqueado: bytes accesibles, desplazamiento de la primera
/// fila y bytes por fila.
struct Locked<'a> {
    bytes: &'a [u8],
    row0: usize,
    pitch: usize,
}

/// Bloquea `buffer` para leerlo (en 2D si lo admite) y llama a `f` con su contenido.
fn with_locked<R>(buffer: &IMFMediaBuffer, default_pitch: usize, f: impl FnOnce(&Locked<'_>) -> Option<R>) -> Option<R> {
    if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer2>() {
        let mut scanline0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        let mut start = std::ptr::null_mut();
        let mut length = 0u32;
        // SAFETY: punteros de salida locales; si el bloqueo funciona, `start` apunta
        // a `length` bytes válidos hasta `Unlock2D` y `scanline0` está dentro de ellos.
        unsafe {
            buffer2d.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut scanline0, &mut pitch, &mut start, &mut length).ok()?;
            let result = (|| {
                let offset = (scanline0 as usize).checked_sub(start as usize)?;
                let pitch = usize::try_from(pitch).ok().filter(|&p| p > 0)?;
                let bytes = std::slice::from_raw_parts(start.cast_const(), length as usize);
                f(&Locked { bytes, row0: offset, pitch })
            })();
            let _ = buffer2d.Unlock2D();
            return result;
        }
    }
    let mut data = std::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: punteros de salida locales; `data` apunta a `length` bytes válidos hasta `Unlock`.
    unsafe {
        buffer.Lock(&mut data, None, Some(&mut length)).ok()?;
        let bytes = std::slice::from_raw_parts(data.cast_const(), length as usize);
        let result = f(&Locked { bytes, row0: 0, pitch: default_pitch.max(1) });
        let _ = buffer.Unlock();
        result
    }
}

/// Formato de la imagen que entrega el lector.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct VideoFormat {
    /// Zona visible dentro del frame decodificado (posición y tamaño pares).
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    /// Alto del frame decodificado (filas de luma antes del plano de croma).
    rows: u32,
    stride: u32,
    fourcc: u32,
    matrix: ColorMatrix,
}

impl VideoFormat {
    fn read(reader: &IMFSourceReader) -> Result<Self, String> {
        // SAFETY: consultas de tipos de una pista seleccionada.
        let (current, native) = unsafe {
            (
                reader.GetCurrentMediaType(VIDEO_STREAM).map_err(|e| mf_error("tipo de vídeo", &e))?,
                reader.GetNativeMediaType(VIDEO_STREAM, 0).ok(),
            )
        };
        let frame = pair(&current, &MF_MT_FRAME_SIZE)
            .filter(|&(w, h)| (2..=16384).contains(&w) && (2..=16384).contains(&h))
            .ok_or("El vídeo no tiene un tamaño válido")?;
        let (x, y, w, h) = aperture(&current, frame);
        let lookup = |key: &GUID| uint32(&current, key).or_else(|| native.as_ref().and_then(|n| uint32(n, key)));
        let (width, height) = (w & !1, h & !1);
        if width < 2 || height < 2 {
            return Err("El vídeo no tiene un tamaño válido".into());
        }
        let matrix = match lookup(&MF_MT_YUV_MATRIX).map(|m| MFVideoTransferMatrix(m as i32)) {
            Some(m) if m == MFVideoTransferMatrix_BT601 || m == MFVideoTransferMatrix_SMPTE240M => ColorMatrix::Bt601,
            Some(m) if m == MFVideoTransferMatrix_BT709 => ColorMatrix::Bt709,
            _ if height >= 720 => ColorMatrix::Bt709,
            _ => ColorMatrix::Bt601,
        };
        let full = lookup(&MF_MT_VIDEO_NOMINAL_RANGE) == Some(MFNominalRange_0_255.0 as u32);
        let stride = uint32(&current, &MF_MT_DEFAULT_STRIDE).map(|s| (s as i32).unsigned_abs()).filter(|&s| s >= frame.0).unwrap_or(frame.0);
        Ok(Self {
            x: x & !1,
            y: y & !1,
            width,
            height,
            rows: frame.1,
            stride,
            fourcc: if full { NV12_FULL } else { NV12_VIDEO },
            matrix,
        })
    }
}

struct VideoStream {
    reader: IMFSourceReader,
    hardware: bool,
    start: i64,
    /// Hasta llegar a `start` se decodifica y se descarta (el salto cae en un keyframe anterior).
    skipping: bool,
    /// Último frame visto antes de `start` (el que se ve en `start` si el siguiente empieza después).
    pending: Option<(i64, IMFSample)>,
    /// Frame ya leído que va después de `pending`.
    queued: Option<(i64, IMFSample)>,
    format: VideoFormat,
    gpu_pool: Option<BufferPool>,
    cpu_pool: Option<BufferPool>,
    /// La copia en la GPU no sirve (superficies de dos texturas): siempre por memoria.
    gpu_unusable: bool,
    last_pts: i64,
    done: bool,
}

// SAFETY: el lector de Media Foundation y sus muestras son libres de hilo
// (objetos del MTA); el lector se usa desde un hilo cada vez (tras el `Mutex` de `Reader`).
unsafe impl Send for VideoStream {}

fn create_video_reader(path: &str, manager: Option<&IMFDXGIDeviceManager>) -> windows_core::Result<IMFSourceReader> {
    let mut attributes = None;
    // SAFETY: atributos propios; el gestor DXGI vive lo que el proceso.
    let reader = unsafe {
        MFCreateAttributes(&mut attributes, 3)?;
        let attributes = attributes.ok_or_else(|| windows_core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        if let Some(manager) = manager {
            attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, manager)?;
            attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        source_reader(path, Some(&attributes))?
    };
    // SAFETY: tipo parcial propio; el lector convierte a NV12 con el procesador de vídeo.
    unsafe {
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(VIDEO_STREAM, true)?;
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(VIDEO_STREAM, None, &output)?;
    }
    Ok(reader)
}

impl VideoStream {
    fn open(path: &str, start: i64, hardware: bool) -> Result<Self, String> {
        let manager = if hardware { gpu().and_then(Gpu::device_manager) } else { None };
        let (reader, hardware) = match manager.map(|m| create_video_reader(path, Some(m))) {
            Some(Ok(reader)) => (reader, true),
            Some(Err(e)) => {
                log::warn!("Vídeo: sin decodificación por hardware ({}); se decodifica por software", e.message());
                (create_video_reader(path, None).map_err(|e| mf_error("abrir la pista de vídeo", &e))?, false)
            }
            None => (create_video_reader(path, None).map_err(|e| mf_error("abrir la pista de vídeo", &e))?, false),
        };
        seek(&reader, start)?;
        let format = VideoFormat::read(&reader)?;
        Ok(Self {
            reader,
            hardware,
            start,
            skipping: start > 0,
            pending: None,
            queued: None,
            format,
            gpu_pool: None,
            cpu_pool: None,
            gpu_unusable: false,
            last_pts: 0,
            done: false,
        })
    }

    fn read(&mut self) -> Result<Option<(i64, IMFSample)>, String> {
        if let Some(queued) = self.queued.take() {
            return Ok(Some(queued));
        }
        match read_sample(&self.reader, VIDEO_STREAM)? {
            Some((ts, sample, changed)) => {
                if changed {
                    let format = VideoFormat::read(&self.reader)?;
                    if format != self.format {
                        self.format = format;
                        self.gpu_pool = None;
                        self.cpu_pool = None;
                    }
                }
                Ok(Some((ts, sample)))
            }
            None => Ok(None),
        }
    }

    fn next(&mut self) -> Result<Option<VideoSample>, String> {
        if self.done {
            return Ok(None);
        }
        let (ts, sample) = loop {
            let Some((ts, sample)) = self.read()? else {
                self.done = true;
                match self.pending.take() {
                    Some(last) => break last,
                    None => return Ok(None),
                }
            };
            if !self.skipping {
                break (ts, sample);
            }
            if ts <= self.start {
                self.pending = Some((ts, sample));
                continue;
            }
            self.skipping = false;
            match self.pending.take() {
                Some(previous) => {
                    self.queued = Some((ts, sample));
                    break previous;
                }
                None => break (ts, sample),
            }
        };
        let frame = self.frame(&sample).ok_or("No se pudo copiar un frame decodificado")?;
        let ts = ts.max(self.last_pts).max(0);
        self.last_pts = ts;
        Ok(Some(VideoSample { pts: ticks_to_duration(ts), frame }))
    }

    fn frame(&mut self, sample: &IMFSample) -> Option<PixelBuffer> {
        // SAFETY: las muestras de vídeo sin comprimir tienen un búfer.
        let buffer = unsafe { sample.GetBufferByIndex(0) }.ok()?;
        if !self.gpu_unusable
            && let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>()
            && let Some(frame) = self.gpu_frame(&dxgi)
        {
            return Some(frame);
        }
        self.cpu_frame(&buffer)
    }

    /// Copia en la GPU el subrecurso del decodificador (sólo la zona visible).
    fn gpu_frame(&mut self, buffer: &IMFDXGIBuffer) -> Option<PixelBuffer> {
        let gpu = gpu()?;
        let f = self.format;
        let mut raw = std::ptr::null_mut();
        // SAFETY: `raw` recibe una referencia propia a la textura del tipo pedido.
        let (texture, subresource) = unsafe {
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw).ok()?;
            (ID3D11Texture2D::from_raw(raw), buffer.GetSubresourceIndex().ok()?)
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: GetDesc rellena una estructura propia.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_NV12
            || desc.Width < f.x + f.width
            || desc.Height < f.y + f.height
            || subresource >= desc.ArraySize.max(1) * desc.MipLevels.max(1)
        {
            return None;
        }
        if self.gpu_pool.is_none() {
            self.gpu_pool = BufferPool::gpu_copies_with_matrix(f.width, f.height, f.fourcc, f.matrix);
        }
        let pool = self.gpu_pool.as_ref()?;
        let surface = pool.next_surface()?;
        if surface.native_nv12().is_none() {
            log::info!("Vídeo: el driver no admite copias NV12 en una textura; los frames pasan por memoria");
            self.gpu_unusable = true;
            self.gpu_pool = None;
            return None;
        }
        copy_visible(gpu, &surface, &texture, subresource, f.x, f.y);
        Some(pool.wrap(surface))
    }

    /// Copia los planos del búfer (en memoria, o leído de la GPU) a un frame NV12.
    fn cpu_frame(&mut self, buffer: &IMFMediaBuffer) -> Option<PixelBuffer> {
        let f = self.format;
        if self.cpu_pool.is_none() {
            self.cpu_pool = BufferPool::new(f.width, f.height, f.fourcc, f.matrix);
        }
        let mut frame = self.cpu_pool.as_ref()?.next_mut()?;
        with_locked(buffer, f.stride as usize, |locked| copy_nv12(locked, &f, &mut frame))?;
        Some(frame.into_shared())
    }
}

fn copy_visible(gpu: &Gpu, surface: &Surface, texture: &ID3D11Texture2D, subresource: u32, x: u32, y: u32) {
    if x == 0 && y == 0 {
        surface.copy_subresource_from(gpu, texture, subresource);
        return;
    }
    let Some(target) = &surface.textures[0] else { return };
    let region = D3D11_BOX { left: x, top: y, front: 0, right: x + surface.width, bottom: y + surface.height, back: 1 };
    let ctx = gpu.context();
    // SAFETY: mismo formato NV12 y la caja cabe en el origen (comprobado con su descripción).
    unsafe { ctx.CopySubresourceRegion(target, 0, 0, 0, 0, texture, subresource, Some(&region)) };
}

fn copy_nv12(locked: &Locked<'_>, f: &VideoFormat, frame: &mut PixelBufferMut) -> Option<()> {
    let (pitch, w) = (locked.pitch, f.width as usize);
    let available = locked.bytes.len().checked_sub(locked.row0)?;
    // El croma empieza tras las filas de luma del frame decodificado; si el
    // búfer mide justo un NV12 completo, su alto real sale de la longitud.
    let total_rows = available / pitch;
    let rows = if available % pitch == 0 && (total_rows * 2) % 3 == 0 && total_rows * 2 / 3 >= (f.y + f.height) as usize {
        total_rows * 2 / 3
    } else {
        f.rows as usize
    };
    let mut lock = frame.lock()?;
    let copy = |dst: &mut [u8], dst_stride: usize, src_start: usize, src_row: usize, count: usize| -> Option<()> {
        for r in 0..count {
            let s = locked.row0 + src_start + (src_row + r) * pitch + f.x as usize;
            let src = locked.bytes.get(s..s + w)?;
            dst.get_mut(r * dst_stride..r * dst_stride + w)?.copy_from_slice(src);
        }
        Some(())
    };
    let luma = lock.plane_mut(0)?;
    copy(luma.data, luma.stride, 0, f.y as usize, f.height as usize)?;
    let chroma = lock.plane_mut(1)?;
    copy(chroma.data, chroma.stride, rows * pitch, f.y as usize / 2, f.height as usize / 2)
}

struct AudioStream {
    reader: IMFSourceReader,
    start: i64,
    rate: u32,
    channels: u32,
    last_pts: i64,
    done: bool,
}

// SAFETY: ver `VideoStream`.
unsafe impl Send for AudioStream {}

impl AudioStream {
    fn open(path: &str, start: i64, rate: u32, channels: u32) -> Result<Self, String> {
        let reader = source_reader(path, None).map_err(|e| mf_error("abrir la pista de audio", &e))?;
        let block = channels * 4;
        // SAFETY: tipo parcial propio; el lector inserta el decodificador y el remuestreador.
        let current = unsafe {
            (|| -> windows_core::Result<IMFMediaType> {
                reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
                reader.SetStreamSelection(AUDIO_STREAM, true)?;
                let output = MFCreateMediaType()?;
                output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
                output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
                output.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)?;
                output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, block * rate)?;
                reader.SetCurrentMediaType(AUDIO_STREAM, None, &output)?;
                reader.GetCurrentMediaType(AUDIO_STREAM)
            })()
        }
        .map_err(|e| mf_error("convertir el audio a PCM", &e))?;
        // SAFETY: lectura de un atributo del tipo actual.
        let subtype = unsafe { current.GetGUID(&MF_MT_SUBTYPE) }.ok();
        let got = (uint32(&current, &MF_MT_AUDIO_SAMPLES_PER_SECOND), uint32(&current, &MF_MT_AUDIO_NUM_CHANNELS));
        if subtype != Some(MFAudioFormat_Float) || got != (Some(rate), Some(channels)) {
            return Err(format!("Media Foundation no convierte el audio a {rate} Hz y {channels} canales"));
        }
        seek(&reader, start)?;
        Ok(Self { reader, start, rate, channels, last_pts: 0, done: false })
    }

    fn next(&mut self) -> Result<Option<AudioSample>, String> {
        let channels = self.channels as usize;
        while !self.done {
            let Some((ts, sample, _)) = read_sample(&self.reader, AUDIO_STREAM)? else {
                self.done = true;
                break;
            };
            // SAFETY: muestra de audio decodificada; se une en un búfer contiguo.
            let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| mf_error("leer el audio", &e))?;
            let mut data = with_locked(&buffer, 0, |locked| {
                let bytes = locked.bytes.get(locked.row0..)?;
                let usable = bytes.len() - bytes.len() % (channels * 4);
                Some(bytes[..usable].as_chunks::<4>().0.iter().map(|&b| f32::from_le_bytes(b)).collect::<Vec<f32>>())
            })
            .ok_or("No se pudo leer un bloque de audio")?;
            let mut ts = ts;
            if ts < self.start {
                // El salto cae antes de `start`: se recorta lo que sobra.
                let skip = (i128::from(self.start - ts) * i128::from(self.rate) / i128::from(TICKS_PER_SEC)) as usize;
                if skip * channels >= data.len() {
                    continue;
                }
                data.drain(..skip * channels);
                ts = self.start;
            }
            let frames = data.len() / channels;
            if frames == 0 {
                continue;
            }
            let ts = ts.max(self.last_pts).max(0);
            self.last_pts = ts;
            return Ok(Some(AudioSample { pts: ticks_to_duration(ts), frames, data }));
        }
        Ok(None)
    }
}

/// Una pasada por el archivo.
pub struct Reader {
    has_audio: bool,
    video: Mutex<Option<VideoStream>>,
    audio: Mutex<Option<AudioStream>>,
    error: Mutex<Option<String>>,
}

impl Reader {
    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    fn fail(&self, error: String) {
        log::warn!("{error}");
        self.error.lock().get_or_insert(error);
    }

    /// El siguiente frame (bloquea hasta decodificarlo); `None` al acabar.
    pub fn next_video(&self) -> Option<VideoSample> {
        crate::com::ensure_mta();
        let mut video = self.video.lock();
        let stream = video.as_mut()?;
        match stream.next() {
            Ok(sample) => sample,
            Err(e) => {
                stream.done = true;
                self.fail(e);
                None
            }
        }
    }

    /// El siguiente bloque de audio; `None` al acabar.
    pub fn next_audio(&self) -> Option<AudioSample> {
        crate::com::ensure_mta();
        let mut audio = self.audio.lock();
        let stream = audio.as_mut()?;
        match stream.next() {
            Ok(sample) => sample,
            Err(e) => {
                stream.done = true;
                self.fail(e);
                None
            }
        }
    }

    /// El error de lectura, si lo hubo.
    pub fn finish(&self) -> Option<String> {
        self.error.lock().clone()
    }

    /// ¿Decodifica la GPU la imagen? (`None` sin pista de vídeo.)
    pub fn hardware_video(&self) -> Option<bool> {
        self.video.lock().as_ref().map(|v| v.hardware)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    const W: u32 = 320;
    const H: u32 = 240;
    const FPS: i64 = 30;
    const FRAMES: i64 = 60;
    const RATE: u32 = 44_100;

    fn luma_of(frame: i64) -> u8 {
        (20 + frame * 3) as u8
    }

    fn memory_sample(bytes: &[u8], time: i64, duration: i64) -> windows_core::Result<IMFSample> {
        // SAFETY: búfer propio del tamaño de `bytes`; se escribe sólo dentro de él.
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            Ok(sample)
        }
    }

    /// MP4 de 2 s: H.264 320×240 a 30 fps con brillo creciente y AAC mono a 44,1 kHz (seno de 440 Hz).
    fn write_test_file(path: &str) -> windows_core::Result<()> {
        let url = HSTRING::from(path);
        // SAFETY: tipos y muestras propios; el escritor se cierra con `Finalize`.
        unsafe {
            let writer = MFCreateSinkWriterFromURL(&url, None, None)?;
            let size = (u64::from(W) << 32) | u64::from(H);
            let video_type = |subtype: &GUID| -> windows_core::Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
                t.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
                Ok(t)
            };
            let video_out = video_type(&MFVideoFormat_H264)?;
            video_out.SetUINT32(&MF_MT_AVG_BITRATE, 2_000_000)?;
            let video = writer.AddStream(&video_out)?;
            writer.SetInputMediaType(video, &video_type(&MFVideoFormat_NV12)?, None)?;

            let audio_type = |subtype: &GUID| -> windows_core::Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
                Ok(t)
            };
            let audio_out = audio_type(&MFAudioFormat_AAC)?;
            audio_out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 16_000)?;
            audio_out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            let audio = writer.AddStream(&audio_out)?;
            let audio_in = audio_type(&MFAudioFormat_PCM)?;
            audio_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2)?;
            audio_in.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 2)?;
            writer.SetInputMediaType(audio, &audio_in, None)?;

            writer.BeginWriting()?;
            let frame_ticks = TICKS_PER_SEC / FPS;
            let audio_per_frame = (RATE as i64 / FPS) as usize;
            let mut nv12 = vec![128u8; (W * H * 3 / 2) as usize];
            for i in 0..FRAMES {
                let pcm: Vec<u8> = (0..audio_per_frame)
                    .flat_map(|n| {
                        let t = (i as usize * audio_per_frame + n) as f32 / RATE as f32;
                        (((t * 440.0 * TAU).sin() * 0.5 * i16::MAX as f32) as i16).to_le_bytes()
                    })
                    .collect();
                writer.WriteSample(audio, &memory_sample(&pcm, i * frame_ticks, frame_ticks)?)?;
                nv12[..(W * H) as usize].fill(luma_of(i));
                writer.WriteSample(video, &memory_sample(&nv12, i * frame_ticks, frame_ticks)?)?;
            }
            writer.Finalize()
        }
    }

    fn test_file() -> Option<(tempfile::TempDir, String)> {
        if started().is_err() {
            eprintln!("Media Foundation no está disponible: se omite la prueba");
            return None;
        }
        let dir = tempfile::tempdir().ok()?;
        let path = dir.path().join("prueba.mp4").to_string_lossy().into_owned();
        if let Err(e) = write_test_file(&path) {
            eprintln!("No se pudo generar el MP4 de prueba ({}): se omite la prueba", e.message());
            return None;
        }
        Some((dir, path))
    }

    fn mean_luma(frame: &PixelBuffer) -> f64 {
        let lock = frame.lock_read().expect("lectura del frame");
        let plane = lock.plane(0).expect("plano Y");
        let sum: u64 = (0..plane.height).flat_map(|y| plane.row(y, plane.width).iter()).map(|&v| u64::from(v)).sum();
        sum as f64 / (plane.width * plane.height) as f64
    }

    fn frame_index(pts: Duration) -> i64 {
        (pts.as_secs_f64() * FPS as f64).round() as i64
    }

    fn check_full_pass(file: &MediaFile, hardware: bool) {
        let reader = file.reader_with(Duration::ZERO, true, 48_000, 2, hardware).expect("lector");
        let mut frames = 0;
        let mut last: Option<Duration> = None;
        while let Some(sample) = reader.next_video() {
            if let Some(last) = last {
                assert!(sample.pts > last, "pts crecientes: {:?} tras {last:?}", sample.pts);
            }
            assert_eq!((sample.frame.width(), sample.frame.height()), (W as usize, H as usize));
            assert_eq!(sample.frame.pixel_format(), NV12_VIDEO);
            assert!(sample.frame.is_bt601(), "320×240 sin matriz indicada: BT.601");
            let expected = f64::from(luma_of(frame_index(sample.pts)));
            let luma = mean_luma(&sample.frame);
            assert!((luma - expected).abs() < 10.0, "frame {:?}: luma {luma:.1}, esperada {expected}", sample.pts);
            if frames == 0 {
                println!("decodificación por hardware: {:?}, frame en la GPU: {}", reader.hardware_video(), sample.frame.is_gpu());
                assert!(sample.pts < Duration::from_millis(34));
            }
            last = Some(sample.pts);
            frames += 1;
        }
        assert_eq!(reader.finish(), None);
        assert!((58..=61).contains(&frames), "{frames} frames");

        assert!(reader.has_audio());
        let mut total = 0;
        let mut last: Option<Duration> = None;
        while let Some(sample) = reader.next_audio() {
            assert_eq!(sample.data.len(), sample.frames * 2);
            if let Some(last) = last {
                assert!(sample.pts >= last);
            }
            last = Some(sample.pts);
            total += sample.frames;
        }
        assert_eq!(reader.finish(), None);
        println!("{frames} frames de vídeo, {total} frames de audio a 48 kHz");
        assert!((91_200..=100_800).contains(&total), "{total} frames de audio");
    }

    #[test]
    fn media_reads_generated_mp4() {
        let Some((_dir, path)) = test_file() else { return };
        let file = MediaFile::open(&path).expect("abrir");
        assert!((file.duration_secs() - 2.0).abs() < 0.1, "duración {}", file.duration_secs());
        assert!(file.has_audio());
        assert_eq!(file.video_geometry(), Some(((W, H), 0)));

        check_full_pass(&file, true);
        check_full_pass(&file, false);

        for hardware in [true, false] {
            let reader = file.reader_with(Duration::from_secs(1), true, 48_000, 2, hardware).expect("lector desde 1 s");
            let first = reader.next_video().expect("primer frame");
            let offset = (first.pts.as_secs_f64() - 1.0).abs();
            assert!(offset <= 1.0 / FPS as f64 + 1e-3, "empieza en {:?}", first.pts);
            let expected = f64::from(luma_of(frame_index(first.pts)));
            assert!((mean_luma(&first.frame) - expected).abs() < 10.0, "el primer frame es el de su pts");
            let audio = reader.next_audio().expect("audio desde 1 s");
            assert!((audio.pts.as_secs_f64() - 1.0).abs() < 0.05, "audio desde {:?}", audio.pts);
        }

        let reader = file.reader(Duration::ZERO, false, 48_000, 2).expect("lector sin imagen");
        assert!(reader.next_video().is_none());
        assert!(reader.next_audio().is_some());
        assert_eq!(reader.finish(), None);
    }

    #[test]
    fn media_open_rejects_missing_files() {
        if started().is_err() {
            return;
        }
        assert!(MediaFile::open("").is_err());
        assert!(MediaFile::open("C:\\no\\existe\\video.mp4").is_err());
    }
}
