//! Audio con WASAPI: micrófonos (captura) y el sonido del ordenador (loopback
//! del dispositivo de salida predeterminado).
//!
//! Las muestras se entregan siempre como PCM float32 intercalado a la
//! frecuencia y canales pedidos (WASAPI convierte con
//! `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`), con el instante en que se capturaron.

use parking_lot::Mutex;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE,
    EDataFlow, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0, eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows_core::{PCWSTR, PWSTR};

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

/// Búfer compartido de WASAPI (100 ns): holgura de sobra para el hilo de captura.
const BUFFER_100NS: i64 = 2_000_000;
/// Cada cuánto se comprueba el dispositivo (y el predeterminado, en loopback).
const DEVICE_CHECK: Duration = Duration::from_secs(1);
/// Espera máxima por un bloque antes de mirar si hay que parar.
const WAIT_MS: u32 = 100;
/// Antigüedad máxima que se acepta en la marca de tiempo de un bloque.
const MAX_AGE_100NS: i64 = 10_000_000;

thread_local! {
    /// Profundidad de llamadas al sink en este hilo (ver `crate::deliver`).
    static IN_SINK: Cell<u32> = const { Cell::new(0) };
}

/// Copia y libera una cadena reservada por COM (`CoTaskMemAlloc`).
///
/// # Safety
/// `text` es nulo o una cadena terminada en nulo de `CoTaskMemAlloc` que no se vuelve a usar.
pub(crate) unsafe fn take_com_string(text: PWSTR) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: cadena válida terminada en nulo (contrato de la función); se libera una vez.
    unsafe {
        let value = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast_const().cast()));
        value
    }
}

/// QPC actual en unidades de 100 ns (las de WASAPI y Media Foundation).
fn qpc_now_100ns() -> Option<i64> {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: salida local.
        unsafe { QueryPerformanceFrequency(&mut f) }.map_or(0, |()| f)
    });
    if frequency <= 0 {
        return None;
    }
    let mut counter = 0i64;
    // SAFETY: salida local.
    unsafe { QueryPerformanceCounter(&mut counter) }.ok()?;
    Some((i128::from(counter) * 10_000_000 / i128::from(frequency)) as i64)
}

/// Cuánto hace (en 100 ns, negativo si es futuro) de la marca QPC `position`.
pub(crate) fn qpc_age_100ns(position: i64) -> Option<i64> {
    qpc_now_100ns().map(|now| now.saturating_sub(position))
}

/// `Instant::now()` menos `age` (en 100 ns, ya acotado a valores razonables).
pub(crate) fn instant_before(now: Instant, age_100ns: i64) -> Instant {
    let age = Duration::from_nanos(age_100ns.max(0) as u64 * 100);
    now.checked_sub(age).unwrap_or(now)
}

/// Instante de captura de un bloque: su marca QPC, entre hace 1 s y ahora.
fn captured_at(position: u64) -> Instant {
    let now = Instant::now();
    match qpc_age_100ns(position.min(i64::MAX as u64) as i64) {
        Some(age) => instant_before(now, age.clamp(0, MAX_AGE_100NS)),
        None => now,
    }
}

fn enumerator() -> windows_core::Result<IMMDeviceEnumerator> {
    crate::com::ensure_mta();
    // SAFETY: CLSID del sistema; COM está iniciado en este hilo.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: interfaz válida; la cadena devuelta es nuestra y se libera aquí.
    unsafe { take_com_string(device.GetId().ok()?) }
}

fn device_info(device: &IMMDevice) -> Option<Device> {
    let id = device_id(device)?;
    // SAFETY: interfaz válida; el PROPVARIANT y la cadena se liberan antes de salir.
    let name = unsafe {
        device.OpenPropertyStore(STGM_READ).ok().and_then(|store| {
            let mut value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
            let text = PropVariantToStringAlloc(&value).ok();
            let _ = PropVariantClear(&mut value);
            take_com_string(text?)
        })
    };
    let name = name.filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone());
    Some(Device { id, name })
}

fn is_active(device: &IMMDevice) -> bool {
    // SAFETY: interfaz válida.
    unsafe { device.GetState() }.is_ok_and(|state| state == DEVICE_STATE_ACTIVE)
}

