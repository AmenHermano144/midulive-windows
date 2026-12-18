//! Captura nativa: Windows.Graphics.Capture (pantallas y ventanas), WASAPI
//! (micrófonos y sonido del ordenador) y Media Foundation (cámaras).

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::FrameSlot;
use crate::config::VideoSettings;
use parking_lot::Mutex;
use platform::audio::{AudioCapture, AudioPacket, AudioSink};
use platform::camera::CameraCapture;
use platform::capture::{ScreenStream, Target};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Fallos simulados para probar la recuperación en vivo (`MIDULIVE_FAULTS`,
/// p. ej. `screen-stop=15,camera-stall=20,mic-stall=25`: segundos desde que
/// arranca cada captura). Cada fallo ocurre una sola vez por proceso.
fn fault_after(name: &str) -> Option<Duration> {
    static FAULTS: std::sync::LazyLock<Vec<(String, u64)>> = std::sync::LazyLock::new(|| {
        std::env::var("MIDULIVE_FAULTS").unwrap_or_default().split(',')
            .filter_map(|f| f.split_once('=')).filter_map(|(k, v)| Some((k.trim().to_string(), v.trim().parse().ok()?)))
            .collect()
    });
    FAULTS.iter().find(|(k, _)| k == name).map(|(_, secs)| Duration::from_secs(*secs))
}

/// La primera vez que se pregunta por el fallo `name` (si está configurado).
fn take_fault(name: &str, once: &AtomicBool) -> Option<Duration> {
    fault_after(name).filter(|_| !once.swap(true, Ordering::Relaxed))
}

/// Margen compartido para absorber variaciones en la entrega de ambas pistas.
const CAPTURE_PLAYOUT: Duration = Duration::from_millis(50);

/// Cuándo se presenta lo capturado en `captured` y recibido en `received`.
fn capture_deadline(received: Instant, captured: Instant, earliest: Instant) -> Instant {
    // Un dispositivo que entrega bloques muy tarde debe seguir siendo audible.
    (captured.min(received) + CAPTURE_PLAYOUT).max(earliest)
}

// ---------- Enumeración ----------

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    /// Ruta del monitor: lo identifica aunque cambie su número.
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

/// Pantallas y ventanas capturables.
pub fn list_shareable() -> ShareableContent {
    let displays = platform::capture::displays()
        .into_iter()
        .map(|d| DisplayInfo { id: d.id, uuid: d.uuid, width: d.width, height: d.height })
        .collect();
    let windows = platform::capture::windows()
        .into_iter()
        .map(|w| WindowInfo { id: w.id, title: w.title, app: w.app, width: w.width, height: w.height })
        .collect();
    ShareableContent { displays, windows }
}

/// Nombre de cada pantalla («DELL U2723QE»…) por id.
pub fn display_names() -> HashMap<u32, String> {
    platform::capture::displays().into_iter().map(|d| (d.id, d.name)).collect()
}

/// Pantalla principal (la de la barra de tareas).
pub fn main_display_id() -> u32 {
    platform::capture::displays().into_iter().find(|d| d.primary).map_or(0, |d| d.id)
}

fn to_info(device: platform::audio::Device) -> DeviceInfo {
    DeviceInfo { id: device.id, name: device.name }
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    platform::camera::list_cameras().into_iter().map(to_info).collect()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    platform::audio::list_inputs().into_iter().map(to_info).collect()
}

/// Micrófono que usa el sistema por defecto (Configuración → Sistema → Sonido).
pub fn default_microphone() -> Option<DeviceInfo> {
    platform::audio::default_input().map(to_info)
}

// ---------- Pantallas y ventanas ----------

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: super::capture::DisplayRef, cursor: bool },
    Window(u32),
    /// Sólo el sonido del ordenador (loopback de la salida predeterminada).
    SystemAudio,
}

impl ScreenTarget {
    /// `None` si la pantalla no está conectada.
    fn capture_target(&self) -> Option<Target> {
        match self {
            ScreenTarget::Display { display, cursor } => {
                let displays = platform::capture::displays();
                let uuid_of = |id: u32| displays.iter().find(|d| d.id == id).map(|d| d.uuid.clone()).unwrap_or_default();
                let id = display.resolve(displays.iter().map(|d| d.id), uuid_of)?;
                Some(Target::Display { id, cursor: *cursor })
            }
            ScreenTarget::Window(id) => Some(Target::Window { id: *id, cursor: false }),
            ScreenTarget::SystemAudio => None,
        }
    }
}

