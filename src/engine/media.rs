//! Fuente de vídeo: decodifica un archivo con Media Foundation (en la GPU si
//! se puede) en su propio hilo y publica cada fotograma a su hora. El audio
//! entra en el mezclador como una entrada más, al mismo reloj que la imagen.

use super::audio::{AudioInput, BLOCK_FRAMES, SAMPLE_RATE};
use super::capture::FrameSlot;
use platform::media::{MediaFile, Reader};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Margen de decodificación. Ambas pistas conservan su hora de presentación.
const VIDEO_LEAD: Duration = Duration::from_millis(45);
const AUDIO_LEAD: Duration = Duration::from_millis(110);
/// Margen de audio entregado por debajo del cual se vuelve a rellenar.
const AUDIO_REFILL: Duration = Duration::from_millis(80);
/// Espera máxima entre vueltas del bucle (para atender a la cancelación).
const MAX_WAIT: Duration = Duration::from_millis(20);
/// Más que esto (unos 115 días) sólo lo declara un archivo dañado.
const MAX_DURATION_SECS: f64 = 1.0e7;
const CHANNELS: usize = 2;

/// Ajustes que cambian sin reiniciar la reproducción.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Reproduce mientras existe; al soltarlo se detiene.
pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
}

impl VideoPlayer {
    /// `active`: si alguien usa los frames. Mientras no (ventana oculta y sin
    /// emisión ni grabación) el reloj y el audio siguen, pero no se decodifica la
    /// imagen; al volver, se retoma en el punto en que va la reproducción.
    pub fn start(path: &str, slot: Arc<FrameSlot>, control: Arc<VideoControl>, active: Arc<AtomicBool>, fps: u32) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_string(), cancelled.clone(), control.clone());
        let spawned = std::thread::Builder::new()
            .name("midulive-video".into())
            .spawn(move || {
                platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
                play(&path, &slot, &ctl, &stop, &active, fps)
            });
        if let Err(e) = spawned {
            log::warn!("No se pudo arrancar el hilo de vídeo: {e}");
        }
        Self { cancelled, control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
    }
}

/// Una pasada por el archivo (cada vuelta del bucle crea un lector nuevo).
type Pass = Reader;

/// Cómo acabó (un tramo de) una pasada.
enum PassEnd {
    /// Llegó al final del archivo. `produced`: salió imagen o audio.
    Finished { produced: bool },
    /// Cambió si se usan los frames: la pasada sigue en `at` (posición en el
    /// archivo) con o sin imagen. `audio_at`: hasta dónde ya se entregó el audio.
    Switch { at: Duration, audio_at: Duration },
}

