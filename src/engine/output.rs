//! Multistream: un único flujo codificado se reparte a N destinos RTMP.
//!
//! Cada destino tiene su hilo y su cola acotada; un destino lento o caído
//! descarta frames por su cuenta sin afectar al resto.

use super::flv::{self, MediaPacket, PacketKind};
use super::rtmp::RtmpClient;
use super::video_encoder::{KeyframeNeed, KeyframeRequester};
use crate::config::Destination;
use crate::i18n::tr;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, unbounded};
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub(super) const QUEUE_CAPACITY: usize = 320;
/// Paquetes de audio que pueden esperar además del vídeo (unos 85 s).
const AUDIO_BACKLOG_MAX: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub enum DestState {
    Connecting,
    Live,
    Reconnecting { attempt: u32, error: String },
    Failed(String),
    Stopped,
}

pub struct DestStatus {
    pub id: u64,
    pub name: String,
    delivery: Mutex<Delivery>,
    video_bytes_sent: AtomicU64,
    pub dropped_frames: AtomicU64,
    /// Fotogramas de vídeo recibidos para este destino, enviados o descartados.
    pub total_frames: AtomicU64,
    pub kbps: AtomicU32,
}

/// Cabeceras de códec que esperan hueco en la cola. Cada una puede emitirse
/// una sola vez, así que se reintentan antes que cualquier otro paquete.
#[derive(Default)]
pub(super) struct PendingHeaders(VecDeque<MediaPacket>);

impl PendingHeaders {
    /// Envía las pendientes en orden. Al primer error para y lo devuelve: esa
    /// cabecera y las siguientes esperan al próximo intento.
    pub(super) fn flush<E>(&mut self, mut send: impl FnMut(&MediaPacket) -> Result<(), E>) -> Result<(), E> {
        while let Some(header) = self.0.front() {
            send(header)?;
            self.0.pop_front();
        }
        Ok(())
    }

    /// Guarda `header` en lugar de la pendiente de su tipo y pista: sólo vale la última.
    pub(super) fn replace(&mut self, header: &MediaPacket) {
        self.0.retain(|h| h.kind != header.kind || h.track != header.track);
        self.0.push_back(header.clone());
    }
}

struct Delivery {
    state: DestState,
    /// Pistas que esperan un keyframe tras llenarse la cola.
    recovery: BTreeMap<u8, Option<Instant>>,
    pending_headers: PendingHeaders,
    overflows: u64,
}

impl Delivery {
    fn new(state: DestState) -> Self {
        Self { state, recovery: BTreeMap::new(), pending_headers: PendingHeaders::default(), overflows: 0 }
    }

    fn enqueue(&mut self, tx: &Sender<Msg>, pkt: &MediaPacket) -> Result<(), TrySendError<Msg>> {
        // Se reintentan antes de admitir el siguiente paquete, aunque sólo
        // quede un hueco en la cola.
        self.pending_headers.flush(|header| tx.try_send(Msg::Packet(header.clone())))?;
        tx.try_send(Msg::Packet(pkt.clone()))
    }

    fn keyframes_due(&mut self, now: Instant) -> Vec<u8> {
        self.recovery.iter_mut().filter_map(|(&track, last)| {
            if last.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(1)) {
                return None;
            }
            *last = Some(now);
            Some(track)
        }).collect()
    }
}

#[derive(Clone, Copy)]
pub(super) struct QueueSample {
    pub id: u64,
    pub fill: f32,
    pub overflows: u64,
    pub video_bytes: u64,
}

impl DestStatus {
    fn new(dest: &Destination) -> Self {
        Self {
            id: dest.id,
            name: dest.name.clone(),
            delivery: Mutex::new(Delivery::new(DestState::Connecting)),
            video_bytes_sent: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            total_frames: AtomicU64::new(0),
            kbps: AtomicU32::new(0),
        }
    }

    pub fn state(&self) -> DestState {
        self.delivery.lock().state.clone()
    }
    fn set(&self, state: DestState) {
        *self.delivery.lock() = Delivery::new(state);
    }
}

/// Cabeceras necesarias para (re)iniciar un destino en cualquier momento.
#[derive(Default, Clone)]
pub struct Headers {
    pub metadata: Option<MediaPacket>,
    /// Cabecera de secuencia de cada pista de vídeo, por número de pista.
    pub video: Vec<MediaPacket>,
    pub audio: Option<MediaPacket>,
}

impl Headers {
    pub fn update(&mut self, pkt: &MediaPacket) {
        if !pkt.header {
            return;
        }
        match pkt.kind {
            PacketKind::Script => self.metadata = Some(pkt.clone()),
            PacketKind::Video => {
                self.video.retain(|p| p.track != pkt.track);
                self.video.push(pkt.clone());
                self.video.sort_by_key(|p| p.track);
            }
            PacketKind::Audio => self.audio = Some(pkt.clone()),
        }
    }
}

enum Msg {
    Packet(MediaPacket),
    Resync(u32),
    Stop,
}