/// Mantiene una imagen reciente de las otras escenas durante el directo.
fn screen_fps(fps: u32, active: bool, standby: bool) -> u32 {
    if !active { 1 } else if standby { fps.min(5) } else { fps }
}

#[test]
fn screen_cadence_tracks_each_scene_without_exceeding_the_canvas_rate() {
    assert_eq!(screen_fps(60, true, false), 60);
    assert_eq!(screen_fps(60, true, true), 5);
    assert_eq!(screen_fps(60, false, true), 1);
    assert_eq!(screen_fps(3, true, true), 3);
}

/// Una captura de pantalla, ventana o del sonido del ordenador.
enum Running {
    Screen(ScreenStream),
    Audio(AudioCapture),
}

impl Running {
    /// El sistema la cerró (ventana cerrada, pantalla desconectada, salida de audio perdida).
    fn closed(&self) -> bool {
        match self {
            Running::Screen(stream) => stream.closed(),
            Running::Audio(capture) => !capture.is_running(),
        }
    }
}

/// Envía el sonido capturado al mezclador.
struct AudioForwarder {
    input: Arc<AudioInput>,
    cancelled: Arc<AtomicBool>,
    /// Cuándo llegó el último bloque (`sys::now_ns`).
    seen: Option<Arc<AtomicU64>>,
    /// Fallo simulado: desde este instante el dispositivo «deja de entregar».
    stall_at: Option<Instant>,
}

impl AudioSink for AudioForwarder {
    fn audio(&self, packet: &AudioPacket<'_>) {
        if self.cancelled.load(Ordering::Relaxed) || self.stall_at.is_some_and(|at| Instant::now() >= at) {
            return;
        }
        if let Some(seen) = &self.seen {
            seen.store(super::sys::now_ns(), Ordering::Relaxed);
        }
        let now = Instant::now();
        let at = capture_deadline(now, packet.captured, now);
        if packet.rate == SAMPLE_RATE || packet.rate == 0 {
            self.input.push_interleaved(packet.data, packet.channels, Some(at));
        } else {
            let (data, ch) = (packet.data, packet.channels.max(1));
            let right = ch.min(2) - 1;
            self.input.push_resampled(packet.frames, packet.rate, Some(at), |i| [data[i * ch], data[i * ch + right]]);
        }
    }
}

pub struct ScreenCapture {
    running: Arc<Mutex<Option<Running>>>,
    cancelled: Arc<AtomicBool>,
}

impl ScreenCapture {
    /// `active`: si alguien usa los frames; sin él (sólo audio) no se regula.
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let running = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (running2, cancelled2) = (running.clone(), cancelled.clone());
        let fps = video.fps.max(1);
        // Si el origen aún no existe (pantalla apagada, ventana cerrada…) se
        // reintenta cada pocos segundos hasta que aparezca o se cancele. Si el
        // sistema la cierra en marcha (monitor desconectado, cambio de la salida
        // de audio), se vuelve a abrir igual: si no, la imagen se quedaría
        // congelada y el sonido del ordenador mudo el resto del directo.
        let spawned = std::thread::Builder::new().name("midulive-capture".into()).spawn(move || {
            platform::com::ensure_mta();
            let mut warned = false;
            let mut reopening = false;
            // Reaperturas seguidas sin que la captura aguante: cada vez se espera más.
            let mut failed_reopens = 0u32;
            while !cancelled2.load(Ordering::Relaxed) {
                let cadence = || {
                    screen_fps(
                        fps,
                        active.as_ref().is_none_or(|a| a.load(Ordering::Relaxed)),
                        slot.as_ref().is_some_and(|s| s.standby.load(Ordering::Relaxed)),
                    )
                };
                let mut current_fps = cadence();
                let opened = open(&target, slot.clone(), audio.clone(), current_fps, cancelled2.clone());
                let Some(stream) = opened else {
                    if !warned {
                        warned = true;
                        log::warn!("Origen de captura no disponible todavía ({target:?}); se reintentará");
                    }
                    if !super::sys::sleep_unless(&cancelled2, Duration::from_secs(3)) {
                        return;
                    }
                    continue;
                };
                {
                    let mut guard = running2.lock();
                    if cancelled2.load(Ordering::Relaxed) {
                        return;
                    }
                    *guard = Some(stream);
                }
                if reopening {
                    log::info!("Captura de {target:?} reabierta");
                }
                warned = false;
                let started_at = Instant::now();
                static SCREEN_STOP: AtomicBool = AtomicBool::new(false);
                let simulated_stop = active.is_some().then(|| take_fault("screen-stop", &SCREEN_STOP)).flatten();
                // Sigue la cadencia de cada escena y vigila que siga abierta.
                while !cancelled2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    let simulated = simulated_stop.is_some_and(|after| started_at.elapsed() >= after);
                    if simulated {
                        log::warn!("Fallo simulado: el sistema cierra la captura de {target:?}");
                    }
                    if simulated || running2.lock().as_ref().is_some_and(Running::closed) {
                        log::warn!("La captura de {target:?} se cerró; se vuelve a abrir");
                        running2.lock().take();
                        break;
                    }
                    if active.is_none() {
                        continue;
                    }
                    let next_fps = cadence();
                    if next_fps != current_fps {
                        current_fps = next_fps;
                        if let Some(Running::Screen(stream)) = running2.lock().as_ref() {
                            stream.set_max_fps(current_fps);
                        }
                    }
                }
                if cancelled2.load(Ordering::Relaxed) {
                    return;
                }
                reopening = true;
                failed_reopens = if started_at.elapsed() > Duration::from_secs(30) { 0 } else { failed_reopens + 1 };
                let wait = Duration::from_millis(500 << failed_reopens.min(5)).min(Duration::from_secs(10));
                if !super::sys::sleep_unless(&cancelled2, wait) {
                    return;
                }
            }
        });
        if let Err(e) = spawned {
            log::error!("No se pudo iniciar el hilo de captura: {e}");
        }
        Self { running, cancelled }
    }
}

