//! Cámaras con Media Foundation (`IMFSourceReader` sobre el dispositivo).
//!
//! Cada frame llega como un [`PixelBuffer`] NV12 en memoria (rango vídeo),
//! convertido por Media Foundation si la cámara entrega YUY2 o MJPEG.

use crate::frame::{BufferPool, ColorMatrix, NV12_VIDEO, PixelBuffer, WriteLock};
use parking_lot::Mutex;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer2, IMFAttributes, IMFMediaBuffer, IMFMediaSource, IMFMediaType, IMFSample,
    IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_HW_MFT_FAILED_START_STREAMING,
    MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_YUV_MATRIX,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF2DBuffer_LockFlags_Read,
    MFCreateAttributes, MFCreateDeviceSource, MFCreateMediaType,
    MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
    MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_YUY2, MFVideoTransferMatrix_BT601,
    MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::{GUID, Interface, PCWSTR, PWSTR};

pub use crate::audio::Device;

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// Altura mínima a la que se limita la búsqueda de modo.
const MIN_HEIGHT: u32 = 360;
/// Lo que se espera a que el hilo de lectura termine solo antes de cerrar el
/// dispositivo por debajo (una lectura bloqueada en una cámara colgada).
const STOP_GRACE: Duration = Duration::from_millis(500);
/// Distancia máxima a ahora de una marca de tiempo para creer que es del reloj QPC.
const QPC_WINDOW_100NS: i64 = 10_000_000;

thread_local! {
    /// Profundidad de llamadas a `on_frame` en este hilo (ver `crate::deliver`).
    static IN_CALLBACK: Cell<u32> = const { Cell::new(0) };
}

fn attributes(count: u32) -> windows_core::Result<IMFAttributes> {
    let mut attributes = None;
    // SAFETY: salida local.
    unsafe { MFCreateAttributes(&mut attributes, count)? };
    attributes.ok_or_else(|| E_POINTER.into())
}

/// Atributos que piden dispositivos de captura de vídeo.
fn video_device_attributes() -> windows_core::Result<IMFAttributes> {
    let attributes = attributes(2)?;
    // SAFETY: atributos propios; claves y valores del sistema.
    unsafe {
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?
    };
    Ok(attributes)
}

fn attribute_string(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    let (mut text, mut len) = (PWSTR::null(), 0u32);
    // SAFETY: salidas locales; la cadena reservada por MF se copia y se libera aquí.
    unsafe {
        attributes
            .GetAllocatedString(key, &mut text, &mut len)
            .ok()?;
        crate::audio::take_com_string(text)
    }
}

/// Cámaras conectadas. `id` es el enlace simbólico del dispositivo.
pub fn list_cameras() -> Vec<Device> {
    if !crate::com::media_foundation() {
        return Vec::new();
    }
    let Ok(attributes) = video_device_attributes() else {
        return Vec::new();
    };
    let (mut list, mut count) = (std::ptr::null_mut(), 0u32);
    // SAFETY: salidas locales. MF devuelve un array de `count` activadores reservado
    // con CoTaskMemAlloc: cada uno se suelta (Release) al sacarlo y el array se libera al final.
    unsafe {
        if MFEnumDeviceSources(&attributes, &mut list, &mut count).is_err() || list.is_null() {
            return Vec::new();
        }
        let devices = std::slice::from_raw_parts_mut(list, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .filter_map(|activate| {
                let id = attribute_string(
                    &activate,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )?;
                let name = attribute_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| id.clone());
                Some(Device { id, name })
            })
            .collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        devices
    }
}

/// El id de `id` si está conectada; con `None`, el de la primera cámara.
pub fn connected_camera_id(id: Option<&str>) -> Option<String> {
    let cameras = list_cameras();
    match id {
        Some(id) => cameras
            .into_iter()
            .any(|c| c.id == id)
            .then(|| id.to_string()),
        None => cameras.into_iter().next().map(|c| c.id),
    }
}

/// Un modo nativo de la cámara.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mode {
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    subtype: GUID,
}

impl Mode {
    fn read(media_type: &IMFMediaType) -> Option<Self> {
        // SAFETY: tipo válido; atributos de valor.
        unsafe {
            let subtype = media_type.GetGUID(&MF_MT_SUBTYPE).ok()?;
            let size = media_type.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
            let rate = media_type.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let (width, height) = ((size >> 32) as u32, size as u32);
            (width > 0 && height > 0).then_some(Self {
                width,
                height,
                fps_num: (rate >> 32) as u32,
                fps_den: (rate as u32).max(1),
                subtype,
            })
        }
    }

