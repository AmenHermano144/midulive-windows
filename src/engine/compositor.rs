//! Composición de la escena en la GPU con Direct3D 11.
//!
//! Cada capa es un quad; el mismo shader escribe en cada plano del destino
//! (ver `platform::render`), así que no hay copias por CPU:
//! - salida de programa: NV12 rango vídeo BT.709 a resolución de lienzo → codificador
//! - preview: BGRA a su tamaño en pantalla → se lee a memoria para la interfaz
//!
//! Direct2D y DirectWrite sólo se usan para rasterizar textos e imágenes una
//! vez (al cambiar).

mod chat_feed;
mod twitch_alerts;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

// Sólo para --selftest --measure-gpu. Tiempo de CPU de los envíos del
// compositor (sumado entre lienzos) y previews reescalados en el mismo envío.
pub(crate) static MEASURE_GPU: AtomicBool = AtomicBool::new(false);
pub(crate) static GPU_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static SCALED_PREVIEWS: AtomicU64 = AtomicU64::new(0);

use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use crate::config::{
    ChatHighlight, ChatMessage, ChatOverlayStyle, Countdown, CountdownFont, CountdownStyle, CountdownWeight, Mask, Scene, Source,
    SourceKind, TwitchAlert, contain,
};
use platform::draw::{Canvas, Font, FontDesign, Image, Rect, Text, weight};
use platform::frame::{BGRA, NV12_FULL, NV12_VIDEO};
use platform::render::{DrawLayer, Renderer, ReuseKey, TargetFormat, Uniforms};
use std::collections::HashMap;

/// Componentes 0..1 de un color 0xRRGGBB.
fn rgb_components(rgb: u32) -> [f32; 3] {
    [(rgb >> 16) & 0xFF, (rgb >> 8) & 0xFF, rgb & 0xFF].map(|c| c as f32 / 255.0)
}

#[derive(Clone)]
enum LayerContent {
    Color(u32),
    Frame(LayerFrame),
    /// Un render anterior del mismo fotograma (las escenas de un fundido).
    Rendered(PixelBuffer, Format),
}

#[derive(Clone)]
enum LayerFrame {
    Live(PixelBuffer, Option<u64>),
    Raster(std::rc::Rc<Raster>),
}

impl LayerFrame {
    fn buffer(&self) -> &PixelBuffer {
        match self {
            Self::Live(frame, _) => frame,
            Self::Raster(image) => &image.buffer,
        }
    }
}

/// Una imagen rasterizada, compartida entre los dos lienzos. Su copia en la
/// GPU vive lo que ella (la guarda el propio `PixelBuffer`) y nunca retiene una captura.
struct Raster {
    buffer: PixelBuffer,
}

