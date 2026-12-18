//! Codificador de vídeo H.264 / HEVC con Media Foundation.
//!
//! Por hardware usa el MFT del fabricante (NVENC, AMF, Quick Sync) con el
//! dispositivo D3D11 compartido: las salidas NV12 del compositor entran sin
//! copias. Por software, el codificador H.264 de Microsoft (lee el frame a memoria).
//!
//! Los paquetes salen en formato AVCC/HVCC (NAL con longitud de 4 bytes, sin
//! los conjuntos de parámetros) y, en cada keyframe, el registro
//! `avcC`/`hvcC` con los SPS/PPS(/VPS) vigentes, listos para FLV y MP4.
//!
//! Los MFT por hardware son asíncronos: un hilo espera sus eventos
//! (`METransformNeedInput` / `METransformHaveOutput`) y `encode` entrega el
//! frame en cuanto el MFT lo pide (si ya lo pidió, en el mismo hilo que llama).
//! El de software es síncrono: un hilo propio alterna `ProcessInput` y
//! `ProcessOutput` con los frames de una cola corta.

use crate::frame::PixelBuffer;
use parking_lot::{Condvar, Mutex};
use std::cell::Cell;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};
use windows_core::{GUID, HRESULT, Interface, PWSTR};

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

type OutputFn = Box<dyn Fn(Result<Packet<'_>, i32>) + Send + Sync>;

/// Frames que esperan a que el MFT los pida. Con el compositor a 60 fps son
/// 50 ms de margen: si se llena, el codificador no da abasto.
const QUEUE_LIMIT: usize = 3;
/// Intentos de abrir una sesión por hardware y espera entre ellos.
const SESSION_ATTEMPTS: u32 = 4;
const SESSION_RETRY: Duration = Duration::from_millis(250);
/// Lo que `encode` espera, como mucho, a que haya sitio en la cola (sólo pasa
/// con la GPU saturada: es mejor retrasar un tick que perder el frame).
const QUEUE_WAIT: Duration = Duration::from_millis(100);
/// Frames entregados al MFT cuya textura se retiene hasta que sale su paquete.
const IN_FLIGHT_LIMIT: usize = 32;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const HNS_PER_MS: i64 = 10_000;

thread_local! {
    /// Hilos que están entregando paquetes (ver `crate::outside_callback`).
    static DELIVERING: Cell<u32> = const { Cell::new(0) };
}

// ---------- Enumeración ----------

fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    }
}

/// Toma la propiedad de un array de `IMFActivate` devuelto por `MFTEnum*`.
///
/// # Safety
/// `array` es nulo o apunta a `count` entradas reservadas con `CoTaskMemAlloc`.
unsafe fn take_activates(array: *mut Option<IMFActivate>, count: u32) -> Vec<IMFActivate> {
    if array.is_null() {
        return Vec::new();
    }
    // SAFETY: lo garantiza quien llama; cada entrada se mueve fuera una sola vez
    // y después se libera el array (no las interfaces, que ya son nuestras).
    unsafe {
        let list = std::slice::from_raw_parts_mut(array, count as usize).iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(array as *const _));
        list
    }
}

/// Los MFT que codifican NV12 a `codec`, en orden de preferencia del sistema.
/// Por hardware, sólo los de la GPU del dispositivo compartido (si se sabe).
fn enumerate(codec: Codec, hardware: bool) -> Vec<IMFActivate> {
    if !crate::com::media_foundation() {
        return Vec::new();
    }
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
    let flags = if hardware {
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0)
    } else {
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0)
    };
    if hardware && let Some(gpu) = crate::d3d::gpu() {
        let mut attributes = None;
        let mut array = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: tipos y salidas locales que viven toda la llamada; el array
        // devuelto se toma con `take_activates` (que lo libera).
        let found = unsafe {
            MFCreateAttributes(&mut attributes, 1).ok().and_then(|()| {
                let attributes = attributes.as_ref()?;
                attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &gpu.luid().to_le_bytes()).ok()?;
                MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), attributes, &mut array, &mut count).ok()?;
                Some(take_activates(array, count))
            })
        };
        if let Some(found) = found
            && !found.is_empty()
        {
            return found;
        }
    }
    let mut array = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: igual que arriba.
    unsafe {
        match MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut array, &mut count) {
            Ok(()) => take_activates(array, count),
            Err(e) => {
                log::warn!("Media Foundation: no se pudieron enumerar los codificadores {codec:?}: {e}");
                Vec::new()
            }
        }
    }
}

/// ¿Hay codificador para `codec` (por hardware si `hardware`)?
pub fn available(codec: Codec, hardware: bool) -> bool {
    !enumerate(codec, hardware).is_empty()
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut text = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: salidas locales; la cadena la reserva MF y se libera aquí.
    unsafe {
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut len).is_err() || text.is_null() {
            return String::new();
        }
        let name = String::from_utf16_lossy(std::slice::from_raw_parts(text.0, len as usize));
        CoTaskMemFree(Some(text.0 as *const _));
        name
    }
}

// ---------- ICodecAPI ----------

fn variant_u32(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt: VT_UI4, Anonymous: VARIANT_0_0_0 { ulVal: value }, ..Default::default() }),
        },
    }
}

fn variant_bool(value: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                Anonymous: VARIANT_0_0_0 { boolVal: VARIANT_BOOL(if value { -1 } else { 0 }) },
                ..Default::default()
            }),
        },
    }
}

/// Propiedades que un MFT no admite, ya avisadas (una vez por MFT y propiedad).
static UNSUPPORTED: Mutex<Vec<(String, u128)>> = Mutex::new(Vec::new());

struct CodecApi {
    api: Option<ICodecAPI>,
    name: String,
}

impl CodecApi {
    fn set(&self, key: &GUID, label: &str, value: &VARIANT) -> bool {
        let Some(api) = &self.api else { return false };
        // SAFETY: `key` y `value` son referencias válidas; el VARIANT es un valor
        // simple (UI4/BOOL) sin memoria propia.
        match unsafe { api.SetValue(key, value) } {
            Ok(()) => true,
            Err(e) => {
                let mut warned = UNSUPPORTED.lock();
                let id = (self.name.clone(), key.to_u128());
                if !warned.contains(&id) {
                    log::info!("{}: no admite {label} ({e})", self.name);
                    warned.push(id);
                }
                false
            }
        }
    }

    fn set_u32(&self, key: &GUID, label: &str, value: u32) -> bool {
        self.set(key, label, &variant_u32(value))
    }

    fn set_bool(&self, key: &GUID, label: &str, value: bool) -> bool {
        self.set(key, label, &variant_bool(value))
    }
}

// ---------- Sesión ----------

/// El MFT y sus interfaces.
struct Mft {
    transform: IMFTransform,
    activate: IMFActivate,
    events: Option<IMFMediaEventGenerator>,
    codec_api: CodecApi,
}