fn default_device(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Option<IMMDevice> {
    // SAFETY: interfaz válida; un error (sin dispositivos) es `None`.
    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.ok()
}

fn device_by_id(enumerator: &IMMDeviceEnumerator, id: &str) -> Option<IMMDevice> {
    let id = crate::wide(id);
    // SAFETY: cadena terminada en nulo que vive toda la llamada.
    unsafe { enumerator.GetDevice(PCWSTR(id.as_ptr())) }.ok()
}

/// Micrófonos activos.
pub fn list_inputs() -> Vec<Device> {
    let Ok(enumerator) = enumerator() else {
        return Vec::new();
    };
    // SAFETY: interfaces válidas; los índices están dentro de `count`.
    unsafe {
        let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        let count = collection.GetCount().unwrap_or(0);
        (0..count)
            .filter_map(|i| collection.Item(i).ok())
            .filter_map(|device| device_info(&device))
            .collect()
    }
}

/// El micrófono predeterminado de Windows (rol de comunicaciones no: consola).
pub fn default_input() -> Option<Device> {
    let enumerator = enumerator().ok()?;
    device_info(&default_device(&enumerator, eCapture)?)
}

/// El id de `id` si está conectado; con `None`, el del predeterminado.
pub fn connected_input_id(id: Option<&str>) -> Option<String> {
    let enumerator = enumerator().ok()?;
    match id {
        Some(id) => device_by_id(&enumerator, id)
            .filter(is_active)
            .map(|_| id.to_string()),
        None => device_id(&default_device(&enumerator, eCapture)?),
    }
}

/// Evento de Win32 propio (se cierra al soltarlo).
struct Event(HANDLE);

// SAFETY: un handle de evento se puede esperar, señalar y cerrar desde cualquier hilo.
unsafe impl Send for Event {}
// SAFETY: ver arriba; las operaciones sobre el evento son atómicas en el núcleo.
unsafe impl Sync for Event {}

impl Event {
    fn new(manual_reset: bool) -> windows_core::Result<Self> {
        // SAFETY: sin nombre ni atributos.
        unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }.map(Self)
    }

    fn set(&self) {
        // SAFETY: handle propio y abierto.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: handle propio que no se vuelve a usar.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Máscara de altavoces habitual para `channels` canales.
fn channel_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        4 => 0x33,
        6 => 0x3F,
        8 => 0x63F,
        _ => 0,
    }
}

fn float_format(rate: u32, channels: u16) -> WAVEFORMATEXTENSIBLE {
    let block = channels * 4;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: channel_mask(channels),
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

/// Un cliente de WASAPI abierto y arrancado.
struct Stream {
    device: IMMDevice,
    id: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Reproducción en silencio en el mismo dispositivo: sin ella, el loopback
    /// deja de entregar bloques cuando nada suena (como hace OBS).
    keepalive: Option<IAudioClient>,
    ready: Event,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: clientes propios y abiertos.
        unsafe {
            let _ = self.client.Stop();
            if let Some(keepalive) = &self.keepalive {
                let _ = keepalive.Stop();
            }
        }
    }
}

/// Abre una reproducción de silencio en `device` con su formato de mezcla.
fn silent_render(device: &IMMDevice) -> windows_core::Result<IAudioClient> {
    // SAFETY: interfaces válidas; el formato de mezcla se libera tras usarlo y el
    // búfer de reproducción se devuelve entero marcado como silencio sin tocarlo.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        let initialized =
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_100NS, 0, mix, None);
        CoTaskMemFree(Some(mix.cast_const().cast()));
        initialized?;
        let frames = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        render.GetBuffer(frames)?;
        render.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
        client.Start()?;
        Ok(client)
    }
}

fn open_stream(
    device: IMMDevice,
    loopback: bool,
    rate: u32,
    channels: u16,
) -> windows_core::Result<Stream> {
    let id = device_id(&device).unwrap_or_default();
    let format = float_format(rate, channels);
    let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    if loopback {
        flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    }
    let ready = Event::new(false)?;
    // SAFETY: interfaces válidas; `format` vive toda la llamada a Initialize (que lo copia).
    let (client, capture) = unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_100NS,
            0,
            std::ptr::from_ref(&format).cast::<WAVEFORMATEX>(),
            None,
        )?;
        client.SetEventHandle(ready.0)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        (client, capture)
    };
    let keepalive = if loopback {
        silent_render(&device)
            .inspect_err(|e| log::warn!("No se pudo abrir la salida en silencio del loopback: {e}"))
            .ok()
    } else {
        None
    };
    // SAFETY: cliente inicializado.
    unsafe { client.Start()? };
    Ok(Stream {
        device,
        id,
        client,
        capture,
        keepalive,
        ready,
    })
}