/// Frame de una fuente y, si se le quita el fondo, la máscara de la persona.
pub struct SourceFrame {
    pub stamp: u64,
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

/// Forma a la que se recorta una capa (px de lienzo).
#[derive(Clone, Copy)]
struct Shape {
    w: f32,
    h: f32,
    radius: f32,
    border: f32,
    border_rgb: u32,
}

#[derive(Clone, Default)]
struct LayerFx {
    /// Máscara de la persona (quitar el fondo).
    person: Option<PixelBuffer>,
    /// Recorta a esta forma (y dibuja su borde).
    shape: Option<Shape>,
    /// Capa de sombra: desenfoque (px de lienzo) y opacidad. Usa `shape` (o la
    /// silueta de `person`) como forma.
    shadow: Option<(f32, f32)>,
    /// Coordenadas verticales locales (0..1) del borde transparente y el opaco.
    fade: Option<(f32, f32)>,
}

/// Una capa ya resuelta: contenido + rectángulo de destino en coordenadas de lienzo.
#[derive(Clone)]
pub struct Layer {
    content: LayerContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    /// Parte del contenido que se dibuja (u0, v0, u1, v1).
    region: [f32; 4],
    fx: LayerFx,
}

const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

impl Layer {
    /// `content` entero en un rectángulo del lienzo, sin efectos.
    fn at(content: LayerContent, x: f32, y: f32, w: f32, h: f32, opacity: f32) -> Self {
        Self { content, x, y, w, h, opacity, region: FULL_REGION, fx: LayerFx::default() }
    }
}

/// Tarjeta (mensaje del chat, alerta) en `rect` con una sombra suave de su
/// forma debajo, para que se lea sobre lo que tape. `size`: tamaño del texto
/// en el lienzo, del que salen el radio de las esquinas y el desenfoque.
fn push_card(
    layers: &mut Vec<Layer>,
    card: std::rc::Rc<Raster>,
    (x, y, w, h): (f32, f32, f32, f32),
    size: f32,
    opacity: f32,
    shadow_opacity: f32,
) {
    let radius = (size as f64 * CHAT_RADIUS) as f32;
    let blur = (size * 0.6).clamp(6.0, 48.0);
    layers.push(Layer {
        fx: LayerFx {
            shape: Some(Shape { w, h, radius, border: 0.0, border_rgb: 0 }),
            shadow: Some((blur, 0.45)),
            ..LayerFx::default()
        },
        ..Layer::at(
            LayerContent::Color(0),
            x - blur * 1.5,
            y - blur * 1.5 + blur * 0.45,
            w + blur * 3.0,
            h + blur * 3.0,
            shadow_opacity,
        )
    });
    layers.push(Layer::at(LayerContent::Frame(LayerFrame::Raster(card)), x, y, w, h, opacity));
}

/// Formato de color del buffer de destino.
#[derive(Clone, Copy)]
struct Format {
    matrix: ColorMatrix,
    video_range: bool,
}

impl Format {
    fn target(self) -> TargetFormat {
        TargetFormat { matrix: self.matrix, video_range: self.video_range }
    }
}

/// Dónde se renderiza: la salida de programa (lienzo completo, para el
/// codificador) o el preview (al tamaño exacto en pantalla).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

impl Target {
    fn format(self) -> Format {
        match self {
            Target::Program => Format { matrix: ColorMatrix::Bt709, video_range: true },
            Target::Preview(..) => Format { matrix: ColorMatrix::Bt601, video_range: false },
        }
    }
}

struct CachedImage {
    kind: SourceKind,
    detail: ImageDetail,
    raster: Option<std::rc::Rc<Raster>>,
    /// Desde cuándo no se ve en ningún lienzo (ver `Compositor::retain_sources`).
    hidden_since: Option<std::time::Instant>,
    /// Imagen de archivo que se está preparando en otro hilo (ver `Compositor::file_image`).
    loading: Option<std::sync::mpsc::Receiver<Option<PixelBuffer>>>,
}

/// Memoria para imágenes y textos que ya no se ven. Volver a su escena no los
/// rasteriza otra vez en el hilo de composición (un archivo grande costaba
/// varios frames al cambiar de escena en directo). Se sueltan los que llevan
/// más tiempo ocultos.
const HIDDEN_IMAGES_BYTES: u64 = 256 * 1024 * 1024;

/// Reserva la caché grande para cambios de escena recientes. En presión
/// crítica sólo se conservan las imágenes visibles.
fn trim_images(cache: &mut SharedImages, now: std::time::Instant, pressure: u64) {
    let (budget, ttl) = match pressure {
        4.. => (0, 0),
        2.. => (32 << 20, 15),
        _ => (HIDDEN_IMAGES_BYTES, 180),
    };
    cache.retain(|_, entries| {
        entries.retain(|e| e.hidden_since.is_none_or(|t| now.saturating_duration_since(t).as_secs() < ttl));
        !entries.is_empty()
    });
    evict_hidden(cache, budget);
}

/// Suelta las imágenes ocultas más antiguas hasta que las ocultas ocupen como
/// mucho `budget` bytes.
fn evict_hidden(cache: &mut HashMap<u64, Vec<CachedImage>>, budget: u64) {
    let mut hidden: Vec<(std::time::Instant, u64, u64)> = cache.iter()
        .flat_map(|(id, entries)| entries.iter().filter_map(move |e| {
            let raster = e.raster.as_ref()?;
            Some((e.hidden_since?, *id, raster.buffer.width() as u64 * raster.buffer.height() as u64 * 4))
        }))
        .collect();
    let mut bytes: u64 = hidden.iter().map(|(.., size)| size).sum();
    hidden.sort_by_key(|(since, ..)| *since);
    for (_, id, size) in hidden {
        if bytes <= budget {
            break;
        }
        if let Some(entries) = cache.get_mut(&id) {
            entries.retain(|e| e.hidden_since.is_none());
            if entries.is_empty() {
                cache.remove(&id);
            }
        }
        bytes = bytes.saturating_sub(size);
    }
}

// Estado visible que no forma parte de la configuración de la fuente.
#[derive(PartialEq)]
enum ImageDetail {
    Static,
    Countdown { seconds: u64, finished: bool },
    Chat(std::sync::Arc<ChatHighlight>, f32),
    TwitchAlert(std::sync::Arc<TwitchAlert>, f32),
}

/// Los shaders de la composición y las copias reducidas de las texturas, que
/// comparten ambos lienzos (componen en el mismo hilo).
#[derive(Clone)]
pub struct GpuResources {
    renderer: std::rc::Rc<std::cell::RefCell<Renderer>>,
}

/// Imágenes ya rasterizadas (archivos, textos, cuentas atrás, chat) por fuente.
/// La comparten los dos lienzos: una imagen no se rasteriza ni se guarda dos
/// veces. `loaded_seq` sube cuando termina una carga en segundo plano para que
/// ambos lienzos se enteren aunque el primero ya consumiera el receptor.
#[derive(Default)]
struct SharedImages {
    entries: HashMap<u64, Vec<CachedImage>>,
    loaded_seq: u64,
    ready: std::sync::Arc<AtomicBool>,
    last_trim: Option<std::time::Instant>,
}

impl std::ops::Deref for SharedImages {
    type Target = HashMap<u64, Vec<CachedImage>>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for SharedImages {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

type ImageCache = std::rc::Rc<std::cell::RefCell<SharedImages>>;

/// Composición ya dibujada y enviada al driver, pendiente de completarse.
pub struct PendingRender {
    buffer: PixelBuffer,
    preview: Option<PixelBuffer>,
    started: std::time::Instant,
}

pub struct Compositor {
    gpu: GpuResources,
    canvas: (u32, u32),
    out_pool: Option<BufferPool>,
    preview_pool: Option<BufferPool>,
    card_pool: Option<BufferPool>,
    cache: ImageCache,
    seen_loaded_seq: u64,
    spare_layers: Vec<Layer>,
    warned_format: bool,
    /// Tamaño nativo de cada fuente (según el último frame o recurso cargado).
    pub native_sizes: HashMap<u64, (f32, f32)>,
    sizes_changed: bool,
    /// Mensaje del chat que pintan las fuentes «Chat individual»; sin él no se ven.
    chat: Option<std::sync::Arc<ChatHighlight>>,
    /// Inicio de la entrada, solapada con el final de la salida anterior.
    chat_since: Option<std::time::Instant>,
    chat_leaving: Vec<DepartingChat>,
    /// Instante del fotograma que se compone: con él avanzan las animaciones del
    /// mensaje, a pasos iguales aunque la composición empiece antes o después.
    clock: std::time::Instant,
    /// Queda por renderizar al menos el fotograma final reposado (ya dentro o ya fuera).
    chat_settling: bool,
    /// Dónde queda la tarjeta de ese mensaje en el lienzo (x, y, ancho, alto), ya reposada.
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    /// Fuentes «Chat» que se ven en este lienzo y los mensajes que muestran.
    feeds: HashMap<u64, chat_feed::Feed>,
    feed_messages: std::sync::Arc<Vec<ChatMessage>>,
    /// En directo no se enseñan los mensajes de ejemplo.
    feed_live: bool,
    /// Alerta que pintan las fuentes «Alertas de Twitch».
    alert: twitch_alerts::Shown,
    /// Capas de esas fuentes del último `compose`: no entran en la salida común
    /// (ver `take_twitch_layers`).
    twitch_layers: Vec<Layer>,
    twitch_preview_only: bool,
}

impl GpuResources {
    pub fn prepare() -> Option<Self> {
        let start = std::time::Instant::now();
        let renderer = Renderer::new()?;
        if super::frame_timings_enabled() {
            log::info!("Preparación de Direct3D: {:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
        }
        Some(Self { renderer: std::rc::Rc::new(std::cell::RefCell::new(renderer)) })
    }
}

impl Compositor {
    pub fn new(gpu: GpuResources) -> Self {
        Self {
            gpu,
            canvas: (0, 0),
            out_pool: None,
            preview_pool: None,
            card_pool: None,
            cache: ImageCache::default(),
            seen_loaded_seq: 0,
            spare_layers: Vec::new(),
            warned_format: false,
            native_sizes: HashMap::new(),
            sizes_changed: false,
            chat: None,
            chat_since: None,
            chat_leaving: Vec::new(),
            clock: std::time::Instant::now(),
            chat_settling: false,
            chat_rect: None,
            feeds: HashMap::new(),
            feed_messages: Default::default(),
            feed_live: false,
            alert: Default::default(),
            twitch_layers: Vec::new(),
            twitch_preview_only: false,
        }
    }

    /// GPU con la que compone.
    pub fn renderer(&self) -> super::gpu::Renderer {
        let renderer = self.gpu.renderer.borrow();
        super::gpu::Renderer::Direct3D { name: renderer.adapter_name().to_string(), luid: renderer.adapter_luid() }
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        if self.canvas != (width, height) {
            self.canvas = (width, height);
            self.out_pool = None;
        }
    }

    pub fn release_unused_pools(&mut self, program: bool, preview: bool) {
        if !program {
            self.out_pool = None;
        }
        if !preview {
            self.preview_pool = None;
        }
        if !program && !preview {
            self.card_pool = None;
            self.feeds.clear();
            self.gpu.renderer.borrow_mut().clear_reductions();
            if let Some(gpu) = platform::d3d::gpu() {
                gpu.trim();
            }
        }
    }

    /// Al acabar el fundido sólo sobran los buffers intermedios. Los que
    /// siguen usando el preview o el codificador vuelven a la reserva al soltarlos.
    pub fn finish_transition(&self) {
        for pool in self.out_pool.iter().chain(&self.preview_pool) {
            pool.release_unused();
        }
    }

    /// Usa la caché de imágenes y las copias reducidas de `other` (deben
    /// componer en el mismo hilo).
    pub fn share_images(&mut self, other: &Compositor) {
        self.cache = other.cache.clone();
        self.gpu = other.gpu.clone();
    }

    /// Una vez por segundo para ambos lienzos, aunque no cambie la escena.
    pub fn trim_hidden(&self, now: std::time::Instant) {
        let mut cache = self.cache.borrow_mut();
        if cache.is_empty() || cache.last_trim.is_some_and(|t| now.saturating_duration_since(t).as_secs() < 1) {
            return;
        }
        cache.last_trim = Some(now);
        // Niveles como los de presión de memoria de la versión de macOS: 1 normal, 2 aviso, 4 crítico.
        let pressure = match platform::process::memory_load() {
            95.. => 4,
            85.. => 2,
            _ => 1,
        };
        trim_images(&mut cache, now, pressure);
    }

    /// Ambos lienzos están inactivos. Al despertar se resolverá la escena actual.
    pub fn clear_images(&self) {
        self.cache.borrow_mut().clear();
    }

    /// Conserva el tamaño de las fuentes de ambas escenas para el editor.
    /// Sólo los ids con valor true siguen mostrando una imagen en algún lienzo.
    pub fn retain_sources(&mut self, keep: &HashMap<u64, bool>, chat: Option<std::sync::Arc<ChatHighlight>>) {
        self.feeds.retain(|id, _| keep.get(id) == Some(&true));
        let chat_changed = self.chat != chat;
        let now = std::time::Instant::now();
        let same_message = matches!((&self.chat, &chat), (Some(old), Some(new)) if old.key == new.key);
        if chat_changed && !same_message {
            let age = self.chat_since.map_or(CHAT_ENTRANCE, |since| self.clock.saturating_duration_since(since));
            if let Some(old) = self.chat.take().filter(|_| age > std::time::Duration::ZERO) {
                self.chat_leaving.push(DepartingChat { chat: old, since: self.clock, age, replaced: chat.is_some() });
            }
            // Si aún no se veía el pendiente, se sustituye sin reiniciar la espera.
            let start = self.chat_leaving.last().map_or(self.clock, |old| self.clock.max(old.since + CHAT_RELAY));
            self.chat_since = chat.is_some().then_some(start);
            self.chat_settling = true;
        }
        self.chat = chat;
        let mut cache = self.cache.borrow_mut();
        cache.retain(|id, entries| {
            if keep.get(id) == Some(&true) {
                entries.iter_mut().for_each(|e| e.hidden_since = None);
                return true;
            }
            // Las cuentas atrás y el chat cambian solos: no merece la pena guardarlos.
            entries.retain(|e| e.detail == ImageDetail::Static && e.raster.is_some());
            entries.iter_mut().for_each(|e| _ = e.hidden_since.get_or_insert(now));
            !entries.is_empty()
        });
        evict_hidden(&mut cache, HIDDEN_IMAGES_BYTES);
        drop(cache);
        let previous = self.native_sizes.len();
        self.native_sizes.retain(|id, _| keep.contains_key(id));
        self.sizes_changed |= self.native_sizes.len() != previous;
    }

    fn note_size(&mut self, id: u64, size: (f32, f32)) {
        self.sizes_changed |= self.native_sizes.insert(id, size) != Some(size);
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        std::mem::take(&mut self.sizes_changed)
    }

    /// Resuelve la escena en una lista de capas (no renderiza aún).
    #[cfg(test)]
    pub fn compose(&mut self, scene: &Scene, frame_for: impl FnMut(usize) -> Option<SourceFrame>) -> Vec<Layer> {
        self.poll_images();
        self.compose_at(scene, crate::config::now_ms(), frame_for)
    }

    pub fn recycle_layers(&mut self, mut layers: Vec<Layer>) {
        layers.clear(); // Nunca retener los frames de captura.
        self.spare_layers = layers;
    }

    pub fn compose_at(
        &mut self,
        scene: &Scene,
        now_ms: u64,
        mut frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        self.seen_loaded_seq = self.cache.borrow().loaded_seq;
        self.chat_rect = None;
        let mut layers = std::mem::take(&mut self.spare_layers);
        layers.reserve(scene.sources.len());
        for (index, source) in scene.sources.iter().enumerate() {
            if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                // Puede seguir viéndose en el otro lienzo: aquí ya no hay que prepararla.
                self.feeds.remove(&source.id);
                continue;
            }
            let frame = match &source.kind {
                SourceKind::TwitchAlerts(style) => {
                    self.compose_twitch_alerts(source, style);
                    continue;
                }
                SourceKind::ChatFeed(style) => {
                    self.note_size(source.id, (source.w, source.h));
                    let feed = self.feeds.entry(source.id).or_insert_with(|| chat_feed::Feed::new(style));
                    feed.draw(source, style, self.feed_live, &mut layers);
                    continue;
                }
                SourceKind::Color { rgb } => {
                    self.note_size(source.id, (source.w, source.h));
                    layers.push(Layer::at(LayerContent::Color(*rgb), source.x, source.y, source.w, source.h, source.opacity));
                    continue;
                }
                SourceKind::Image { path } => {
                    self.file_image(source, path).map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Text { text, size, rgb } => {
                    self.cached(source, ImageDetail::Static, |this| {
                        this.rasterize_card_pooled(&text_card(text, *size, *rgb)?)
                    })
                    .map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Countdown(countdown) => {
                    let detail = ImageDetail::Countdown {
                        seconds: countdown.remaining_secs(now_ms),
                        finished: countdown.is_finished(now_ms),
                    };
                    self.cached(source, detail, |this| {
                        this.rasterize_card_pooled(&countdown_card(&countdown.display_text(now_ms), &countdown.style)?)
                    })
                    .map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Chat(style) => {
                    self.compose_chat(source, style, &mut layers);
                    continue;
                }
                SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_) => frame_for(index).map(|s| (LayerFrame::Live(s.frame, Some(s.stamp)), s.person)),
            };
            let Some((frame, person)) = frame else { continue };
            let (iw, ih) = (frame.buffer().width() as f32, frame.buffer().height() as f32);
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            // Se guarda el tamaño sin recortar: es la referencia del recorte.
            self.note_size(source.id, (iw, ih));
            // "Contain": la parte visible nunca se deforma dentro de su rectángulo.
            let ((x, y, w, h), _) = contain(source.rect(), source.crop.visible((iw, ih)));
            let region = source.crop.uv((iw, ih));
            let effects = &source.effects;
            let person = person.filter(|_| effects.remove_background);
            let radius = match effects.mask {
                Mask::None => 0.0,
                Mask::Rounded => effects.radius.max(0.0),
                Mask::Circle => 1.0e6,
            };
            let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
            // El círculo es de verdad un círculo, centrado en la imagen (no una cápsula).
            let (shape_w, shape_h) = if effects.mask == Mask::Circle { (w.min(h), w.min(h)) } else { (w, h) };
            let shape = Shape { w: shape_w, h: shape_h, radius, border, border_rgb: effects.border_rgb };
            if effects.shadow {
                let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
                let dy = blur * 0.45;
                // La silueta de la persona proyecta su sombra en el mismo rectángulo;
                // la forma, en uno ampliado para que quepa el desenfoque.
                let (sx, sy, sw, sh) = if person.is_some() {
                    (x, y + dy, w, h)
                } else {
                    (x - blur * 1.5, y - blur * 1.5 + dy, w + blur * 3.0, h + blur * 3.0)
                };
                layers.push(Layer {
                    content: LayerContent::Color(0),
                    x: sx,
                    y: sy,
                    w: sw,
                    h: sh,
                    opacity: source.opacity,
                    region,
                    fx: LayerFx { person: person.clone(), shape: Some(shape), shadow: Some((blur, 0.5)), fade: None },
                });
            }
            let shaped = effects.mask != Mask::None || border > 0.0;
            layers.push(Layer {
                content: LayerContent::Frame(frame),
                x,
                y,
                w,
                h,
                opacity: source.opacity,
                region,
                fx: LayerFx { person, shape: shaped.then_some(shape), shadow: None, fade: None },
            });
        }
        // Con la animación acabada, esto ya es su estado final.
        self.chat_settling &= self.chat_animating();
        self.alert.settling &= self.alert.animating(self.clock);
        layers
    }

    fn cached(
        &mut self,
        source: &Source,
        detail: ImageDetail,
        make: impl FnOnce(&mut Self) -> Option<PixelBuffer>,
    ) -> Option<std::rc::Rc<Raster>> {
        if let Some(entries) = self.cache.borrow_mut().get_mut(&source.id) {
            if let Some(hit) = entries.iter().find(|e| e.kind == source.kind && e.detail == detail) {
                return hit.raster.clone();
            }
            // Sólo el chat y las alertas tienen dos variantes simultáneas (ancho por lienzo).
            // Suelta el mensaje o el segundo de la cuenta atrás anterior antes de rasterizar el nuevo.
            entries.retain(|e| match (&e.detail, &detail) {
                (ImageDetail::Chat(old, _), ImageDetail::Chat(_, _)) => e.kind == source.kind
                    && (self.chat.as_ref() == Some(old) || self.chat_leaving.iter().any(|exit| exit.chat == *old)),
                (ImageDetail::TwitchAlert(old, _), ImageDetail::TwitchAlert(new, _)) => {
                    old == new && e.kind == source.kind
                }
                _ => false,
            });
            // Hasta dos anchos por mensaje, también durante el relevo.
            let variant = |e: &CachedImage| match (&e.detail, &detail) {
                (ImageDetail::Chat(old, _), ImageDetail::Chat(new, _)) => old == new,
                _ => true,
            };
            if entries.iter().filter(|e| variant(e)).count() >= 2
                && let Some(i) = entries.iter().position(variant)
            {
                entries.remove(i);
            }
        }
        let raster = make(self).map(|buffer| std::rc::Rc::new(Raster { buffer }));
        self.cache.borrow_mut().entry(source.id).or_default().push(CachedImage {
            kind: source.kind.clone(), detail, raster: raster.clone(), hidden_since: None, loading: None,
        });
        raster
    }

    /// Imagen de archivo. Decodificarla tarda decenas de ms (una 4K, unos 70):
    /// se hace en otro hilo, que también la sube a la GPU, para que su primera
    /// aparición no se coma frames del directo. Mientras tanto no se dibuja
    /// (aparece unos frames después) y se invalida la escena una vez al recibirla.
    fn file_image(&mut self, source: &Source, path: &str) -> Option<std::rc::Rc<Raster>> {
        type Job = Box<dyn FnOnce() + Send>;
        static IMAGE_QUEUE: std::sync::LazyLock<Option<crossbeam_channel::Sender<Job>>> = std::sync::LazyLock::new(|| {
            let (tx, rx) = crossbeam_channel::unbounded::<Job>();
            let spawned = std::thread::Builder::new().name("midulive-images".into()).spawn(move || {
                for job in rx {
                    job();
                }
            });
            match spawned {
                Ok(_) => Some(tx),
                Err(e) => {
                    log::error!("No se pudo crear el hilo de imágenes: {e}");
                    None
                }
            }
        });
        let mut cache = self.cache.borrow_mut();
        if let Some(entry) = cache.get(&source.id).and_then(|entries| {
            entries.iter().find(|e| e.kind == source.kind && e.detail == ImageDetail::Static)
        }) {
            return entry.raster.clone();
        }
        let ready = cache.ready.clone();
        let entries = cache.entry(source.id).or_default();
        // Otra imagen en esta fuente: la anterior ya no sirve.
        entries.clear();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let path = path.to_string();
        let job: Job = Box::new(move || {
            let buffer = load_image(&path).and_then(|image| image.to_pixel_buffer());
            if let Some(buffer) = &buffer {
                buffer.prepare_gpu();
            }
            if tx.send(buffer).is_ok() {
                ready.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        if let Some(queue) = IMAGE_QUEUE.as_ref() {
            let _ = queue.send(job);
        }
        entries.push(CachedImage {
            kind: source.kind.clone(),
            detail: ImageDetail::Static,
            raster: None,
            hidden_since: None,
            loading: Some(rx),
        });
        None
    }

    /// La cola de imágenes sólo despierta la caché. Procesar la respuesta
    /// aquí también resuelve imágenes con opacidad cero o sin rectángulo.
    pub fn poll_images(&self) {
        let mut cache = self.cache.borrow_mut();
        if !cache.ready.swap(false, std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let mut changed = false;
        for entry in cache.values_mut().flatten() {
            let Some(rx) = &entry.loading else { continue };
            let buffer = match rx.try_recv() {
                Ok(buffer) => buffer,
                Err(std::sync::mpsc::TryRecvError::Empty) => continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
            };
            entry.loading = None;
            entry.raster = buffer.map(|buffer| std::rc::Rc::new(Raster { buffer }));
            changed |= entry.raster.is_some();
        }
        if changed {
            cache.loaded_seq = cache.loaded_seq.wrapping_add(1);
        }
    }

    #[cfg(test)]
    pub fn waiting_for_images(&self) -> bool {
        self.cache.borrow().values().flatten().any(|e| e.loading.is_some())
    }

    /// ¿Llegó alguna imagen en segundo plano que este lienzo aún no ha compuesto?
    pub fn has_fresh_images(&self) -> bool {
        self.cache.borrow().loaded_seq != self.seen_loaded_seq
    }

    /// Pone en hora las animaciones del mensaje del chat: `tick` es el instante del fotograma.
    pub fn set_clock(&mut self, tick: std::time::Instant) {
        self.clock = tick;
        // También se llama en el lienzo sin preview ni encoder.
        if self.chat_leaving.first().is_some_and(|old| self.clock >= old.since + CHAT_EXIT) {
            self.chat_leaving.retain(|old| self.clock < old.since + CHAT_EXIT);
            self.cache.borrow_mut().retain(|_, entries| {
                entries.retain(|e| match &e.detail {
                    ImageDetail::Chat(msg, _) => self.chat.as_ref() == Some(msg) || self.chat_leaving.iter().any(|old| old.chat == *msg),
                    _ => true,
                });
                !entries.is_empty()
            });
        }
    }

    fn compose_chat(&mut self, source: &Source, style: &ChatOverlayStyle, layers: &mut Vec<Layer>) {
        if self.chat.is_none() && self.chat_leaving.is_empty() {
            self.cache.borrow_mut().remove(&source.id);
            return;
        }
        // Las salientes quedan detrás. Se prepara la nueva incluso durante
        // la espera, sin descontar tiempo de la animación al llegar el avatar.
        for index in 0..=self.chat_leaving.len() {
            let current = index == self.chat_leaving.len();
            let (chat, pose) = if let Some(old) = self.chat_leaving.get(index) {
                (old.chat.clone(), old.pose(self.clock))
            } else {
                let Some(chat) = &self.chat else { break };
                let age = self.chat_since.map_or(CHAT_ENTRANCE, |since| self.clock.saturating_duration_since(since));
                (chat.clone(), ChatPose::entering(age))
            };
            let wrap = source.w.max(120.0);
            let image = self.cached(source, ImageDetail::Chat(chat.clone(), wrap), |this| {
                this.rasterize_card_pooled(&chat_card(&chat, style, wrap)?)
            });
            let Some(frame) = image else { continue };
            let (iw, ih) = (frame.buffer.width() as f32, frame.buffer.height() as f32);
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            if current {
                self.note_size(source.id, (iw, ih));
            }
            // Si no cabe en su rectángulo, se reduce.
            let fit = (source.w / iw).min(source.h / ih).min(1.0);
            // Sólo se desplaza: cambiar el tamaño del texto en cada fotograma lo hace temblar.
            let opacity = source.opacity * pose.opacity;
            if opacity == 0. && !self.chat_leaving.is_empty() {
                continue;
            }
            // En horizontal va pegado al borde inferior izquierdo del rectángulo (crece
            // hacia arriba); en vertical, centrado en él.
            let vertical = self.canvas.1 > self.canvas.0;
            let place = |w: f32, h: f32| {
                if vertical {
                    (source.x + (source.w - w) / 2.0, source.y + (source.h - h) / 2.0)
                } else {
                    (source.x, source.y + source.h - h)
                }
            };
            let (w, h) = (iw * fit, ih * fit);
            let (x, y) = place(w, h);
            if current {
                self.chat_rect = Some((x, y, w, h));
            }
            let y = y + pose.drop * (h * 0.24).clamp(14.0, 36.0);
            let size = style.size.clamp(8.0, 400.0) * fit;
            push_card(layers, frame, (x, y, w, h), size, opacity, opacity);
        }
    }

    /// El mensaje del chat o la alerta de Twitch siguen entrando o saliendo: hay
    /// que componer cada frame aunque no cambie nada más.
    pub fn animating(&self) -> bool {
        self.chat_animating() || self.alert.animating(self.clock)
    }

    fn chat_animating(&self) -> bool {
        match &self.chat {
            Some(_) => self.chat_since.is_some_and(|since| self.clock < since + CHAT_ENTRANCE),
            None => self.chat_leaving.last().is_some_and(|old| self.clock < old.since + CHAT_EXIT),
        }
    }

    /// Pone al día las fuentes «Chat» con los últimos mensajes. Devuelve si hay
    /// que volver a componer. Se llama en cada tick: sin novedades no hace nada.
    pub fn update_feeds(&mut self, messages: &std::sync::Arc<Vec<ChatMessage>>, live: bool) -> bool {
        let changed = live != self.feed_live || !std::sync::Arc::ptr_eq(messages, &self.feed_messages);
        if changed {
            self.feed_messages = messages.clone();
            self.feed_live = live;
        }
        let mut render = false;
        for feed in self.feeds.values_mut() {
            render |= feed.update(messages, live, changed, self.clock);
        }
        render
    }

    /// Sigue pendiente de componer el estado final reposado (dentro o fuera del todo).
    pub fn needs_chat_settle(&self) -> bool {
        self.chat_settling || self.alert.settling
    }

    fn rasterize_card_pooled(&mut self, card: &Card) -> Option<PixelBuffer> {
        rasterize_card_with_pool(card, &mut self.card_pool)
    }
}

impl Compositor {
    /// Renderiza las capas en `target`: la salida de programa a resolución de
    /// lienzo (NV12 rango vídeo BT.709, para el codificador) o el preview a su
    /// tamaño en pantalla (BGRA).
    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_frame(layers, target, None).map(|(frame, _)| frame)
    }

    /// La previsualización opcional lee los mismos planos que se acaban de
    /// escribir. Ambos trabajos se completan antes de publicar cualquiera de los dos.
    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let frame = self.submit_frame(layers, target, preview_size).and_then(|p| self.complete_render(p));
        // Un fallo en la conversión opcional no debe estropear el fotograma de emisión.
        frame.or_else(|| preview_size.and_then(|_| self.render(layers, target).map(|frame| (frame, None))))
    }

    /// Dibuja la composición de un fotograma en la GPU y la envía al driver sin
    /// esperar: ambos lienzos se encadenan antes de leer nada.
    pub fn submit_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        self.commit_frame(layers, target, preview_size, std::time::Instant::now())
    }

    /// Las escenas intermedias, el fundido y su preview comparten un envío.
    #[cfg(test)]
    pub fn render_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let pending = self.submit_transition(first, second, opacity, target, preview_size)?;
        self.complete_render(pending)
    }

    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let started = std::time::Instant::now();
        let Some(first_frame) = self.encode_layers(first, target) else {
            return self.abort_submit();
        };
        let second_frame = match second {
            Some(layers) => match self.encode_layers(layers, target) {
                Some(frame) => Some(frame),
                None => return self.abort_submit(),
            },
            None => None,
        };
        let mut layers = arrayvec::ArrayVec::<Layer, 2>::new();
        let format = target.format();
        let first_opacity = if second_frame.is_some() { 1.0 } else { opacity };
        layers.push(self.full_canvas_layer(LayerContent::Rendered(first_frame, format), first_opacity));
        if let Some(frame) = second_frame {
            layers.push(self.full_canvas_layer(LayerContent::Rendered(frame, format), opacity));
        }
        self.commit_frame(&layers, target, preview_size, started)
    }

    /// Si un envío falla a medias, las copias reducidas quizá no se pintaron:
    /// se sueltan para no reutilizar una a medio hacer.
    fn abort_submit<T>(&mut self) -> Option<T> {
        self.gpu.renderer.borrow_mut().clear_reductions();
        None
    }

    fn encode_layers(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        let buffer = match target {
            Target::Program => {
                let (w, h) = self.canvas;
                if self.out_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
                    self.out_pool = BufferPool::render_targets(w, h, NV12_VIDEO, ColorMatrix::Bt709);
                }
                self.out_pool.as_ref()?.next()?
            }
            Target::Preview(pw, ph) => self.preview_buffer(pw, ph)?,
        };
        self.draw(layers, &buffer, target.format())?;
        Some(buffer)
    }

    fn commit_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
        started: std::time::Instant,
    ) -> Option<PendingRender> {
        debug_assert!(preview_size.is_none() || target == Target::Program);
        let Some(buffer) = self.encode_layers(layers, target) else {
            return self.abort_submit();
        };
        let preview = preview_size.and_then(|(w, h)| {
            let preview = self.preview_buffer(w, h)?;
            let layer = self.full_canvas_layer(LayerContent::Rendered(buffer.clone(), target.format()), 1.0);
            self.draw(&[layer], &preview, Target::Preview(w, h).format())?;
            Some(preview)
        });
        self.gpu.renderer.borrow().flush();
        Some(PendingRender { buffer, preview, started })
    }

    /// La interfaz pinta el preview desde memoria: se lee aquí, en el hilo de
    /// composición, y no en el de la interfaz (que no debe esperar a la GPU).
    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let shown = (pending.buffer.pixel_format() == BGRA).then_some(&pending.buffer);
        for preview in [shown, pending.preview.as_ref()].into_iter().flatten() {
            if !preview.prefetch_cpu() {
                self.gpu.renderer.borrow_mut().clear_reductions();
                return None;
            }
        }
        if MEASURE_GPU.load(Relaxed) {
            GPU_NS.fetch_add(pending.started.elapsed().as_nanos() as u64, Relaxed);
            if pending.preview.is_some() {
                SCALED_PREVIEWS.fetch_add(1, Relaxed);
            }
        }
        Some((pending.buffer, pending.preview))
    }

