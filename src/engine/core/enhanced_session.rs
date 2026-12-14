//! Twitch Enhanced Broadcasting dentro de la sesión de emisión: la
//! configuración se pide a Twitch en segundo plano, se crea un codificador por
//! calidad (todos leen la salida ya compuesta de su lienzo; VideoToolbox
//! escala) y una única conexión multipista. Si algo falla, Twitch emite como
//! cualquier otro destino.

use super::{Engine, Governor, Hub, Session, ix};
use crate::config::{Canvas, Config, Destination, EncoderKind, RateControl};
use crate::engine::enhanced::{self, CanvasInfo, EnhancedState, Interleaver, Plan};
use crate::engine::flv::{self, StreamInfo};
use crate::engine::gpu::EncoderStatus;
use crate::engine::output::{BroadcastOptions, Broadcaster, DestState};
use crate::engine::video_encoder::{KeyframeClock, KeyframeRequester, VideoEncoder, VideoEncoderConfig};
use crate::engine::{DestStats, Stats};
use crate::i18n::tr;
use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Las calidades de Twitch y su conexión.
pub(super) struct Enhanced {
    dest_id: u64,
    /// Con qué se arrancó: para volver a empezar si la conexión no se recupera.
    dest: Destination,
    config: Config,
    tracks: Vec<Track>,
    pub(super) hub: Arc<Hub>,
    /// Tamaño de los lienzos que usa (los compone aunque no tengan codificador propio).
    canvases: [Option<(u32, u32)>; 2],
    governor: Option<Mutex<Governor>>,
}

struct Track {
    canvas: Canvas,
    encoder: Arc<VideoEncoder>,
    kind: EncoderKind,
    width: u32,
    height: u32,
    kbps: u32,
    divisor: u32,
}

/// Estado compartido con el hilo que pide la configuración.
#[derive(Default)]
pub(super) struct Shared {
    /// Serializa la instalación (incluido el fallback RTMP) con la parada.
    pub(super) installing: Mutex<()>,
    /// Destino de Twitch que espera su configuración.
    pending: Mutex<Option<u64>>,
    state: Mutex<Option<EnhancedState>>,
    /// Cambia al detener la emisión: invalida las configuraciones en vuelo.
    generation: AtomicU64,
    /// En los tests, la configuración que «devuelve Twitch» (sin red).
    #[cfg(test)]
    plan_for_tests: Mutex<Option<Plan>>,
}

/// Codificadores que alimenta cada lienzo, con cada cuántos frames y si son de
/// Twitch (reciben también las fuentes que sólo salen en Twitch), y el tamaño al
/// que se compone.
pub(super) type CanvasEncoders = [Option<(Vec<(Arc<VideoEncoder>, u32, bool)>, (u32, u32))>; 2];

impl Enhanced {
    pub(super) fn uses_vertical(&self) -> bool {
        self.canvases[1].is_some()
    }
}

impl Session {
    /// No queda nada que codificar.
    pub(super) fn is_empty(&self) -> bool {
        self.pipelines.iter().all(Option::is_none) && self.recording.is_none() && self.enhanced.is_none()
    }

    pub(super) fn canvas_encoders(&self) -> CanvasEncoders {
        [0, 1].map(|i| {
            let pipeline = self.pipelines[i].as_ref();
            let recording = (i == 0).then_some(self.recording.as_ref()).flatten();
            let tracks: Vec<_> = self
                .enhanced
                .iter()
                .flat_map(|e| e.tracks.iter())
                .filter(|t| ix(t.canvas) == i)
                .map(|t| (t.encoder.clone(), t.divisor, true))
                .collect();
            let size = pipeline
                .or(recording)
                .map(|p| (p.info.width, p.info.height))
                .or_else(|| self.enhanced.as_ref().and_then(|e| e.canvases[i]))?;
            if pipeline.is_none() && recording.is_none() && tracks.is_empty() {
                return None;
            }
            let encoders = pipeline
                .into_iter()
                .chain(recording)
                .map(|p| (p.encoder.clone(), 1, false))
                .chain(tracks)
                .collect();
            Some((encoders, size))
        })
    }

    /// Para la conexión multipista y suelta sus codificadores.
    pub(super) fn stop_enhanced(&mut self) {
        if let Some(e) = self.enhanced.take() {
            if let Some(b) = e.hub.broadcaster.write().take() {
                b.stop();
            }
            self.audio.remove(&e.hub);
        }
    }
}

impl Shared {
    /// Si `id` seguía esperando su configuración en la emisión `generation`,
    /// deja de esperar y devuelve `true`.
    fn take_pending(&self, id: u64, generation: u64) -> bool {
        let mut pending = self.pending.lock();
        if *pending == Some(id) && self.generation.load(Ordering::Acquire) == generation {
            *pending = None;
            true
        } else {
            false
        }
    }

    /// Al detener la emisión.
    pub(super) fn reset(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        *self.pending.lock() = None;
        *self.state.lock() = None;
    }

    /// Al quitar el destino de la emisión. `true` si estaba esperando.
    pub(super) fn cancel(&self, id: u64) -> bool {
        let mut pending = self.pending.lock();
        if *pending == Some(id) {
            *pending = None;
            *self.state.lock() = None;
            true
        } else {
            false
        }
    }
}