    fn fps(&self) -> f64 {
        f64::from(self.fps_num) / f64::from(self.fps_den)
    }

    /// Preferencia de formato a igual tamaño y fps (menor es mejor).
    fn format_rank(&self) -> u8 {
        match self.subtype {
            s if s == MFVideoFormat_NV12 => 0,
            s if s == MFVideoFormat_YUY2 => 1,
            s if s == MFVideoFormat_MJPG => 3,
            _ => 2,
        }
    }
}

/// El modo con la mayor altura que no pase de `max_height` (o la menor si todas
/// pasan), los fps más altos sin pasar de `fps` (o los más bajos si todos
/// pasan) y, a igualdad, el más ancho y sin comprimir.
fn choose_mode(modes: &[Mode], max_height: u32, fps: u32) -> Option<usize> {
    let limit = max_height.max(MIN_HEIGHT);
    let height = modes
        .iter()
        .map(|m| m.height)
        .filter(|&h| h <= limit)
        .max()
        .or_else(|| modes.iter().map(|m| m.height).min())?;
    let at_height = || modes.iter().filter(move |m| m.height == height);
    // 29,97 cuenta como 30.
    let target = if fps == 0 {
        f64::INFINITY
    } else {
        f64::from(fps) + 0.05
    };
    let rate = at_height()
        .map(Mode::fps)
        .filter(|&r| r <= target)
        .max_by(f64::total_cmp)
        .or_else(|| at_height().map(Mode::fps).min_by(f64::total_cmp))?;
    modes
        .iter()
        .enumerate()
        .filter(|(_, m)| m.height == height && (m.fps() - rate).abs() < 1e-6)
        .min_by_key(|(_, m)| (std::cmp::Reverse(m.width), m.format_rank()))
        .map(|(i, _)| i)
}

fn native_types(reader: &IMFSourceReader) -> Vec<(Mode, IMFMediaType)> {
    // SAFETY: lector válido; termina con el primer índice que no existe.
    (0..)
        .map_while(|i| unsafe { reader.GetNativeMediaType(STREAM, i) }.ok())
        .filter_map(|t| Some((Mode::read(&t)?, t)))
        .collect()
}

/// Formato de los frames que entrega el lector (NV12).
#[derive(Clone, Copy, PartialEq)]
struct Output {
    width: u32,
    height: u32,
    /// Bytes por fila si el búfer no es 2D.
    stride: usize,
    matrix: ColorMatrix,
}

impl Output {
    fn read(reader: &IMFSourceReader) -> Result<Self, String> {
        // SAFETY: lector válido; atributos de valor.
        unsafe {
            let current = reader
                .GetCurrentMediaType(STREAM)
                .map_err(|e| format!("La cámara no tiene formato: {e}"))?;
            let size = current
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(|e| format!("La cámara no tiene tamaño: {e}"))?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            let stride = current
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .ok()
                .map(|s| s as i32)
                .filter(|&s| s >= width as i32)
                .map_or(width as usize, |s| s as usize);
            let matrix = match current.GetUINT32(&MF_MT_YUV_MATRIX) {
                Ok(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => ColorMatrix::Bt601,
                Ok(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => ColorMatrix::Bt709,
                _ if height >= 720 => ColorMatrix::Bt709,
                _ => ColorMatrix::Bt601,
            };
            Ok(Self {
                width,
                height,
                stride,
                matrix,
            })
        }
    }

    fn pool(&self) -> Option<BufferPool> {
        BufferPool::new(self.width, self.height, NV12_VIDEO, self.matrix)
    }
}

/// Dispositivo y lector abiertos en el hilo de lectura.
struct Session {
    source: IMFMediaSource,
    reader: IMFSourceReader,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: fuente propia; tras Shutdown no se vuelve a usar. Cerrarla
        // suelta el dispositivo (se apaga la luz de la cámara).
        let _ = unsafe { self.source.Shutdown() };
    }
}

fn open_session(
    id: &str,
    wanted: Option<Mode>,
    max_height: u32,
    fps: u32,
) -> Result<(Session, Mode), String> {
    let link = crate::wide(id);
    // SAFETY: atributos propios y cadena terminada en nulo que vive toda la llamada (MF la copia).
    let source = unsafe {
        let attributes = video_device_attributes().map_err(|e| e.to_string())?;
        attributes
            .SetString(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                PCWSTR(link.as_ptr()),
            )
            .map_err(|e| e.to_string())?;
        MFCreateDeviceSource(&attributes).map_err(|e| format!("No se pudo abrir la cámara: {e}"))?
    };
    // SAFETY: fuente y atributos válidos.
    let reader = unsafe {
        let created = attributes(1).and_then(|attributes| {
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            MFCreateSourceReaderFromMediaSource(&source, &attributes)
        });
        match created {
            Ok(reader) => reader,
            Err(e) => {
                let _ = source.Shutdown();
                return Err(format!("No se pudo leer la cámara: {e}"));
            }
        }
    };
    let session = Session { source, reader };
    let natives = native_types(&session.reader);
    let modes: Vec<Mode> = natives.iter().map(|(m, _)| *m).collect();
    let index = wanted
        .and_then(|w| modes.iter().position(|m| *m == w))
        .or_else(|| choose_mode(&modes, max_height, fps))
        .ok_or("La cámara no ofrece ningún formato de vídeo")?;
    let (mode, native) = &natives[index];
    // SAFETY: lector válido; los tipos viven toda la llamada.
    unsafe {
        let reader = &session.reader;
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        let _ = reader.SetStreamSelection(STREAM, true);
        reader
            .SetCurrentMediaType(STREAM, None, native)
            .map_err(|e| format!("La cámara rechazó su modo: {e}"))?;
        let output = MFCreateMediaType().map_err(|e| e.to_string())?;
        output
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| e.to_string())?;
        output
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| e.to_string())?;
        reader
            .SetCurrentMediaType(STREAM, None, &output)
            .map_err(|e| format!("La cámara no puede dar NV12: {e}"))?;
    }
    Ok((session, *mode))
}