    fn preview_buffer(&mut self, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let (pw, ph) = (pw.max(16) & !1, ph.max(16) & !1);
        if self.preview_pool.as_ref().is_none_or(|p| (p.width, p.height) != (pw, ph)) {
            self.preview_pool = BufferPool::render_targets(pw, ph, BGRA, ColorMatrix::Bt601);
        }
        self.preview_pool.as_ref()?.next()
    }

    /// Capa que cubre todo el lienzo con `frame` (un render anterior).
    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        self.full_canvas_layer(LayerContent::Frame(LayerFrame::Live(frame, None)), opacity)
    }

    fn full_canvas_layer(&self, content: LayerContent, opacity: f32) -> Layer {
        Layer::at(content, 0.0, 0.0, self.canvas.0 as f32, self.canvas.1 as f32, opacity)
    }

    /// Preview a partir de la salida de programa ya renderizada (una sola capa).
    pub fn render_preview_from_output(&mut self, output: &PixelBuffer, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }

    fn draw(&mut self, layers: &[Layer], target: &PixelBuffer, format: Format) -> Option<()> {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        // Píxeles de destino por píxel de lienzo (para el antialias de las formas).
        let k = target.width() as f32 / cw.max(1.0);
        // Una capa de color opaco que cubre todo el destino tapa por completo las
        // anteriores. Sus tamaños nativos ya se han resuelto para el editor.
        let background = layers.iter().enumerate().rev().find_map(|(i, layer)| {
            let LayerContent::Color(rgb) = layer.content else { return None };
            (layer.opacity >= 1.0 && layer.fx.shadow.is_none() && layer.fx.shape.is_none() && layer.fx.person.is_none()
                && layer.x <= 0.0 && layer.y <= 0.0 && layer.x + layer.w >= cw && layer.y + layer.h >= ch)
                .then_some((i + 1, rgb))
        });
        let (first, rgb) = background.unwrap_or((0, 0));
        let layers = &layers[first..];
        let mut prepared = Vec::with_capacity(layers.len());
        for layer in layers {
            if layer.x >= cw || layer.y >= ch || layer.x + layer.w <= 0.0 || layer.y + layer.h <= 0.0 {
                continue;
            }
            let mut uniforms = Uniforms {
                rect: [
                    layer.x / cw * 2.0 - 1.0,
                    1.0 - layer.y / ch * 2.0,
                    (layer.x + layer.w) / cw * 2.0 - 1.0,
                    1.0 - (layer.y + layer.h) / ch * 2.0,
                ],
                color: [0.0; 4],
                decode: [0.0, 1.0, 1.0, layer.opacity.clamp(0.0, 1.0)],
                region: layer.region,
                modes: [0, 1, 0, 0],
                shape: [0.0; 4],
                quad: [layer.w * k, layer.h * k, 0.0, 0.0],
                border: [0.0; 4],
                fx: [0, 0, 0, i32::from(layer.region != FULL_REGION)],
                turns: [0; 4],
            };
            if let Some(shape) = layer.fx.shape {
                uniforms.fx[0] = layer.fx.shadow.is_none() as i32;
                uniforms.shape = [shape.w * k, shape.h * k, shape.radius * k, shape.border * k];
                let [r, g, b] = rgb_components(shape.border_rgb);
                uniforms.border = [r, g, b, 1.0];
            }
            if let Some((clear, opaque)) = layer.fx.fade && (opaque - clear).abs() > 0.0001 {
                uniforms.fx[0] = 2;
                uniforms.shape[0] = clear;
                uniforms.shape[1] = (opaque - clear).recip();
            }
            if let Some((blur, alpha)) = layer.fx.shadow {
                uniforms.fx[2] = 1;
                uniforms.quad[2] = blur * k;
                uniforms.quad[3] = alpha;
            }
            let person = layer.fx.person.clone();
            if person.is_some() {
                uniforms.fx[1] = 1;
            }
            let (frame, key) = match &layer.content {
                LayerContent::Color(rgb) => {
                    let [r, g, b] = rgb_components(*rgb);
                    uniforms.color = [r, g, b, 1.0];
                    (None, None)
                }
                LayerContent::Rendered(frame, format) => {
                    if frame.is_planar() {
                        uniforms.set_nv12(format.matrix == ColorMatrix::Bt601, format.video_range);
                    } else {
                        uniforms.modes[0] = 1;
                    }
                    (Some(frame.clone()), None)
                }
                LayerContent::Frame(LayerFrame::Raster(image)) => {
                    uniforms.modes[0] = 1;
                    (Some(image.buffer.clone()), Some(ReuseKey::Image(image.buffer.downgrade())))
                }
                LayerContent::Frame(LayerFrame::Live(frame, stamp)) => {
                    let pixel_format = frame.pixel_format();
                    if pixel_format == BGRA {
                        uniforms.modes[0] = 1;
                    } else if pixel_format == NV12_VIDEO || pixel_format == NV12_FULL {
                        uniforms.set_nv12(frame.is_bt601(), pixel_format == NV12_VIDEO);
                    } else {
                        if !self.warned_format {
                            self.warned_format = true;
                            log::warn!("Formato de píxel no soportado en una fuente: {pixel_format:#x}");
                        }
                        continue;
                    }
                    (Some(frame.clone()), stamp.map(ReuseKey::Frame))
                }
            };
            prepared.push(DrawLayer { uniforms, frame, person, key });
        }
        self.gpu.renderer.borrow_mut().draw(target, format.target(), rgb, &mut prepared).then_some(())
    }
}