/// Lienzos que se ofrecen a Twitch: el principal y, con Dual Format, el vertical.
fn canvases(dest: &Destination, config: &Config, fps: u32) -> Vec<CanvasInfo> {
    let video = &config.video;
    let mut canvases = vec![CanvasInfo { canvas: Canvas::Main, width: video.width, height: video.height, fps }];
    if dest.enhanced_vertical && config.vertical.enabled {
        canvases.push(CanvasInfo {
            canvas: Canvas::Vertical,
            width: config.vertical.width,
            height: config.vertical.height,
            fps,
        });
    }
    canvases
}

impl Engine {
    /// Empieza a emitir a `dest` con Enhanced Broadcasting. La configuración se
    /// pide en otro hilo; mientras, el destino aparece como «conectando».
    pub(super) fn start_enhanced(&self, dest: &Destination, config: &Config) {
        let shared = &self.inner.enhanced;
        *shared.pending.lock() = Some(dest.id);
        *shared.state.lock() = Some(EnhancedState::Preparing);
        let generation = shared.generation.load(Ordering::Acquire);
        let id = dest.id;
        let (engine, dest, config) = (self.clone(), dest.clone(), config.clone());
        let spawned = std::thread::Builder::new().name("midulive-twitch-enhanced".into()).spawn(move || {
            let fps = config.video.fps.max(1);
            let offered = canvases(&dest, &config, fps);
            #[cfg(test)]
            let plan = {
                let _ = (&offered, enhanced::CONFIG_URL, enhanced::request as fn(&str, &[CanvasInfo]) -> Result<Plan>);
                engine.inner.enhanced.plan_for_tests.lock().clone().context("sin configuración de prueba")
            };
            #[cfg(not(test))]
            let plan = enhanced::request(dest.key.trim(), &offered);
            engine.install_enhanced(&dest, &config, plan, generation);
        });
        if let Err(e) = spawned {
            log::warn!("No se pudo lanzar Enhanced Broadcasting: {e}");
            self.inner.enhanced.cancel(id);
        }
    }

    fn install_enhanced(&self, dest: &Destination, config: &Config, plan: Result<Plan>, generation: u64) {
        let _install = self.inner.enhanced.installing.lock();
        // Se detuvo la emisión o se quitó el destino mientras tanto.
        if !self.inner.enhanced.take_pending(dest.id, generation) {
            return;
        }
        let built = plan.and_then(|plan| {
            self.build_enhanced(dest, config, &plan)?;
            Ok(plan)
        });
        let error = match built {
            Ok(plan) => {
                log::info!("Twitch Enhanced Broadcasting: {}", plan.summary());
                *self.inner.enhanced.state.lock() =
                    Some(EnhancedState::Active { summary: plan.summary(), warning: plan.warning });
                if self.inner.enhanced.generation.load(Ordering::Acquire) != generation {
                    self.remove_destination(dest.id);
                }
                return;
            }
            Err(error) => {
                self.end_idle_pipelines();
                error
            }
        };
        // Sin Enhanced Broadcasting, Twitch emite como cualquier otro destino:
        // con el codificador de su lienzo si cumple los límites de Twitch (H.264
        // y su bitrate máximo) y, si no, con uno propio en H.264 a ese máximo.
        // Con fuentes que sólo salen en Twitch, también con uno propio: el del
        // lienzo es el de los demás destinos.
        let reason = format!("{error:#}");
        log::warn!("Twitch Enhanced Broadcasting no disponible: {reason}");
        *self.inner.enhanced.state.lock() = Some(EnhancedState::Fallback(reason));
        let out = &config.output;
        let fits = !out.encoder.is_hevc() && config.canvas_bitrate(Canvas::Main) <= dest.platform.max_bitrate_kbps();
        let added = if fits && !config.has_twitch_only_sources() {
            self.add_regular_destination(dest, config)
        } else {
            let plan = fallback_plan(dest, config);
            log::info!(
                "{}: codificador propio de {} kbps (el lienzo supera su máximo, va en HEVC o hay fuentes sólo para Twitch)",
                dest.name,
                plan.total_kbps()
            );
            self.build_enhanced(dest, config, &plan).or_else(|e| {
                self.end_idle_pipelines();
                log::warn!("{}: {e:#}; se usa el codificador del lienzo", dest.name);
                self.add_regular_destination(dest, config)
            })
        };
        if let Err(e) = added {
            log::warn!("{}: {e:#}", dest.name);
        }
        // Si la emisión se detuvo justo ahora, no se deja nada en marcha.
        if self.inner.enhanced.generation.load(Ordering::Acquire) != generation {
            self.remove_destination(dest.id);
        }
    }