struct Output {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    status: Arc<DestStatus>,
    stop: Arc<AtomicBool>,
    /// Paquetes de vídeo que admite la cola (el audio no tiene límite: ver `push`).
    capacity: usize,
    /// Audio que recibe (ver `flv::audio_track`).
    audio_track: u8,
}

#[derive(Clone, Copy)]
pub struct BroadcastOptions {
    /// Anuncia HEVC al conectar (`fourCcList`).
    pub hevc: bool,
    pub auto_reconnect: bool,
    /// Reintentos antes de abandonar (`None`: mientras dure la emisión).
    pub max_reconnect_attempts: Option<u32>,
    /// Pistas de vídeo de la conexión (Enhanced RTMP multipista: varias).
    pub video_tracks: usize,
}

impl BroadcastOptions {
    /// Paquetes en cola por destino: los mismos segundos de margen con una
    /// pista que con varias (cada calidad añade sus paquetes por segundo).
    fn queue_capacity(&self) -> usize {
        QUEUE_CAPACITY * self.video_tracks.clamp(1, 8)
    }
}

/// Conserva también los hilos de destinos o grabaciones recién detenidos.
/// Cada uno, con si hay que esperarlo hasta el final (una grabación cerrando
/// su MP4) o sólo `NETWORK_CLOSE_WAIT` (un destino cerrando su conexión).
#[derive(Clone, Default)]
pub struct OutputWorkers(Arc<Mutex<Vec<(std::thread::JoinHandle<()>, bool)>>>);

/// Un destino detenido cierra en orden en unos 5 s como mucho (ver
/// `RtmpClient::close`); uno que aún resolvía el servidor o conectaba puede
/// tardar mucho más y no debe retener el cierre de la app.
const NETWORK_CLOSE_WAIT: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(6) };

impl OutputWorkers {
    /// Un hilo que hay que esperar hasta que termine.
    pub fn track(&self, worker: std::thread::JoinHandle<()>) {
        self.push(worker, true);
    }

    fn track_network(&self, worker: std::thread::JoinHandle<()>) {
        self.push(worker, false);
    }

    fn push(&self, worker: std::thread::JoinHandle<()>, must_finish: bool) {
        let mut workers = self.0.lock();
        workers.retain(|(w, _)| !w.is_finished());
        workers.push((worker, must_finish));
    }

    /// Se llama después de detener todas las salidas, sin cerrojos de la sesión.
    pub fn wait(&self) {
        self.wait_network(NETWORK_CLOSE_WAIT);
    }

    fn wait_network(&self, timeout: Duration) {
        let workers: Vec<_> = self.0.lock().drain(..).collect();
        let deadline = Instant::now() + timeout;
        for (worker, must_finish) in workers {
            if !must_finish {
                while !worker.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if !worker.is_finished() {
                    log::warn!("Un destino sigue cerrando su conexión; no se le espera más");
                    continue;
                }
            }
            if worker.join().is_err() {
                log::warn!("Un hilo de salida terminó inesperadamente");
            }
        }
    }
}

pub struct Broadcaster {
    workers: OutputWorkers,
    outputs: Vec<Output>,
    headers: Arc<Mutex<Headers>>,
    options: BroadcastOptions,
    request_keyframe: KeyframeRequester,
}

impl Broadcaster {
    pub fn start(
        workers: OutputWorkers,
        destinations: &[Destination],
        options: BroadcastOptions,
        headers: Headers,
        request_keyframe: KeyframeRequester,
    ) -> Self {
        let mut broadcaster =
            Self { workers, outputs: Vec::new(), headers: Arc::new(Mutex::new(headers)), options, request_keyframe };
        for dest in destinations {
            broadcaster.add(dest);
        }
        broadcaster
    }