fn load_image(path: &str) -> Option<Image> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    Image::open(path)
}

/// Tamaño en píxeles de una imagen en disco.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    Image::size_of_file(path).map(|(w, h)| (w as f32, h as f32))
}

// ---------- Textos con DirectWrite ----------
//
// Textos, cuentas atrás y mensajes del chat cambian a menudo (una cuenta atrás,
// cada segundo): se maquetan con DirectWrite y se pintan con Direct2D en
// memoria en ~1 ms, una vez por cambio. El lienzo de las tarjetas tiene el
// origen abajo a la izquierda, como en la versión de macOS.

/// Texto listo para dibujar con su caja (ancho, alto).
struct TextBlock {
    text: Text,
    size: (f64, f64),
}

/// Rectángulo redondeado relleno de un color.
struct Fill {
    rect: Rect,
    rgb: u32,
    alpha: f64,
    radius: f64,
}

impl Fill {
    /// Ocupa toda la tarjeta (el fondo).
    fn whole(size: (f64, f64), rgb: u32, alpha: f64, radius: f64) -> Self {
        Self { rect: Rect::new(0.0, 0.0, size.0, size.1), rgb, alpha, radius }
    }
}

/// Imagen hecha de rectángulos redondeados (el primero, el fondo) y textos
/// encima, en coordenadas con el origen abajo a la izquierda.
struct Card {
    size: (f64, f64),
    /// Se pintan en orden, antes que las imágenes y los textos.
    fills: Vec<Fill>,
    images: Vec<CardImage>,
    /// Cada texto con la esquina inferior izquierda de su caja.
    texts: Vec<(TextBlock, (f64, f64))>,
    /// Desenfoque de la sombra de imágenes y textos (0 = sin sombra).
    shadow: f64,
}

struct CardImage {
    image: Image,
    rect: Rect,
    radius: f64,
}

impl CardImage {
    /// `image` entera y centrada en `area`, sin deformarla.
    fn contained(image: Image, area: Rect) -> Self {
        let (iw, ih) = (image.width().max(1) as f64, image.height().max(1) as f64);
        let scale = (area.w / iw).min(area.h / ih);
        let (w, h) = (iw * scale, ih * scale);
        let rect = Rect::new(area.x + (area.w - w) / 2.0, area.y + (area.h - h) / 2.0, w, h);
        Self { image, rect, radius: 0.0 }
    }
}

impl Card {
    /// Un texto suelto, del tamaño de su caja.
    fn text(block: TextBlock) -> Self {
        let size = (block.size.0.ceil(), block.size.1.ceil());
        Self { size, fills: Vec::new(), images: Vec::new(), texts: vec![(block, (0.0, 0.0))], shadow: 0.0 }
    }

    fn pixel_size(&self) -> (f32, f32) {
        (self.size.0.ceil() as f32, self.size.1.ceil() as f32)
    }
}

/// Fuente del sistema de `size` px.
fn system_font(size: f64, weight: u16) -> Option<Font> {
    Font::new(FontDesign::System, size, weight, false)
}

fn text_block(text: &str, font: &Font, rgb: u32) -> Option<TextBlock> {
    if text.is_empty() {
        return None;
    }
    let text = Text::new(text, font, rgb)?;
    let size = (text.width(), text.height());
    Some(TextBlock { text, size })
}

fn text_card(text: &str, size: f32, rgb: u32) -> Option<Card> {
    let font = system_font(size.clamp(4.0, 2000.0) as f64, weight::BOLD)?;
    text_block(text, &font, rgb).map(Card::text)
}

/// Rasteriza `card` en un buffer BGRA premultiplicado.
#[cfg(test)]
fn rasterize_card(card: &Card) -> Option<PixelBuffer> {
    let mut pool = None;
    rasterize_card_with_pool(card, &mut pool)
}

/// Pinta los fondos, las imágenes y los textos de `card`.
fn paint_card(canvas: &mut Canvas, card: &Card) {
    for &Fill { rect, rgb, alpha, radius } in &card.fills {
        canvas.fill_rounded_rect(rect, radius.clamp(0.0, rect.w.min(rect.h) / 2.0), rgb, alpha);
    }
    canvas.set_shadow(card.shadow.max(0.0));
    for CardImage { image, rect, radius } in &card.images {
        canvas.draw_image(image, *rect, *radius);
    }
    for (block, (x, y)) in &card.texts {
        canvas.draw_text(&block.text, *x, *y);
    }
    canvas.set_shadow(0.0);
}

/// `card` dibujada en una imagen de su tamaño.
fn card_image(card: &Card) -> Option<Image> {
    let (w, h) = (card.size.0.ceil(), card.size.1.ceil());
    if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 || w > 16384.0 || h > 16384.0 {
        return None;
    }
    let mut canvas = Canvas::new(w as usize, h as usize)?;
    paint_card(&mut canvas, card);
    canvas.finish()
}

fn rasterize_card_with_pool(card: &Card, cached_pool: &mut Option<BufferPool>) -> Option<PixelBuffer> {
    let image = card_image(card)?;
    let (w, h) = (image.width() as u32, image.height() as u32);
    if !cached_pool.as_ref().is_some_and(|p| (p.width, p.height) == (w, h)) {
        *cached_pool = Some(BufferPool::new(w, h, BGRA, ColorMatrix::Bt709)?);
    }
    let mut buffer = cached_pool.as_ref()?.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        let plane = lock.plane_mut(0)?;
        let len = w as usize * 4;
        for y in 0..h as usize {
            let start = y * plane.stride;
            plane.data.get_mut(start..start + len)?.copy_from_slice(image.row(y)?.get(..len)?);
        }
    }
    Some(buffer.into_shared())
}

// ---------- Mensaje del chat ----------

/// Reparte `text` en líneas que no superan `max` según `measure`. Las palabras
/// más largas que una línea se parten por caracteres. Busca cada corte por
/// bisección: medir texto es lo que más cuesta, y un enlace o un mensaje de spam
/// de cientos de caracteres no puede costar una medida por carácter.
fn wrap_lines(text: &str, max: f64, mut measure: impl FnMut(&str) -> f64) -> Vec<String> {
    // El mayor `n` de `1..=len` con el que cabe `text(n)`; 0 si no cabe ninguno.
    let mut longest = |len: usize, text: &dyn Fn(usize) -> String| {
        let (mut lo, mut hi, mut mid) = (0, len, len);
        while lo < hi {
            if measure(&text(mid)) <= max { lo = mid } else { hi = mid - 1 }
            mid = (lo + hi).div_ceil(2);
        }
        lo
    };
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut words: std::collections::VecDeque<String> = paragraph.split_whitespace().map(String::from).collect();
        while !words.is_empty() {
            let line = |n: usize| words.range(..n).map(String::as_str).collect::<Vec<_>>().join(" ");
            let fit = longest(words.len(), &line);
            if fit > 0 {
                lines.push(line(fit));
                words.drain(..fit);
                continue;
            }
            // No cabe ni una palabra: lo que quepa de ella, y el resto sigue en la siguiente línea.
            let chars: Vec<char> = words.pop_front().unwrap_or_default().chars().collect();
            let fit = longest(chars.len(), &|n| chars[..n].iter().collect()).max(1);
            lines.push(chars.iter().take(fit).collect());
            if fit < chars.len() {
                words.push_front(chars[fit..].iter().collect());
            }
        }
    }
    lines
}