    fn build_enhanced(
        &self,
        dest: &Destination,
        config: &Config,
        plan: &Plan,
    ) -> Result<()> {
        let _init = self.inner.pipeline_init.lock();
        let fps = config.video.fps.max(1);
        let out = &config.output;
        let first = plan.tracks.first().context(tr("Twitch no ha devuelto calidades", "Twitch returned no quality levels"))?;
        let first_div = first.divisor.max(1);
        let hub = Arc::new(Hub {
            interleaver: Some(Mutex::new(Interleaver::new(plan.tracks.len()))),
            ..Hub::default()
        });
        hub.push(&flv::metadata_packet(&StreamInfo {
            width: first.width,
            height: first.height,
            fps: (fps / first_div).max(1),
            video_kbps: first.kbps,
            audio_kbps: out.audio_bitrate_kbps,
            hevc: first.kind.is_hevc(),
        }));
        let mut tracks = Vec::with_capacity(plan.tracks.len());
        let mut sizes: [Option<(u32, u32)>; 2] = [None, None];
        // Todas las calidades ponen sus keyframes en los mismos frames.
        let keyframes = KeyframeClock::new();
        // Los codificadores se abren y precalientan fuera de `session.lock()`
        // para no bloquear `Engine::stats()` en la interfaz.
        for (track, t) in plan.tracks.iter().enumerate() {
            let divisor = t.divisor.max(1);
            let cfg = VideoEncoderConfig {
                width: t.width,
                height: t.height,
                fps: (fps / divisor).max(1),
                bitrate_kbps: t.kbps,
                keyframe_sec: t.keyint_sec,
                kind: t.kind,
                profile: t.profile,
                rate_control: RateControl::Cbr,
                real_time: true,
                quality: None,
            };
            let sink_hub = hub.clone();
            let encoder = VideoEncoder::new_in_group(
                &cfg,
                track as u8,
                config.canvas_size(t.canvas),
                Box::new(move |pkt| sink_hub.push(&pkt)),
                keyframes.clone(),
            )
            .with_context(|| {
                trf!("No se pudo crear el codificador de {}×{}", "Could not create the {}×{} encoder", t.width, t.height)
            })?;
            sizes[ix(t.canvas)] = Some(config.canvas_size(t.canvas));
            tracks.push(Track {
                canvas: t.canvas,
                encoder: Arc::new(encoder),
                kind: t.kind,
                width: t.width,
                height: t.height,
                kbps: t.kbps,
                divisor,
            });
        }
        let mut vertical_changed = false;
        if let Some(vsize) = sizes[ix(Canvas::Vertical)] {
            let mut v = self.inner.vertical.lock();
            if *v != Some(vsize) {
                *v = Some(vsize);
                vertical_changed = true;
            }
        }
        let target = Destination { server: plan.server.clone(), key: plan.key.clone(), ..dest.clone() };
        let options = BroadcastOptions {
            // Sin `fourCcList`: cada paquete multipista lleva el FourCC de su códec.
            hevc: false,
            auto_reconnect: out.auto_reconnect,
            // Unos 35 s de reintentos; después se pide otra configuración a
            // Twitch (su autorización puede haber caducado) y se empieza de nuevo.
            max_reconnect_attempts: Some(out.max_reconnect_attempts.min(6)),
            video_tracks: tracks.len(),
        };
        let mut guard = self.inner.session.lock();
        let session = self.ensure_session(&mut guard, config)?;
        session.audio.add(&hub);
        let headers = hub.headers.lock().clone();
        let broadcaster = Broadcaster::start(
            self.inner.output_workers.clone(), &[target], options, headers, keyframe_requester(&tracks),
        );
        *hub.broadcaster.write() = Some(broadcaster);
        hub.sync_headers();
        let governor = out.dynamic_bitrate.then(|| Mutex::new(Governor::new(plan.total_kbps(), tracks.len())));
        session.enhanced = Some(Enhanced {
            dest_id: dest.id, dest: dest.clone(), config: config.clone(), tracks, hub, canvases: sizes, governor,
        });
        self.inner.publish_encoders(Some(session));
        drop(guard);
        if vertical_changed {
            self.inner.sync_captures();
        }
        self.inner.scene_version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Si la conexión de Enhanced Broadcasting agotó sus reintentos (la ingesta
    /// de Twitch caída un rato o una autorización caducada), la rehace desde
    /// cero: pide otra configuración a Twitch y vuelve a conectar. Sin esto,
    /// Twitch se quedaría fuera el resto del directo. Barato; ~1 vez por segundo.
    pub(super) fn revive_enhanced(&self) {
        let _install = self.inner.enhanced.installing.lock();
        if !self.is_streaming() {
            return;
        }
        let (dest, config) = {
            let mut guard = self.inner.session.lock();
            let Some(session) = guard.as_mut() else { return };
            let Some(e) = session.enhanced.as_ref() else { return };
            if !e.config.output.auto_reconnect {
                return;
            }
            let failed = e.hub.broadcaster.read().as_ref()
                .is_some_and(|b| b.statuses().iter().any(|s| matches!(s.state(), DestState::Failed(_))));
            if !failed {
                return;
            }
            let revived = (e.dest.clone(), e.config.clone());
            session.stop_enhanced();
            // Si no, el compositor seguiría codificando con las calidades
            // retiradas (su salida ya no va a ninguna parte).
            self.inner.publish_encoders(Some(session));
            revived
        };
        log::warn!("{}: la conexión no se recuperó; se vuelve a pedir la configuración a Twitch", dest.name);
        self.start_enhanced(&dest, &config);
    }

    /// Quita Twitch con Enhanced Broadcasting si es `id`. `true` si lo era.
    pub(super) fn remove_enhanced(&self, id: u64) -> bool {
        let _install = self.inner.enhanced.installing.lock();
        if self.inner.enhanced.cancel(id) {
            return true;
        }
        let mut guard = self.inner.session.lock();
        let Some(session) = guard.as_mut() else { return false };
        if session.enhanced.as_ref().is_none_or(|e| e.dest_id != id) {
            return false;
        }
        session.stop_enhanced();
        self.inner.publish_encoders(Some(session));
        *self.inner.enhanced.state.lock() = None;
        true
    }

    /// Destinos, codificadores y estado de Enhanced Broadcasting para las estadísticas.
    pub(super) fn enhanced_stats(&self, session: Option<&Session>, stats: &mut Stats) {
        if let Some(e) = session.and_then(|s| s.enhanced.as_ref()) {
            for t in &e.tracks {
                stats.frames_failed += t.encoder.frames_failed();
                stats.encoders.push(EncoderStatus {
                    canvas: t.canvas,
                    kind: t.kind,
                    hardware: t.encoder.hardware(),
                    detail: Some(format!("Twitch {}×{}", t.width, t.height)),
                });
            }
            if let Some(b) = e.hub.broadcaster.read().as_ref() {
                for status in b.statuses() {
                    let kbps = status.kbps.load(Ordering::Relaxed);
                    stats.total_kbps += kbps;
                    stats.dests.push(DestStats {
                        id: status.id,
                        state: Some(status.state()),
                        kbps,
                        dropped_frames: status.dropped_frames.load(Ordering::Relaxed),
                        total_frames: status.total_frames.load(Ordering::Relaxed),
                    });
                }
            }
        }
        if let Some(id) = *self.inner.enhanced.pending.lock() {
            stats.dests.push(DestStats {
                id,
                state: Some(DestState::Connecting),
                kbps: 0,
                dropped_frames: 0,
                total_frames: 0,
            });
        }
        stats.enhanced = self.inner.enhanced.state.lock().clone();
    }
}

/// Twitch sin Enhanced Broadcasting, con su propio codificador H.264 al
/// bitrate del lienzo principal limitado al máximo de Twitch (una pista: va
/// como RTMP normal).
fn fallback_plan(dest: &Destination, config: &Config) -> Plan {
    let out = &config.output;
    let kind = if out.encoder == EncoderKind::H264Software { EncoderKind::H264Software } else { EncoderKind::H264Hardware };
    Plan {
        server: dest.server.clone(),
        key: dest.key.clone(),
        tracks: vec![enhanced::TrackPlan {
            canvas: Canvas::Main,
            width: config.video.width,
            height: config.video.height,
            kind,
            profile: out.profile,
            kbps: config.canvas_bitrate(Canvas::Main).min(dest.platform.max_bitrate_kbps()),
            keyint_sec: out.keyframe_interval_sec.clamp(1, 10),
            divisor: 1,
        }],
        warning: None,
    }
}

/// Bitrate dinámico de las calidades de Twitch: todas a la vez, en proporción.
pub(super) fn adapt_enhanced(session: &Session, now: Instant) {
    let Some(e) = &session.enhanced else { return };
    let Some(governor) = &e.governor else { return };
    let broadcaster = e.hub.broadcaster.read();
    let Some(broadcaster) = broadcaster.as_ref() else { return };
    let samples = broadcaster.queue_samples();
    let current: u32 = e.tracks.iter().map(|t| t.encoder.bitrate_kbps()).sum();
    if let Some(total) = governor.lock().step(&samples, current, now) {
        // VideoToolbox admite como mínimo 100 kbps por pista. Distribuye sólo
        // el resto del presupuesto y conserva el sobrante de cada redondeo.
        let mut available = total.saturating_sub(100 * e.tracks.len() as u32);
        let mut weight: u64 = e.tracks.iter().map(|t| u64::from(t.kbps.saturating_sub(100))).sum();
        for t in &e.tracks {
            let share = u64::from(t.kbps.saturating_sub(100));
            let extra = (u64::from(available) * share).checked_div(weight).unwrap_or(0) as u32;
            let kbps = 100 + extra;
            if kbps != t.encoder.bitrate_kbps() {
                t.encoder.set_bitrate(kbps);
            }
            available -= extra;
            weight -= share;
        }
        log::info!("Bitrate dinámico (Twitch, {} calidades): {current} → {total} kbps", e.tracks.len());
    }
}

/// Al conectar se piden todas las pistas; al recuperar una pérdida, sólo la afectada.
/// Cualquier petición va a todas las calidades: Twitch cambia de calidad en
/// los keyframes y deben caer en el mismo frame en todas (ver `FrameTick`).
fn keyframe_requester(tracks: &[Track]) -> KeyframeRequester {
    let encoders: Vec<_> = tracks.iter().map(|t| Arc::downgrade(&t.encoder)).collect();
    Arc::new(move |_track, need| {
        for encoder in encoders.iter().filter_map(std::sync::Weak::upgrade) {
            encoder.request(need);
        }
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::config::{H264Profile, Platform};
    use crate::engine::enhanced::TrackPlan;
    use crate::engine::flv::Amf;
    use crate::engine::rtmp::{ChunkReader, Message, write_chunks};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    fn stream_config() -> Config {
        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = false;
        config
    }

    /// Servidor RTMP mínimo: acepta la publicación y reenvía lo que recibe.
    pub(crate) fn fake_server() -> (u16, mpsc::Receiver<Message>) {
        fake_server_with_pause(None)
    }

    fn fake_server_with_pause(resume: Option<mpsc::Receiver<()>>) -> (u16, mpsc::Receiver<Message>) {
        let (port, rx, _) = fake_publications(resume, 0);
        (port, rx)
    }

    /// Acepta `cuts + 1` publicaciones; las `cuts` primeras se cortan al recibir
    /// la señal del emisor devuelto.
    fn fake_publications(
        mut resume: Option<mpsc::Receiver<()>>, cuts: usize,
    ) -> (u16, mpsc::Receiver<Message>, mpsc::Sender<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let (cut_tx, cut_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for publication in 0..=cuts {
                serve_publication(&listener, &tx, resume.take(), (publication < cuts).then_some(&cut_rx));
            }
        });
        (port, rx, cut_tx)
    }

    fn serve_publication(
        listener: &TcpListener, tx: &mpsc::Sender<Message>, mut resume: Option<mpsc::Receiver<()>>,
        cut: Option<&mpsc::Receiver<()>>,
    ) {
        // Una sonda HTTP local puede abrir el puerto antes que el emisor.
        // Sólo un saludo RTMP inicia la publicación que se comprueba aquí.
        let mut c0c1 = [0u8; 1537];
        let mut sock = loop {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            if sock.read_exact(&mut c0c1[..1]).is_ok() && c0c1[0] == 3 {
                break sock;
            }
        };
        sock.read_exact(&mut c0c1[1..]).unwrap();
        let mut s = vec![3u8];
        s.extend_from_slice(&[0u8; 1536]);
        s.extend_from_slice(&c0c1[1..]);
        sock.write_all(&s).unwrap();
        let mut c2 = [0u8; 1536];
        sock.read_exact(&mut c2).unwrap();
        let mut reader = ChunkReader::default();
        let mut buf = [0u8; 64 * 1024];
        let reply = |sock: &mut std::net::TcpStream, values: &[Amf]| {
            let mut body = Vec::new();
            values.iter().for_each(|v| v.encode(&mut body));
            let mut out = Vec::new();
            write_chunks(&mut out, 3, 20, 0, 0, &body, 128);
            sock.write_all(&out).unwrap();
        };
        loop {
            let n = match sock.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            for msg in reader.feed(&buf[..n]).unwrap() {
                if msg.type_id == 20 {
                    let cmd = crate::engine::flv::amf_decode_all(&msg.payload);
                    let name = cmd.first().and_then(Amf::as_str).unwrap_or_default().to_string();
                    let txn = cmd.get(1).and_then(Amf::as_f64).unwrap_or(0.0);
                    match name.as_str() {
                        "connect" => reply(&mut sock, &[Amf::str("_result"), Amf::Number(txn), Amf::Null, Amf::Null]),
                        "createStream" => {
                            reply(&mut sock, &[Amf::str("_result"), Amf::Number(txn), Amf::Null, Amf::Number(1.0)])
                        }
                        "publish" => {
                            let key = cmd.get(3).and_then(Amf::as_str).unwrap_or_default().to_string();
                            tx.send(Message { type_id: 0, stream_id: 0, timestamp: 0, payload: key.into_bytes() })
                                .ok();
                            reply(
                                &mut sock,
                                &[
                                    Amf::str("onStatus"),
                                    Amf::Number(0.0),
                                    Amf::Null,
                                    Amf::Object(vec![
                                        ("level".into(), Amf::str("status")),
                                        ("code".into(), Amf::str("NetStream.Publish.Start")),
                                    ]),
                                ],
                            );
                            if let Some(resume) = resume.take() {
                                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                            }
                        }
                        _ => {}
                    }
                } else if matches!(msg.type_id, 8 | 9 | 18) {
                    if tx.send(msg).is_err() || cut.is_some_and(|c| c.try_recv().is_ok()) { return; }
                }
            }
        }
    }

    /// Pista y tipo de un mensaje de vídeo: (pista, cabecera, keyframe, FourCC).
    fn parse_video(data: &[u8]) -> (u8, bool, bool, [u8; 4]) {
        let keyframe = data[0] >> 4 & 0x7 == 1;
        if data[0] & 0x80 == 0 {
            return (0, data[1] == 0, keyframe, *b"avc1");
        }
        let packet = data[0] & 0x0F;
        if packet == 6 {
            let fourcc = data[2..6].try_into().unwrap();
            (data[6], data[1] & 0x0F == 0, keyframe, fourcc)
        } else {
            (0, packet == 0, keyframe, data[1..5].try_into().unwrap())
        }
    }

    /// De punta a punta: motor real (compositor + VideoToolbox) enviando tres
    /// calidades por una conexión multipista a un servidor RTMP local.
    #[test]
    fn multitrack_end_to_end() {
        let config = stream_config();
        let (engine, _preview) = Engine::new(&config);
        let (port, rx, cut) = fake_publications(None, 1);
        let mut dest = Destination::new(Platform::Twitch);
        dest.key = "live_test".into();
        dest.enhanced = true;
        let track = |width, height, kind, kbps| TrackPlan {
            canvas: Canvas::Main,
            width,
            height,
            kind,
            profile: H264Profile::High,
            kbps,
            keyint_sec: 1,
            divisor: 1,
        };
        let plan = Plan {
            server: format!("rtmp://127.0.0.1:{port}/app"),
            key: "live_test?clientConfigId=abc".into(),
            tracks: vec![
                track(1920, 1080, EncoderKind::H264Hardware, 6000),
                // A la mitad de fps: sus keyframes deben coincidir con los de las demás.
                TrackPlan { divisor: 2, ..track(640, 360, EncoderKind::H264Hardware, 800) },
                track(1080, 1920, EncoderKind::HevcHardware, 3000),
            ],
            warning: None,
        };
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        engine.install_enhanced(&dest, &config, Ok(plan), generation);
        assert!(matches!(engine.stats().enhanced, Some(EnhancedState::Active { .. })));

        // El servidor corta la primera publicación. En las dos se comprueban las
        // cabeceras, el arranque por keyframe y el reloj compartido con AAC.
        for publication in 0..2 {
            let deadline = Instant::now() + Duration::from_secs(10);
            let publish = loop {
                let msg = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("publish");
                if msg.type_id == 0 { break msg; }
            };
            assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_test?clientConfigId=abc");
            let mut seen_header = [false; 3];
            let mut seen_delta = [false; 3];
            let mut last_ts = [None; 3];
            let mut last_frame_ts = 0u32;
            let mut last_audio_ts = None;
            let mut metadata = false;
            let deadline = Instant::now() + Duration::from_secs(15);
            while seen_delta.contains(&false) || last_audio_ts.is_none() {
                let remaining = deadline.checked_duration_since(Instant::now()).expect("tiempo de espera agotado");
                let msg = rx.recv_timeout(remaining).expect("keyframe y vídeo intermedio por pista");
                match msg.type_id {
                    18 => metadata = true,
                    8 if msg.payload.get(1) == Some(&1) => {
                        assert!(last_ts.iter().any(Option::is_some), "AAC empieza con vídeo decodificable");
                        assert!(msg.timestamp >= last_frame_ts, "AAC intercalado con el vídeo");
                        if let Some(previous) = last_audio_ts {
                            assert!(matches!(msg.timestamp - previous, 21 | 22), "1024 muestras a 48 kHz");
                        }
                        last_frame_ts = msg.timestamp;
                        last_audio_ts = Some(msg.timestamp);
                    }
                    9 => {
                        let (track, header, keyframe, fourcc) = parse_video(&msg.payload);
                        let t = track as usize;
                        assert!(t < 3, "pista {t}");
                        assert_eq!(&fourcc, if t == 2 { b"hvc1" } else { b"avc1" }, "códec de la pista {t}");
                        if header {
                            seen_header[t] = true;
                            continue;
                        }
                        assert!(metadata, "onMetaData antes que el vídeo");
                        assert!(seen_header[t], "cabecera de la pista {t} antes que sus frames");
                        if let Some(previous) = last_ts[t] {
                            assert!(msg.timestamp >= previous, "pista {t} en orden");
                        } else {
                            assert!(keyframe, "la pista {t} empieza en keyframe");
                        }
                        if last_ts.iter().all(Option::is_none) {
                            assert_eq!(msg.timestamp, 0, "el primer keyframe fija el origen de la publicación");
                        }
                        seen_delta[t] |= !keyframe;
                        last_ts[t] = Some(msg.timestamp);
                        assert!(msg.timestamp >= last_frame_ts, "pistas intercaladas por tiempo");
                        last_frame_ts = msg.timestamp;
                    }
                    _ => {}
                }
            }
            if publication == 0 {
                cut.send(()).unwrap();
            }
        }

        // Resincroniza en la última conexión y exige un keyframe nuevo en cada
        // calidad (pedido con `keyframe_requester`), seguido de audio en el mismo tramo de tiempo.
        assert!(engine.resync_stream());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut headers = [false; 3];
        let mut keys = [None; 3];
        loop {
            let msg = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            assert_ne!(msg.type_id, 0, "la publicación RTMP sigue abierta");
            if msg.type_id == 9 {
                let (track, header, key, _) = parse_video(&msg.payload);
                let t = track as usize;
                if header {
                    headers[t] = true;
                } else if headers[t] && keys[t].is_none() {
                    assert!(key && msg.timestamp > 0);
                    keys[t] = Some(msg.timestamp);
                }
            }
            if keys.iter().all(Option::is_some) && msg.type_id == 8 && msg.payload.get(1) == Some(&1) {
                assert!(msg.timestamp >= keys.iter().flatten().copied().max().unwrap());
                break;
            }
        }
        assert!(keys.iter().all(|k| *k == keys[0]), "el keyframe pedido cae en el mismo frame en todas: {keys:?}");

        // Los GOP siguientes (1 s) también empiezan en el mismo frame en todas las calidades.
        let mut gops: [Vec<u32>; 3] = Default::default();
        let deadline = Instant::now() + Duration::from_millis(2600);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Ok(msg) = rx.recv_timeout(remaining) else { break };
            if msg.type_id == 9 {
                let (track, header, key, _) = parse_video(&msg.payload);
                if key && !header && Some(msg.timestamp) > keys[0] {
                    gops[track as usize].push(msg.timestamp);
                    if gops.iter().all(|track| track.len() >= 2) {
                        break;
                    }
                }
            }
        }
        let common = gops.iter().map(Vec::len).min().unwrap();
        assert!(common >= 2, "{gops:?}");
        assert!(gops.iter().all(|g| g[..common] == gops[0][..common]), "{gops:?}");

        let stats = engine.stats();
        let twitch: Vec<_> = stats.dests.iter().filter(|d| d.id == dest.id).collect();
        assert_eq!(twitch.len(), 1);
        assert_eq!(twitch[0].state, Some(DestState::Live));
        let details: Vec<_> = stats.encoders.iter().filter_map(|e| e.detail.clone()).collect();
        assert_eq!(details, ["Twitch 1920×1080", "Twitch 640×360", "Twitch 1080×1920"]);
        assert!(stats.encoders.iter().all(|e| e.hardware == Some(true)));

        engine.stop_stream();
        assert!(engine.inner.session.lock().is_none(), "sin emisión no queda sesión");
        assert_eq!(engine.stats().enhanced, None);
        engine.shutdown();
    }

    #[test]
    fn stalled_receiver_recovers_the_affected_track() {
        use crate::engine::output::{Headers, OutputWorkers};
        use crate::engine::video_encoder::KeyframeNeed;

        let (resume, pause) = mpsc::channel();
        let (port, received) = fake_server_with_pause(Some(pause));
        let mut dest = Destination::new(Platform::Twitch);
        dest.server = format!("rtmp://127.0.0.1:{port}/app");
        dest.key = "local".into();
        let (request, requested) = mpsc::channel();
        let workers = OutputWorkers::default();
        let broadcaster = Broadcaster::start(
            workers.clone(), &[dest],
            BroadcastOptions { hevc: false, auto_reconnect: false, max_reconnect_attempts: Some(0), video_tracks: 1 },
            Headers::default(), Arc::new(move |track, need| { let _ = request.send((track, need)); }),
        );
        let timeout = Duration::from_secs(5);
        assert_eq!(requested.recv_timeout(timeout).unwrap(), (None, KeyframeNeed::Now));
        let packet = |keyframe, timestamp| {
            flv::video_frame_track(64 * 1024, keyframe, timestamp, 0, false, 1, |dst| {
                dst.resize(dst.len() + 64 * 1024, 1);
                true
            }).unwrap()
        };
        let delta = packet(false, 100);
        broadcaster.push(&packet(true, 0));
        for _ in 0..8192 { broadcaster.push(&delta); }
        assert!(broadcaster.queue_samples()[0].overflows > 0);
        resume.send(()).unwrap();
        assert_eq!(requested.recv_timeout(timeout).unwrap(), (Some(1), KeyframeNeed::Recovery));
        broadcaster.push(&packet(true, 200));
        broadcaster.push(&packet(false, 201));
        let deadline = Instant::now() + timeout;
        let mut recovered = false;
        loop {
            let msg = received.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            if msg.type_id != 9 { continue; }
            let (track, _, key, _) = parse_video(&msg.payload);
            assert_eq!(track, 1);
            if msg.timestamp == 200 { recovered = key; }
            if msg.timestamp == 201 { break; }
        }
        assert!(recovered, "la pista reanuda con el keyframe solicitado");
        broadcaster.stop();
        workers.wait();
    }

    /// Si Twitch no da configuración, Twitch emite como cualquier otro destino.
    #[test]
    fn fallback_to_regular_stream() {
        let config = stream_config();
        let (engine, _preview) = Engine::new(&config);
        let (port, rx) = fake_server();
        let mut dest = Destination::new(Platform::Twitch);
        dest.server = format!("rtmp://127.0.0.1:{port}/app");
        dest.key = "live_plain".into();
        dest.enhanced = true;
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        engine.install_enhanced(&dest, &config, Err(anyhow::anyhow!("GPU no soportada")), generation);
        assert_eq!(engine.stats().enhanced, Some(EnhancedState::Fallback("GPU no soportada".into())));
        let publish = rx.recv_timeout(Duration::from_secs(10)).expect("publish");
        assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_plain");
        engine.stop_stream();
        engine.shutdown();
    }

    /// Si el lienzo principal supera el máximo de Twitch, el respaldo no le
    /// manda esos 10 Mbps: usa un codificador H.264 propio a su máximo.
    #[test]
    fn fallback_caps_twitch_bitrate_with_its_own_encoder() {
        let mut config = stream_config();
        config.output.video_bitrate_kbps = 10_000;
        let (engine, _preview) = Engine::new(&config);
        let (port, rx) = fake_server();
        let mut dest = Destination::new(Platform::Twitch);
        dest.server = format!("rtmp://127.0.0.1:{port}/app");
        dest.key = "live_plain".into();
        dest.enhanced = true;
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        engine.install_enhanced(&dest, &config, Err(anyhow::anyhow!("no disponible")), generation);
        {
            let guard = engine.inner.session.lock();
            let session = guard.as_ref().unwrap();
            assert!(session.pipelines[0].is_none(), "no debe compartir el codificador de 10 Mbps");
            let tracks = &session.enhanced.as_ref().expect("codificador propio").tracks;
            assert_eq!(tracks.iter().map(|t| (t.kbps, t.kind)).collect::<Vec<_>>(), [(8_500, EncoderKind::H264Hardware)]);
        }
        let publish = rx.recv_timeout(Duration::from_secs(10)).expect("publish");
        assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_plain");
        // Una sola pista: va como RTMP normal (H.264 clásico, sin multipista).
        let video = std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(10)).ok())
            .find(|m| m.type_id == 9 && m.payload.len() > 5).expect("vídeo");
        assert_eq!(video.payload[0] & 0x80, 0);
        engine.stop_stream();
        engine.shutdown();
    }