fn play(path: &str, slot: &FrameSlot, control: &VideoControl, cancelled: &AtomicBool, active: &AtomicBool, fps: u32) {
    if path.is_empty() {
        return;
    }
    // Un disco externo que aún no se ha montado (o OneDrive descargando el
    // archivo) no deja la fuente vacía para siempre: se espera a que aparezca.
    let mut warned = false;
    while !std::path::Path::new(path).is_file() {
        if !warned {
            warned = true;
            log::warn!("Vídeo no encontrado: {path}; se esperará a que aparezca");
        }
        if !super::sys::sleep_unless(cancelled, Duration::from_secs(2)) {
            return;
        }
    }
    let asset = match MediaFile::open(path) {
        Ok(asset) => asset,
        Err(e) => {
            log::warn!("No se pudo abrir el vídeo {path}: {e}");
            return;
        }
    };
    let duration = asset.duration_secs();
    // Una duración absurda (archivo dañado) desbordaría `origin + duration`: se
    // trata como desconocida.
    let known = duration.is_finite() && duration > 0.0 && duration < MAX_DURATION_SECS;
    let duration = Duration::from_secs_f64(if known { duration } else { 0.0 });
    // Con duración desconocida no se puede retomar a mitad: siempre con imagen,
    // y la pasada no se corta aunque nadie use los frames.
    let has_audio = asset.has_audio();
    // Los vídeos grabados con el móvil en vertical guardan la imagen tumbada y
    // un giro que hay que aplicar al mostrarla.
    let turns = asset.video_geometry().map_or(0, |(_, rotation)| rotation / 90);
    let mut origin = super::sys::video_ticks(Instant::now(), fps).2;
    let mut failures = 0;
    // Dónde sigue la pasada en curso tras un cambio (posición y audio entregado).
    let mut resume: Option<(Duration, Duration)> = None;
    while !cancelled.load(Ordering::Relaxed) {
        if let Some(ahead) = origin.checked_duration_since(Instant::now())
            && ahead > VIDEO_LEAD
        {
            std::thread::sleep((ahead - VIDEO_LEAD).min(MAX_WAIT));
            continue;
        }
        // Se obtiene el primer frame para el tamaño nativo y se conserva
        // el último en vídeos sin bucle. Al ocultarse sólo cambia la pista
        // de imagen: el reloj y el cursor del audio siguen avanzando.
        let needs_image = || duration.is_zero() || (active.load(Ordering::Relaxed)
            && (slot.generation() == 0 || slot.video_users.load(Ordering::Relaxed) > 0
                || (!control.looping.load(Ordering::Relaxed)
                    && duration.saturating_sub(origin.elapsed()) <= Duration::from_millis(300))));
        let with_video = needs_image();
        let (start, audio_from) = resume.take().unwrap_or_default();
        let end = if !start.is_zero() && start >= duration {
            PassEnd::Finished { produced: true }
        } else if !with_video && !has_audio {
            wait_inactive(origin, duration, &needs_image, cancelled)
        } else {
            match open(&asset, start, with_video) {
                Some(pass) => run_pass(&pass, origin, audio_from, slot, control, cancelled, &needs_image, with_video, turns),
                None => PassEnd::Finished { produced: false },
            }
        };
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        match end {
            PassEnd::Switch { at, audio_at } => {
                let now = if needs_image() { "se retoma" } else { "deja de decodificarse" };
                log::info!("Vídeo: la imagen {now} en {:.2} s", at.as_secs_f64());
                resume = Some((at, audio_at));
                continue;
            }
            // Retomada a mitad, puede no quedar nada que leer: no es un fallo.
            PassEnd::Finished { produced: false } if start.is_zero() => {
                // Un archivo que no se puede leer ahora (disco externo dormido, OneDrive
                // descargándolo) puede volver: se reintenta cada vez más espaciado
                // (hasta 30 s) en vez de dejar la fuente congelada para siempre.
                failures += 1;
                if failures == 3 {
                    log::warn!("No se pudo reproducir el vídeo {path}; se seguirá reintentando");
                }
                if failures >= 3 {
                    let wait = Duration::from_secs((1u64 << (failures - 3).min(5)).min(30));
                    if !super::sys::sleep_unless(cancelled, wait) {
                        return;
                    }
                    origin = super::sys::video_ticks(Instant::now(), fps).2;
                    continue;
                }
            }
            PassEnd::Finished { produced: true } if failures >= 3 => {
                log::info!("Vídeo {path}: reproducción recuperada");
                failures = 0;
            }
            PassEnd::Finished { .. } => failures = 0,
        }
        // Sin bucle: se queda el último fotograma hasta que se active o se quite la fuente.
        let paused = !control.looping.load(Ordering::Relaxed);
        while !control.looping.load(Ordering::Relaxed) {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // La vuelta empieza justo donde acaba la anterior; si ya vamos tarde, desde ahora.
        let next = origin + duration;
        let now = Instant::now();
        origin = if paused || duration.is_zero() || now.saturating_duration_since(next) > Duration::from_millis(250) {
            super::sys::video_ticks(now, fps).2
        } else {
            next
        };
    }
}

/// Sin imagen que decodificar ni audio: sólo corre el reloj hasta el final de
/// la pasada o hasta que vuelvan a usarse los frames.
fn wait_inactive(origin: Instant, duration: Duration, needs_image: &impl Fn() -> bool, cancelled: &AtomicBool) -> PassEnd {
    while !cancelled.load(Ordering::Relaxed) {
        let elapsed = origin.elapsed();
        if needs_image() {
            return PassEnd::Switch { at: elapsed, audio_at: elapsed };
        }
        if elapsed >= duration {
            break;
        }
        std::thread::sleep(MAX_WAIT);
    }
    PassEnd::Finished { produced: true }
}

/// Lector desde `start` (posición en el archivo), con imagen sólo si `with_video`.
fn open(asset: &MediaFile, start: Duration, with_video: bool) -> Option<Pass> {
    // PCM float32 intercalado a 48 kHz estéreo: el formato del mezclador.
    match asset.reader(start, with_video, SAMPLE_RATE, CHANNELS as u32) {
        Ok(pass) => Some(pass),
        Err(error) => {
            log::warn!("{error}");
            None
        }
    }
}

/// Reproduce (lo que queda de) una pasada con el reloj empezando en `origin`.
/// El audio anterior a `audio_from` ya se entregó y se salta. Si cambia si se
/// usan los frames (`active` distinto de `with_video`), se para para seguir en
/// otro lector (ver `PassEnd::Switch`).
#[allow(clippy::too_many_arguments)]
fn run_pass(
    pass: &Pass,
    origin: Instant,
    audio_from: Duration,
    slot: &FrameSlot,
    control: &VideoControl,
    cancelled: &AtomicBool,
    needs_image: &impl Fn() -> bool,
    with_video: bool,
    turns: u32,
) -> PassEnd {
    let mut next_frame = pass.next_video();
    let mut audio: Vec<f32> = Vec::new();
    let mut audio_pos = 0usize; // muestras (no fotogramas) ya entregadas de `audio`
    let mut audio_at = audio_from; // instante del primer fotograma pendiente de `audio`
    let mut audio_done = !pass.has_audio();
    let mut produced = false;
    let frame_secs = 1.0 / SAMPLE_RATE as f64;
    while !cancelled.load(Ordering::Relaxed) {
        if needs_image() != with_video {
            let at = origin.elapsed();
            return PassEnd::Switch { at, audio_at: audio_at.max(at) };
        }
        let wake = (|| {
            let elapsed = origin.elapsed();
            // Audio: se entrega lo que cae antes de `elapsed + AUDIO_LEAD`.
            let horizon = elapsed + AUDIO_LEAD;
            while !audio_done {
                if audio_pos >= audio.len() {
                    match pass.next_audio() {
                        Some(sample) => {
                            audio_at = sample.pts;
                            let keep_from = elapsed.saturating_sub(Duration::from_secs_f64(BLOCK_FRAMES as f64 * frame_secs))
                                .max(audio_from);
                            let length = (sample.frames as f64 * frame_secs).min(MAX_DURATION_SECS);
                            if audio_at.saturating_add(Duration::from_secs_f64(length)) <= keep_from {
                                continue;
                            }
                            audio = sample.data;
                            audio_pos = 0;
                            if audio_at < keep_from {
                                let frames = ((keep_from - audio_at).as_secs_f64() / frame_secs) as usize;
                                audio_pos = (frames * CHANNELS).min(audio.len()) & !1;
                                audio_at += Duration::from_secs_f64((audio_pos / CHANNELS) as f64 * frame_secs);
                            }
                            continue;
                        }
                        None => {
                            audio_done = true;
                            break;
                        }
                    }
                }
                if audio_at >= horizon {
                    break;
                }
                let frames_due = ((horizon - audio_at).as_secs_f64() / frame_secs).ceil() as usize;
                let take = (frames_due * CHANNELS).min(audio.len() - audio_pos) & !1;
                if take == 0 {
                    break;
                }
                control.audio.push_interleaved(&audio[audio_pos..audio_pos + take], CHANNELS, origin.checked_add(audio_at));
                audio_pos += take;
                audio_at = audio_at.saturating_add(Duration::from_secs_f64((take / CHANNELS) as f64 * frame_secs));
                produced = true;
            }
            // Si el lector se atasca, sirve primero el PCM y salta imágenes ya
            // sustituidas. Acota el trabajo de vídeo entre dos entregas de audio.
            let video_budget = Instant::now() + Duration::from_millis(5);
            while let Some(sample) = next_frame.take() {
                let time = sample.pts;
                let elapsed = origin.elapsed();
                if time > elapsed + VIDEO_LEAD {
                    next_frame = Some(sample);
                    break;
                }
                next_frame = pass.next_video();
                if next_frame.as_ref().is_none_or(|next| next.pts > origin.elapsed())
                    && let Some(when) = origin.checked_add(time)
                {
                    let frame = match turns {
                        0 => sample.frame,
                        turns => platform::render::rotate_nv12(&sample.frame, turns).unwrap_or(sample.frame),
                    };
                    slot.schedule(when, frame);
                    produced = true;
                }
                if Instant::now() >= video_budget {
                    break;
                }
            }
            if next_frame.is_none() && audio_done {
                return None;
            }
            // Duerme hasta lo siguiente que toque (fotograma o bloque de audio).
            let mut wake = MAX_WAIT;
            if let Some(sample) = &next_frame {
                wake = wake.min(sample.pts.saturating_sub(elapsed + VIDEO_LEAD));
            }
            if !audio_done {
                // Se rellena cuando el audio entregado baja de `AUDIO_REFILL` por
                // delante (se entrega hasta `AUDIO_LEAD`): unos 30 ms de sueño en
                // vez de despertar cada 10 ms con el mismo margen de seguridad.
                wake = wake.min(audio_at.saturating_sub(origin.elapsed() + AUDIO_REFILL));
            }
            Some(wake)
        })();
        let Some(wake) = wake else {
            break;
        };
        std::thread::sleep(wake.max(Duration::from_millis(1)));
    }
    if let Some(error) = pass.finish() {
        log::warn!("Error leyendo el vídeo: {error}");
    }
    PassEnd::Finished { produced }
}