/// Lo que espera a entrar en el MFT.
struct Pending {
    frame: PixelBuffer,
    pts: i64,
    duration: i64,
    keyframe: bool,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Pending>,
    /// `METransformNeedInput` recibidos sin frame que darles.
    need_input: u32,
    /// Frames dentro del MFT asíncrono (su textura no puede volver a la reserva).
    in_flight: VecDeque<(i64, PixelBuffer)>,
    closing: bool,
    drained: bool,
    finished: bool,
}

struct Shared {
    mft: Mft,
    output: OutputFn,
    width: u32,
    height: u32,
    asynchronous: bool,
    /// El MFT lee texturas D3D11 (tiene el gestor DXGI).
    d3d: bool,
    provides_samples: bool,
    output_size: u32,
    bitrate_peak: Option<f32>,
    state: Mutex<State>,
    changed: Condvar,
    packetizer: Mutex<Packetizer>,
    /// HRESULT que hace fallar los envíos (sesión perdida), o 0.
    failed: AtomicI32,
}

// SAFETY: los MFT de vídeo se crean en el MTA y los asíncronos deben ser
// seguros entre hilos (requisito de Media Foundation). El síncrono sólo lo usa
// su hilo de trabajo (y `ICodecAPI`, que el MFT de Microsoft serializa); las
// colas y el estado van con cerrojos.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

/// Una sesión de codificación. Al soltarla se vacía (entrega lo pendiente) y se cierra.
pub struct VideoEncoder {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    name: String,
    hardware: bool,
}

impl VideoEncoder {
    /// `output` recibe cada paquete (o el HRESULT de un fallo) en el hilo del
    /// codificador, en orden de decodificación.
    pub fn new(options: &EncoderOptions, output: impl Fn(Result<Packet<'_>, i32>) + Send + Sync + 'static) -> Result<Self, String> {
        let o = options;
        if !(16..=8192).contains(&o.width) || !(16..=8192).contains(&o.height) || !o.width.is_multiple_of(2) || !o.height.is_multiple_of(2)
        {
            return Err(format!("tamaño de vídeo no válido: {}×{}", o.width, o.height));
        }
        if o.fps == 0 || o.bitrate_bps == 0 {
            return Err("fps y bitrate deben ser mayores que cero".into());
        }
        if !crate::com::media_foundation() {
            return Err("Media Foundation no está disponible".into());
        }
        let mut output: Option<OutputFn> = Some(Box::new(output));
        let mut errors = Vec::new();
        // Los drivers limitan las sesiones simultáneas por GPU y sueltan las
        // cerradas con algo de retraso: al reiniciar un directo enseguida, el
        // primer intento puede fallar aunque el siguiente ya funcione.
        let attempts = if o.hardware { SESSION_ATTEMPTS } else { 1 };
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(SESSION_RETRY);
            }
            let candidates = enumerate(o.codec, o.hardware);
            if candidates.is_empty() {
                return Err(match (o.codec, o.hardware) {
                    (Codec::Hevc, false) => "no hay codificador HEVC por software".into(),
                    (codec, true) => format!("no hay codificador {codec:?} por hardware"),
                    (codec, false) => format!("no hay codificador {codec:?} por software"),
                });
            }
            errors.clear();
            for activate in candidates {
                let name = friendly_name(&activate);
                match open(o, activate, &name) {
                    Ok(shared) => {
                        let output = output.take().ok_or("codificador ya creado")?;
                        let shared = Arc::new(Shared { output, ..shared });
                        let worker = shared.clone();
                        let thread = std::thread::Builder::new()
                            .name("midulive.encoder".into())
                            .spawn(move || {
                                crate::com::ensure_mta();
                                if worker.asynchronous { event_loop(&worker) } else { sync_loop(&worker) }
                            })
                            .map_err(|e| format!("no se pudo crear el hilo del codificador: {e}"))?;
                        log::info!("Codificador {:?} {}: {name}", o.codec, if o.hardware { "por hardware" } else { "por software" });
                        return Ok(Self { shared, thread: Some(thread), name, hardware: o.hardware });
                    }
                    Err((activate, e)) => {
                        log::warn!("No se pudo abrir {name} (intento {}): {e}", attempt + 1);
                        // SAFETY: suelta el MFT que se llegó a crear (o nada).
                        let _ = unsafe { activate.ShutdownObject() };
                        bury(Grave { _transform: None, _activate: activate });
                        errors.push(format!("{name}: {e}"));
                    }
                }
            }
        }
        Err(errors.join("; "))
    }

    /// Envía un frame NV12 (de cualquier tamaño: se escala en la GPU al de la
    /// sesión). Devuelve el HRESULT si el codificador lo rechaza.
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64, keyframe: bool) -> Result<(), i32> {
        let shared = &*self.shared;
        let failed = shared.failed.load(Ordering::Acquire);
        if failed != 0 {
            return Err(failed);
        }
        if !frame.is_planar() {
            return Err(E_INVALIDARG.0);
        }
        let frame = if (frame.width() as u32, frame.height() as u32) == (shared.width, shared.height) {
            frame.clone()
        } else {
            crate::render::scale_nv12(frame, shared.width, shared.height).ok_or(E_FAIL.0)?
        };
        let pending = Pending {
            frame,
            pts: (pts_ms as i64).saturating_mul(HNS_PER_MS),
            duration: (duration_ms as i64).saturating_mul(HNS_PER_MS),
            keyframe,
        };
        let mut state = shared.state.lock();
        if state.closing || state.finished {
            return Err(MF_E_SHUTDOWN.0);
        }
        if shared.asynchronous && state.need_input > 0 && state.queue.is_empty() {
            state.need_input -= 1;
            return shared.submit(&mut state, pending).map_err(|e| shared.fail(e));
        }
        // Un codificador momentáneamente ocupado (un keyframe grande) suele
        // liberar sitio enseguida: se espera como mucho un frame antes de rechazarlo.
        let deadline = Instant::now() + QUEUE_WAIT;
        while state.queue.len() >= QUEUE_LIMIT {
            if shared.changed.wait_until(&mut state, deadline).timed_out() && state.queue.len() >= QUEUE_LIMIT {
                return Err(MF_E_NOTACCEPTING.0);
            }
            if state.closing || state.finished {
                return Err(MF_E_SHUTDOWN.0);
            }
        }
        state.queue.push_back(pending);
        shared.changed.notify_all();
        Ok(())
    }

    /// Cambia el bitrate en marcha.
    pub fn set_bitrate(&self, bps: u32) -> bool {
        if bps == 0 {
            return false;
        }
        let api = &self.shared.mft.codec_api;
        let ok = api.set_u32(&CODECAPI_AVEncCommonMeanBitRate, "AVEncCommonMeanBitRate", bps);
        if ok && let Some(peak) = self.shared.bitrate_peak {
            api.set_u32(&CODECAPI_AVEncCommonMaxBitRate, "AVEncCommonMaxBitRate", (bps as f32 * peak) as u32);
        }
        ok
    }

    /// ¿Codifica la GPU? (`None`: no se sabe).
    pub fn hardware(&self) -> Option<bool> {
        Some(self.hardware)
    }

    /// Nombre del MFT («NVIDIA H.264 Encoder MFT»).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Simula que el sistema pierde la sesión (pruebas): los envíos siguientes fallan.
    pub fn invalidate(&self) {
        self.shared.failed.store(MF_E_SHUTDOWN.0, Ordering::Release);
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        let shared = self.shared.clone();
        let thread = self.thread.take();
        crate::outside_callback(&DELIVERING, "midulive.encoder.close", move || {
            close(&shared, thread);
            // Sólo el MFT: lo demás (la salida, los frames) se suelta ya.
            bury(Grave { _transform: Some(shared.mft.transform.clone()), _activate: shared.mft.activate.clone() });
        });
    }
}

