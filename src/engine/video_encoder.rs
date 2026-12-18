//! Codificador de vídeo con Media Foundation (H.264 / HEVC, por la GPU o por software).

use super::flv::{self, MediaPacket};
use super::sys::PixelBuffer;
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, bail};
use parking_lot::Mutex;
use platform::encode::{Codec, EncoderOptions, Packet, Profile};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    /// `true` en directo (baja latencia); `false` en grabación local (más margen de calidad).
    pub real_time: bool,
    /// Calidad constante (0.0..=1.0): cuando el codificador la admite, reemplaza
    /// CBR/ABR para mantener un QP bajo constante incluso en pantallas estáticas.
    pub quality: Option<f32>,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

/// Para qué hace falta un keyframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeNeed {
    /// Un destino o una grabación empieza (o se resincroniza): en el siguiente frame.
    Now,
    /// Un destino descartó frames por congestión. Basta el siguiente GOP: un
    /// keyframe forzado lo pagarían en calidad todos los destinos del codificador.
    Recovery,
}

/// Pide un keyframe en la pista indicada (`None`: todas).
pub type KeyframeRequester = Arc<dyn Fn(Option<u8>, KeyframeNeed) + Send + Sync>;

/// Momento del lienzo de un frame. Los GOP se cuentan en ticks del lienzo,
/// así todas las calidades de un lienzo ponen el keyframe en el mismo frame
/// (Twitch Enhanced las corta a la vez para cambiar de calidad).
#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    /// Tick del lienzo desde que empezó la codificación.
    pub index: u64,
    /// Ticks por segundo del lienzo.
    pub fps: u32,
    /// Un GOP sólo empieza en ticks múltiplos de este valor: los que reciben
    /// todos los codificadores del lienzo (mcm de sus divisores).
    pub align: u64,
}

/// Una petición de recuperación sólo adelanta el keyframe si el siguiente GOP
/// tardaría más que esto (intervalos de keyframe largos).
const RECOVERY_MAX_WAIT_SEC: u64 = 3;
/// Sin GOP previo.
const NO_GOP: u64 = u64::MAX;

/// Cuándo va cada keyframe. Las calidades de Twitch Enhanced comparten uno: el
/// primer codificador que pasa por un tick decide por todos. Si no, una
/// petición que llega mientras se codifica un tick (desde el hilo de un
/// destino) caería en ese tick en unas calidades y en el siguiente en otras.
pub struct KeyframeClock(Mutex<ClockState>);

struct ClockState {
    now: bool,
    recovery: bool,
    /// GOP (tick / ticks por GOP) del último keyframe programado.
    last_gop: u64,
    last_key_tick: u64,
    /// Último tick decidido y si llevaba keyframe.
    decided: Option<(u64, bool)>,
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(ClockState {
            now: true,
            recovery: false,
            last_gop: NO_GOP,
            last_key_tick: NO_GOP,
            decided: None,
        })))
    }

    fn request(&self, need: KeyframeNeed) {
        let mut state = self.0.lock();
        match need {
            KeyframeNeed::Now => state.now = true,
            KeyframeNeed::Recovery => state.recovery = true,
        }
    }

    /// ¿Va un keyframe en este tick? Al empezar cada GOP, cuando se pidió uno
    /// para ya o cuando una recuperación esperaría demasiado al siguiente GOP.
    fn decide(&self, tick: FrameTick, keyframe_sec: u32) -> bool {
        let mut state = self.0.lock();
        if let Some((index, keyframe)) = state.decided
            && index == tick.index
        {
            return keyframe;
        }
        if !tick.index.is_multiple_of(tick.align.max(1)) {
            return false;
        }
        let fps = u64::from(tick.fps.max(1));
        let gop_ticks = (fps * u64::from(keyframe_sec.clamp(1, 10))).max(1);
        let gop = tick.index / gop_ticks;
        let scheduled = std::mem::replace(&mut state.last_gop, gop) != gop;
        let now = std::mem::take(&mut state.now);
        let recovery = state.recovery && {
            let max_wait = RECOVERY_MAX_WAIT_SEC * fps;
            let until_next = gop_ticks - tick.index % gop_ticks;
            let last = state.last_key_tick;
            until_next > max_wait && (last == NO_GOP || tick.index.saturating_sub(last) >= max_wait)
        };
        let keyframe = scheduled || now || recovery;
        if keyframe {
            state.recovery = false;
            state.last_key_tick = tick.index;
        }
        state.decided = Some((tick.index, keyframe));
        keyframe
    }
}