/// Ejecuta `f` con los bytes de `buffer` bloqueado para lectura y su paso de fila.
fn with_locked<R>(
    buffer: &IMFMediaBuffer,
    stride: usize,
    f: impl FnOnce(&[u8], usize) -> R,
) -> Option<R> {
    if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer2>() {
        let (mut scan0, mut pitch, mut start, mut len) =
            (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
        // SAFETY: salidas locales; si el bloqueo funciona se desbloquea antes de salir.
        if unsafe {
            buffer2d.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut start,
                &mut len,
            )
        }
        .is_ok()
        {
            let offset = (scan0 as usize).wrapping_sub(start as usize);
            let result =
                (pitch > 0 && !scan0.is_null() && scan0 >= start && offset <= len as usize).then(
                    || {
                        // SAFETY: [scan0, start + len) está dentro del búfer bloqueado (Lock2DSize da sus límites).
                        let data = unsafe {
                            std::slice::from_raw_parts(scan0.cast_const(), len as usize - offset)
                        };
                        f(data, pitch as usize)
                    },
                );
            // SAFETY: bloqueado arriba; `data` ya no existe.
            let _ = unsafe { buffer2d.Unlock2D() };
            return result;
        }
    }
    let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
    // SAFETY: salidas locales; se desbloquea antes de salir.
    unsafe { buffer.Lock(&mut data, None, Some(&mut len)) }.ok()?;
    let result = (!data.is_null()).then(|| {
        // SAFETY: `len` bytes válidos mientras dura el bloqueo.
        f(
            unsafe { std::slice::from_raw_parts(data.cast_const(), len as usize) },
            stride,
        )
    });
    // SAFETY: bloqueado arriba; el slice ya no existe.
    let _ = unsafe { buffer.Unlock() };
    result
}

/// Copia un NV12 con filas de `pitch` bytes (luma y después croma) a `frame`.
fn copy_nv12(src: &[u8], pitch: usize, height: usize, frame: &mut WriteLock<'_>) -> bool {
    let chroma_height = height.div_ceil(2);
    let mut copy_plane = |index: usize, base: usize, rows: usize| -> bool {
        let Some(plane) = frame.plane_mut(index) else {
            return false;
        };
        let row = plane.stride.min(pitch);
        if rows == 0 || src.len() < base + pitch * (rows - 1) + row {
            return false;
        }
        for y in 0..rows {
            let from = base + y * pitch;
            plane.data[y * plane.stride..][..row].copy_from_slice(&src[from..from + row]);
        }
        true
    };
    copy_plane(0, 0, height) && copy_plane(1, pitch * height, chroma_height)
}