/// Referencias a un MFT cerrado que lo mantienen vivo un rato más.
struct Grave {
    _transform: Option<IMFTransform>,
    _activate: IMFActivate,
}

// SAFETY: objetos COM libres de hilo (el MFT ya está cerrado); sólo se sueltan.
unsafe impl Send for Grave {}

/// Lo que tarda en soltarse del todo un MFT cerrado.
const GRAVE_TIME: Duration = Duration::from_secs(5);

/// Retiene un MFT ya cerrado unos segundos antes de soltarlo. El de NVIDIA
/// (`nvEncMFT*.dll`) puede tener aún trabajo en la cola de Media Foundation
/// tras `Shutdown`: si el objeto se destruye antes, ese trabajo entra en una
/// sección crítica ya liberada y tumba el proceso.
fn bury(grave: Grave) {
    static GRAVES: Mutex<Vec<(Instant, Grave)>> = Mutex::new(Vec::new());
    let now = Instant::now();
    let expired: Vec<(Instant, Grave)> = {
        let mut graves = GRAVES.lock();
        graves.push((now, grave));
        let keep = graves.iter().position(|(at, _)| now.saturating_duration_since(*at) < GRAVE_TIME).unwrap_or(graves.len());
        graves.drain(..keep).collect()
    };
    // Fuera del cerrojo: soltar un MFT puede esperar al dispositivo D3D11.
    drop(expired);
}

/// Vacía el MFT (entregando lo que quede), lo cierra y espera a su hilo.
fn close(shared: &Shared, thread: Option<JoinHandle<()>>) {
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    let lost = shared.failed.load(Ordering::Acquire) != 0;
    let mut state = shared.state.lock();
    state.closing = true;
    if lost {
        state.queue.clear();
    }
    shared.changed.notify_all();
    let mut joinable = true;
    if shared.asynchronous {
        while !state.queue.is_empty() && !state.finished {
            if shared.changed.wait_until(&mut state, deadline).timed_out() {
                state.queue.clear();
                break;
            }
        }
        if !lost && !state.finished {
            drop(state);
            let transform = &shared.mft.transform;
            // SAFETY: mensajes sin parámetros a un MFT válido.
            let drain = unsafe {
                transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                    .and_then(|()| transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))
            };
            state = shared.state.lock();
            if drain.is_ok() {
                while !state.drained && !state.finished {
                    if shared.changed.wait_until(&mut state, deadline).timed_out() {
                        log::warn!("Codificador: el vaciado no terminó a tiempo");
                        break;
                    }
                }
            }
        }
        let exited = state.finished || state.drained;
        drop(state);
        // SAFETY: mensajes sin parámetros; `Shutdown` desbloquea el `GetEvent` del hilo.
        unsafe {
            let _ = shared.mft.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            match shared.mft.transform.cast::<IMFShutdown>() {
                Ok(shutdown) => {
                    let _ = shutdown.Shutdown();
                }
                Err(_) if !exited => {
                    log::warn!("Codificador: el MFT no se puede cerrar; su hilo queda suelto");
                    joinable = false;
                }
                Err(_) => {}
            }
        }
    } else {
        drop(state);
    }
    if let Some(thread) = thread
        && joinable
    {
        let _ = thread.join();
    }
    shared.state.lock().in_flight.clear();
    // SAFETY: el hilo ya no usa el MFT; se libera una vez.
    let _ = unsafe { shared.mft.activate.ShutdownObject() };
}

/// Crea y configura el MFT de `activate`. Si falla, devuelve el `IMFActivate`
/// para cerrarlo.
fn open(o: &EncoderOptions, activate: IMFActivate, name: &str) -> Result<Shared, (IMFActivate, String)> {
    match configure(o, &activate, name) {
        Ok((mft_parts, info)) => Ok(Shared {
            mft: Mft { activate, ..mft_parts },
            output: Box::new(|_: Result<Packet<'_>, i32>| {}),
            width: o.width,
            height: o.height,
            asynchronous: info.asynchronous,
            d3d: info.d3d,
            provides_samples: info.provides_samples,
            output_size: info.output_size,
            bitrate_peak: (!o.cbr && o.quality.is_none()).then_some(o.peak_factor.max(1.0)),
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            packetizer: Mutex::new(Packetizer::new(o.codec)),
            failed: AtomicI32::new(0),
        }),
        Err(e) => Err((activate, e)),
    }
}

struct SessionInfo {
    asynchronous: bool,
    d3d: bool,
    provides_samples: bool,
    output_size: u32,
}

fn configure(o: &EncoderOptions, activate: &IMFActivate, name: &str) -> Result<(Mft, SessionInfo), String> {
    let err = |what: &str, e: windows_core::Error| format!("{what}: {e}");
    // SAFETY: llamadas COM sobre interfaces válidas con argumentos locales que
    // viven toda la llamada; el gestor DXGI vive lo que el proceso.
    unsafe {
        let transform: IMFTransform = activate.ActivateObject().map_err(|e| err("ActivateObject", e))?;
        let attributes = transform.GetAttributes().ok();
        let asynchronous = attributes.as_ref().and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok()).unwrap_or(0) != 0;
        if asynchronous && let Some(a) = &attributes {
            a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|e| err("MF_TRANSFORM_ASYNC_UNLOCK", e))?;
        }
        let d3d_aware = attributes.as_ref().and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok()).unwrap_or(0) != 0;
        let mut d3d = false;
        if o.hardware
            && d3d_aware
            && let Some(manager) = crate::d3d::gpu().and_then(|g| g.device_manager())
        {
            match transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) {
                Ok(()) => d3d = true,
                Err(e) => log::warn!("{name}: no acepta el dispositivo D3D11 ({e}); se le darán frames en memoria"),
            }
        }

        let codec_api = CodecApi { api: transform.cast::<ICodecAPI>().ok(), name: name.to_owned() };
        apply_rate_control(&codec_api, o);
        codec_api.set_u32(&CODECAPI_AVEncMPVGOPSize, "AVEncMPVGOPSize", o.max_keyframe_interval);
        codec_api.set_u32(&CODECAPI_AVEncMPVDefaultBPictureCount, "AVEncMPVDefaultBPictureCount", 0);
        codec_api.set_bool(&CODECAPI_AVLowLatencyMode, "AVLowLatencyMode", o.real_time);

        let output = MFCreateMediaType().map_err(|e| err("MFCreateMediaType", e))?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| err("tipo", e))?;
        output.SetGUID(&MF_MT_SUBTYPE, &subtype(o.codec)).map_err(|e| err("tipo", e))?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, o.bitrate_bps).map_err(|e| err("tipo", e))?;
        set_video_format(&output, o).map_err(|e| err("tipo", e))?;
        let profile = match (o.codec, o.profile) {
            (Codec::Hevc, _) => eAVEncH265VProfile_Main_420_8.0 as u32,
            (Codec::H264, Profile::Baseline) => eAVEncH264VProfile_Base.0 as u32,
            (Codec::H264, Profile::Main) => eAVEncH264VProfile_Main.0 as u32,
            (Codec::H264, Profile::High) => eAVEncH264VProfile_High.0 as u32,
        };
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).map_err(|e| err("tipo", e))?;
        transform.SetOutputType(0, &output, 0).map_err(|e| err("SetOutputType", e))?;

        let input = MFCreateMediaType().map_err(|e| err("MFCreateMediaType", e))?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| err("tipo", e))?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| err("tipo", e))?;
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, o.width).map_err(|e| err("tipo", e))?;
        set_video_format(&input, o).map_err(|e| err("tipo", e))?;
        transform.SetInputType(0, &input, 0).map_err(|e| err("SetInputType", e))?;

        let info = transform.GetOutputStreamInfo(0).map_err(|e| err("GetOutputStreamInfo", e))?;
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
        let output_size = info.cbSize.max(o.width * o.height * 3 / 2);

        let events = if asynchronous {
            Some(transform.cast::<IMFMediaEventGenerator>().map_err(|e| err("IMFMediaEventGenerator", e))?)
        } else {
            None
        };
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| err("BEGIN_STREAMING", e))?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| err("START_OF_STREAM", e))?;
        let mft = Mft { transform, activate: activate.clone(), events, codec_api };
        Ok((mft, SessionInfo { asynchronous, d3d, provides_samples, output_size }))
    }
}