/// Lo que comparte la salida del codificador con quien lo usa.
struct CallbackCtx {
    sink: PacketSink,
    hevc: bool,
    /// Pista de vídeo de los paquetes (Enhanced RTMP multipista; 0 normalmente).
    track: u8,
    last_config: Mutex<Vec<u8>>,
    encoded: AtomicU64,
    failed: AtomicU64,
    /// Sesión vigente: lo que entregue una sesión ya sustituida se descarta
    /// (iría detrás del keyframe de la nueva con tiempos anteriores).
    generation: AtomicU64,
    /// Errores seguidos que entrega el codificador en su salida.
    failing: AtomicU32,
    /// Última vez (`sys::now_ns`) que la sesión vigente llamó al callback.
    last_output_ns: AtomicU64,
}

/// La sesión de Media Foundation en uso y lo que se averiguó al crearla.
struct Live {
    session: Arc<platform::encode::VideoEncoder>,
    /// Codifica la GPU (`None`: no se sabe).
    hardware: Option<bool>,
}

pub struct VideoEncoder {
    shared: Arc<Shared>,
    cfg: VideoEncoderConfig,
    ctx: Arc<CallbackCtx>,
    bitrate_kbps: AtomicU32,
}

/// Lo que comparte el codificador con el hilo que recrea su sesión.
struct Shared {
    live: Mutex<Live>,
    keyframes: Arc<KeyframeClock>,
    /// Envíos seguidos que el codificador ha rechazado.
    rejected: AtomicU32,
    /// Hay un hilo creando la sesión de reemplazo.
    rebuilding: AtomicBool,
    last_rebuild: Mutex<Option<Instant>>,
    rebuilds: AtomicU64,
    /// Lo que informa la sesión vigente (ver `Live::hardware`): 0 no lo dice,
    /// 1 software, 2 hardware. Fuera del cerrojo de la sesión, que se mantiene
    /// durante cada envío: la interfaz lo consulta cada segundo.
    hardware: AtomicU8,
    /// Último envío (`sys::now_ns`) y desde cuándo se cuenta un silencio del
    /// callback (se reinicia al instalar una sesión o tras un hueco de envíos).
    last_submit_ns: AtomicU64,
    stall_from_ns: AtomicU64,
}

/// `MF_E_SHUTDOWN`: la sesión ya no sirve.
const SESSION_SHUTDOWN: i32 = 0xC00D3E85_u32 as i32;
/// `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET`: el driver de la
/// gráfica se reinició (actualización, TDR) y se llevó la sesión.
const DEVICE_REMOVED: i32 = 0x887A0005_u32 as i32;
const DEVICE_RESET: i32 = 0x887A0007_u32 as i32;
/// Entre dos intentos de recrear la sesión.
const REBUILD_COOLDOWN: Duration = Duration::from_secs(2);
/// Una sesión que acepta frames pero no entrega nada durante este tiempo está
/// colgada. Si dejan de enviarse frames más de la mitad, la cuenta vuelve a
/// empezar (ver `stall_reference`).
const OUTPUT_STALL_NS: u64 = 3_000_000_000;

/// Desde cuándo se cuenta el silencio del callback al enviar en `now` (el
/// envío anterior fue en `previous`): tras un hueco de envíos, desde ahora.
fn stall_reference(now: u64, previous: u64, from: u64) -> u64 {
    if now.saturating_sub(previous) > OUTPUT_STALL_NS / 2 { now } else { from }
}