    /// Con fuentes que sólo salen en Twitch, el respaldo no comparte el
    /// codificador del lienzo aunque quepa: sólo el suyo recibe esas fuentes.
    #[test]
    fn fallback_keeps_its_own_encoder_for_twitch_only_sources() {
        let mut config = stream_config();
        config.output.video_bitrate_kbps = 4_000;
        let canvas = (config.video.width, config.video.height);
        let alerts = crate::config::Source::new("Alertas", crate::config::SourceKind::TwitchAlerts(Default::default()), canvas);
        config.scenes[0].sources.push(alerts);
        let (engine, _preview) = Engine::new(&config);
        let (port, rx) = fake_server();
        let mut dest = Destination::new(Platform::Twitch);
        dest.server = format!("rtmp://127.0.0.1:{port}/app");
        dest.key = "live_plain".into();
        dest.enhanced = true;
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        engine.install_enhanced(&dest, &config, Err(anyhow::anyhow!("no disponible")), generation);
        {
            let guard = engine.inner.session.lock();
            let session = guard.as_ref().unwrap();
            assert!(session.pipelines[0].is_none(), "no comparte el codificador del lienzo");
            let tracks = &session.enhanced.as_ref().expect("codificador propio").tracks;
            assert_eq!(tracks.iter().map(|t| t.kbps).collect::<Vec<_>>(), [4_000]);
            let [main, _] = session.canvas_encoders();
            let (encoders, _) = main.expect("lienzo principal");
            assert!(encoders.iter().all(|(_, _, twitch)| *twitch), "su codificador recibe las capas de Twitch");
        }
        assert_eq!(String::from_utf8(rx.recv_timeout(Duration::from_secs(10)).expect("publish").payload).unwrap(), "live_plain");
        engine.stop_stream();
        engine.shutdown();
    }