/// Interpolación de quinto grado con velocidad y aceleración nulas en
/// ambos extremos. La simetría evita sobrepasar el destino por redondeo.
fn glide(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    let x = t.min(1. - t);
    let value = x * x * x * (10. + x * (6. * x - 15.));
    if t < 0.5 { value } else { 1. - value }
}

/// Lo que tarda en entrar el mensaje del chat.
const CHAT_ENTRANCE: std::time::Duration = std::time::Duration::from_millis(520);
/// Lo que tarda en irse.
const CHAT_EXIT: std::time::Duration = std::time::Duration::from_millis(280);
const CHAT_RELAY: std::time::Duration = std::time::Duration::from_millis(140);

struct DepartingChat {
    chat: std::sync::Arc<ChatHighlight>,
    since: std::time::Instant,
    age: std::time::Duration,
    replaced: bool,
}

impl DepartingChat {
    fn pose(&self, clock: std::time::Instant) -> ChatPose {
        let elapsed = clock.saturating_duration_since(self.since);
        let t = elapsed.as_secs_f32() / CHAT_EXIT.as_secs_f32();
        // Si se interrumpe la subida, conserva su velocidad y cambia de
        // dirección gradualmente. No recupera opacidad al empezar a salir.
        let rising = ChatPose::entering(self.age + elapsed);
        let from = ChatPose::entering(self.age);
        // En el relevo ambas tarjetas avanzan hacia arriba, sin cruzarse.
        let target = if self.replaced { -0.62 } else { 0.72 };
        let fade = if self.replaced { t * 1.18 } else { t };
        ChatPose {
            drop: rising.drop + (target - rising.drop) * glide(t),
            opacity: from.opacity * (1. - glide(fade)),
        }
    }
}

/// Dónde está el mensaje del chat mientras entra o sale.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ChatPose {
    /// Desplazamiento vertical relativo. Cero es reposo, negativo sube al dar paso al siguiente.
    drop: f32,
    opacity: f32,
}

impl ChatPose {
    const RESTED: Self = Self { drop: 0.0, opacity: 1.0 };

    /// La tarjeta se vuelve legible antes de asentarse. La trayectoria
    /// tiene un frenado largo, sin rebote ni cambios de escala del texto.
    fn entering(elapsed: std::time::Duration) -> Self {
        let t = elapsed.as_secs_f32() / CHAT_ENTRANCE.as_secs_f32();
        if t >= 1. {
            return Self::RESTED;
        }
        Self {
            drop: (1. - t).powi(4) * (1. + 4. * t + 10. * t * t),
            opacity: glide(t * 2.6),
        }
    }
}

/// Fondo de la tarjeta del chat (y color de la inicial del autor).
const CHAT_BACKGROUND: u32 = 0x101116;
/// Radio de la tarjeta del chat, en proporción al tamaño de letra.
const CHAT_RADIUS: f64 = 0.55;

/// Inicial del autor para su círculo: la primera letra o cifra del nombre (sin
/// la @ de YouTube), en mayúscula.
fn chat_initial(name: &str) -> Option<String> {
    let name = name.trim();
    let first = name.chars().find(|c| c.is_alphanumeric()).or_else(|| name.chars().next())?;
    Some(first.to_uppercase().collect())
}

/// Ocupa en el texto el sitio de un emoji con imagen.
const EMOTE: char = '\u{FFFC}';
/// Al principio del texto, deja un hueco para lo que vaya delante.
const LEAD: char = '\u{FFFB}';

/// El texto del mensaje con `EMOTE` en lugar de cada emoji con imagen, y esas
/// imágenes en orden. Las que no se pueden leer se quedan como texto; las que aún
/// no han llegado (sin bytes), como un hueco.
fn chat_text(chat: &ChatHighlight) -> (String, Vec<Option<Image>>) {
    rich_text(&chat.text, &chat.emotes)
}

/// Ver `chat_text`.
fn rich_text(message: &str, emotes: &[(std::ops::Range<usize>, std::sync::Arc<Vec<u8>>)]) -> (String, Vec<Option<Image>>) {
    let (mut text, mut images, mut at) = (String::new(), Vec::new(), 0);
    let plain = |part: &str| part.replace([EMOTE, LEAD], "");
    for (range, bytes) in emotes {
        let (Some(before), true) = (message.get(at..range.start), message.is_char_boundary(range.end)) else { continue };
        let image = Image::decode(bytes);
        if image.is_none() && !bytes.is_empty() {
            continue;
        }
        text.push_str(&plain(before));
        text.push(EMOTE);
        images.push(image);
        at = range.end;
    }
    text.push_str(&plain(message.get(at..).unwrap_or_default()));
    (text, images)
}

/// Tarjeta del mensaje destacado: cabecera con la foto del autor (o un círculo
/// de su color con su inicial) y su nombre (en ese color, que la interfaz ya aclara), y
/// debajo el texto partido en líneas de como mucho `max_width` píxeles, todo
/// sobre una caja redondeada oscura.
fn chat_card(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0) as f64;
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.2).round();
    // Entre el círculo y el nombre, y entre la cabecera y el mensaje.
    let (beside, below) = ((size * 0.35).round(), (size * 0.35).round());
    let name_font = system_font(size * 0.8, weight::BOLD)?;
    let initial_font = system_font(size * 0.62, weight::BOLD)?;
    let text_font = system_font(size, weight::MEDIUM)?;
    let inner = (max_width as f64 - pad_x * 2.0).max(size * 4.0);
    let (background, text_color) = chat.background.map_or((CHAT_BACKGROUND, 0xFFFFFF), |rgb| (rgb, chat.color));
    let name = text_block(chat.name.trim(), &name_font, chat.color);
    let (text, emotes) = chat_text(chat);
    let lines = chat_lines(&text, size, inner, 0.0, |text| text_block(text, &text_font, text_color));
    if name.is_none() && lines.is_empty() {
        return None;
    }
    let dims = |block: &TextBlock| (block.size.0.ceil(), block.size.1.ceil());
    let (header_w, header_h) = name.as_ref().map_or((0.0, 0.0), |name| {
        let (w, h) = dims(name);
        (avatar + beside + w, avatar.max(h))
    });
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f64::max);
    let lines_h: f64 = lines.iter().map(|line| line.height).sum();
    let spacing = if name.is_some() && !lines.is_empty() { below } else { 0.0 };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    // Se coloca de arriba abajo; el origen de la tarjeta está abajo.
    let at = |x: f64, top: f64, height: f64| (x, h - top - height);
    // El color de un Super Chat, sin transparencia para que sea el suyo.
    let mut fills = vec![Fill::whole((w, h), background, if chat.background.is_some() { 1.0 } else { 0.92 }, size * CHAT_RADIUS)];
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    if let Some(name) = name {
        let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
        let (cx, cy) = at(pad_x, circle_top, avatar);
        let circle = Rect::new(cx, cy, avatar, avatar);
        fills.push(Fill { rect: circle, rgb: chat.color, alpha: 1.0, radius: avatar / 2.0 });
        if let Some(image) = chat.avatar.as_deref().and_then(|bytes| Image::decode(bytes)) {
            images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
        } else if let Some(letter) = chat_initial(&chat.name).and_then(|c| text_block(&c, &initial_font, background)) {
            let (lw, lh) = dims(&letter);
            let origin = at(pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round(), lh);
            texts.push((letter, origin));
        }
        let nh = dims(&name).1;
        texts.push((name, at(pad_x + avatar + beside, pad_y + ((header_h - nh) / 2.0).round(), nh)));
    }
    let mut card = Card { size: (w, h), fills, images, texts, shadow: 0.0 };
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}

fn emote_size(size: f64) -> f64 {
    (size * 1.35).round()
}

/// Reparte el texto de un mensaje (ver `chat_text`) en líneas de como mucho
/// `max` píxeles, con sus textos (los crea `block`, a tamaño `size`) y emojis
/// colocados. Si empieza por `LEAD`, deja ahí un hueco de ancho `lead`.
fn chat_lines(text: &str, size: f64, max: f64, lead: f64, block: impl Fn(&str) -> Option<TextBlock>) -> Vec<ChatCardLine> {
    let (emote, space) = (emote_size(size), (size * 0.28).round());
    // Reparte una línea en textos y emojis (`None`), cada uno con su x; y su ancho.
    let place = |line: &str| {
        let (line, mut x) = line.strip_prefix(LEAD).map_or((line, 0.0), |rest| (rest, lead));
        let mut parts = Vec::new();
        for (i, part) in line.split(EMOTE).enumerate() {
            if i > 0 {
                parts.push((x, None));
                x += emote;
            }
            let word = part.trim();
            if part.starts_with(' ') {
                x += space;
            }
            if let Some(block) = block(word) {
                let width = block.size.0;
                parts.push((x, Some(block)));
                x += width;
                if part.ends_with(' ') {
                    x += space;
                }
            }
        }
        (parts, x)
    };
    wrap_lines(text, max, |line| place(line).1)
        .iter()
        .map(|line| {
            let (parts, width) = place(line);
            let height = parts.iter().map(|(_, part): &(f64, Option<TextBlock>)| part.as_ref().map_or(emote, |b| b.size.1.ceil()));
            ChatCardLine { width: width.ceil(), height: height.fold(0.0, f64::max), parts, emote }
        })
        .filter(|line| line.width > 0.0)
        .collect()
}

impl Card {
    /// Pone las líneas de un mensaje, con sus emojis en orden, desde `top` hacia abajo.
    fn add_lines(&mut self, lines: Vec<ChatCardLine>, emotes: Vec<Option<Image>>, left: f64, mut top: f64) {
        let mut emotes = emotes.into_iter();
        for line in lines {
            for (x, part) in line.parts {
                let height = part.as_ref().map_or(line.emote, |block| block.size.1.ceil());
                let top = top + ((line.height - height) / 2.0).round();
                let origin = (left + x, self.size.1 - top - height);
                match part {
                    Some(block) => self.texts.push((block, origin)),
                    None => self.images.extend(emotes.next().flatten().map(|image| {
                        CardImage::contained(image, Rect::new(origin.0, origin.1, line.emote, line.emote))
                    })),
                }
            }
            top += line.height;
        }
    }
}

/// Línea del mensaje: textos y emojis (`None`), cada uno con su x.
struct ChatCardLine {
    parts: Vec<(f64, Option<TextBlock>)>,
    width: f64,
    height: f64,
    /// Lado de sus emojis.
    emote: f64,
}