fn hardware_code(hardware: Option<bool>) -> u8 {
    match hardware {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

/// Pico permitido sobre el bitrate medio cuando no es constante.
fn peak_factor(rate_control: RateControl, real_time: bool) -> f32 {
    match (rate_control, real_time) {
        (RateControl::Cbr, _) => 1.15,
        (RateControl::Abr, true) => 1.5,
        (RateControl::Abr, false) => 2.0,
    }
}

/// Crea y configura una sesión que publica con `ctx`. Pasa a ser la vigente
/// cuando se publica su generación (la devuelta) con [`install`].
fn open_session(cfg: &VideoEncoderConfig, kbps: u32, ctx: &Arc<CallbackCtx>) -> Result<(Live, u64)> {
    let start = super::frame_timings_enabled().then(std::time::Instant::now);
    let bps = (u64::from(kbps.clamp(100, 500_000)) * 1000).min(u64::from(u32::MAX)) as u32;
    let fps = cfg.fps.clamp(1, 1000);
    // Los keyframes los pide `VideoEncoder::keyframe_at` en ticks del lienzo.
    // El codificador sólo pone uno si pasa un segundo más sin ninguno (p. ej.
    // si el lienzo deja de componer un rato): con su propia cuenta, cada calidad
    // lo pondría en un frame distinto o repetiría el nuestro un frame antes.
    let key_sec = cfg.keyframe_sec.clamp(1, 10) + 1;
    let options = EncoderOptions {
        width: cfg.width,
        height: cfg.height,
        fps,
        bitrate_bps: bps,
        codec: if cfg.kind.is_hevc() { Codec::Hevc } else { Codec::H264 },
        hardware: cfg.kind != EncoderKind::H264Software,
        profile: match cfg.profile {
            H264Profile::Baseline => Profile::Baseline,
            H264Profile::Main => Profile::Main,
            H264Profile::High => Profile::High,
        },
        cbr: cfg.rate_control == RateControl::Cbr,
        peak_factor: peak_factor(cfg.rate_control, cfg.real_time),
        quality: cfg.quality,
        real_time: cfg.real_time,
        max_keyframe_interval: fps * key_sec,
    };
    let generation = ctx.generation.load(Ordering::Acquire) + 1;
    let callback_ctx = ctx.clone();
    let session = platform::encode::VideoEncoder::new(&options, move |packet| on_output(&callback_ctx, generation, packet));
    let session = match session {
        Ok(session) => session,
        Err(e) => bail!(
            "{}",
            trf!(
                "No se pudo crear el codificador {} ({e})",
                "Could not create the {} encoder ({e})",
                cfg.kind.label()
            )
        ),
    };
    let hardware = session.hardware();
    if cfg.kind != EncoderKind::H264Software && hardware == Some(false) {
        log::warn!("{} no usa el codificador de la gráfica ({})", cfg.kind.label(), session.name());
    }
    if let Some(start) = start {
        log::info!(
            "Codificador {} {}×{}: preparado en {:.2} ms",
            session.name(),
            cfg.width,
            cfg.height,
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
    Ok((Live { session: Arc::new(session), hardware }, generation))
}

/// Hace vigente la sesión `live`: desde aquí se descarta lo que entregue la anterior.
fn install(shared: &Shared, ctx: &CallbackCtx, (live, generation): (Live, u64)) -> Live {
    let mut current = shared.live.lock();
    shared.hardware.store(hardware_code(live.hardware), Ordering::Relaxed);
    shared.stall_from_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    ctx.failing.store(0, Ordering::Relaxed);
    ctx.generation.store(generation, Ordering::Release);
    shared.rejected.store(0, Ordering::Relaxed);
    // La sesión nueva empieza en keyframe (y, en un grupo, todas las calidades con ella).
    shared.keyframes.request(KeyframeNeed::Now);
    std::mem::replace(&mut *current, live)
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, sink)
    }

    /// Codificador cuyos paquetes van a la pista `track` de una conexión
    /// multipista. Acepta frames de cualquier tamaño: se escalan en la GPU al
    /// de la sesión (así cada calidad sale del mismo frame compuesto).
    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, sink, KeyframeClock::new())
    }

    /// Como [`Self::new_track`], con los keyframes de `keyframes` (compartido por
    /// las calidades de una misma conexión).
    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        track: u8,
        sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        let ctx = Arc::new(CallbackCtx {
            sink,
            hevc: cfg.kind.is_hevc(),
            track,
            last_config: Mutex::new(Vec::new()),
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            failing: AtomicU32::new(0),
            last_output_ns: AtomicU64::new(0),
        });
        let kbps = cfg.bitrate_kbps.max(100);
        let (live, generation) = open_session(cfg, kbps, &ctx)?;
        ctx.generation.store(generation, Ordering::Release);
        let hardware = AtomicU8::new(hardware_code(live.hardware));
        Ok(Self {
            shared: Arc::new(Shared {
                hardware,
                last_submit_ns: AtomicU64::new(0),
                stall_from_ns: AtomicU64::new(super::sys::now_ns()),
                live: Mutex::new(live),
                keyframes,
                rejected: AtomicU32::new(0),
                rebuilding: AtomicBool::new(false),
                last_rebuild: Mutex::new(None),
                rebuilds: AtomicU64::new(0),
            }),
            cfg: cfg.clone(),
            ctx,
            bitrate_kbps: AtomicU32::new(kbps),
        })
    }

    /// ¿Codifica la GPU? (`None`: no se sabe).
    pub fn hardware(&self) -> Option<bool> {
        match self.shared.hardware.load(Ordering::Relaxed) {
            0 => None,
            code => Some(code == 2),
        }
    }

    /// Bitrate de vídeo actual (kbps).
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    /// Cambia el bitrate sin reiniciar la sesión (bitrate dinámico).
    /// Suelta el cerrojo antes de llamar al codificador para no frenar `encode`.
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let kbps = kbps.clamp(100, 500_000);
        let session = self.shared.live.lock().session.clone();
        let ok = session.set_bitrate(kbps * 1000);
        if ok {
            self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        ok
    }

    /// Pide un keyframe (a todo su grupo, si comparte reloj).
    pub fn request(&self, need: KeyframeNeed) {
        self.shared.keyframes.request(need);
    }

    fn keyframe_at(&self, tick: FrameTick) -> bool {
        self.shared.keyframes.decide(tick, self.cfg.keyframe_sec)
    }

    /// Codifica un frame con su tiempo de medios como reloj del GOP (sin lienzo).
    #[cfg(test)]
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let fps = self.cfg.fps.max(1);
        let tick = FrameTick { index: pts_ms * u64::from(fps) / 1000, fps, align: 1 };
        self.encode_at(frame, pts_ms, duration_ms, tick)
    }

    pub fn encode_at(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64, tick: FrameTick) -> bool {
        let shared = &self.shared;
        let keyframe = self.keyframe_at(tick);
        let session = shared.live.lock().session.clone();
        let status = match session.encode(frame, pts_ms, duration_ms, keyframe) {
            Ok(()) => 0,
            Err(status) => status,
        };
        let stalled = status == 0 && self.output_stalled();
        let rejected = if status == 0 {
            shared.rejected.store(0, Ordering::Relaxed);
            0
        } else {
            if keyframe {
                shared.keyframes.request(KeyframeNeed::Now);
            }
            self.ctx.failed.fetch_add(1, Ordering::Relaxed);
            shared.rejected.fetch_add(1, Ordering::Relaxed) + 1
        };
        if let Some(reason) = self.lost(status, rejected, stalled) {
            self.recover(reason);
        }
        status == 0
    }

    /// ¿Lleva la sesión `OUTPUT_STALL_NS` aceptando frames sin llamar al
    /// callback (ni con un frame descartado)? Un hueco de envíos (la composición
    /// falló un rato) vuelve a empezar la cuenta: no es culpa de la sesión.
    fn output_stalled(&self) -> bool {
        let shared = &self.shared;
        let now = super::sys::now_ns();
        let previous = shared.last_submit_ns.swap(now, Ordering::Relaxed);
        let from = stall_reference(now, previous, shared.stall_from_ns.load(Ordering::Relaxed));
        shared.stall_from_ns.store(from, Ordering::Relaxed);
        now.saturating_sub(from.max(self.ctx.last_output_ns.load(Ordering::Relaxed))) > OUTPUT_STALL_NS
    }

    /// Si la sesión ya no codifica, por qué.
    fn lost(&self, status: i32, rejected: u32, stalled: bool) -> Option<String> {
        if matches!(status, SESSION_SHUTDOWN | DEVICE_REMOVED | DEVICE_RESET) {
            return Some(format!("Media Foundation {status:#x}"));
        }
        if stalled {
            return Some(format!("sin salida en {} s", OUTPUT_STALL_NS / 1_000_000_000));
        }
        // Un segundo de frames (mínimo 10) seguidos con error. Una gráfica sólo
        // saturada responde tarde, pero responde: no es motivo para recrearla.
        let limit = self.cfg.fps.max(10);
        if rejected >= limit {
            return Some(format!("{rejected} envíos rechazados (Media Foundation {status:#x})"));
        }
        let failing = self.ctx.failing.load(Ordering::Relaxed);
        (failing >= limit).then(|| format!("{failing} frames seguidos con error"))
    }

    /// Sustituye la sesión por otra igual, creada en otro hilo: crearla y
    /// precalentarla no debe parar el hilo de composición (ni los demás
    /// lienzos y calidades). Quien usa este codificador no nota el cambio.
    fn recover(&self, reason: String) {
        let shared = &self.shared;
        {
            let mut last = shared.last_rebuild.lock();
            let now = Instant::now();
            if last.is_some_and(|t| now.saturating_duration_since(t) < REBUILD_COOLDOWN) {
                return;
            }
            if shared.rebuilding.swap(true, Ordering::AcqRel) {
                return;
            }
            *last = Some(now);
        }
        let (w, h) = (self.cfg.width, self.cfg.height);
        log::warn!("Codificador {} {w}×{h} sin respuesta ({reason}): se recrea la sesión", self.cfg.kind.label());
        let (shared, ctx, cfg) = (self.shared.clone(), self.ctx.clone(), self.cfg.clone());
        let kbps = self.bitrate_kbps();
        let rebuild = move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            platform::com::ensure_mta();
            let opened = open_session(&cfg, kbps, &ctx);
            match opened {
                Ok(opened) => {
                    let old = install(&shared, &ctx, opened);
                    shared.rebuilds.fetch_add(1, Ordering::Relaxed);
                    log::info!("Codificador {w}×{h} recreado");
                    // La anterior está dañada o colgada: invalidarla evita que su
                    // Drop espere a vaciar lo que nunca va a entregar.
                    old.session.invalidate();
                    *shared.last_rebuild.lock() = Some(Instant::now());
                    shared.rebuilding.store(false, Ordering::Release);
                    drop(old);
                }
                Err(e) => {
                    log::error!("No se pudo recrear el codificador {w}×{h}: {e:#}");
                    *shared.last_rebuild.lock() = Some(Instant::now());
                    shared.rebuilding.store(false, Ordering::Release);
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name("midulive-encoder-rebuild".into()).spawn(rebuild) {
            log::error!("No se pudo lanzar la recreación del codificador: {e}");
            self.shared.rebuilding.store(false, Ordering::Release);
        }
    }

    pub fn frames_encoded(&self) -> u64 {
        self.ctx.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.ctx.failed.load(Ordering::Relaxed)
    }

    /// Veces que se ha recreado la sesión del codificador.
    #[cfg(test)]
    fn rebuilds(&self) -> u64 {
        self.shared.rebuilds.load(Ordering::Relaxed)
    }

    /// Simula que el sistema pierde la sesión.
    #[cfg(test)]
    fn invalidate_session(&self) {
        self.shared.live.lock().session.invalidate();
    }
}

/// Cada paquete codificado (o fallido) de la sesión.
fn on_output(ctx: &CallbackCtx, generation: u64, packet: std::result::Result<Packet<'_>, i32>) {
    if ctx.generation.load(Ordering::Acquire) != generation {
        return;
    }
    // La sesión responde (aunque sea con un error).
    ctx.last_output_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    let packet = match packet {
        Ok(packet) => packet,
        Err(_) => {
            ctx.failed.fetch_add(1, Ordering::Relaxed);
            ctx.failing.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    ctx.failing.store(0, Ordering::Relaxed);
    let ts_ms = packet.dts_ms.max(0) as u32;
    if packet.keyframe
        && let Some(config) = packet.config
    {
        let mut last = ctx.last_config.lock();
        if *last != config {
            let mut header = flv::video_sequence_header_track(config, ctx.hevc, ctx.track);
            header.ts_ms = ts_ms;
            (ctx.sink)(header);
            *last = config.to_vec();
        }
    }
    if packet.data.is_empty() {
        return;
    }
    let cts = (packet.pts_ms - packet.dts_ms).clamp(0, 10_000) as i32;
    let data = packet.data;
    let flv_packet = flv::video_frame_track(data.len(), packet.keyframe, ts_ms, cts, ctx.hevc, ctx.track, |body| {
        body.extend_from_slice(data);
        true
    });
    if let Some(flv_packet) = flv_packet {
        ctx.encoded.fetch_add(1, Ordering::Relaxed);
        (ctx.sink)(flv_packet);
    }
}

/// Envía un frame y, si la sesión aún no lo acepta (una gráfica ocupada con
/// otras pruebas en paralelo tarda en abrir la suya), lo reintenta.
#[cfg(test)]
fn encode_patiently(encoder: &VideoEncoder, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
    (0..20).any(|_| encoder.encode(frame, pts_ms, duration_ms) || {
        std::thread::sleep(Duration::from_millis(25));
        false
    })
}

#[cfg(test)]
#[test]
fn warmup_never_publishes_a_sample_or_consumes_the_first_keyframe() {
    let cfg = VideoEncoderConfig {
        width: 640, height: 360, fps: 60, bitrate_kbps: 2500, keyframe_sec: 2,
        kind: EncoderKind::H264Hardware, profile: H264Profile::High, rate_control: RateControl::Cbr,
        real_time: true, quality: None,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    assert_eq!((encoder.frames_encoded(), encoder.frames_failed()), (0, 0));
    assert!(rx.try_recv().is_err());

    let pool = super::sys::BufferPool::render_targets(640, 360, platform::frame::NV12_VIDEO, super::sys::ColorMatrix::Bt709).unwrap();
    assert!(encode_patiently(&encoder, &pool.next().unwrap(), 123, 17));
    drop(encoder); // drena los callbacks pendientes
    let packets: Vec<_> = rx.into_iter().collect();
    assert_eq!(packets.len(), 2);
    assert!(packets[0].header);
    assert!(packets[1].keyframe && !packets[1].header);
    assert_eq!(packets[1].ts_ms, 123);
}

#[cfg(test)]
#[test]
fn encoders_emit_periodic_keyframes_in_media_time() {
    let pool = super::sys::BufferPool::render_targets(320, 180, platform::frame::NV12_VIDEO, super::sys::ColorMatrix::Bt709).unwrap();
    let frame = pool.next().unwrap();
    for kind in [EncoderKind::H264Hardware, EncoderKind::HevcHardware] {
        let cfg = VideoEncoderConfig {
            width: 320, height: 180, fps: 4, bitrate_kbps: 400, keyframe_sec: 1,
            kind, profile: H264Profile::High, rate_control: RateControl::Cbr,
            real_time: true, quality: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
        for pts in [0, 250, 500, 750, 1000] {
            assert!(encode_patiently(&encoder, &frame, pts, 250));
        }
        drop(encoder);
        let keyframes: Vec<_> = rx.into_iter().filter(|p| !p.header && p.keyframe).map(|p| p.ts_ms).collect();
        assert!(keyframes.starts_with(&[0]) && keyframes.len() >= 2, "{kind:?}: {keyframes:?}");
    }
}

#[cfg(test)]
#[test]
fn a_lost_session_is_recreated_and_resumes_with_a_keyframe() {
    let cfg = VideoEncoderConfig {
        width: 320, height: 180, fps: 30, bitrate_kbps: 800, keyframe_sec: 2,
        kind: EncoderKind::H264Hardware, profile: H264Profile::High, rate_control: RateControl::Cbr,
        real_time: true, quality: None,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    let pool = super::sys::BufferPool::render_targets(320, 180, platform::frame::NV12_VIDEO, super::sys::ColorMatrix::Bt709).unwrap();
    let frame = pool.next().unwrap();
    for i in 0..5 {
        assert!(encode_patiently(&encoder, &frame, i * 33, 33));
    }
    encoder.invalidate_session();
    // El primer envío tras perder la sesión falla y la recrea en otro hilo.
    assert!(!encoder.encode(&frame, 5 * 33, 33));
    let deadline = Instant::now() + Duration::from_secs(5);
    while encoder.rebuilds() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(encoder.rebuilds(), 1);
    for i in 6..12 {
        assert!(encode_patiently(&encoder, &frame, i * 33, 33));
    }
    drop(encoder);
    let frames: Vec<_> = rx.into_iter().filter(|p| !p.header).collect();
    let times: Vec<_> = frames.iter().map(|p| p.ts_ms).collect();
    assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
    let resumed = frames.iter().position(|p| p.ts_ms >= 6 * 33).unwrap();
    assert!(frames[resumed].keyframe, "{times:?}");
    assert_eq!(frames.len(), 11);
}

#[cfg(test)]
#[test]
fn a_session_that_accepts_frames_but_never_answers_is_lost() {
    const S: u64 = 1_000_000_000;
    let stalled = |now: u64, previous: u64, from: u64, output: u64| {
        let from = stall_reference(now, previous, from);
        now.saturating_sub(from.max(output)) > OUTPUT_STALL_NS
    };
    // Envíos cada 33 ms y el callback calla desde hace más de 3 s.
    assert!(stalled(100 * S, 100 * S - S / 30, 90 * S, 96 * S));
    // Responde (aunque sea descartando frames): sigue viva.
    assert!(!stalled(100 * S, 100 * S - S / 30, 90 * S, 99 * S));
    // Tras un hueco de envíos (la composición falló un rato) la cuenta vuelve a empezar.
    assert!(!stalled(100 * S, 98 * S, 90 * S, 50 * S));
    // Recién creada, antes de su primera respuesta.
    assert!(!stalled(100 * S, 0, 0, 0));
}

#[cfg(test)]
#[test]
fn keyframes_align_across_tracks_and_recovery_waits_for_the_next_gop() {
    let open = |fps, keyframe_sec, clock: &Arc<KeyframeClock>| {
        let cfg = VideoEncoderConfig {
            width: 320, height: 180, fps, bitrate_kbps: 400, keyframe_sec,
            kind: EncoderKind::H264Hardware, profile: H264Profile::High, rate_control: RateControl::Cbr,
            real_time: true, quality: None,
        };
        VideoEncoder::new_in_group(&cfg, 0, Box::new(|_| {}), clock.clone()).unwrap()
    };
    // Lienzo a 60 fps: una calidad a 60 y otra a 30 (divisor 2), GOP de 2 s.
    // Empiezan en un tick impar y se salta el tick del GOP: las dos lo ponen en el mismo.
    let clock = KeyframeClock::new();
    let (full, half) = (open(60, 2, &clock), open(30, 2, &clock));
    let mut keys: [Vec<u64>; 2] = [vec![], vec![]];
    for index in (1001..1500).filter(|&i| i != 1080) {
        let tick = FrameTick { index, fps: 60, align: 2 };
        if full.keyframe_at(tick) { keys[0].push(index); }
        if index == 1300 {
            full.request(KeyframeNeed::Recovery);
        }
        // Una petición urgente llega (desde otro hilo) entre la primera calidad y la
        // segunda del mismo tick: las dos la atienden en el siguiente, no cada una en uno.
        if index == 1402 {
            half.request(KeyframeNeed::Now);
        }
        if index % 2 == 0 && half.keyframe_at(tick) { keys[1].push(index); }
    }
    // La recuperación de 1300 espera al GOP de 1320; la petición urgente, al tick 1404.
    assert_eq!(keys[0], [1002, 1082, 1200, 1320, 1404, 1440]);
    assert_eq!(keys[0], keys[1]);

    // Con un GOP de 10 s, una recuperación no espera al siguiente: va en cuanto
    // han pasado 3 s desde el último keyframe.
    let long = open(30, 10, &KeyframeClock::new());
    let mut keys = vec![];
    for index in 0..400 {
        if index == 30 { long.request(KeyframeNeed::Recovery); }
        if long.keyframe_at(FrameTick { index, fps: 30, align: 1 }) { keys.push(index); }
    }
    assert_eq!(keys, [0, 90, 300]);
}