    /// Kick no admite los 10 Mbps del lienzo: al sumarlo en pleno directo baja
    /// el bitrate, y el dinámico no lo vuelve a subir.
    #[test]
    fn adding_kick_mid_stream_lowers_the_canvas_bitrate() {
        let mut config = stream_config();
        config.output.video_bitrate_kbps = 10_000;
        config.output.dynamic_bitrate = true;
        config.destinations.clear();
        let (port, _youtube) = fake_server();
        let mut youtube = Destination::new(Platform::YouTube);
        (youtube.server, youtube.key, youtube.enabled) = (format!("rtmp://127.0.0.1:{port}/app"), "a".into(), true);
        config.destinations.push(youtube);
        let (engine, _preview) = Engine::new(&config);
        engine.start_stream(&config).unwrap();
        let bitrates = || {
            let guard = engine.inner.session.lock();
            let p = guard.as_ref().unwrap().pipelines[0].as_ref().unwrap();
            (p.encoder.bitrate_kbps(), p.governor.as_ref().unwrap().lock().target)
        };
        assert_eq!(bitrates(), (10_000, 10_000));
        let (port, _kick) = fake_server();
        let mut kick = Destination::new(Platform::Kick);
        (kick.server, kick.key, kick.enabled) = (format!("rtmp://127.0.0.1:{port}/app"), "b".into(), true);
        engine.add_destination(&kick, &config).unwrap();
        assert_eq!(bitrates(), (8_000, 8_000));
        engine.stop_stream();
        engine.shutdown();
    }