/// Abre la captura de `target`. `None` si el origen no está (aún).
fn open(
    target: &ScreenTarget,
    slot: Option<Arc<FrameSlot>>,
    audio: Option<Arc<AudioInput>>,
    fps: u32,
    cancelled: Arc<AtomicBool>,
) -> Option<Running> {
    if matches!(target, ScreenTarget::SystemAudio) {
        let input = audio?;
        let sink = Arc::new(AudioForwarder { input, cancelled, seen: None, stall_at: None });
        return match AudioCapture::loopback(SAMPLE_RATE, 2, sink) {
            Ok(capture) => Some(Running::Audio(capture)),
            Err(e) => {
                log::warn!("No se pudo capturar el sonido del ordenador: {e}");
                None
            }
        };
    }
    let slot = slot?;
    let capture_target = target.capture_target()?;
    let on_frame = move |frame, captured| {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        slot.schedule(capture_deadline(now, captured, now), frame);
    };
    match ScreenStream::start(&capture_target, fps, on_frame) {
        Ok(stream) => Some(Running::Screen(stream)),
        Err(e) => {
            log::warn!("No se pudo capturar {target:?}: {e}");
            None
        }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        // Cerrar la sesión puede esperar al sistema: fuera del hilo que suelta.
        if let Some(running) = self.running.lock().take() {
            platform::process::spawn_detached("midulive-close-screen", move || drop(running));
        }
    }
}

// ---------- Cámara y micrófono ----------

enum Device {
    Camera(CameraCapture),
    Microphone(AudioCapture),
}

impl Device {
    fn is_running(&self) -> bool {
        match self {
            Device::Camera(c) => c.is_running(),
            Device::Microphone(m) => m.is_running(),
        }
    }

    fn device_connected(&self) -> bool {
        match self {
            Device::Camera(c) => c.device_connected(),
            Device::Microphone(m) => m.device_connected(),
        }
    }

    fn device_id(&self) -> String {
        match self {
            Device::Camera(c) => c.device_id(),
            Device::Microphone(m) => m.device_id(),
        }
    }
}

fn connected_device_id(video: bool, id: Option<&str>) -> Option<String> {
    if video { platform::camera::connected_camera_id(id) } else { platform::audio::connected_input_id(id) }
}

pub struct AvCapture {
    running: Arc<Mutex<Option<Arc<Device>>>>,
    cancelled: Arc<AtomicBool>,
    /// Última muestra recibida (`sys::now_ns`).
    seen: Arc<AtomicU64>,
    /// Cuándo terminó el intento de abrirla, saliera bien o no (0: aún no).
    settled: Arc<AtomicU64>,
    /// Cámara parada a propósito porque nadie usa sus frames.
    paused: Arc<AtomicBool>,
    /// Serializa los arranques y paradas de la cámara (ver `CAMERA_IDLE_STOP`).
    switching: Arc<Mutex<()>>,
    /// Id pedido; None = predeterminado del sistema.
    wanted: Option<String>,
    video: bool,
}