    /// Empieza a enviar a otro destino (también en pleno directo: arranca en
    /// el siguiente keyframe, como al reconectar).
    pub fn add(&mut self, dest: &Destination) {
        if self.outputs.iter().any(|o| o.status.id == dest.id) {
            return;
        }
        let capacity = self.options.queue_capacity();
        let (tx, rx) = unbounded();
        let status = Arc::new(DestStatus::new(dest));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            stop: stop.clone(),
            server: dest.server.clone(),
            key: dest.key.clone(),
            hevc: self.options.hevc,
            auto_reconnect: self.options.auto_reconnect,
            max_attempts: self.options.max_reconnect_attempts,
            audio_rate: dest.platform.audio_rate(),
            capacity,
            rx: rx.clone(),
            status: status.clone(),
            headers: self.headers.clone(),
            request_keyframe: self.request_keyframe.clone(),
        };
        // Un nombre con un byte nulo haría un pánico al crear el hilo.
        let name = format!("midulive-rtmp-{}", dest.name).replace('\0', "");
        let spawned = std::thread::Builder::new()
            .name(name)
            .spawn(move || {
                // El envío en directo no debe quedarse detrás de trabajo de fondo.
                platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
                worker.run()
            });
        match spawned {
            Ok(handle) => self.workers.track_network(handle),
            // Sin hilos libres (el sistema al límite): el destino figura como fallido.
            Err(e) => {
                log::error!("[{}] no se pudo crear su hilo de envío: {e}", dest.name);
                status.set(DestState::Failed(trf!("No se pudo iniciar el envío: {e}", "Could not start sending: {e}")));
            }
        }
        self.outputs.push(Output { tx, rx, status, stop, capacity, audio_track: flv::audio_track(dest.platform.audio_rate()) });
    }

    /// Deja de enviar a un destino (el cierre de red sigue en segundo plano).
    /// `false` si no estaba.
    pub fn remove(&mut self, id: u64) -> bool {
        let Some(ix) = self.outputs.iter().position(|o| o.status.id == id) else { return false };
        self.outputs.remove(ix).stop();
        true
    }

    pub fn is_empty(&self) -> bool {
        self.outputs.is_empty()
    }

    pub fn statuses(&self) -> Vec<Arc<DestStatus>> {
        self.outputs.iter().map(|o| o.status.clone()).collect()
    }

    /// Cada destino con lo llena que está su cola (0 = vacía, 1 = llena): si
    /// crece, la red no da abasto con el bitrate actual.
    pub(super) fn queue_samples(&self) -> Vec<QueueSample> {
        self.outputs.iter().filter_map(|out| {
            let delivery = out.status.delivery.lock();
            (delivery.state == DestState::Live).then(|| QueueSample {
                id: out.status.id,
                fill: out.tx.len() as f32 / out.capacity.max(1) as f32,
                overflows: delivery.overflows,
                video_bytes: out.status.video_bytes_sent.load(Ordering::Relaxed),
            })
        }).collect()
    }

    /// La pista llegó después de que venciese la espera del intercalador.
    /// Sus deltas dependen de un frame que ya no tiene el receptor.
    pub(super) fn late_video(&self, track: u8) {
        for out in &self.outputs {
            let mut delivery = out.status.delivery.lock();
            if delivery.state == DestState::Live {
                delivery.recovery.entry(track).or_insert(None);
                if track == 0 {
                    out.status.total_frames.fetch_add(1, Ordering::Relaxed);
                    out.status.dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Añade las cabeceras que aún no tiene: las que llegaron mientras se
    /// instalaba (Media Foundation no repite la de un códec que no cambia).
    pub fn adopt_headers(&self, headers: &Headers) {
        let missing: Vec<MediaPacket> = {
            let own = self.headers.lock();
            let metadata = headers.metadata.iter().filter(|_| own.metadata.is_none());
            let video = headers.video.iter().filter(|p| !own.video.iter().any(|o| o.track == p.track));
            let audio = headers.audio.iter().filter(|_| own.audio.is_none());
            metadata.chain(video).chain(audio).cloned().collect()
        };
        for pkt in &missing {
            self.push(pkt);
        }
    }

    /// Reparte un paquete a todos los destinos. Nunca bloquea.
    pub fn push(&self, pkt: &MediaPacket) {
        /// Huecos reservados para los keyframes cuando la red se atasca.
        const VIDEO_DROP_HEADROOM: usize = 16;
        if pkt.header {
            self.headers.lock().update(pkt);
        }
        let is_video_frame = pkt.kind == PacketKind::Video && !pkt.header;
        let is_audio_frame = pkt.kind == PacketKind::Audio && !pkt.header;
        for out in &self.outputs {
            if is_audio_frame && pkt.track != out.audio_track {
                continue;
            }
            let mut delivery = out.status.delivery.lock();
            if delivery.state != DestState::Live {
                continue;
            }
            // Con varias pistas sólo cuenta la principal (son las mismas imágenes).
            if is_video_frame && pkt.track == 0 {
                out.status.total_frames.fetch_add(1, Ordering::Relaxed);
            }
            if is_video_frame && !pkt.keyframe && delivery.recovery.contains_key(&pkt.track) {
                if pkt.track == 0 {
                    out.status.dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            // El límite es sólo para el vídeo: en un atasco se
            // congela la imagen, pero el audio sigue entrando y llega entero
            // cuando la red se recupera (un corte de sonido se nota más). Está
            // acotado: un envío atascado se corta a los 15 s y, al reconectar,
            // la cola se vacía.
            let (cap, len) = (out.capacity, out.tx.len());
            let delta_full = !pkt.keyframe && cap > VIDEO_DROP_HEADROOM * 2 && len >= cap - VIDEO_DROP_HEADROOM;
            // Cota de seguridad: un enlace más lento que el propio audio, sin llegar
            // a atascarse, lo acumularía durante horas.
            let audio_full = pkt.kind == PacketKind::Audio && len >= cap + AUDIO_BACKLOG_MAX;
            if audio_full {
                delivery.overflows += 1;
                continue;
            }
            if is_video_frame && (delta_full || len >= cap) {
                delivery.overflows += 1;
                if pkt.track == 0 {
                    out.status.dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
                delivery.recovery.entry(pkt.track).or_insert(None);
                continue;
            }
            match delivery.enqueue(&out.tx, pkt) {
                Ok(()) => {
                    if is_video_frame && pkt.keyframe {
                        delivery.recovery.remove(&pkt.track);
                    }
                }
                Err(TrySendError::Full(_)) => {
                    delivery.overflows += 1;
                    if pkt.header {
                        delivery.pending_headers.replace(pkt);
                    }
                    if is_video_frame && pkt.track == 0 {
                        out.status.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    // Sólo los fotogramas de la pista afectada dependen del vídeo perdido.
                    if pkt.kind == PacketKind::Video {
                        delivery.recovery.entry(pkt.track).or_insert(None);
                    }
                }
                Err(TrySendError::Disconnected(_)) => {}
            }
        }
    }

    pub(super) fn resync(&self, cutoff_ms: u32) -> bool {
        let headers = self.headers.lock();
        let mut requested = false;
        for out in &self.outputs {
            let mut delivery = out.status.delivery.lock();
            if delivery.state != DestState::Live { continue; }
            // El productor usa el mismo cerrojo. Incluso con la cola llena, el
            // siguiente paquete que entre irá detrás de la orden de resincronización.
            while out.rx.try_recv().is_ok() {}
            delivery.recovery.clear();
            delivery.pending_headers = PendingHeaders(headers.video.iter().chain(&headers.audio).cloned().collect());
            requested |= out.tx.try_send(Msg::Resync(cutoff_ms)).is_ok();
        }
        drop(headers);
        if requested { (self.request_keyframe)(None, KeyframeNeed::Now); }
        requested
    }

    /// Detiene todos los destinos en segundo plano (el cierre de red puede tardar).
    pub fn stop(self) {
        for output in self.outputs {
            output.stop();
        }
    }
}

impl Output {
    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.try_send(Msg::Stop);
    }
}

struct Worker {
    stop: Arc<AtomicBool>,
    server: String,
    key: String,
    hevc: bool,
    auto_reconnect: bool,
    max_attempts: Option<u32>,
    audio_rate: u32,
    capacity: usize,
    rx: Receiver<Msg>,
    status: Arc<DestStatus>,
    headers: Arc<Mutex<Headers>>,
    request_keyframe: KeyframeRequester,
}

enum Exit {
    Stopped,
    Error(String),
}

/// Cada publicación RTMP tiene su origen. El audio y todas las calidades
/// conservan la distancia original entre muestras, incluso después de un hueco.
struct PublicationClock {
    base_ms: Option<u32>,
    segment_start: Option<u32>,
    waiting_for_video: bool,
    video_started: [bool; 256],
    retry_keyframe: [bool; 256],
    audio_started: bool,
    last_media_ms: u32,
}

impl PublicationClock {
    fn new() -> Self {
        Self { base_ms: None, segment_start: None, waiting_for_video: true, video_started: [false; 256], retry_keyframe: [false; 256], audio_started: false, last_media_ms: 0 }
    }

    fn resync(&mut self, cutoff_ms: u32) {
        self.segment_start = Some(cutoff_ms);
        self.waiting_for_video = true;
        self.video_started.fill(false);
        self.retry_keyframe.fill(true);
        self.audio_started = false;
    }

    /// El primer keyframe solicitado puede pertenecer a un tick de vídeo que ya
    /// estaba en vuelo al pulsar el botón. Repite la petición una vez que la
    /// pista entregue vídeo posterior al corte, sin esperar al siguiente GOP.
    fn needs_new_keyframe(&mut self, pkt: &MediaPacket) -> bool {
        let i = pkt.track as usize;
        pkt.kind == PacketKind::Video && !self.video_started[i]
            && self.segment_start.is_some_and(|start| (pkt.ts_ms.wrapping_sub(start) as i32) >= 0)
            && std::mem::take(&mut self.retry_keyframe[i])
    }

    fn prepare(&mut self, pkt: &mut MediaPacket) -> bool {
        if pkt.header {
            pkt.ts_ms = self.last_media_ms;
            return true;
        }
        let started = match pkt.kind {
            PacketKind::Video => {
                let started = &mut self.video_started[pkt.track as usize];
                if !*started && !pkt.keyframe { return false; }
                started
            }
            PacketKind::Audio => &mut self.audio_started,
            PacketKind::Script => return true,
        };
        if !*started {
            if self.segment_start.is_some_and(|start| (pkt.ts_ms.wrapping_sub(start) as i32) < 0) {
                return false;
            }
            if self.waiting_for_video {
                if pkt.kind != PacketKind::Video { return false; }
                self.segment_start = Some(pkt.ts_ms);
                self.waiting_for_video = false;
            }
            *started = true;
        }
        // Sólo empezar otra conexión RTMP vuelve a poner el reloj a cero.
        let base = *self.base_ms.get_or_insert(pkt.ts_ms);
        let rel = pkt.ts_ms.wrapping_sub(base);
        if (rel.wrapping_sub(self.last_media_ms) as i32) > 0 {
            self.last_media_ms = rel;
        }
        pkt.ts_ms = rel;
        true
    }
}

impl Worker {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn run(self) {
        let mut attempt = 0u32;
        while !self.stopped() {
            let error = match RtmpClient::connect(&self.server, &self.key, self.hevc) {
                Ok(client) => {
                    attempt = 0;
                    match self.publish(client) {
                        Exit::Stopped => break,
                        Exit::Error(error) => error,
                    }
                }
                // `{:#}` incluye la causa (p. ej. clave incorrecta, DNS, TLS).
                Err(error) => format!("{error:#}"),
            };
            // Una caída larga reintenta cada 10 s: el registro no anota todos.
            if attempt < 12 || attempt.is_multiple_of(30) {
                log::warn!("[{}] {error} (intento {})", self.status.name, attempt + 1);
            }
            if !self.wait_before_retry(&mut attempt, error) {
                break;
            }
        }
        self.status.kbps.store(0, Ordering::Relaxed);
        if self.stopped() || !matches!(self.status.state(), DestState::Failed(_)) {
            self.status.set(DestState::Stopped);
        }
    }

    /// Espera con backoff descartando paquetes. Devuelve false si hay que abandonar.
    fn wait_before_retry(&self, attempt: &mut u32, error: String) -> bool {
        *attempt += 1;
        self.status.kbps.store(0, Ordering::Relaxed);
        let give_up = !self.auto_reconnect || self.max_attempts.is_some_and(|max| *attempt > max);
        if give_up {
            self.status.set(DestState::Failed(error));
            // push() ya no encola. Libera los paquetes de la conexión anterior
            // aunque la salida siga figurando en el panel hasta el fin del directo.
            while self.rx.try_recv().is_ok() {}
            return false;
        }
        self.status.set(DestState::Reconnecting { attempt: *attempt, error });
        let until = Instant::now() + retry_delay(*attempt);
        loop {
            if self.stopped() {
                return false;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            let msg = self.rx.recv_timeout(left);
            match msg {
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
                Ok(Msg::Packet(_) | Msg::Resync(_)) | Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn publish(&self, mut client: RtmpClient) -> Exit {
        if self.stopped() {
            client.close();
            return Exit::Stopped;
        }
        // Al reconectar pueden quedar paquetes de la publicación anterior.
        while let Ok(msg) = self.rx.try_recv() {
            if matches!(msg, Msg::Stop) {
                client.close();
                return Exit::Stopped;
            }
        }
        let headers = {
            // Al abrir la cola, una cabecera nueva ya estará en esta copia o
            // llegará por la cola. El envío de red queda fuera del cerrojo.
            let headers = self.headers.lock();
            self.status.set(DestState::Live);
            headers.clone()
        };
        let all = headers.metadata.iter().chain(&headers.video).chain(&headers.audio);
        for pkt in all {
            client.queue_media(&flv::header_at_rate(pkt.clone(), self.audio_rate));
        }
        if let Err(e) = client.flush_pending() {
            return Exit::Error(friendly_io_error(&e));
        }
        log::info!("[{}] conectado", self.status.name);
        (self.request_keyframe)(None, KeyframeNeed::Now);
        let mut clock = PublicationClock::new();
        let mut recovery_check = Instant::now();
        let mut window_start = Instant::now();
        let mut window_bytes = 0u64;
        let mut stopping_since = None;
        loop {
            if self.stopped() {
                // El productor ya se ha retirado. Deja salir los paquetes que
                // aceptamos antes del stop, con margen acotado para una red lenta.
                let since = stopping_since.get_or_insert_with(Instant::now);
                if self.rx.is_empty() || since.elapsed() >= Duration::from_millis(500) {
                    client.close();
                    return Exit::Stopped;
                }
            }
            match self.rx.recv_timeout(Duration::from_millis(250)) {
                Ok(first) => {
                    // Sólo se agrupan paquetes ya disponibles: el primero nunca espera al siguiente.
                    let mut video_bytes = 0u64;
                    for msg in std::iter::once(first).chain(self.rx.try_iter()).take(16) {
                        let mut pkt = match msg {
                            Msg::Packet(pkt) => flv::header_at_rate(pkt, self.audio_rate),
                            Msg::Resync(cutoff_ms) => {
                                clock.resync(cutoff_ms);
                                continue;
                            }
                            Msg::Stop => {
                                client.close();
                                return Exit::Stopped;
                            }
                        };
                        if clock.prepare(&mut pkt) {
                            if pkt.kind == PacketKind::Video && !pkt.header {
                                video_bytes += pkt.data.len() as u64;
                            }
                            if client.queue_media(&pkt) >= 32 * 1024 {
                                break;
                            }
                        } else if clock.needs_new_keyframe(&pkt) {
                            (self.request_keyframe)(Some(pkt.track), KeyframeNeed::Now);
                        }
                    }
                    match client.flush_pending() {
                        Ok(n) => {
                            window_bytes += n as u64;
                            self.status.video_bytes_sent.fetch_add(video_bytes, Ordering::Relaxed);
                        }
                        Err(e) => return Exit::Error(friendly_io_error(&e)),
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    client.close();
                    return Exit::Stopped;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            if now >= recovery_check {
                recovery_check = now + Duration::from_millis(100);
                if self.rx.len() <= self.capacity / 4 {
                    let tracks = self.status.delivery.lock().keyframes_due(now);
                    for track in tracks {
                        (self.request_keyframe)(Some(track), KeyframeNeed::Recovery);
                    }
                }
            }
            let elapsed = now.saturating_duration_since(window_start);
            if elapsed >= Duration::from_secs(1) {
                let secs = elapsed.as_secs_f64();
                let kbps = if secs > 0.0 { (window_bytes as f64 * 8.0 / 1000.0 / secs) as u32 } else { 0 };
                self.status.kbps.store(kbps, Ordering::Relaxed);
                window_start = Instant::now();
                window_bytes = 0;
                if let Err(e) = client.poll_incoming() {
                    return Exit::Error(format!("{e:#}"));
                }
            }
        }
    }
}

/// Backoff del reintento `attempt` (desde 1): 1, 2, 4, 8 y luego cada 10 s.
/// Un directo caído pierde espectadores a cada segundo: en cuanto vuelve el
/// servidor (o la red) se reconecta como mucho 10 s después. En los tests, ms.
fn retry_delay(attempt: u32) -> Duration {
    let units = (1u64 << attempt.saturating_sub(1).min(4)).min(10);
    if cfg!(test) { Duration::from_millis(units) } else { Duration::from_secs(units) }
}

fn friendly_io_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        WouldBlock | TimedOut => {
            tr("Tiempo de espera agotado al enviar (red saturada)", "Timed out while sending (network congested)").into()
        }
        BrokenPipe | ConnectionReset | ConnectionAborted => {
            tr("El servidor cerró la conexión", "The server closed the connection").into()
        }
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Platform;
    use crossbeam_channel::bounded;

    #[test]
    fn stop_drains_accepted_frames_on_a_healthy_destination() {
        let (port, received) = crate::engine::core::fake_server();
        let mut dest = Destination::new(Platform::Custom);
        dest.server = format!("rtmp://127.0.0.1:{port}/live");
        dest.key = "local".into();
        let (ready, live) = bounded(1);
        let (release, resume) = bounded(1);
        let timeout = Duration::from_secs(3);
        let workers = OutputWorkers::default();
        let broadcaster = Broadcaster::start(
            workers.clone(), &[dest], BroadcastOptions { hevc: false, auto_reconnect: false, max_reconnect_attempts: Some(0), video_tracks: 1 },
            Headers::default(), Arc::new(move |_, _| {
                ready.send(()).unwrap();
                resume.recv_timeout(timeout).unwrap();
            }),
        );
        live.recv_timeout(timeout).unwrap();
        for frame in 0..32 {
            broadcaster.push(&crate::engine::flv::video_frame(&[1], frame == 0, frame * 17, 0, false));
        }
        broadcaster.stop();
        release.send(()).unwrap();
        workers.wait();
        let times: Vec<_> = received.iter().filter(|m| m.type_id == 9).map(|m| m.timestamp).collect();
        assert_eq!(times, (0..32).map(|frame| frame * 17).collect::<Vec<_>>());
    }

    /// Instagram recibe el audio a 44,1 kHz, con sus cabeceras; los demás, a 48.
    #[test]
    fn each_destination_gets_audio_at_its_rate() {
        for (platform, rate, asc, frame) in
            [(Platform::Custom, 48_000., [0x11, 0x90], 48), (Platform::Instagram, 44_100., [0x12, 0x10], 44)]
        {
            let (port, received) = crate::engine::core::fake_server();
            let mut dest = Destination::new(platform);
            dest.server = format!("rtmp://127.0.0.1:{port}/live");
            dest.key = "local".into();
            let (ready, live) = bounded(1);
            let timeout = Duration::from_secs(3);
            let workers = OutputWorkers::default();
            let info = flv::StreamInfo { width: 1080, height: 1920, fps: 30, video_kbps: 6000, audio_kbps: 160, hevc: false };
            let mut headers = Headers::default();
            headers.update(&flv::metadata_packet(&info));
            let broadcaster = Broadcaster::start(
                workers.clone(), &[dest], BroadcastOptions { hevc: false, auto_reconnect: false, max_reconnect_attempts: Some(0), video_tracks: 1 },
                headers, Arc::new(move |_, _| { ready.try_send(()).ok(); }),
            );
            live.recv_timeout(timeout).unwrap();
            // La cabecera AAC llega con la emisión ya en marcha.
            broadcaster.push(&flv::audio_sequence_header());
            broadcaster.push(&flv::video_frame(&[1], true, 0, 0, false));
            broadcaster.push(&flv::audio_frame_track(&[48], 10, flv::audio_track(48_000)));
            broadcaster.push(&flv::audio_frame_track(&[44], 10, flv::audio_track(44_100)));
            broadcaster.stop();
            workers.wait();
            let messages: Vec<_> = received.iter().collect();
            let audio: Vec<_> = messages.iter().filter(|m| m.type_id == 8).map(|m| m.payload.to_vec()).collect();
            assert_eq!(audio, [vec![0xAF, 0, asc[0], asc[1]], vec![0xAF, 1, frame]], "{platform:?}");
            let meta = messages.iter().find(|m| m.type_id == 18).expect("metadatos");
            let values = flv::amf_decode_all(&meta.payload);
            let get = |key| values.iter().find_map(|v| v.get(key)).and_then(flv::Amf::as_f64);
            assert_eq!((get("audiosamplerate"), get("height")), (Some(rate), Some(1920.)), "{platform:?}");
        }
    }

    #[test]
    fn closing_does_not_wait_for_a_destination_stuck_connecting() {
        // Acepta la conexión pero nunca responde al handshake (10 s de plazo).
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready, connected) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            ready.send(socket).unwrap();
        });
        let mut dest = Destination::new(Platform::Custom);
        dest.server = format!("rtmp://127.0.0.1:{port}/live");
        dest.key = "local".into();
        let workers = OutputWorkers::default();
        let broadcaster = Broadcaster::start(
            workers.clone(), &[dest], BroadcastOptions { hevc: false, auto_reconnect: false, max_reconnect_attempts: Some(0), video_tracks: 1 },
            Headers::default(), Arc::new(|_, _| {}),
        );
        let socket = connected.recv_timeout(Duration::from_secs(3)).unwrap();
        server.join().unwrap();
        broadcaster.stop();
        let started = Instant::now();
        let timeout = Duration::from_millis(60);
        workers.wait_network(timeout);
        assert!(started.elapsed() >= timeout && started.elapsed() < timeout + Duration::from_secs(1));
        drop(socket);
    }

    #[test]
    fn media_timestamps_keep_their_distance_across_losses_and_reconnects() {
        use crate::engine::flv::{audio_frame, video_frame};
        for base in [1970u32, 180_000, u32::MAX - 30] {
            let mut clock = PublicationClock::new();
            assert!(!clock.prepare(&mut audio_frame(&[], base - 100)));
            assert!(!clock.prepare(&mut video_frame(&[], false, base - 100, 0, false)));
            let mut key = video_frame(&[], true, base, 0, false);
            assert!(clock.prepare(&mut key));
            assert_eq!(key.ts_ms, 0);
            assert!(!clock.prepare(&mut audio_frame(&[], base - 1)));
            for elapsed in [15, 36, 10_820, 65_700] {
                let mut video = video_frame(&[], true, base.wrapping_add(elapsed), 0, false);
                let mut audio = audio_frame(&[], base.wrapping_add(elapsed + 7));
                assert!(clock.prepare(&mut video) && clock.prepare(&mut audio));
                assert_eq!((video.ts_ms, audio.ts_ms), (elapsed, elapsed + 7));
            }
        }
    }

    fn output_with_one_slot() -> (Broadcaster, Arc<DestStatus>, Receiver<Msg>) {
        let mut broadcaster = Broadcaster::start(
            OutputWorkers::default(),
            &[],
            BroadcastOptions { hevc: false, auto_reconnect: true, max_reconnect_attempts: Some(1), video_tracks: 1 },
            Headers::default(),
            Arc::new(|_, _| {}),
        );
        let status = Arc::new(DestStatus::new(&Destination::new(Platform::Twitch)));
        let (tx, rx) = bounded(1);
        broadcaster.outputs.push(Output { tx, rx: rx.clone(), status: status.clone(), stop: Arc::new(AtomicBool::new(false)), capacity: 1, audio_track: 0 });
        (broadcaster, status, rx)
    }

    #[test]
    fn resync_replaces_a_full_queue_and_preserves_the_running_clock() {
        use crate::engine::flv::{audio_frame, video_frame};
        let (broadcaster, status, rx) = output_with_one_slot();
        status.set(DestState::Live);
        let mut clock = PublicationClock::new();
        assert!(clock.prepare(&mut video_frame(&[], true, 500, 0, false)));
        broadcaster.push(&audio_frame(&[], 700));
        assert!(rx.is_full());
        assert!(broadcaster.resync(1000) && broadcaster.resync(1200));
        let Msg::Resync(cutoff) = rx.try_recv().unwrap() else { panic!("quedaron paquetes antiguos") };
        assert_eq!(cutoff, 1200);
        clock.resync(cutoff);
        assert!(!clock.prepare(&mut video_frame(&[], true, 1199, 0, false)));
        let mut delta = video_frame(&[], false, 1201, 0, false);
        assert!(!clock.prepare(&mut delta));
        assert!(clock.needs_new_keyframe(&delta));
        assert!(!clock.needs_new_keyframe(&delta));
        assert!(!clock.prepare(&mut audio_frame(&[], 1202)));
        let mut key = video_frame(&[], true, 1230, 0, false);
        assert!(clock.prepare(&mut key));
        assert_eq!(key.ts_ms, 730);
        assert!(!clock.prepare(&mut audio_frame(&[], 1229)));
        let mut audio = audio_frame(&[], 1240);
        assert!(clock.prepare(&mut audio));
        assert_eq!(audio.ts_ms, 740);
    }

    #[test]
    fn counts_congestion_only_while_publishing() {
        let (broadcaster, status, rx) = output_with_one_slot();
        let frame = MediaPacket {
            kind: PacketKind::Video, ts_ms: 0, data: Default::default(), keyframe: true, header: false, track: 0,
        };
        let delta = MediaPacket { keyframe: false, ..frame.clone() };
        let header = MediaPacket { header: true, track: 1, ..frame.clone() };
        broadcaster.push(&header);
        for _ in 0..QUEUE_CAPACITY * 2 {
            broadcaster.push(&frame);
        }
        assert!(rx.is_empty());
        assert_eq!(broadcaster.headers.lock().video[0].track, 1);
        assert_eq!(status.total_frames.load(Ordering::Relaxed), 0);
        assert_eq!(status.dropped_frames.load(Ordering::Relaxed), 0);

        status.set(DestState::Live);
        broadcaster.push(&frame);
        broadcaster.push(&delta); // Cola llena.
        rx.try_recv().unwrap();
        broadcaster.push(&delta); // Esperando keyframe.
        broadcaster.push(&frame);
        rx.try_recv().unwrap();
        assert_eq!(status.total_frames.load(Ordering::Relaxed), 4);
        assert_eq!(status.dropped_frames.load(Ordering::Relaxed), 2);

        // Descartar audio o vídeo secundario no rompe la pista principal.
        broadcaster.push(&frame);
        broadcaster.push(&MediaPacket { kind: PacketKind::Audio, ..delta.clone() });
        rx.try_recv().unwrap();
        broadcaster.push(&delta);
        rx.try_recv().unwrap();
        broadcaster.push(&frame);
        broadcaster.push(&MediaPacket { track: 1, ..delta.clone() });
        rx.try_recv().unwrap();
        broadcaster.push(&delta);
        rx.try_recv().unwrap();
        broadcaster.push(&MediaPacket { track: 1, ..delta.clone() });
        assert!(rx.is_empty());
        assert_eq!(status.dropped_frames.load(Ordering::Relaxed), 2);

        status.set(DestState::Reconnecting { attempt: 1, error: String::new() });
        broadcaster.push(&frame);
        broadcaster.push(&delta);
        assert!(rx.is_empty());
        assert_eq!(status.total_frames.load(Ordering::Relaxed), 8);
        assert_eq!(status.dropped_frames.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_stall_drops_video_but_never_audio() {
        use crate::engine::flv::{audio_frame, video_frame};
        let (mut broadcaster, status, _) = output_with_one_slot();
        let (tx, rx) = unbounded();
        broadcaster.outputs[0] = Output { tx, rx: rx.clone(), status: status.clone(), stop: Arc::new(AtomicBool::new(false)), capacity: 64, audio_track: 0 };
        status.set(DestState::Live);
        // Nadie lee (red atascada): el vídeo para al llenarse su parte de la cola.
        broadcaster.push(&video_frame(&[], true, 0, 0, false));
        for i in 1..200 {
            broadcaster.push(&video_frame(&[], false, i * 33, 0, false));
        }
        let video_queued = rx.len();
        assert_eq!(video_queued, 64 - 16);
        for i in 0..500 {
            broadcaster.push(&audio_frame(&[], i * 21));
        }
        assert_eq!(rx.len(), video_queued + 500, "todo el audio en cola");
        // Ni siquiera un keyframe entra con la cola por encima de su límite de vídeo.
        broadcaster.push(&video_frame(&[], true, 9000, 0, false));
        assert_eq!(rx.len(), video_queued + 500);
        assert!(status.delivery.lock().recovery.contains_key(&0));
    }

    #[test]
    fn retries_codec_header_before_recovered_video() {
        let (broadcaster, status, rx) = output_with_one_slot();
        status.set(DestState::Live);
        let key = MediaPacket {
            kind: PacketKind::Video, ts_ms: 0, data: Default::default(), keyframe: true, header: false, track: 42,
        };
        let header = MediaPacket { header: true, ..key.clone() };
        broadcaster.push(&key);
        broadcaster.push(&header);
        let now = Instant::now();
        assert_eq!(status.delivery.lock().keyframes_due(now), [42]);
        assert!(status.delivery.lock().keyframes_due(now + Duration::from_millis(100)).is_empty());
        rx.try_recv().unwrap();
        broadcaster.push(&key);
        assert!(matches!(rx.try_recv(), Ok(Msg::Packet(p)) if p.header && p.track == 42));
        broadcaster.push(&MediaPacket { track: 31, keyframe: false, ..key.clone() });
        assert!(matches!(rx.try_recv(), Ok(Msg::Packet(p)) if p.track == 31));
        broadcaster.push(&key);
        assert!(matches!(rx.try_recv(), Ok(Msg::Packet(p)) if p.keyframe && !p.header && p.track == 42));
        assert!(status.delivery.lock().keyframes_due(now + Duration::from_secs(2)).is_empty());
    }
}