fn copy_sample(sample: &IMFSample, output: &Output, pool: &BufferPool) -> Option<PixelBuffer> {
    // SAFETY: muestra válida; devuelve el único búfer o una copia contigua.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.ok()?;
    let mut frame = pool.next_mut()?;
    let copied = {
        let mut lock = frame.lock()?;
        with_locked(&buffer, output.stride, |data, pitch| {
            copy_nv12(data, pitch, output.height as usize, &mut lock)
        })?
    };
    copied.then(|| frame.into_shared())
}

/// El instante de captura de una muestra: su marca si es del reloj QPC (el de
/// las cámaras de Media Foundation); si no, ahora.
fn sample_instant(time_100ns: i64) -> Instant {
    let now = Instant::now();
    match crate::audio::qpc_age_100ns(time_100ns) {
        Some(age) if (-QPC_WINDOW_100NS..=QPC_WINDOW_100NS).contains(&age) => {
            crate::audio::instant_before(now, age)
        }
        _ => now,
    }
}

fn is_device_lost(code: windows_core::HRESULT) -> bool {
    code == MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED || code == MF_E_HW_MFT_FAILED_START_STREAMING
}

type OnFrame = dyn Fn(PixelBuffer, Instant) + Send + Sync;

struct Inner {
    id: String,
    max_height: u32,
    fps: u32,
    /// Modo elegido la primera vez: `start` vuelve a él.
    mode: Mutex<Option<Mode>>,
    running: AtomicBool,
    connected: AtomicBool,
    on_frame: Box<OnFrame>,
}