impl AvCapture {
    /// `active`: si alguien usa los frames (ver `CAMERA_IDLE_STOP`).
    /// `canvas`: alto y fps del lienzo, para elegir el modo de la cámara.
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        let device = Some(device_id.to_string()).filter(|s| !s.is_empty());
        Self::start(true, canvas, device, Some(slot), None, Some(active))
    }

    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        Self::start(false, (0, 0), device_id.map(str::to_string), None, Some(input), None)
    }

    fn start(
        video: bool,
        (height, fps): (u32, u32),
        device_id: Option<String>,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let running = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let switching = Arc::new(Mutex::new(()));
        let seen = Arc::new(AtomicU64::new(0));
        let settled = Arc::new(AtomicU64::new(0));
        let paused = Arc::new(AtomicBool::new(false));
        let (running2, cancelled2, switching2) = (running.clone(), cancelled.clone(), switching.clone());
        let (seen2, settled2, paused2) = (seen.clone(), settled.clone(), paused.clone());
        let wanted = device_id.clone();
        // Abrir el dispositivo bloquea: fuera del hilo que llama.
        platform::process::spawn_detached("midulive-av-capture", move || {
            let (running, cancelled, switching, seen, settled, paused) = (running2, cancelled2, switching2, seen2, settled2, paused2);
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            static CAMERA_STALL: AtomicBool = AtomicBool::new(false);
            static MIC_STALL: AtomicBool = AtomicBool::new(false);
            let stall = if video { take_fault("camera-stall", &CAMERA_STALL) } else { take_fault("mic-stall", &MIC_STALL) };
            let stall_at = stall.map(|after| Instant::now() + after);
            let opened = if video {
                let (slot, seen, cancelled) = (slot.clone(), seen.clone(), cancelled.clone());
                let on_frame = move |frame, captured| {
                    let Some(slot) = &slot else { return };
                    if cancelled.load(Ordering::Relaxed) || stall_at.is_some_and(|at| Instant::now() >= at) {
                        return;
                    }
                    let now_ns = super::sys::now_ns();
                    seen.store(now_ns, Ordering::Relaxed);
                    // En espera (otra escena) basta una imagen reciente de vez en cuando.
                    if slot.standby.load(Ordering::Relaxed) && !slot.camera_due(now_ns) {
                        return;
                    }
                    let now = Instant::now();
                    slot.schedule(capture_deadline(now, captured, now), frame);
                };
                CameraCapture::open(device_id.as_deref(), height, fps, on_frame).map(Device::Camera)
            } else {
                let Some(input) = audio else { return };
                let sink = Arc::new(AudioForwarder { input, cancelled: cancelled.clone(), seen: Some(seen.clone()), stall_at });
                AudioCapture::microphone(device_id.as_deref(), SAMPLE_RATE, 2, sink).map(Device::Microphone)
            };
            let what = if video { "cámara" } else { "micrófono" };
            let device = match opened {
                Ok(device) => Arc::new(device),
                Err(e) => {
                    log::warn!("No se pudo abrir el {what}: {e}");
                    settled.store(super::sys::now_ns(), Ordering::Relaxed);
                    return;
                }
            };
            // Margen para la primera muestra desde aquí.
            seen.store(super::sys::now_ns(), Ordering::Relaxed);
            settled.store(super::sys::now_ns(), Ordering::Relaxed);
            log::info!("Captura de {what} iniciada ({})", device.device_id());
            {
                let mut guard = running.lock();
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }
                *guard = Some(device);
            }
            // Sigue a los consumidores: tras `CAMERA_IDLE_STOP` sin ellos se para
            // la cámara (se apaga su piloto) y, en cuanto vuelven, se reanuda.
            let Some(active) = active else { return };
            let (mut idle_since, mut stopped) = (None::<Instant>, false);
            while !cancelled.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                let in_use = active.load(Ordering::Relaxed);
                if in_use {
                    idle_since = None;
                }
                let since = *idle_since.get_or_insert_with(Instant::now);
                let stop = !in_use && !stopped && since.elapsed() >= CAMERA_IDLE_STOP;
                if !(stop || (in_use && stopped)) {
                    continue;
                }
                // Fuera del cerrojo de `running`: arrancar o parar bloquea un rato.
                let Some(device) = running.lock().clone() else { break };
                let Device::Camera(camera) = &*device else { break };
                let _switching = switching.lock();
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                if stop {
                    paused.store(true, Ordering::Relaxed);
                    camera.stop();
                } else {
                    camera.start();
                    seen.store(super::sys::now_ns(), Ordering::Relaxed);
                    paused.store(false, Ordering::Relaxed);
                }
                stopped = stop;
                log::info!("Cámara {}", if stop { "detenida: nadie usa sus frames" } else { "reanudada" });
            }
        });
        Self { running, cancelled, seen, settled, paused, switching, wanted, video }
    }

    /// Hay que reabrir la captura: no se pudo abrir y ya hay un dispositivo,
    /// el abierto se desconectó, se paró o dejó de entregar muestras, el pedido
    /// no estaba al arrancar (se usó el predeterminado) y ya está conectado, o
    /// cambió el predeterminado del sistema. Con `follow_default` a `false` (en
    /// directo) no se cambia al nuevo predeterminado mientras el abierto
    /// funcione: unos auriculares que se conectan no se quedan con el micro.
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        let now = super::sys::now_ns();
        let guard = self.running.lock();
        let Some(running) = guard.as_ref() else {
            // Aún abriendo: nada que reabrir. Si falló, se reintenta (cada pocos
            // segundos) cuando haya algún dispositivo que abrir.
            let settled = self.settled.load(Ordering::Relaxed);
            let wanted = connected_device_id(self.video, self.wanted.as_deref()).is_some();
            // Sin la cámara elegida no se abre otra: sólo cuenta que vuelva la suya.
            let fallback = !(self.video && self.wanted.is_some()) && connected_device_id(self.video, None).is_some();
            return settled != 0 && now.saturating_sub(settled) >= REOPEN_AFTER.as_nanos() as u64 && (wanted || fallback);
        };
        if !running.device_connected() {
            return true;
        }
        if !self.paused.load(Ordering::Relaxed) {
            let silent = now.saturating_sub(self.seen.load(Ordering::Relaxed));
            if !running.is_running() || silent >= STALLED_AFTER.as_nanos() as u64 {
                return true;
            }
        }
        let opened = running.device_id();
        let switch = connected_device_id(self.video, self.wanted.as_deref()).is_some_and(|id| id != opened);
        switch && (self.wanted.is_some() || follow_default)
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