    /// Si la conexión de Enhanced Broadcasting agota sus reintentos, se vuelve a
    /// pedir la configuración y se conecta de nuevo (aquí, a otro servidor).
    #[test]
    fn exhausted_enhanced_connection_is_rebuilt_with_a_new_config() {
        let mut config = stream_config();
        config.output.max_reconnect_attempts = 1;
        let (engine, _preview) = Engine::new(&config);
        let dead = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        let (port, rx) = fake_server();
        let mut dest = Destination::new(Platform::Twitch);
        dest.key = "live_test".into();
        dest.enhanced = true;
        let plan = |port: u16, key: &str| Plan {
            server: format!("rtmp://127.0.0.1:{port}/app"),
            key: key.into(),
            tracks: vec![TrackPlan {
                canvas: Canvas::Main, width: 640, height: 360, kind: EncoderKind::H264Hardware,
                profile: H264Profile::High, kbps: 800, keyint_sec: 1, divisor: 1,
            }],
            warning: None,
        };
        *engine.inner.enhanced.plan_for_tests.lock() = Some(plan(port, "live_test?clientConfigId=nueva"));
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        engine.install_enhanced(&dest, &config, Ok(plan(dead, "live_test?clientConfigId=vieja")), generation);
        let deadline = Instant::now() + Duration::from_secs(15);
        let publish = loop {
            assert!(Instant::now() < deadline, "no se rehízo la conexión");
            engine.revive_enhanced();
            if let Ok(msg) = rx.recv_timeout(Duration::from_millis(100)) && msg.type_id == 0 {
                break msg;
            }
        };
        assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_test?clientConfigId=nueva");
        assert!(matches!(engine.stats().enhanced, Some(EnhancedState::Active { .. })));
        engine.stop_stream();
        engine.shutdown();
    }