impl Inner {
    /// Bucle de lectura hasta `stop` o un error.
    fn read_frames(&self, session: &Session, stop: &AtomicBool) {
        let mut output = match Output::read(&session.reader) {
            Ok(o) => o,
            Err(e) => {
                log::warn!("{e}");
                return;
            }
        };
        let mut pool = output.pool();
        while !stop.load(Ordering::Acquire) {
            let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
            // SAFETY: lector válido; salidas locales. Lectura síncrona: espera al siguiente frame.
            let read = unsafe {
                session.reader.ReadSample(
                    STREAM,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            if let Err(e) = read {
                log::warn!("La cámara {} dejó de dar frames: {e}", self.id);
                self.connected.store(
                    !is_device_lost(e.code()) && connected_camera_id(Some(&self.id)).is_some(),
                    Ordering::Release,
                );
                break;
            }
            if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0 {
                log::warn!("La cámara {} terminó su flujo (flags {flags:#x})", self.id);
                self.connected.store(
                    connected_camera_id(Some(&self.id)).is_some(),
                    Ordering::Release,
                );
                break;
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0
                && let Ok(changed) = Output::read(&session.reader)
                && changed != output
            {
                output = changed;
                pool = output.pool();
            }
            let (Some(sample), Some(pool)) = (sample, pool.as_ref()) else {
                continue;
            };
            let captured = sample_instant(time);
            if let Some(frame) = copy_sample(&sample, &output, pool) {
                crate::deliver(&IN_CALLBACK, || (self.on_frame)(frame, captured));
            }
        }
    }
}

/// La fuente compartida con quien para el hilo, para poder cerrarla si una
/// lectura se queda colgada.
struct SharedSource(IMFMediaSource);

// SAFETY: las fuentes de Media Foundation son libres de hilo (MTA); desde fuera sólo se llama a Shutdown.
unsafe impl Send for SharedSource {}

/// El hilo de lectura de una sesión.
struct Worker {
    stop: Arc<AtomicBool>,
    source: Arc<Mutex<Option<SharedSource>>>,
    /// Se desconecta cuando el hilo termina.
    done: mpsc::Receiver<()>,
    thread: JoinHandle<()>,
}

impl Worker {
    fn spawn(inner: &Arc<Inner>) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let source = Arc::new(Mutex::new(None));
        let (done_tx, done) = mpsc::channel::<()>();
        let (opened_tx, opened_rx) = mpsc::channel();
        let thread = {
            let (inner, stop, source) = (inner.clone(), stop.clone(), source.clone());
            std::thread::Builder::new()
                .name("midulive-camera".into())
                .spawn(move || {
                    let _done = done_tx;
                    crate::com::ensure_mta();
                    let wanted = *inner.mode.lock();
                    let session = match open_session(&inner.id, wanted, inner.max_height, inner.fps)
                    {
                        Ok((session, mode)) => {
                            *inner.mode.lock() = Some(mode);
                            session
                        }
                        Err(e) => {
                            let _ = opened_tx.send(Err(e));
                            return;
                        }
                    };
                    *source.lock() = Some(SharedSource(session.source.clone()));
                    inner.connected.store(true, Ordering::Release);
                    inner.running.store(true, Ordering::Release);
                    let _ = opened_tx.send(Ok(()));
                    inner.read_frames(&session, &stop);
                    inner.running.store(false, Ordering::Release);
                    *source.lock() = None;
                })
                .map_err(|e| format!("No se pudo crear el hilo de la cámara: {e}"))?
        };
        let worker = Self {
            stop,
            source,
            done,
            thread,
        };
        match opened_rx.recv() {
            Ok(Ok(())) => Ok(worker),
            Ok(Err(e)) => {
                worker.finish();
                Err(e)
            }
            Err(_) => {
                worker.finish();
                Err("El hilo de la cámara terminó al arrancar".into())
            }
        }
    }

    fn finish(self) {
        self.stop.store(true, Ordering::Release);
        if let Err(mpsc::RecvTimeoutError::Timeout) = self.done.recv_timeout(STOP_GRACE)
            && let Some(source) = self.source.lock().as_ref()
        {
            log::warn!("La cámara no responde: se cierra el dispositivo");
            // SAFETY: fuente viva (la retiene el `Arc`); Shutdown desbloquea la lectura pendiente.
            let _ = unsafe { source.0.Shutdown() };
        }
        let _ = self.thread.join();
    }
}

/// Captura de una cámara. Al soltarla se detiene y se cierra el dispositivo.
pub struct CameraCapture {
    inner: Arc<Inner>,
    worker: Mutex<Option<Worker>>,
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
        if !crate::com::media_foundation() {
            return Err("Media Foundation no está disponible".into());
        }
        let id = connected_camera_id(id).ok_or("La cámara no está conectada")?;
        let inner = Arc::new(Inner {
            id,
            max_height,
            fps,
            mode: Mutex::new(None),
            running: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            on_frame: Box::new(on_frame),
        });
        let worker = Worker::spawn(&inner)?;
        Ok(Self {
            inner,
            worker: Mutex::new(Some(worker)),
        })
    }

    /// Reabre el dispositivo (tras `stop` o un error) con el mismo modo.
    pub fn start(&self) {
        let mut worker = self.worker.lock();
        if worker.is_some() && self.is_running() {
            return;
        }
        if let Some(old) = worker.take() {
            self.finish(old);
        }
        match Worker::spawn(&self.inner) {
            Ok(w) => *worker = Some(w),
            Err(e) => log::warn!("No se pudo reanudar la cámara: {e}"),
        }
    }

    /// Deja de leer frames y suelta el dispositivo (se apaga su luz).
    pub fn stop(&self) {
        if let Some(old) = self.worker.lock().take() {
            self.finish(old);
        }
    }

    fn finish(&self, worker: Worker) {
        worker.stop.store(true, Ordering::Release);
        self.inner.running.store(false, Ordering::Release);
        // Desde `on_frame`, esperar al hilo de lectura sería esperarse a sí mismo.
        crate::outside_callback(&IN_CALLBACK, "midulive-camera-stop", move || {
            worker.finish()
        });
    }

    pub fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::Acquire)
    }

    pub fn device_connected(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire)
    }

    pub fn device_id(&self) -> String {
        self.inner.id.clone()
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn mode(width: u32, height: u32, fps: u32, subtype: GUID) -> Mode {
        Mode {
            width,
            height,
            fps_num: fps,
            fps_den: 1,
            subtype,
        }
    }

    #[test]
    fn chooses_the_closest_mode_without_going_over() {
        let modes = [
            mode(1920, 1080, 30, MFVideoFormat_MJPG),
            mode(1920, 1080, 5, MFVideoFormat_YUY2),
            mode(1280, 720, 30, MFVideoFormat_MJPG),
            mode(1280, 720, 30, MFVideoFormat_YUY2),
            mode(1280, 720, 10, MFVideoFormat_NV12),
            mode(960, 720, 30, MFVideoFormat_NV12),
            mode(640, 480, 60, MFVideoFormat_YUY2),
            mode(640, 480, 30, MFVideoFormat_YUY2),
        ];
        assert_eq!(
            choose_mode(&modes, 720, 30),
            Some(3),
            "720p30 sin comprimir y el más ancho"
        );
        assert_eq!(choose_mode(&modes, 1080, 30), Some(0));
        assert_eq!(
            choose_mode(&modes, 1080, 4),
            Some(1),
            "si todos pasan de los fps, los más bajos"
        );
        assert_eq!(choose_mode(&modes, 480, 60), Some(6));
        assert_eq!(
            choose_mode(&modes, 100, 30),
            Some(7),
            "nunca por debajo de 360 si hay algo mayor"
        );
        let big = [
            mode(3840, 2160, 30, MFVideoFormat_NV12),
            mode(2560, 1440, 30, MFVideoFormat_NV12),
        ];
        assert_eq!(
            choose_mode(&big, 720, 30),
            Some(1),
            "si todos pasan de la altura, el más pequeño"
        );
        let ntsc = [Mode {
            width: 1280,
            height: 720,
            fps_num: 30000,
            fps_den: 1001,
            subtype: MFVideoFormat_NV12,
        }];
        assert_eq!(choose_mode(&ntsc, 720, 30), Some(0));
        assert_eq!(choose_mode(&[], 720, 30), None);
    }

    #[test]
    fn copies_padded_nv12() {
        let (width, height, pitch) = (4usize, 2usize, 8usize);
        let mut src = vec![0u8; pitch * 3];
        for y in 0..height {
            src[y * pitch..y * pitch + width].fill(10 + y as u8);
        }
        src[pitch * height..pitch * height + width].fill(99);
        let pool =
            BufferPool::new(width as u32, height as u32, NV12_VIDEO, ColorMatrix::Bt601).unwrap();
        let mut frame = pool.next_mut().unwrap();
        assert!(copy_nv12(&src, pitch, height, &mut frame.lock().unwrap()));
        let frame = frame.into_shared();
        let read = frame.lock_read().unwrap();
        assert_eq!(read.plane(0).unwrap().row(1, width), &[11; 4]);
        assert_eq!(read.plane(1).unwrap().row(0, width), &[99; 4]);
        let mut short = pool.next_mut().unwrap();
        assert!(!copy_nv12(
            &src[..pitch * 2],
            pitch,
            height,
            &mut short.lock().unwrap()
        ));
    }

    #[test]
    fn lists_cameras() {
        if !crate::com::media_foundation() {
            println!("se omite: Media Foundation no está disponible");
            return;
        }
        let cameras = list_cameras();
        println!("cámaras: {cameras:#?}");
        assert_eq!(
            connected_camera_id(None),
            cameras.first().map(|c| c.id.clone())
        );
        assert_eq!(connected_camera_id(Some("no-existe")), None);
    }

    fn wait_for_frames(count: &AtomicUsize, at_least: usize, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if count.load(Ordering::Relaxed) >= at_least {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn captures_nv12_frames_and_restarts() {
        if !crate::com::media_foundation() {
            println!("se omite: Media Foundation no está disponible");
            return;
        }
        if list_cameras().is_empty() {
            println!("se omite: no hay ninguna cámara");
            return;
        }
        let frames = Arc::new(AtomicUsize::new(0));
        let bad = Arc::new(AtomicBool::new(false));
        let camera = {
            let (frames, bad) = (frames.clone(), bad.clone());
            CameraCapture::open(None, 720, 30, move |frame, captured| {
                let ok = frame.pixel_format() == NV12_VIDEO
                    && (1..=720).contains(&frame.height())
                    && (1..=16384).contains(&frame.width())
                    && captured <= Instant::now()
                    && frame.lock_read().is_some_and(|l| l.plane(1).is_some());
                if !ok {
                    bad.store(true, Ordering::Relaxed);
                }
                if frames.fetch_add(1, Ordering::Relaxed) == 0 {
                    println!("primer frame: {frame:?}");
                }
            })
        };
        let camera = match camera {
            Ok(c) => c,
            Err(e) => {
                println!("se omite: {e}");
                return;
            }
        };
        assert!(!camera.device_id().is_empty());
        if !wait_for_frames(&frames, 3, Duration::from_secs(3)) && !camera.is_running() {
            println!("se omite: la cámara no da frames (¿en uso por otra aplicación?)");
            return;
        }
        assert!(frames.load(Ordering::Relaxed) >= 3, "no llegan frames");
        assert!(
            !bad.load(Ordering::Relaxed),
            "frames con formato inesperado"
        );
        assert!(camera.device_connected());

        camera.stop();
        assert!(!camera.is_running());
        let stopped = frames.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            frames.load(Ordering::Relaxed),
            stopped,
            "sigue dando frames tras stop"
        );

        camera.start();
        assert!(camera.is_running());
        assert!(
            wait_for_frames(&frames, stopped + 3, Duration::from_secs(3)),
            "no vuelve tras start"
        );
        assert!(!bad.load(Ordering::Relaxed));
    }
}