/// Tamaño, cadencia, barrido y color (BT.709 en rango vídeo) de un tipo de vídeo.
fn set_video_format(media: &IMFMediaType, o: &EncoderOptions) -> windows_core::Result<()> {
    // SAFETY: atributos simples sobre un tipo propio.
    unsafe {
        media.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(o.width) << 32) | u64::from(o.height))?;
        media.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(o.fps) << 32) | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    Ok(())
}

fn apply_rate_control(api: &CodecApi, o: &EncoderOptions) {
    const MODE: &str = "AVEncCommonRateControlMode";
    if let Some(quality) = o.quality {
        let value = (quality.clamp(0.0, 1.0) * 100.0).round() as u32;
        if api.set_u32(&CODECAPI_AVEncCommonRateControlMode, MODE, eAVEncCommonRateControlMode_Quality.0 as u32)
            && api.set_u32(&CODECAPI_AVEncCommonQuality, "AVEncCommonQuality", value)
        {
            return;
        }
    }
    if o.cbr {
        api.set_u32(&CODECAPI_AVEncCommonRateControlMode, MODE, eAVEncCommonRateControlMode_CBR.0 as u32);
        api.set_u32(&CODECAPI_AVEncCommonMeanBitRate, "AVEncCommonMeanBitRate", o.bitrate_bps);
    } else {
        api.set_u32(&CODECAPI_AVEncCommonRateControlMode, MODE, eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
        api.set_u32(&CODECAPI_AVEncCommonMeanBitRate, "AVEncCommonMeanBitRate", o.bitrate_bps);
        let peak = (o.bitrate_bps as f32 * o.peak_factor.max(1.0)) as u32;
        api.set_u32(&CODECAPI_AVEncCommonMaxBitRate, "AVEncCommonMaxBitRate", peak);
    }
}

impl Shared {
    /// Marca la sesión como perdida con `hr` y lo devuelve.
    fn fail(&self, hr: i32) -> i32 {
        let _ = self.failed.compare_exchange(0, hr, Ordering::AcqRel, Ordering::Acquire);
        hr
    }

    /// Entrega un frame al MFT (con el cerrojo del estado tomado: serializa las entradas).
    fn submit(&self, state: &mut State, pending: Pending) -> Result<(), i32> {
        let sample = self.input_sample(&pending)?;
        if pending.keyframe {
            self.mft.codec_api.set_u32(&CODECAPI_AVEncVideoForceKeyFrame, "AVEncVideoForceKeyFrame", 1);
        }
        // SAFETY: muestra válida para el flujo 0.
        unsafe { self.mft.transform.ProcessInput(0, &sample, 0) }.map_err(|e| e.code().0)?;
        if self.asynchronous && self.d3d && pending.frame.is_gpu() {
            if state.in_flight.len() >= IN_FLIGHT_LIMIT {
                state.in_flight.pop_front();
            }
            state.in_flight.push_back((pending.pts, pending.frame));
        }
        Ok(())
    }

    /// Muestra de entrada: la textura NV12 del frame si el MFT trabaja en la
    /// GPU y el frame está en una sola textura; si no, una copia en memoria.
    fn input_sample(&self, pending: &Pending) -> Result<IMFSample, i32> {
        let frame = &pending.frame;
        let texture = (self.d3d && frame.is_gpu()).then(|| frame.surface().and_then(|s| s.native_nv12().cloned())).flatten();
        // SAFETY: interfaces y punteros locales; la memoria del búfer se escribe
        // entre `Lock` y `Unlock` sin pasar de su longitud máxima.
        unsafe {
            let buffer = match texture {
                Some(texture) => {
                    let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false).map_err(|e| e.code().0)?;
                    let length = buffer.cast::<IMF2DBuffer>().and_then(|b| b.GetContiguousLength()).map_err(|e| e.code().0)?;
                    buffer.SetCurrentLength(length).map_err(|e| e.code().0)?;
                    buffer
                }
                None => self.memory_buffer(frame)?,
            };
            let sample = MFCreateSample().map_err(|e| e.code().0)?;
            sample.AddBuffer(&buffer).map_err(|e| e.code().0)?;
            sample.SetSampleTime(pending.pts).map_err(|e| e.code().0)?;
            sample.SetSampleDuration(pending.duration.max(1)).map_err(|e| e.code().0)?;
            Ok(sample)
        }
    }

    fn memory_buffer(&self, frame: &PixelBuffer) -> Result<IMFMediaBuffer, i32> {
        let (w, h) = (self.width as usize, self.height as usize);
        let size = w * h + w * h / 2;
        let lock = frame.lock_read().ok_or(E_FAIL.0)?;
        let (Some(luma), Some(chroma)) = (lock.plane(0), lock.plane(1)) else { return Err(E_FAIL.0) };
        // SAFETY: el búfer tiene `size` bytes y se escribe sólo dentro de ellos
        // mientras está bloqueado.
        unsafe {
            let buffer = MFCreateAlignedMemoryBuffer(size as u32, 15).map_err(|e| e.code().0)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).map_err(|e| e.code().0)?;
            let out = std::slice::from_raw_parts_mut(data, size);
            let (out_y, out_uv) = out.split_at_mut(w * h);
            for (y, row) in out_y.chunks_exact_mut(w).enumerate() {
                let src = luma.row(y, w);
                row[..src.len()].copy_from_slice(src);
            }
            for (y, row) in out_uv.chunks_exact_mut(w).enumerate() {
                let src = chroma.row(y, w);
                row[..src.len()].copy_from_slice(src);
            }
            let _ = buffer.Unlock();
            buffer.SetCurrentLength(size as u32).map_err(|e| e.code().0)?;
            Ok(buffer)
        }
    }

    /// Una llamada a `ProcessOutput`. `Ok(false)`: el MFT necesita más entrada.
    fn process_output(&self) -> Result<bool, i32> {
        let transform = &self.mft.transform;
        loop {
            let sample = if self.provides_samples {
                None
            } else {
                // SAFETY: crea una muestra propia con un búfer del tamaño que pide el MFT.
                unsafe {
                    let sample = MFCreateSample().map_err(|e| e.code().0)?;
                    let buffer = MFCreateMemoryBuffer(self.output_size).map_err(|e| e.code().0)?;
                    sample.AddBuffer(&buffer).map_err(|e| e.code().0)?;
                    Some(sample)
                }
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: un búfer de salida para el flujo 0; lo que deje el MFT en
            // `pSample`/`pEvents` se toma después (una vez) para liberarlo.
            let result = unsafe { transform.ProcessOutput(0, &mut buffers, &mut status) };
            // SAFETY: cada campo se toma una sola vez y `buffers` no se vuelve a usar.
            let (sample, _events) = unsafe { (ManuallyDrop::take(&mut buffers[0].pSample), ManuallyDrop::take(&mut buffers[0].pEvents)) };
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        self.deliver(&sample);
                    }
                    return Ok(true);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: renegocia el tipo de salida con el que propone el MFT.
                    unsafe {
                        let media = transform.GetOutputAvailableType(0, 0).map_err(|e| e.code().0)?;
                        transform.SetOutputType(0, &media, 0).map_err(|e| e.code().0)?;
                    }
                }
                Err(e) => return Err(e.code().0),
            }
        }
    }

    /// Convierte una muestra de salida en paquete y la entrega.
    fn deliver(&self, sample: &IMFSample) {
        // SAFETY: lecturas de atributos de una muestra válida; el búfer contiguo
        // se lee sólo entre `Lock` y `Unlock`, hasta su longitud actual.
        let (pts, dts, clean) = unsafe {
            let pts = sample.GetSampleTime().unwrap_or(0);
            let dts = sample.GetUINT64(&MFSampleExtension_DecodeTimestamp).map(|t| t as i64).unwrap_or(pts);
            let clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            (pts, dts, clean)
        };
        let mut packetizer = self.packetizer.lock();
        // SAFETY: ver arriba.
        let converted = unsafe {
            let Ok(buffer) = sample.ConvertToContiguousBuffer() else { return };
            let mut data = std::ptr::null_mut();
            let mut len = 0u32;
            if buffer.Lock(&mut data, None, Some(&mut len)).is_err() {
                return;
            }
            let bytes = if data.is_null() { &[][..] } else { std::slice::from_raw_parts(data, len as usize) };
            let keyframe = packetizer.convert(bytes, clean);
            let _ = buffer.Unlock();
            keyframe
        };
        let keyframe = match converted {
            Some(keyframe) => keyframe,
            None => return,
        };
        if keyframe && packetizer.config.is_empty() {
            let header = self.sequence_header();
            packetizer.load_parameter_sets(&header);
        }
        let packet = Packet {
            data: &packetizer.data,
            pts_ms: hns_to_ms(pts),
            dts_ms: hns_to_ms(dts),
            keyframe,
            config: (keyframe && !packetizer.config.is_empty()).then_some(&packetizer.config[..]),
        };
        crate::deliver(&DELIVERING, || (self.output)(Ok(packet)));
        drop(packetizer);
        if self.asynchronous {
            let mut state = self.state.lock();
            while state.in_flight.front().is_some_and(|(t, _)| *t <= pts) {
                state.in_flight.pop_front();
            }
        }
    }

    /// `MF_MT_MPEG_SEQUENCE_HEADER` del tipo de salida (SPS/PPS en Annex B), si lo hay.
    fn sequence_header(&self) -> Vec<u8> {
        // SAFETY: lectura de un blob del tipo actual en un búfer de su tamaño.
        unsafe {
            let Ok(media) = self.mft.transform.GetOutputCurrentType(0) else { return Vec::new() };
            let Ok(size) = media.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else { return Vec::new() };
            let mut blob = vec![0u8; size as usize];
            if media.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None).is_err() {
                return Vec::new();
            }
            blob
        }
    }

    fn report(&self, hr: i32) {
        self.fail(hr);
        crate::deliver(&DELIVERING, || (self.output)(Err(hr)));
    }
}