/// Tamaño de la tarjeta de un mensaje (para pruebas).
#[cfg(test)]
pub fn chat_size(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<(f32, f32)> {
    chat_card(chat, style, max_width).map(|card| card.pixel_size())
}

// ---------- Cuenta atrás ----------

/// Familia tipográfica de los estilos de texto.
fn font_design(font: CountdownFont) -> FontDesign {
    match font {
        CountdownFont::System => FontDesign::System,
        CountdownFont::Mono => FontDesign::Mono,
        CountdownFont::Rounded => FontDesign::Rounded,
        CountdownFont::Serif => FontDesign::Serif,
    }
}

/// Fuente de la cuenta atrás, siempre con cifras de ancho fijo.
fn countdown_font(style: &CountdownStyle) -> Option<Font> {
    let size = style.size.clamp(4.0, 2000.0) as f64;
    let weight = match style.weight {
        CountdownWeight::Regular => weight::REGULAR,
        CountdownWeight::Semibold => weight::SEMIBOLD,
        CountdownWeight::Bold => weight::BOLD,
        CountdownWeight::Black => weight::BLACK,
    };
    Font::new(font_design(style.font), size, weight, true)
}

/// Texto de la cuenta atrás con su caja de fondo opcional (esquinas redondeadas).
fn countdown_card(text: &str, style: &CountdownStyle) -> Option<Card> {
    let block = text_block(text, &countdown_font(style)?, style.rgb)?;
    if !style.background {
        return Some(Card::text(block));
    }
    let pad = style.bg_padding.clamp(0.0, 1000.0).round() as f64;
    let (w, h) = (block.size.0.ceil() + pad * 2.0, block.size.1.ceil() + pad * 2.0);
    let radius = (style.bg_radius.max(0.0) as f64).min(w.min(h) / 2.0);
    let background = Fill::whole((w, h), style.bg_rgb, style.bg_opacity.clamp(0.0, 1.0) as f64, radius);
    Some(Card { size: (w, h), fills: vec![background], images: Vec::new(), texts: vec![(block, (pad, pad))], shadow: 0.0 })
}

/// Tamaño de la caja de una cuenta atrás: el de su texto más ancho (duración
/// completa o texto final), en píxeles de lienzo.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    countdown
        .layout_texts()
        .iter()
        .filter_map(|text| countdown_card(text, &countdown.style))
        .map(|card| card.pixel_size())
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
}

#[cfg(test)]
fn test_gpu() -> GpuResources {
    platform::process::on_crash(|report| eprintln!("[ERROR] {report}"));
    GpuResources::prepare().expect("Direct3D 11")
}

#[cfg(test)]
mod chat_tests {
    use super::*;

    /// Capas de la tarjeta del chat: (sombra, tarjeta).
    fn chat_layers(comp: &mut Compositor, scene: &Scene) -> (Layer, Layer) {
        let mut layers = comp.compose(scene, |_| None).into_iter();
        (layers.next().expect("sombra"), layers.next().expect("tarjeta"))
    }

    #[test]
    fn chat_enters_animated_and_centers_on_vertical() {
        let mut comp = Compositor::new(test_gpu());
        comp.set_canvas(1920, 1080);
        let mut scene = Scene::new("Chat");
        scene.sources.push(Source::new("Chat", SourceKind::Chat(Default::default()), (1920, 1080)));
        let keep = HashMap::from([(scene.sources[0].id, true)]);
        let chat = ChatHighlight { name: "midu".into(), color: 0xFFD600, text: "Hola".into(), ..Default::default() };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(chat.clone())));
        assert!(comp.animating());
        let (_, entering) = chat_layers(&mut comp, &scene);
        assert!(entering.opacity < 0.5, "empieza casi transparente: {}", entering.opacity);
        // Ya ha entrado: en su sitio, pegada abajo a la izquierda.
        comp.clock = comp.chat_since.unwrap() + CHAT_ENTRANCE;
        assert!(!comp.animating());
        let (shadow, card) = chat_layers(&mut comp, &scene);
        let source = &scene.sources[0];
        assert_eq!((card.opacity, shadow.opacity), (1.0, 1.0));
        assert_eq!((card.x, card.y + card.h), (source.x, source.y + source.h));
        assert!(entering.y > card.y && entering.w == card.w, "sólo sube al entrar");
        // El mismo mensaje no vuelve a animarse; otro sí.
        comp.retain_sources(&keep, Some(std::sync::Arc::new(chat.clone())));
        assert!(!comp.animating());
        // Ni cuando llega su avatar.
        let with_avatar = ChatHighlight { avatar: Some([0u8; 4].into()), ..chat.clone() };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(with_avatar)));
        assert!(!comp.animating());
        let other = ChatHighlight { key: 1, text: "Otro".into(), ..chat };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(other)));
        assert!(comp.animating());
        // Antes de que entre, el anterior se va desde donde estaba.
        let (_, replaced) = chat_layers(&mut comp, &scene);
        assert_eq!((replaced.y, replaced.opacity), (card.y, 1.0));
        comp.set_clock(comp.clock + CHAT_EXIT);
        let incoming = chat_layers(&mut comp, &scene).1;
        assert!(incoming.opacity > 0.5 && incoming.opacity < 1.);
        comp.clock = comp.chat_since.unwrap() + CHAT_ENTRANCE;
        let (_, card) = chat_layers(&mut comp, &scene);
        assert!(card.opacity == 1.0 && !comp.animating() && !comp.needs_chat_settle());
        // Al quitarlo, se va con la animación al revés y deja de pintarse.
        comp.retain_sources(&keep, None);
        chat_layers(&mut comp, &scene);
        assert!(comp.animating() && comp.needs_chat_settle());
        comp.clock += CHAT_EXIT / 2;
        let (_, leaving) = chat_layers(&mut comp, &scene);
        assert!(leaving.opacity > 0.3 && leaving.opacity < 0.8 && leaving.y > card.y, "a medio salir: {}", leaving.opacity);
        comp.set_clock(comp.clock + CHAT_EXIT);
        assert!(!comp.animating() && comp.needs_chat_settle(), "falta componer el fotograma sin él");
        assert!(comp.compose(&scene, |_| None).is_empty() && !comp.needs_chat_settle());
        comp.retain_sources(&keep, Some(std::sync::Arc::new(ChatHighlight { text: "Otro".into(), ..Default::default() })));
        // En vertical va centrada en su caja.
        comp.set_canvas(1080, 1920);
        comp.chat_since = None;
        scene.sources[0] = Source { id: scene.sources[0].id, ..Source::new("Chat", SourceKind::Chat(Default::default()), (1080, 1920)) };
        let (_, card) = chat_layers(&mut comp, &scene);
        let source = &scene.sources[0];
        assert!(((card.x + card.w / 2.0) - (source.x + source.w / 2.0)).abs() < 0.5);
        assert!(((card.y + card.h / 2.0) - (source.y + source.h / 2.0)).abs() < 0.5);
    }

    /// A 30 fps ningún fotograma da un salto, ni al arrancar ni al frenar.
    #[test]
    fn chat_moves_in_small_steps() {
        let frame = std::time::Duration::from_secs(1) / 30;
        let poses: Vec<_> = (0..=22).map(|i| ChatPose::entering(frame * i)).collect();
        assert_eq!((poses[0], poses[22]), (ChatPose { drop: 1.0, opacity: 0.0 }, ChatPose::RESTED));
        let steps: Vec<_> = poses.windows(2).map(|p| p[0].drop - p[1].drop).collect();
        assert!(steps.iter().all(|step| (0.0..0.15).contains(step)), "{steps:?}");
        assert!(steps.windows(2).all(|s| (s[0] - s[1]).abs() < 0.07), "{steps:?}");
    }

    #[test]
    fn interrupted_highlight_preserves_position_and_velocity() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let delta = Duration::from_millis(1);
        for age in [40, 100, 160, 280, 520] {
            let age = Duration::from_millis(age);
            let before = ChatPose::entering(age - delta);
            let start = ChatPose::entering(age);
            for replaced in [true, false] {
                let old = DepartingChat { chat: Default::default(), since: now, age, replaced };
                assert_eq!(old.pose(now), start);
                let next = old.pose(now + delta);
                assert!(((start.drop - before.drop) - (next.drop - start.drop)).abs() < 0.0001);
                let mut opacity = start.opacity;
                for ms in 1..=280 {
                    let pose = old.pose(now + Duration::from_millis(ms));
                    assert!(pose.opacity <= opacity);
                    opacity = pose.opacity;
                }
                assert_eq!(opacity, 0.);
            }
        }
    }

    #[test]
    fn rapid_highlights_settle_without_a_blank_frame_or_stale_images() {
        use std::time::Duration;
        let mut comp = Compositor::new(test_gpu());
        let mut scene = Scene::new("Chat");
        let source = Source::new("Chat", SourceKind::Chat(Default::default()), (1920, 1080));
        let id = source.id;
        let keep = HashMap::from([(id, true)]);
        scene.sources.push(source);
        let start = comp.clock;
        for i in 0..120 {
            comp.set_clock(start + Duration::from_secs_f64(i as f64 / 60.));
            if matches!(i, 0 | 40 | 45 | 53 | 57) {
                let chat = ChatHighlight { key: i, text: format!("Prueba {i}"), ..Default::default() };
                comp.retain_sources(&keep, Some(chat.into()));
            }
            let layers = comp.compose(&scene, |_| None);
            if i > 0 {
                assert!(layers.iter().any(|l| l.opacity > 0.), "fotograma {i}");
            }
            assert!(comp.chat_leaving.len() <= 2);
        }
        assert_eq!(comp.chat.as_ref().unwrap().key, 57);
        assert_eq!(comp.cache.borrow()[&id].len(), 1);
        assert!(comp.chat_leaving.is_empty() && !comp.animating() && !comp.needs_chat_settle());
    }

    #[test]
    fn wraps_words_and_long_words() {
        let measure = |t: &str| t.chars().count() as f64 * 10.0;
        assert_eq!(wrap_lines("hola que tal estas", 90.0, measure), ["hola que", "tal estas"]);
        assert_eq!(wrap_lines("abcdefghijkl", 50.0, measure), ["abcde", "fghij", "kl"]);
        assert_eq!(wrap_lines("uno\ndos", 500.0, measure), ["uno", "dos"]);
        assert!(wrap_lines("   ", 50.0, measure).is_empty());
    }

    #[test]
    fn chat_card_wraps_to_width() {
        let style = ChatOverlayStyle::default();
        let short = ChatHighlight { name: "midudev".into(), color: 0xFF4500, text: "Hola".into(), ..Default::default() };
        let long = ChatHighlight { text: "Este es un mensaje bastante largo que tiene que ocupar varias líneas en la tarjeta".into(), ..short.clone() };
        let (sw, sh) = chat_size(&short, &style, 600.0).unwrap();
        let (lw, lh) = chat_size(&long, &style, 600.0).unwrap();
        assert!(sw < 600.0 && lw <= 600.0, "{sw} {lw}");
        assert!(lh > sh * 1.5, "el mensaje largo ocupa varias líneas: {sh} → {lh}");
    }

    #[test]
    fn chat_card_paints_its_background_and_text() {
        let chat = ChatHighlight { name: "midudev".into(), color: 0x9146FF, text: "Hola chat 🚀".into(), ..Default::default() };
        let card = chat_card(&chat, &ChatOverlayStyle::default(), 640.0).unwrap();
        let buffer = rasterize_card(&card).unwrap();
        assert_eq!((buffer.width() as f32, buffer.height() as f32), card.pixel_size());
        let lock = buffer.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        let (w, h) = (buffer.width(), buffer.height());
        assert_eq!(plane.row(0, 4)[3], 0, "esquina redondeada transparente");
        assert!(plane.row(h / 2, w * 4).chunks_exact(4).any(|px| px[3] > 200), "fondo opaco");
        let white = (0..h).any(|y| plane.row(y, w * 4).chunks_exact(4).any(|px| px[0] > 200 && px[1] > 200 && px[2] > 200));
        assert!(white, "texto blanco");
    }

    /// `MIDULIVE_CHAT_PNG=C:\ruta.png cargo test -- --ignored chat_card_png`: guarda la tarjeta para verla.
    #[test]
    #[ignore]
    fn chat_card_png() {
        let path = std::env::var("MIDULIVE_CHAT_PNG").expect("MIDULIVE_CHAT_PNG");
        // Con `MIDULIVE_CHAT_IMAGE=C:\ruta.png`, esa imagen hace de avatar y de emoji.
        let image: Option<std::sync::Arc<Vec<u8>>> =
            std::env::var("MIDULIVE_CHAT_IMAGE").ok().map(|path| std::fs::read(path).unwrap().into());
        let text = "¿Alguien ha probado :a: ya el nuevo modo de Midulive para enseñar mensajes del chat en el directo? 🚀 :a::a:";
        let chat = ChatHighlight {
            name: "midudev".into(),
            color: 0x9146FF,
            text: text.into(),
            avatar: image.as_ref().map(|i| i.as_slice().into()),
            emotes: image.iter().flat_map(|i| text.match_indices(":a:").map(|(at, _)| (at..at + 3, i.clone()))).collect(),
            ..Default::default()
        };
        let card = chat_card(&chat, &ChatOverlayStyle::default(), 640.0).unwrap();
        let buffer = rasterize_card(&card).unwrap();
        platform::draw::write_png(&buffer, &path).unwrap();
    }
}