    /// Detener la emisión mientras se pide la configuración no deja nada en marcha.
    #[test]
    fn stop_while_preparing() {
        let config = stream_config();
        let (engine, _preview) = Engine::new(&config);
        let mut dest = Destination::new(Platform::Twitch);
        dest.key = "k".into();
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        assert!(engine.stats().dests.iter().any(|d| d.id == dest.id && d.state == Some(DestState::Connecting)));
        engine.stop_stream();
        engine.install_enhanced(&dest, &config, Err(anyhow::anyhow!("tarde")), generation);
        assert!(engine.inner.session.lock().is_none());
        assert!(engine.stats().dests.is_empty());
        engine.shutdown();
    }

    /// En modo prueba, Twitch recibe la clave con `bandwidthtest=true`.
    #[test]
    fn test_mode_key_reaches_server() {
        let mut config = stream_config();
        let (port, rx) = fake_server();
        let twitch = config.destinations.iter_mut().find(|d| d.platform == Platform::Twitch).unwrap();
        twitch.server = format!("rtmp://127.0.0.1:{port}/app");
        twitch.key = "live_test".into();
        twitch.enabled = true;
        twitch.bandwidth_test = true;
        for d in config.destinations.iter_mut().filter(|d| d.platform != Platform::Twitch) {
            d.enabled = false;
        }
        let (engine, _preview) = Engine::new(&config);
        engine.start_stream(&config).unwrap();
        let publish = rx.recv_timeout(Duration::from_secs(10)).expect("publish");
        assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_test?bandwidthtest=true");
        engine.stop_stream();
        engine.shutdown();
    }
}