fn hns_to_ms(t: i64) -> i64 {
    (t + HNS_PER_MS / 2).div_euclid(HNS_PER_MS)
}

/// Hilo de eventos de un MFT asíncrono.
fn event_loop(shared: &Shared) {
    let Some(events) = &shared.mft.events else { return };
    loop {
        // SAFETY: espera bloqueante del siguiente evento; `Shutdown` la desbloquea.
        let event = match unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
            Ok(event) => event,
            Err(e) => {
                if !shared.state.lock().closing {
                    log::warn!("Codificador: se perdió la cola de eventos: {e}");
                    shared.report(e.code().0);
                }
                break;
            }
        };
        // SAFETY: lecturas de un evento válido.
        let (kind, status) = unsafe { (event.GetType().unwrap_or(0), event.GetStatus().unwrap_or(HRESULT(0))) };
        if status.is_err() {
            log::warn!("Codificador: evento {kind} con error {status:?}");
            shared.report(status.0);
            break;
        }
        if kind == METransformNeedInput.0 as u32 {
            let mut state = shared.state.lock();
            match state.queue.pop_front() {
                Some(pending) => {
                    if let Err(hr) = shared.submit(&mut state, pending) {
                        drop(state);
                        shared.report(hr);
                        continue;
                    }
                }
                None => state.need_input += 1,
            }
            shared.changed.notify_all();
        } else if kind == METransformHaveOutput.0 as u32 {
            if let Err(hr) = shared.process_output() {
                log::warn!("Codificador: ProcessOutput falló: {hr:#010x}");
                shared.report(hr);
            }
        } else if kind == METransformDrainComplete.0 as u32 {
            let mut state = shared.state.lock();
            state.drained = true;
            shared.changed.notify_all();
            if state.closing {
                break;
            }
        } else if kind == MEError.0 as u32 {
            shared.report(E_FAIL.0);
            break;
        }
    }
    let mut state = shared.state.lock();
    state.finished = true;
    shared.changed.notify_all();
}