struct Shared {
    running: AtomicBool,
    connected: AtomicBool,
    id: Mutex<String>,
}

#[derive(Clone)]
enum Target {
    Microphone(Option<String>),
    Loopback,
}

struct Config {
    target: Target,
    rate: u32,
    channels: u16,
    sink: Arc<dyn AudioSink>,
}

impl Config {
    fn open(&self, enumerator: &IMMDeviceEnumerator) -> Result<Stream, String> {
        let (device, loopback) = match &self.target {
            Target::Microphone(Some(id)) => {
                let device = device_by_id(enumerator, id).filter(is_active);
                (
                    device.ok_or_else(|| format!("El micrófono {id} no está conectado"))?,
                    false,
                )
            }
            Target::Microphone(None) => (
                default_device(enumerator, eCapture)
                    .ok_or("No hay ningún micrófono predeterminado")?,
                false,
            ),
            Target::Loopback => (
                default_device(enumerator, eRender)
                    .ok_or("No hay ninguna salida de audio predeterminada")?,
                true,
            ),
        };
        open_stream(device, loopback, self.rate, self.channels)
            .map_err(|e| format!("No se pudo abrir el audio: {e}"))
    }

    fn is_loopback(&self) -> bool {
        matches!(self.target, Target::Loopback)
    }

    /// Entrega todos los bloques pendientes al sink.
    fn drain(&self, stream: &Stream, scratch: &mut Vec<f32>) -> windows_core::Result<()> {
        let channels = usize::from(self.channels);
        loop {
            // SAFETY: cliente arrancado.
            if unsafe { stream.capture.GetNextPacketSize()? } == 0 {
                return Ok(());
            }
            let (mut data, mut frames, mut flags, mut position) =
                (std::ptr::null_mut(), 0u32, 0u32, 0u64);
            // SAFETY: salidas locales; el búfer se devuelve con ReleaseBuffer antes de volver a pedir otro.
            unsafe {
                stream.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut position),
                )?
            };
            let samples = frames as usize * channels;
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            scratch.clear();
            scratch.resize(samples, 0.0);
            if !silent && !data.is_null() {
                // SAFETY: WASAPI entrega `frames` bloques del formato pedido (float32 × `channels`)
                // y `scratch` tiene exactamente ese tamaño; se copia como bytes (sin exigir alineación).
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data,
                        scratch.as_mut_ptr().cast::<u8>(),
                        samples * 4,
                    )
                };
            }
            // SAFETY: devuelve el búfer que se acaba de pedir.
            unsafe { stream.capture.ReleaseBuffer(frames)? };
            if frames == 0 {
                continue;
            }
            let captured = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                Instant::now()
            } else {
                captured_at(position)
            };
            let packet = AudioPacket {
                data: scratch,
                frames: frames as usize,
                channels,
                rate: self.rate,
                captured,
                silent,
                discontinuity: flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0,
            };
            crate::deliver(&IN_SINK, || self.sink.audio(&packet));
        }
    }
}

/// Prioridad de MMCSS «Pro Audio» mientras vive.
struct ProAudio(Option<HANDLE>);

impl ProAudio {
    fn begin() -> Self {
        let task = crate::wide("Pro Audio");
        let mut index = 0u32;
        // SAFETY: cadena terminada en nulo y salida local.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(task.as_ptr()), &mut index) };
        Self(
            handle
                .inspect_err(|e| log::warn!("MMCSS no disponible para el audio: {e}"))
                .ok(),
        )
    }
}