/// Tras un intento fallido de abrir la cámara o el micro, cuándo se reintenta.
const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// Sin muestras durante este tiempo, la captura se da por colgada y se reabre.
const STALLED_AFTER: Duration = Duration::from_secs(3);

impl Drop for AvCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(running) = self.running.lock().take() {
            // Cerrar el dispositivo bloquea; se hace en segundo plano (tras una
            // posible reanudación en curso, para que no quede encendida).
            let switching = self.switching.clone();
            platform::process::spawn_detached("midulive-av-stop", move || {
                let _switching = switching.lock();
                drop(running);
            });
        }
    }
}

/// Tiempo seguido sin nadie que use los frames (ventana oculta y sin emisión
/// ni grabación) tras el que se detiene la cámara. Cambiar de app un momento no
/// la toca; con la app mucho rato en segundo plano deja de consumir (y se apaga
/// su piloto). Al volver a usarse se reanuda sola.
const CAMERA_IDLE_STOP: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_capture_uses_one_deadline_despite_different_callback_latency() {
        let capture = Instant::now();
        for lag_ms in [2, 17, 38] {
            let arrived = capture + Duration::from_millis(lag_ms);
            assert_eq!(capture_deadline(arrived, capture, arrived), capture + CAPTURE_PLAYOUT);
        }
        let late = capture + Duration::from_millis(150);
        let first_sample = late - Duration::from_millis(21);
        assert_eq!(capture_deadline(late, capture, first_sample), first_sample);
    }

    #[test]
    fn lists_devices_without_panicking() {
        let content = list_shareable();
        if let Some(main) = content.displays.iter().find(|d| d.id == main_display_id()) {
            assert!(main.width > 0 && main.height > 0);
            assert!(display_names().contains_key(&main.id));
        }
        let _ = (list_cameras(), list_microphones(), default_microphone());
    }
}