/// Hilo de trabajo de un MFT síncrono.
fn sync_loop(shared: &Shared) {
    let transform = &shared.mft.transform;
    loop {
        let pending = {
            let mut state = shared.state.lock();
            while state.queue.is_empty() && !state.closing {
                shared.changed.wait(&mut state);
            }
            let Some(pending) = state.queue.pop_front() else { break };
            shared.changed.notify_all();
            pending
        };
        if shared.failed.load(Ordering::Acquire) != 0 {
            continue;
        }
        let sample = match shared.input_sample(&pending) {
            Ok(sample) => sample,
            Err(hr) => {
                shared.report(hr);
                continue;
            }
        };
        if pending.keyframe {
            shared.mft.codec_api.set_u32(&CODECAPI_AVEncVideoForceKeyFrame, "AVEncVideoForceKeyFrame", 1);
        }
        let mut result = Ok(());
        for _ in 0..2 {
            // SAFETY: muestra válida para el flujo 0.
            result = unsafe { transform.ProcessInput(0, &sample, 0) }.map_err(|e| e.code());
            match result {
                Err(code) if code == MF_E_NOTACCEPTING => {
                    if let Err(hr) = drain_outputs(shared) {
                        result = Err(HRESULT(hr));
                        break;
                    }
                }
                _ => break,
            }
        }
        if let Err(code) = result {
            shared.report(code.0);
            continue;
        }
        if let Err(hr) = drain_outputs(shared) {
            shared.report(hr);
        }
    }
    if shared.failed.load(Ordering::Acquire) == 0 {
        // SAFETY: mensajes sin parámetros a un MFT válido.
        let drained = unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .and_then(|()| transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))
        };
        if drained.is_ok() {
            let _ = drain_outputs(shared);
        }
    }
    // SAFETY: mensaje sin parámetros.
    let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    let mut state = shared.state.lock();
    state.finished = true;
    shared.changed.notify_all();
}

fn drain_outputs(shared: &Shared) -> Result<(), i32> {
    while shared.process_output()? {}
    Ok(())
}

// ---------- Annex B → AVCC/HVCC ----------

/// Convierte la salida Annex B del MFT en NAL con longitud y mantiene los
/// conjuntos de parámetros vigentes y su registro `avcC`/`hvcC`.
struct Packetizer {
    codec: Codec,
    data: Vec<u8>,
    config: Vec<u8>,
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

/// Tipo de NAL según el códec.
fn nal_type(codec: Codec, nal: &[u8]) -> u8 {
    match codec {
        Codec::H264 => nal[0] & 0x1F,
        Codec::Hevc => (nal[0] >> 1) & 0x3F,
    }
}

const H264_IDR: u8 = 5;
const H264_SPS: u8 = 7;
const H264_PPS: u8 = 8;
const H264_AUD: u8 = 9;
const HEVC_IRAP: std::ops::RangeInclusive<u8> = 16..=21;
const HEVC_VPS: u8 = 32;
const HEVC_SPS: u8 = 33;
const HEVC_PPS: u8 = 34;
const HEVC_AUD: u8 = 35;

/// NAL de un flujo Annex B (o, si no empieza por un código de inicio, con longitud de 4 bytes).
fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let annex_b = data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]);
    if !annex_b {
        let mut nals = Vec::new();
        let mut rest = data;
        while rest.len() >= 4 {
            let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            if len == 0 || len > rest.len() - 4 {
                break;
            }
            nals.push(&rest[4..4 + len]);
            rest = &rest[4 + len..];
        }
        return nals;
    }
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (k, &start) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map_or(data.len(), |&next| next - 3);
        let mut nal = &data[start..end];
        while let [rest @ .., 0] = nal {
            nal = rest;
        }
        if !nal.is_empty() {
            nals.push(nal);
        }
    }
    nals
}

impl Packetizer {
    fn new(codec: Codec) -> Self {
        Self { codec, data: Vec::new(), config: Vec::new(), vps: Vec::new(), sps: Vec::new(), pps: Vec::new() }
    }

    /// Rellena `data` con los NAL de vídeo de `bytes`. Devuelve si es keyframe,
    /// o `None` si no hay nada que entregar.
    fn convert(&mut self, bytes: &[u8], clean_point: bool) -> Option<bool> {
        self.data.clear();
        let mut keyframe = clean_point;
        let mut params_changed = false;
        for nal in split_nals(bytes) {
            let kind = nal_type(self.codec, nal);
            let slot = match (self.codec, kind) {
                (Codec::H264, H264_SPS) | (Codec::Hevc, HEVC_SPS) => Some(&mut self.sps),
                (Codec::H264, H264_PPS) | (Codec::Hevc, HEVC_PPS) => Some(&mut self.pps),
                (Codec::Hevc, HEVC_VPS) => Some(&mut self.vps),
                _ => None,
            };
            if let Some(slot) = slot {
                if slot.as_slice() != nal {
                    slot.clear();
                    slot.extend_from_slice(nal);
                    params_changed = true;
                }
                continue;
            }
            match (self.codec, kind) {
                (Codec::H264, H264_AUD) | (Codec::Hevc, HEVC_AUD) => continue,
                (Codec::H264, H264_IDR) => keyframe = true,
                (Codec::Hevc, k) if HEVC_IRAP.contains(&k) => keyframe = true,
                _ => {}
            }
            self.data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            self.data.extend_from_slice(nal);
        }
        if params_changed || (keyframe && self.config.is_empty()) {
            self.rebuild_config();
        }
        (!self.data.is_empty()).then_some(keyframe)
    }

    /// Toma los conjuntos de parámetros de una cabecera Annex B (la del tipo de salida).
    fn load_parameter_sets(&mut self, header: &[u8]) {
        for nal in split_nals(header) {
            match (self.codec, nal_type(self.codec, nal)) {
                (Codec::H264, H264_SPS) | (Codec::Hevc, HEVC_SPS) => self.sps = nal.to_vec(),
                (Codec::H264, H264_PPS) | (Codec::Hevc, HEVC_PPS) => self.pps = nal.to_vec(),
                (Codec::Hevc, HEVC_VPS) => self.vps = nal.to_vec(),
                _ => {}
            }
        }
        self.rebuild_config();
    }

    fn rebuild_config(&mut self) {
        let config = match self.codec {
            Codec::H264 => avcc_record(&self.sps, &self.pps),
            Codec::Hevc => hvcc_record(&self.vps, &self.sps, &self.pps),
        };
        self.config = config.unwrap_or_default();
    }
}

/// RBSP de un NAL: sin los bytes de prevención de emulación (`00 00 03`).
fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Lector de bits big-endian con Exp-Golomb.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, n: u32) -> Option<u64> {
        let mut value = 0u64;
        for _ in 0..n {
            value = (value << 1) | u64::from(self.bit()?);
        }
        Some(value)
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        self.bits(n).map(|v| v as u32)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos += n;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)?) as u32)
    }
}