impl Drop for ProAudio {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            // SAFETY: handle de MMCSS de este hilo.
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

fn run(
    config: Config,
    shared: Arc<Shared>,
    stop: Arc<Event>,
    opened: mpsc::Sender<Result<(), String>>,
) {
    crate::com::ensure_mta();
    let _priority = ProAudio::begin();
    let enumerator = match enumerator() {
        Ok(e) => e,
        Err(e) => {
            let _ = opened.send(Err(format!("WASAPI no está disponible: {e}")));
            return;
        }
    };
    let stream = match config.open(&enumerator) {
        Ok(s) => s,
        Err(e) => {
            let _ = opened.send(Err(e));
            return;
        }
    };
    *shared.id.lock() = stream.id.clone();
    shared.connected.store(true, Ordering::Release);
    shared.running.store(true, Ordering::Release);
    let _ = opened.send(Ok(()));
    drop(opened);

    let mut current = Some(stream);
    let mut scratch = Vec::new();
    let mut last_check = Instant::now();
    loop {
        let mut handles = [stop.0, HANDLE::default()];
        let count = match &current {
            Some(s) => {
                handles[1] = s.ready.0;
                2
            }
            None => 1,
        };
        // SAFETY: handles abiertos durante toda la espera.
        let wait = unsafe { WaitForMultipleObjects(&handles[..count], false, WAIT_MS) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if let Some(s) = &current
            && let Err(e) = config.drain(s, &mut scratch)
        {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                log::info!("El dispositivo de audio {} ha desaparecido", s.id);
            } else {
                log::warn!("Error capturando audio de {}: {e}", s.id);
            }
            current = None;
            shared.connected.store(false, Ordering::Release);
            if !config.is_loopback() {
                break;
            }
            // Se reabre enseguida con el predeterminado nuevo.
            last_check = Instant::now() - DEVICE_CHECK;
        }
        if last_check.elapsed() < DEVICE_CHECK {
            continue;
        }
        last_check = Instant::now();
        if config.is_loopback() {
            let default_id = default_device(&enumerator, eRender).and_then(|d| device_id(&d));
            let current_id = current.as_ref().map(|s| s.id.clone());
            if default_id.is_some() && default_id != current_id {
                // Soltar antes de abrir: el silencio de la salida anterior no debe seguir.
                current = None;
                match config.open(&enumerator) {
                    Ok(s) => {
                        log::info!("El loopback sigue a la salida predeterminada {}", s.id);
                        *shared.id.lock() = s.id.clone();
                        shared.connected.store(true, Ordering::Release);
                        current = Some(s);
                    }
                    Err(e) => {
                        log::warn!("{e}");
                        shared.connected.store(false, Ordering::Release);
                    }
                }
            } else if default_id.is_none() {
                current = None;
                shared.connected.store(false, Ordering::Release);
            }
        } else if let Some(s) = &current
            && !is_active(&s.device)
        {
            shared.connected.store(false, Ordering::Release);
            break;
        }
    }
    shared.running.store(false, Ordering::Release);
}

/// Captura en marcha. Al soltarla se detiene (y espera a su hilo).
pub struct AudioCapture {
    shared: Arc<Shared>,
    stop: Arc<Event>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// Abre el micrófono `id` (o el predeterminado) a `rate` Hz y `channels` canales.
    pub fn microphone(
        id: Option<&str>,
        rate: u32,
        channels: u32,
        sink: Arc<dyn AudioSink>,
    ) -> Result<Self, String> {
        Self::start(
            Target::Microphone(id.map(str::to_string)),
            rate,
            channels,
            sink,
        )
    }

    /// Captura lo que suena en la salida predeterminada (loopback). Sigue al
    /// predeterminado si cambia.
    pub fn loopback(rate: u32, channels: u32, sink: Arc<dyn AudioSink>) -> Result<Self, String> {
        Self::start(Target::Loopback, rate, channels, sink)
    }

    fn start(
        target: Target,
        rate: u32,
        channels: u32,
        sink: Arc<dyn AudioSink>,
    ) -> Result<Self, String> {
        if !(8000..=384_000).contains(&rate) || !(1..=8).contains(&channels) {
            return Err(format!(
                "Formato de audio no válido: {rate} Hz, {channels} canales"
            ));
        }
        let stop = Arc::new(
            Event::new(true).map_err(|e| format!("No se pudo crear el evento de audio: {e}"))?,
        );
        let shared = Arc::new(Shared {
            running: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            id: Mutex::new(String::new()),
        });
        let config = Config {
            target,
            rate,
            channels: channels as u16,
            sink,
        };
        let (opened_tx, opened_rx) = mpsc::channel();
        let thread = {
            let (shared, stop) = (shared.clone(), stop.clone());
            std::thread::Builder::new()
                .name("midulive-audio".into())
                .spawn(move || run(config, shared, stop, opened_tx))
                .map_err(|e| format!("No se pudo crear el hilo de audio: {e}"))?
        };
        let opened = opened_rx
            .recv()
            .unwrap_or_else(|_| Err("El hilo de audio terminó al arrancar".into()));
        let capture = Self {
            shared,
            stop,
            thread: Some(thread),
        };
        opened.map(|()| capture)
    }