#[cfg(test)]
mod countdown_tests {
    use super::*;

    #[core::prelude::v1::test]
    fn countdown_box_follows_font_size_and_background() {
        let mut countdown = Countdown::default();
        let (w, h) = countdown_size(&countdown).expect("medida");
        assert!(w > h && h > countdown.style.size, "caja {w}×{h}");
        countdown.style.size *= 2.0;
        let (w2, _) = countdown_size(&countdown).unwrap();
        assert!(w2 > w * 1.5, "al duplicar la letra la caja crece ({w} → {w2})");
        countdown.style.background = false;
        let (w3, h3) = countdown_size(&countdown).unwrap();
        assert!(w3 < w2 && h3 < h * 2.0);
        for font in CountdownFont::ALL {
            countdown.style.font = font;
            assert!(countdown_size(&countdown).is_some(), "{font:?}");
        }
    }

    #[core::prelude::v1::test]
    fn countdown_digits_have_fixed_width() {
        for font in CountdownFont::ALL {
            let mut countdown = Countdown::default();
            countdown.style.font = font;
            countdown.duration_secs = 11 * 60 + 11;
            let ones = countdown_size(&countdown).unwrap();
            countdown.duration_secs = 8 * 60 + 8;
            let eights = countdown_size(&countdown).unwrap();
            assert!((ones.0 - eights.0).abs() <= 1.0, "{font:?}: {ones:?} vs {eights:?}");
        }
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    fn nv12_pixels(frame: &PixelBuffer) -> Vec<u8> {
        let mut bytes = Vec::new();
        let lock = frame.lock_read().expect("bloqueo");
        for index in 0..2 {
            let plane = lock.plane(index).expect("plano");
            for row in 0..plane.height {
                bytes.extend_from_slice(plane.row(row, frame.width()));
            }
        }
        bytes
    }

    fn bgra_pixels(frame: &PixelBuffer) -> Vec<u8> {
        let lock = frame.lock_read().expect("bloqueo");
        let plane = lock.plane(0).expect("plano");
        (0..plane.height).flat_map(|row| plane.row(row, frame.width() * 4).to_vec()).collect()
    }

    /// Color de un píxel de una salida NV12 BT.709 de rango vídeo.
    fn nv12_rgb(frame: &PixelBuffer, x: usize, y: usize) -> [u8; 3] {
        let lock = frame.lock_read().unwrap();
        let (luma, chroma) = (lock.plane(0).unwrap(), lock.plane(1).unwrap());
        let l = (luma.data[y * luma.stride + x] as f32 - 16.0) * 255.0 / 219.0;
        let at = (y / 2) * chroma.stride + (x / 2) * 2;
        let cb = (chroma.data[at] as f32 - 128.0) * 255.0 / 224.0;
        let cr = (chroma.data[at + 1] as f32 - 128.0) * 255.0 / 224.0;
        [l + 1.5748 * cr, l - 0.1873 * cb - 0.4681 * cr, l + 1.8556 * cb].map(|v| v.round().clamp(0.0, 255.0) as u8)
    }

    #[test]
    fn program_and_preview_keep_colors_and_single_pixel_lines() {
        let mut comp = Compositor::new(test_gpu());
        comp.set_canvas(128, 32);
        let mut scene = Scene::new("Patrón");
        let colors = [0, 0xffffff, 0xff0000, 0x00ff00, 0x0000ff, 0x166534, 0x808080];
        for x in 0..128 {
            let rgb = colors.get(x / 16).copied().unwrap_or(if x % 2 == 0 { 0 } else { 0xffffff });
            if x < 112 && x % 16 != 0 {
                continue;
            }
            let mut src = Source::new("Banda", SourceKind::Color { rgb }, (128, 32));
            src.set_rect((x as f32, 0., if x < 112 { 16. } else { 1. }, 32.));
            scene.sources.push(src);
        }
        let layers = comp.compose(&scene, |_| None);
        let (program, preview) = comp.render_frame(&layers, Target::Program, Some((128, 32))).unwrap();
        let preview = preview.unwrap();
        let shown = bgra_pixels(&preview);
        for x in 0..128 {
            if x < 112 && x % 16 != 8 {
                continue;
            }
            let expected = colors.get(x / 16).copied().unwrap_or(if x % 2 == 0 { 0 } else { 0xffffff });
            let px = &shown[(16 * 128 + x) * 4..][..4];
            let rgb = [px[2], px[1], px[0]];
            for (i, shift) in [16, 8, 0].into_iter().enumerate() {
                assert!(rgb[i].abs_diff((expected >> shift) as u8) <= 3, "preview x={x}: {rgb:?} frente a {expected:06x}");
            }
            if x < 112 {
                let rgb = nv12_rgb(&program, x, 16);
                for (i, shift) in [16, 8, 0].into_iter().enumerate() {
                    assert!(rgb[i].abs_diff((expected >> shift) as u8) <= 4, "programa x={x}: {rgb:?} frente a {expected:06x}");
                }
            }
        }
    }

    #[test]
    fn live_reductions_are_shared_until_the_frame_changes() {
        let gpu = test_gpu();
        let (mut main, mut vertical) = (Compositor::new(gpu.clone()), Compositor::new(gpu));
        vertical.share_images(&main);
        let pool = BufferPool::new(512, 512, BGRA, ColorMatrix::Bt709).unwrap();
        let frame = |value, stamp| {
            let mut buffer = pool.next_mut().unwrap();
            buffer.lock().unwrap().plane_mut(0).unwrap().data.fill(value);
            LayerContent::Frame(LayerFrame::Live(buffer.into_shared(), Some(stamp)))
        };
        let render = |comp: &mut Compositor, content| {
            comp.set_canvas(64, 64);
            let layer = comp.full_canvas_layer(content, 1.);
            nv12_pixels(&comp.render(&[layer], Target::Program).unwrap())
        };
        let white = frame(255, 1);
        let first = render(&mut main, white.clone());
        assert_eq!(first, render(&mut vertical, white));
        assert_eq!(main.gpu.renderer.borrow().reductions().len(), 1);
        assert!(std::rc::Rc::ptr_eq(&main.gpu.renderer, &vertical.gpu.renderer));
        assert!(first != render(&mut main, frame(0, 2)));
    }

    #[test]
    fn static_reductions_follow_content_and_scale_and_release_on_idle() {
        let mut comp = Compositor::new(test_gpu());
        comp.set_canvas(64, 64);
        let pool = BufferPool::new(512, 512, BGRA, ColorMatrix::Bt709).unwrap();
        let raster = |value| {
            let mut buffer = pool.next_mut().unwrap();
            buffer.lock().unwrap().plane_mut(0).unwrap().data.fill(value);
            LayerContent::Frame(LayerFrame::Raster(std::rc::Rc::new(Raster { buffer: buffer.into_shared() })))
        };
        let mut layers = [comp.full_canvas_layer(raster(255), 1.)];
        let render = |comp: &mut Compositor, layers: &[Layer]| nv12_pixels(&comp.render(layers, Target::Program).unwrap());
        let first = render(&mut comp, &layers);
        assert_eq!(comp.gpu.renderer.borrow().reductions(), [4]);
        assert_eq!(render(&mut comp, &layers), first);
        assert_eq!(comp.gpu.renderer.borrow().reductions().len(), 1);
        layers[0].w = 32.;
        render(&mut comp, &layers);
        assert!(comp.gpu.renderer.borrow().reductions().contains(&8));
        layers[0].w = 64.;
        layers[0].content = raster(0);
        assert_ne!(render(&mut comp, &layers), first);
        comp.release_unused_pools(false, false);
        assert!(comp.gpu.renderer.borrow().reductions().is_empty());
    }

    /// Líneas de 1 px reducidas 2×, 3×, 4× y 6× (una pantalla 4K en un recuadro
    /// o en el lienzo vertical): deben dar un gris uniforme, sin bandas de moiré.
    #[test]
    fn strong_downscales_do_not_alias_fine_lines() {
        let (sw, sh) = (3840usize, 64usize);
        let pool = BufferPool::new(sw as u32, sh as u32, BGRA, ColorMatrix::Bt709).unwrap();
        let mut buffer = pool.next_mut().unwrap();
        {
            let mut lock = buffer.lock().unwrap();
            let plane = lock.plane_mut(0).unwrap();
            for y in 0..sh {
                for x in 0..sw {
                    let v = if x % 2 == 0 { 255 } else { 0 };
                    plane.data[y * plane.stride + x * 4..][..4].copy_from_slice(&[v, v, v, 255]);
                }
            }
        }
        let lines = buffer.into_shared();
        for factor in [2usize, 3, 4, 6] {
            let (w, h) = (sw / factor, 16);
            let mut comp = Compositor::new(test_gpu());
            comp.set_canvas(w as u32, h as u32);
            let mut scene = Scene::new("Líneas");
            let mut source = Source::new("Pantalla", SourceKind::Display { display_id: 1, show_cursor: false, uuid: None }, (w as u32, h as u32));
            source.set_rect((0.0, 0.0, w as f32, sh as f32 / factor as f32));
            scene.sources.push(source);
            let layers = comp.compose(&scene, |_| Some(SourceFrame { frame: lines.clone(), person: None, stamp: 1 }));
            let out = comp.render(&layers, Target::Program).unwrap();
            let luma = nv12_pixels(&out);
            let row = &luma[(sh / factor / 2) * w..][..w];
            // Lejos de los bordes (el recorte repite el texel del borde).
            let inner = &row[8..w - 8];
            let (lo, hi) = (*inner.iter().min().unwrap(), *inner.iter().max().unwrap());
            assert!(hi - lo <= 6, "{factor}×: luma entre {lo} y {hi}");
        }
    }

    #[test]
    fn opaque_clear_matches_the_drawn_background() {
        let mut comp = Compositor::new(test_gpu());
        comp.set_canvas(32, 32);
        let mut scene = Scene::new("Fondo");
        scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0 }, (32, 32)));
        for rgb in [0, 0xffffff, 0x808080, 0xff0000, 0x00ff00, 0x0000ff, 0x1e3a8a, 0x166534] {
            scene.sources[0].kind = SourceKind::Color { rgb };
            let mut layers = comp.compose(&scene, |_| None);
            for target in [Target::Program, Target::Preview(32, 32)] {
                let pixels = |frame: &PixelBuffer| if frame.is_planar() { nv12_pixels(frame) } else { bgra_pixels(frame) };
                let row = if target == Target::Program { 32 } else { 32 * 4 };
                layers[0].w = 32.0;
                let clear = pixels(&comp.render(&layers, target).unwrap());
                layers[0].w = 30.0;
                let draw = pixels(&comp.render(&layers, target).unwrap());
                let keep = if target == Target::Program { 28 } else { 28 * 4 };
                for (a, b) in clear.chunks_exact(row).zip(draw.chunks_exact(row)) {
                    for (x, y) in a[..keep].iter().zip(&b[..keep]) {
                        assert!(x.abs_diff(*y) <= 1, "{rgb:06x} {target:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn batched_transitions_match_separate_submissions() {
        let mut comp = Compositor::new(test_gpu());
        comp.set_canvas(96, 64);
        let mut scene = Scene::new("Fundido");
        scene.sources.push(Source::new("Base", SourceKind::Color { rgb: 0x406020 }, (96, 64)));
        let first = comp.compose(&scene, |_| None);
        scene.sources[0].kind = SourceKind::Color { rgb: 0x3070ff };
        scene.sources[0].set_rect((11.0, 9.0, 51.0, 40.0));
        let second = comp.compose(&scene, |_| None);
        let pixels = |frame: &PixelBuffer| if frame.is_planar() { nv12_pixels(frame) } else { bgra_pixels(frame) };
        for target in [Target::Program, Target::Preview(64, 40)] {
            let preview = (target == Target::Program).then_some((30, 22));
            for second in [None, Some(second.as_slice())] {
                let opacity = 0.37;
                let buffer = comp.render(&first, target).unwrap();
                let format = target.format();
                let mut layers = vec![comp.full_canvas_layer(LayerContent::Rendered(buffer, format), if second.is_some() { 1.0 } else { opacity })];
                if let Some(second) = second {
                    let buffer = comp.render(second, target).unwrap();
                    layers.push(comp.full_canvas_layer(LayerContent::Rendered(buffer, format), opacity));
                }
                let (expected, scaled) = comp.render_frame(&layers, target, preview).unwrap();
                let (actual, actual_scaled) = comp.render_transition(&first, second, opacity, target, preview).unwrap();
                assert!(pixels(&actual) == pixels(&expected), "target {target:?}, crossfade {}", second.is_some());
                assert_eq!(actual_scaled.as_ref().map(pixels), scaled.as_ref().map(pixels));
            }
        }
    }

    #[test]
    fn program_and_scaled_preview_match_separate_passes() {
        let mut comp = Compositor::new(test_gpu());
        let size = (192, 108);
        comp.set_canvas(size.0, size.1);
        let mut scene = Scene::new("Preview");
        for (i, rgb) in [0xff0000, 0x00ff00, 0x0000ff, 0x7f91a3, 0xffffff].into_iter().enumerate() {
            let mut source = Source::new("Banda", SourceKind::Color { rgb }, size);
            source.set_rect((i as f32 * 35.0, i as f32 * 3.0, 44.0, 89.0));
            scene.sources.push(source);
        }
        let layers = comp.compose(&scene, |_| None);
        let reference = comp.render(&layers, Target::Program).unwrap();
        for size in [(192, 108), (98, 62), (227, 151), (1, 1)] {
            let (program, preview) = comp.render_frame(&layers, Target::Program, Some(size)).unwrap();
            assert_eq!(nv12_pixels(&program), nv12_pixels(&reference));
            let preview = preview.expect("preview en el mismo envío");
            let expected = comp.render_preview_from_output(&reference, size.0, size.1).unwrap();
            assert_eq!((preview.width(), preview.height()), (expected.width(), expected.height()));
            assert_eq!(bgra_pixels(&preview), bgra_pixels(&expected), "preview {size:?}");
        }
    }
}

#[cfg(test)]
mod image_cache_tests {
    use super::*;
    use crate::config::{Scene, Source};

    fn frame_of(comp: &mut Compositor, scene: &Scene) -> PixelBuffer {
        let layers = comp.compose(scene, |_| None);
        // La primera capa con imagen (la tarjeta del chat lleva antes su sombra).
        let frame = layers.into_iter().find_map(|l| match l.content {
            LayerContent::Frame(frame) => Some(frame),
            _ => None,
        });
        frame.expect("sin imagen").buffer().clone()
    }

    #[test]
    fn clearing_a_highlight_releases_both_wrapped_cards() {
        let mut comp = Compositor::new(test_gpu());
        let mut scene = Scene::new("Chat");
        scene.sources.push(Source::new("Chat", SourceKind::Chat(Default::default()), (400, 300)));
        let id = scene.sources[0].id;
        let keep = HashMap::from([(id, true)]);
        let chat = ChatHighlight { name: "Midu".into(), color: 0xffffff, text: "Un mensaje de prueba".into(), ..Default::default() };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(chat)));
        scene.sources[0].w = 400.0;
        let wide = frame_of(&mut comp, &scene);
        scene.sources[0].w = 180.0;
        assert_ne!(frame_of(&mut comp, &scene), wide);
        scene.sources[0].w = 400.0;
        assert_eq!(frame_of(&mut comp, &scene), wide);
        comp.retain_sources(&keep, None);
        comp.set_clock(comp.clock + CHAT_EXIT);
        assert!(comp.compose(&scene, |_| None).is_empty());
        assert!(!comp.cache.borrow().contains_key(&id), "al acabar de salir suelta sus tarjetas");
    }

    #[test]
    fn raster_is_shared_and_released_on_idle() {
        let gpu = test_gpu();
        let (mut main, mut vertical) = (Compositor::new(gpu.clone()), Compositor::new(gpu));
        vertical.share_images(&main);
        let mut scene = Scene::new("Prueba");
        scene.sources.push(Source::new("Texto", SourceKind::Text { text: "GPU".into(), size: 24., rgb: 0xffffff }, (128, 64)));
        let id = scene.sources[0].id;
        let mut shared: Option<PixelBuffer> = None;
        for comp in [&mut main, &mut vertical] {
            comp.set_canvas(128, 64);
            let layers = comp.compose(&scene, |_| None);
            comp.render(&layers, Target::Program).unwrap();
            let cache = comp.cache.borrow();
            let current = cache[&id][0].raster.as_ref().unwrap().buffer.clone();
            if let Some(previous) = &shared {
                assert_eq!(&current, previous);
            }
            shared = Some(current);
        }
        let weak = std::rc::Rc::downgrade(main.cache.borrow()[&id][0].raster.as_ref().unwrap());
        drop(shared);
        main.retain_sources(&HashMap::from([(id, false)]), None);
        // Oculta se conserva (volver a mostrarla es inmediato) hasta que falte sitio.
        assert!(weak.upgrade().is_some());
        evict_hidden(&mut main.cache.borrow_mut(), 0);
        assert!(weak.upgrade().is_none());
        assert!(main.native_sizes.contains_key(&id));
        frame_of(&mut main, &scene);
        main.clear_images();
        assert!(vertical.cache.borrow().is_empty());
    }

    /// Los dos lienzos comparten las imágenes rasterizadas; al cambiar la fuente
    /// se rehace y la versión anterior se suelta.
    #[test]
    fn canvases_share_rasterized_images() {
        let gpu = test_gpu();
        let (mut main, mut vertical) = (Compositor::new(gpu.clone()), Compositor::new(gpu));
        vertical.share_images(&main);
        let mut scene = Scene::new("Prueba");
        let text = SourceKind::Text { text: "Hola".into(), size: 48.0, rgb: 0xFFFFFF };
        scene.sources.push(Source::new("Texto", text, (1920, 1080)));
        let first = frame_of(&mut main, &scene);
        assert_eq!(frame_of(&mut vertical, &scene), first, "el vertical reutiliza la imagen");
        assert_eq!(frame_of(&mut main, &scene), first);

        scene.sources[0].kind = SourceKind::Text { text: "Adiós".into(), size: 48.0, rgb: 0xFFFFFF };
        let second = frame_of(&mut vertical, &scene);
        assert_ne!(second, first);
        assert_eq!(frame_of(&mut main, &scene), second);
        let id = scene.sources[0].id;
        assert_eq!(main.cache.borrow()[&id].len(), 1, "no se queda la imagen del texto anterior");
    }

    #[test]
    fn memory_pressure_only_expires_hidden_images() {
        let mut comp = Compositor::new(test_gpu());
        let mut scene = Scene::new("Prueba");
        for name in ["Visible", "Oculta"] {
            let kind = SourceKind::Text { text: name.into(), size: 24., rgb: 0xffffff };
            scene.sources.push(Source::new(name, kind, (640, 480)));
        }
        let (visible, hidden) = (scene.sources[0].id, scene.sources[1].id);
        for (pressure, ttl) in [(1, 180), (2, 15), (4, 0)] {
            frame_of(&mut comp, &scene);
            comp.retain_sources(&HashMap::from([(visible, true)]), None);
            let mut cache = comp.cache.borrow_mut();
            let since = cache[&hidden][0].hidden_since.unwrap();
            if ttl > 0 {
                trim_images(&mut cache, since + std::time::Duration::from_secs(ttl - 1), pressure);
                assert!(cache.contains_key(&hidden));
            }
            trim_images(&mut cache, since + std::time::Duration::from_secs(ttl), pressure);
            assert!(!cache.contains_key(&hidden));
            assert!(cache.contains_key(&visible));
        }
    }

    #[test]
    fn images_of_another_scene_stay_rasterized_within_a_budget() {
        let mut comp = Compositor::new(test_gpu());
        let mut scene = Scene::new("Prueba");
        for text in ["Uno", "Dos"] {
            let kind = SourceKind::Text { text: text.into(), size: 48.0, rgb: 0xFFFFFF };
            scene.sources.push(Source::new(text, kind, (1920, 1080)));
        }
        frame_of(&mut comp, &scene);
        let (first, second) = (scene.sources[0].id, scene.sources[1].id);
        let raster = |comp: &Compositor, id| comp.cache.borrow()[&id][0].raster.clone().unwrap();
        let before = raster(&comp, first);
        // Se cambia a una escena sin ellas: siguen rasterizadas…
        comp.retain_sources(&HashMap::from([(first, false)]), None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        comp.retain_sources(&HashMap::new(), None);
        assert_eq!(comp.cache.borrow().len(), 2);
        // …y al volver se usa la misma imagen, sin rasterizarla otra vez.
        comp.retain_sources(&HashMap::from([(first, true), (second, true)]), None);
        frame_of(&mut comp, &scene);
        assert!(std::rc::Rc::ptr_eq(&before, &raster(&comp, first)));
        assert!(comp.cache.borrow()[&first][0].hidden_since.is_none());
        // Sin sitio para las dos ocultas, se suelta la que lleva más tiempo oculta.
        comp.retain_sources(&HashMap::from([(second, true)]), None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        comp.retain_sources(&HashMap::new(), None);
        let one = {
            let r = raster(&comp, second);
            r.buffer.width() as u64 * r.buffer.height() as u64 * 4
        };
        evict_hidden(&mut comp.cache.borrow_mut(), one);
        let cache = comp.cache.borrow();
        assert!(!cache.contains_key(&first) && cache.contains_key(&second));
    }

    #[test]
    fn file_images_load_off_the_compositor_thread() {
        let mut comp = Compositor::new(test_gpu());
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("logo.png");
        let card = rasterize_card(&text_card("Logo", 64.0, 0xFFFFFF).unwrap()).unwrap();
        platform::draw::write_png(&card, png.to_str().unwrap()).unwrap();
        let mut scene = Scene::new("Prueba");
        let kind = SourceKind::Image { path: png.to_string_lossy().into() };
        scene.sources.push(Source::new("Logo", kind, (1920, 1080)));
        let wait = |comp: &mut Compositor, scene: &Scene| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut layers = comp.compose(scene, |_| None);
            while comp.waiting_for_images() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(2));
                layers = comp.compose(scene, |_| None);
            }
            layers
        };
        assert!(comp.compose(&scene, |_| None).is_empty(), "no espera a la imagen");
        assert!(comp.waiting_for_images());
        scene.sources[0].opacity = 0.;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while comp.waiting_for_images() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            comp.poll_images();
        }
        assert!(comp.has_fresh_images());
        assert!(comp.compose(&scene, |_| None).is_empty());
        assert!(!comp.has_fresh_images());
        scene.sources[0].opacity = 1.;
        assert_eq!(comp.compose(&scene, |_| None).len(), 1);
        assert!(!comp.waiting_for_images());
        // Un archivo que no existe no deja la composición esperando.
        scene.sources[0].kind = SourceKind::Image { path: dir.path().join("no.png").to_string_lossy().into() };
        assert!(wait(&mut comp, &scene).is_empty());
        assert!(!comp.waiting_for_images());
    }

    /// Lo que cuesta en el hilo de composición la primera aparición de una
    /// imagen y las siguientes. `MIDULIVE_BENCH_IMAGES=a.png,b.png`.
    #[test]
    #[ignore = "medición de rendimiento"]
    fn image_first_appearance_cost() {
        let paths = std::env::var("MIDULIVE_BENCH_IMAGES").unwrap_or_default();
        let mut comp = Compositor::new(test_gpu());
        for path in paths.split(',').filter(|p| !p.is_empty()) {
            let mut scene = Scene::new("Bench");
            scene.sources.push(Source::new("Imagen", SourceKind::Image { path: path.into() }, (1920, 1080)));
            let start = std::time::Instant::now();
            assert!(comp.compose(&scene, |_| None).is_empty());
            let composing = start.elapsed();
            while comp.compose(&scene, |_| None).is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let ready = start.elapsed();
            let start = std::time::Instant::now();
            frame_of(&mut comp, &scene);
            println!(
                "{path}: lista en {:.1} ms (en otro hilo), primera composición {:.3} ms, siguientes {:.3} ms",
                ready.as_secs_f64() * 1e3,
                composing.as_secs_f64() * 1e3,
                start.elapsed().as_secs_f64() * 1e3,
            );
        }
    }
}