/// Croma y profundidad de un SPS H.264 (los perfiles altos los declaran).
fn h264_sps_format(sps: &[u8]) -> Option<(u32, u32, u32)> {
    let data = rbsp(sps.get(1..)?);
    let mut r = Bits::new(&data);
    let profile = r.u(8)?;
    r.skip(16)?;
    r.ue()?;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.skip(1)?;
        }
        return Some((chroma, r.ue()?, r.ue()?));
    }
    Some((1, 0, 0))
}

/// Registro `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15 §5.3.3).
fn avcc_record(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() || sps.len() > 0xFFFF || pps.len() > 0xFFFF {
        return None;
    }
    let mut out = vec![1, sps[1], sps[2], sps[3], 0xFC | 3, 0xE0 | 1];
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    if matches!(sps[1], 100 | 110 | 122 | 144) {
        let (chroma, luma_depth, chroma_depth) = h264_sps_format(sps)?;
        out.extend_from_slice(&[0xFC | chroma as u8, 0xF8 | luma_depth as u8, 0xF8 | chroma_depth as u8, 0]);
    }
    Some(out)
}

/// Lo que el `hvcC` copia del SPS de HEVC.
struct HevcSps {
    profile_space_tier_idc: u8,
    compatibility: u32,
    constraints: u64,
    level: u8,
    chroma: u32,
    luma_depth: u32,
    chroma_depth: u32,
    temporal_layers: u32,
    temporal_nested: bool,
}