    /// El hilo de captura sigue vivo y sin error.
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    /// El dispositivo abierto sigue presente y activo.
    pub fn device_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }

    /// Id del endpoint abierto.
    pub fn device_id(&self) -> String {
        self.shared.id.lock().clone()
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.set();
        let Some(thread) = self.thread.take() else {
            return;
        };
        // Desde el propio sink, esperar al hilo sería esperarse a sí mismo.
        crate::outside_callback(&IN_SINK, "midulive-audio-stop", move || {
            let _ = thread.join();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Counter {
        frames: AtomicUsize,
        packets: AtomicUsize,
        bad: AtomicBool,
    }

    impl AudioSink for Counter {
        fn audio(&self, packet: &AudioPacket<'_>) {
            let ok = packet.rate == 48_000
                && packet.channels == 2
                && packet.data.len() == packet.frames * packet.channels
                && packet.captured <= Instant::now()
                && (!packet.silent || packet.data.iter().all(|&s| s == 0.0));
            if !ok {
                self.bad.store(true, Ordering::Relaxed);
            }
            self.frames.fetch_add(packet.frames, Ordering::Relaxed);
            self.packets.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn capture_one_second(
        open: impl FnOnce(Arc<dyn AudioSink>) -> Result<AudioCapture, String>,
    ) -> Option<Arc<Counter>> {
        let counter = Arc::new(Counter::default());
        let capture = match open(counter.clone()) {
            Ok(c) => c,
            Err(e) => {
                println!("se omite: {e}");
                return None;
            }
        };
        assert!(capture.is_running() && capture.device_connected());
        assert!(!capture.device_id().is_empty());
        std::thread::sleep(Duration::from_secs(1));
        assert!(capture.is_running());
        drop(capture);
        Some(counter)
    }

    #[test]
    fn lists_inputs() {
        let inputs = list_inputs();
        println!("micrófonos: {inputs:#?}");
        let default = default_input();
        println!("predeterminado: {default:?}");
        if let Some(default) = default {
            assert!(inputs.contains(&default));
            assert_eq!(connected_input_id(None), Some(default.id.clone()));
            assert_eq!(connected_input_id(Some(&default.id)), Some(default.id));
        }
        assert_eq!(connected_input_id(Some("{no-existe}")), None);
    }

    #[test]
    fn captures_the_default_microphone() {
        if default_input().is_none() {
            println!("se omite: no hay micrófono");
            return;
        }
        let Some(counter) =
            capture_one_second(|sink| AudioCapture::microphone(None, 48_000, 2, sink))
        else {
            return;
        };
        let frames = counter.frames.load(Ordering::Relaxed);
        println!(
            "micrófono: {} bloques, {frames} frames",
            counter.packets.load(Ordering::Relaxed)
        );
        assert!(
            !counter.bad.load(Ordering::Relaxed),
            "bloques con formato inesperado"
        );
        assert!(frames > 24_000, "sólo {frames} frames en 1 s");
    }

    #[test]
    fn loopback_keeps_delivering_in_silence() {
        let Some(counter) = capture_one_second(|sink| AudioCapture::loopback(48_000, 2, sink))
        else {
            return;
        };
        let frames = counter.frames.load(Ordering::Relaxed);
        println!(
            "loopback: {} bloques, {frames} frames",
            counter.packets.load(Ordering::Relaxed)
        );
        assert!(
            !counter.bad.load(Ordering::Relaxed),
            "bloques con formato inesperado"
        );
        assert!(frames > 24_000, "sólo {frames} frames en 1 s");
    }

    #[test]
    fn rejects_bad_formats_and_missing_devices() {
        let sink: Arc<dyn AudioSink> = Arc::new(Counter::default());
        assert!(AudioCapture::microphone(None, 48_000, 0, sink.clone()).is_err());
        assert!(AudioCapture::microphone(Some("{no-existe}"), 48_000, 2, sink).is_err());
    }

    #[test]
    fn qpc_timestamps_are_clamped() {
        let now = qpc_now_100ns().unwrap() as u64;
        let before = Instant::now();
        assert!(
            captured_at(now + 50_000_000) >= before,
            "el futuro es ahora"
        );
        let old = captured_at(now.saturating_sub(100_000_000));
        assert!(
            before.duration_since(old) <= Duration::from_millis(1100),
            "como mucho 1 s atrás"
        );
    }
}