fn parse_hevc_sps(sps: &[u8]) -> Option<HevcSps> {
    let data = rbsp(sps.get(2..)?);
    let mut r = Bits::new(&data);
    r.u(4)?;
    let max_sub_layers = r.u(3)?;
    let temporal_nested = r.u(1)? == 1;
    // profile_tier_level(1, sps_max_sub_layers_minus1)
    let profile_space_tier_idc = r.u(8)? as u8;
    let compatibility = r.u(32)?;
    let constraints = r.bits(48)?;
    let level = r.u(8)? as u8;
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..max_sub_layers as usize {
        sub_profile[i] = r.u(1)? == 1;
        sub_level[i] = r.u(1)? == 1;
    }
    if max_sub_layers > 0 {
        r.skip(2 * (8 - max_sub_layers as usize))?;
    }
    for i in 0..max_sub_layers as usize {
        if sub_profile[i] {
            r.skip(88)?;
        }
        if sub_level[i] {
            r.skip(8)?;
        }
    }
    r.ue()?;
    let chroma = r.ue()?;
    if chroma == 3 {
        r.skip(1)?;
    }
    r.ue()?;
    r.ue()?;
    if r.u(1)? == 1 {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    let luma_depth = r.ue()?;
    let chroma_depth = r.ue()?;
    Some(HevcSps {
        profile_space_tier_idc,
        compatibility,
        constraints,
        level,
        chroma,
        luma_depth,
        chroma_depth,
        temporal_layers: max_sub_layers + 1,
        temporal_nested,
    })
}

/// Registro `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15 §8.3.3).
fn hvcc_record(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if vps.is_empty() || pps.is_empty() || [vps, sps, pps].iter().any(|n| n.len() > 0xFFFF) {
        return None;
    }
    let info = parse_hevc_sps(sps)?;
    let mut out = vec![1, info.profile_space_tier_idc];
    out.extend_from_slice(&info.compatibility.to_be_bytes());
    out.extend_from_slice(&info.constraints.to_be_bytes()[2..]);
    out.push(info.level);
    out.extend_from_slice(&[0xF0, 0x00]);
    out.push(0xFC);
    out.push(0xFC | (info.chroma as u8 & 3));
    out.push(0xF8 | (info.luma_depth as u8 & 7));
    out.push(0xF8 | (info.chroma_depth as u8 & 7));
    out.extend_from_slice(&[0, 0]);
    out.push(((info.temporal_layers as u8 & 7) << 3) | (u8::from(info.temporal_nested) << 2) | 3);
    out.push(3);
    for (kind, nal) in [(HEVC_VPS, vps), (HEVC_SPS, sps), (HEVC_PPS, pps)] {
        out.push(0x80 | kind);
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{BufferPool, ColorMatrix, NV12_VIDEO};
    use crate::render::{DrawLayer, Renderer, TargetFormat, Uniforms};
    use std::sync::mpsc;

    struct Out {
        data: Vec<u8>,
        pts: i64,
        dts: i64,
        keyframe: bool,
        config: Option<Vec<u8>>,
    }

    fn options(codec: Codec, hardware: bool) -> EncoderOptions {
        EncoderOptions {
            width: 640,
            height: 360,
            fps: 30,
            bitrate_bps: 2_000_000,
            codec,
            hardware,
            profile: Profile::High,
            cbr: true,
            peak_factor: 1.5,
            quality: None,
            real_time: true,
            max_keyframe_interval: 120,
        }
    }

    fn start(o: &EncoderOptions) -> (VideoEncoder, mpsc::Receiver<Result<Out, i32>>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let encoder = VideoEncoder::new(o, move |p| {
            let item = p.map(|p| Out {
                data: p.data.to_vec(),
                pts: p.pts_ms,
                dts: p.dts_ms,
                keyframe: p.keyframe,
                config: p.config.map(<[u8]>::to_vec),
            });
            let _ = tx.lock().send(item);
        })
        .unwrap();
        (encoder, rx)
    }

    fn solid(rgb: u32) -> DrawLayer {
        let [r, g, b] = [(rgb >> 16) & 0xFF, (rgb >> 8) & 0xFF, rgb & 0xFF].map(|c| c as f32 / 255.0);
        DrawLayer {
            uniforms: Uniforms {
                rect: [-0.5, 0.5, 0.5, -0.5],
                color: [r, g, b, 1.0],
                decode: [0.0, 1.0, 1.0, 1.0],
                region: [0.0, 0.0, 1.0, 1.0],
                quad: [320.0, 180.0, 0.0, 0.0],
                ..Uniforms::default()
            },
            frame: None,
            person: None,
            key: None,
        }
    }

    /// Frames del compositor (GPU) o en memoria, con contenido que cambia.
    fn frames(gpu: bool, width: u32, height: u32) -> impl FnMut(usize) -> PixelBuffer {
        let pool = if gpu {
            BufferPool::render_targets(width, height, NV12_VIDEO, ColorMatrix::Bt709).unwrap()
        } else {
            BufferPool::new(width, height, NV12_VIDEO, ColorMatrix::Bt709).unwrap()
        };
        let mut renderer = if gpu { Renderer::new() } else { None };
        move |i| {
            if let Some(renderer) = renderer.as_mut() {
                let frame = pool.next().unwrap();
                let format = TargetFormat { matrix: ColorMatrix::Bt709, video_range: true };
                let colors = [0xFF0000, 0x00FF00, 0x0000FF, 0xFFFF00];
                assert!(renderer.draw(&frame, format, colors[(i / 7) % 4], &mut [solid(colors[(i / 3 + 1) % 4])]));
                frame
            } else {
                let mut frame = pool.next_mut().unwrap();
                {
                    let mut lock = frame.lock().unwrap();
                    let y = lock.plane_mut(0).unwrap();
                    let stride = y.stride;
                    for (row, line) in y.data.chunks_mut(stride).enumerate() {
                        for (x, px) in line.iter_mut().enumerate() {
                            *px = (16 + ((x + row + i * 4) % 200)) as u8;
                        }
                    }
                    lock.plane_mut(1).unwrap().data.fill(128);
                }
                frame.into_shared()
            }
        }
    }

    fn check_nals(codec: Codec, data: &[u8]) {
        let mut rest = data;
        assert!(!rest.is_empty());
        while !rest.is_empty() {
            assert!(rest.len() >= 4);
            let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            assert!(len > 0 && len <= rest.len() - 4, "la longitud AVCC se sale del paquete");
            let kind = nal_type(codec, &rest[4..]);
            let forbidden: &[u8] = match codec {
                Codec::H264 => &[H264_SPS, H264_PPS, H264_AUD],
                Codec::Hevc => &[HEVC_VPS, HEVC_SPS, HEVC_PPS, HEVC_AUD],
            };
            assert!(!forbidden.contains(&kind), "NAL {kind} no debería ir en los datos");
            rest = &rest[4 + len..];
        }
    }

    fn check_config(codec: Codec, config: &[u8]) {
        match codec {
            Codec::H264 => {
                assert_eq!(config[0], 1);
                assert_eq!(config[5] & 0x1F, 1, "un SPS");
                let sps_len = u16::from_be_bytes([config[6], config[7]]) as usize;
                assert_eq!(config[8] & 0x1F, H264_SPS);
                assert_eq!(&config[1..4], &config[9..12], "perfil y nivel del SPS");
                assert_eq!(config[8 + sps_len], 1, "un PPS");
                assert_eq!(config[9 + sps_len + 2] & 0x1F, H264_PPS);
            }
            Codec::Hevc => {
                assert_eq!(config[0], 1);
                assert_eq!(config[1] & 0x1F, 1, "perfil Main");
                assert_eq!(config[16] & 3, 1, "4:2:0");
                assert_eq!(config[22], 3);
                let mut pos = 23;
                for kind in [HEVC_VPS, HEVC_SPS, HEVC_PPS] {
                    assert_eq!(config[pos] & 0x3F, kind);
                    assert_eq!(u16::from_be_bytes([config[pos + 1], config[pos + 2]]), 1);
                    let len = u16::from_be_bytes([config[pos + 3], config[pos + 4]]) as usize;
                    assert_eq!(nal_type(Codec::Hevc, &config[pos + 5..]), kind);
                    pos += 5 + len;
                }
                assert_eq!(pos, config.len());
            }
        }
    }

    fn run(codec: Codec, hardware: bool) {
        let o = options(codec, hardware);
        let (encoder, rx) = start(&o);
        println!("{codec:?} hardware={hardware}: {} (GPU: {:?}, D3D11: {})", encoder.name(), encoder.hardware(), encoder.shared.d3d);
        let mut next = frames(hardware, 640, 360);
        let mut big = frames(hardware, 1280, 720);
        let mut sent = Vec::new();
        for i in 0..61 {
            // El último llega a 1280×720 y se escala al tamaño de la sesión.
            let frame = if i == 60 { big(i) } else { next(i) };
            let pts = i as u64 * 33;
            let mut tries = 0;
            while let Err(hr) = encoder.encode(&frame, pts, 33, i == 0 || i == 40) {
                assert_eq!(hr, MF_E_NOTACCEPTING.0, "encode falló: {hr:#x}");
                tries += 1;
                assert!(tries < 400, "la cola no avanza");
                std::thread::sleep(Duration::from_millis(5));
            }
            sent.push(pts as i64);
        }
        drop(encoder);
        let packets: Vec<Out> = rx.try_iter().map(|p| p.expect("paquete con error")).collect();
        let keyframes: Vec<i64> = packets.iter().filter(|p| p.keyframe).map(|p| p.pts).collect();
        let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
        println!("  {} paquetes, {bytes} bytes, keyframes en {keyframes:?}", packets.len());
        if let Some(config) = &packets.first().and_then(|p| p.config.clone()) {
            println!("  config: {:02x?}", &config[..config.len().min(24)]);
        }
        assert!(packets.len() >= 55, "{} paquetes", packets.len());
        let first = &packets[0];
        assert!(first.keyframe, "el primero es keyframe");
        check_config(codec, first.config.as_deref().expect("registro en el primer keyframe"));
        let mut last_dts = i64::MIN;
        for p in &packets {
            check_nals(codec, &p.data);
            assert!(p.dts > last_dts, "dts creciente");
            last_dts = p.dts;
            assert!(sent.contains(&p.pts), "pts {} no enviado", p.pts);
            assert_eq!(p.keyframe, p.config.is_some());
        }
        let at_40 = packets.iter().find(|p| p.pts == 40 * 33).expect("frame 40");
        assert!(at_40.keyframe, "frame 40 forzado a keyframe");
        assert!(packets.iter().any(|p| p.pts == 60 * 33), "el frame escalado sale");
    }

    #[test]
    fn encodes_h264_hardware() {
        if !available(Codec::H264, true) {
            return;
        }
        run(Codec::H264, true);
    }

    #[test]
    fn encodes_h264_software() {
        if !available(Codec::H264, false) {
            return;
        }
        run(Codec::H264, false);
    }

    #[test]
    fn encodes_hevc_hardware() {
        if !available(Codec::Hevc, true) {
            return;
        }
        run(Codec::Hevc, true);
    }

    #[test]
    fn invalidate_makes_encode_fail() {
        let hardware = available(Codec::H264, true);
        if !hardware && !available(Codec::H264, false) {
            return;
        }
        let (encoder, _rx) = start(&options(Codec::H264, hardware));
        let frame = frames(hardware, 640, 360)(0);
        assert!(encoder.encode(&frame, 0, 33, true).is_ok());
        assert!(encoder.set_bitrate(1_500_000) || !hardware);
        encoder.invalidate();
        assert_eq!(encoder.encode(&frame, 33, 33, false), Err(MF_E_SHUTDOWN.0));
    }

    #[test]
    fn parses_parameter_sets() {
        let annex_b = [
            0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x67, 0x42, 0, 0x1E, 0xAB, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80, 0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0,
        ];
        let mut p = Packetizer::new(Codec::H264);
        assert_eq!(p.convert(&annex_b, false), Some(true));
        assert_eq!(p.data, [0, 0, 0, 3, 0x65, 0x88, 0x84]);
        assert_eq!(&p.config[..6], &[1, 0x42, 0, 0x1E, 0xFF, 0xE1]);
        assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3]), [0, 0, 1, 0, 0]);
        let mut r = Bits::new(&[0b0010_0101, 0b1000_0000]);
        assert_eq!((r.ue(), r.ue(), r.ue()), (Some(3), Some(0), Some(2)));
    }
}
