//! Fuente «Chat»: los últimos mensajes en columna; los nuevos entran por abajo.
//!
//! Cada mensaje se rasteriza una sola vez, fuera del hilo de composición, y los
//! que caben se juntan en una imagen. Quieta es una capa más; cuando llegan
//! mensajes, la GPU sólo desplaza esa imagen. Por muy rápido que vaya el chat, se
//! prepara como mucho una imagen por `STEP`: los que llegan mientras tanto entran juntos.

use super::*;
use crate::config::{ChatBackground, ChatFeed, Platform};
use crate::i18n::{is_english, tr};
use platform::cg::Bitmap;
use platform::consts::NSFontDescriptorSystemDesignMonospaced;
use dispatch2::{DispatchQoS, GlobalQueueIdentifier};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Al desplazar varias filas damos más tiempo para seguir leyendo el texto.
fn slide_time(distance: f32) -> Duration {
    Duration::from_millis(300 + (distance * 0.8).min(260.0).round() as u64)
}

/// Lo mínimo entre una tanda de mensajes y la siguiente.
const STEP: Duration = Duration::from_millis(360);
/// Lo que se añade si la tanda cambió la columna entera (menos, en proporción):
/// con un chat muy rápido, da tiempo a leer y no se dibuja lo que nadie ve.
const READ: Duration = Duration::from_millis(1000);

/// Una fuente «Chat» en un lienzo.
pub struct Feed {
    style: ChatFeed,
    /// Tamaño de la columna de mensajes.
    size: (u32, u32),
    /// Los mensajes han cambiado desde la última columna pedida.
    stale: bool,
    /// Lo han hecho el estilo o el tamaño, o se ha borrado un mensaje a la vista: no espera.
    urgent: bool,
    job: Option<Receiver<Column>>,
    column: Option<Column>,
    image: Option<std::rc::Rc<Raster>>,
    // Si una ráfaga reemplaza toda la columna, la anterior se desvanece
    // desde su posición real, aunque ya no esté en el historial del chat.
    outgoing: Option<(std::rc::Rc<Raster>, f32)>,
    since: Instant,
    elapsed: Duration,
    /// Falta componer la columna ya quieta.
    moving: bool,
}

/// Mensajes preparados en segundo plano. De arriba abajo, la imagen lleva los que
/// se van, los que se quedan y los que entran.
struct Column {
    style: ChatFeed,
    size: (u32, u32),
    buffer: Option<PixelBuffer>,
    pool: Option<BufferPool>,
    /// Alto de los que se van y de los que entran, con su separación.
    leaving: f32,
    entering: f32,
    /// Claves de los mensajes que quedan a la vista.
    keys: Vec<u64>,
    /// Son los mensajes de ejemplo.
    sample: bool,
    /// Se preparó con la interfaz en inglés (los de ejemplo van en su idioma).
    english: bool,
    /// Ya rasterizados, para la siguiente columna.
    rows: Vec<Row>,
}

impl Column {
    fn replaces_all(&self, image: &PixelBuffer) -> bool {
        self.entering > 0.0 && self.entering == image.height() as f32
    }

    /// ¿Se ha borrado alguno de los mensajes que enseña? Los que sólo han quedado
    /// atrás (más antiguos que los de su plataforma) no cuentan.
    fn lost(&self, messages: &[ChatMessage]) -> bool {
        !self.sample
            && self.rows.iter().map(|row| &row.message).filter(|shown| self.keys.contains(&shown.content.key)).any(|shown| {
                let mut keys = messages.iter().filter(|m| m.platform == shown.platform).map(|m| m.content.key);
                keys.next().is_none_or(|oldest| oldest < shown.content.key && keys.all(|key| key != shown.content.key))
            })
    }
}

#[derive(Clone)]
struct Row {
    message: ChatMessage,
    image: Option<Arc<Bitmap>>,
}

impl Feed {
    pub fn new(style: &ChatFeed) -> Self {
        Self {
            style: style.clone(),
            size: (0, 0),
            stale: false,
            urgent: false,
            job: None,
            column: None,
            image: None,
            outgoing: None,
            since: Instant::now(),
            elapsed: Duration::ZERO,
            moving: false,
        }
    }

    /// Recoge la columna que se estuviera preparando y pide otra si hace falta.
    /// Devuelve si hay que volver a componer.
    pub fn update(&mut self, messages: &Arc<Vec<ChatMessage>>, live: bool, changed: bool, clock: Instant) -> bool {
        self.stale |= changed;
        let mut arrived = false;
        match self.job.as_ref().map(Receiver::try_recv) {
            Some(Ok(mut column)) => {
                self.outgoing = self.column.as_ref().and_then(|old| {
                    if column.replaces_all(column.buffer.as_ref()?) && !old.sample && !column.sample && !old.lost(messages) {
                        Some((self.image.take()?, old.leaving))
                    } else {
                        None
                    }
                });
                self.image = column.buffer.take().map(|buffer| std::rc::Rc::new(Raster { buffer, texture: Default::default() }));
                self.column = Some(column);
                self.job = None;
                self.since = clock;
                self.moving = true;
                arrived = true;
            }
            Some(Err(TryRecvError::Disconnected)) => self.job = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        self.elapsed = clock.saturating_duration_since(self.since);
        let column = self.column.as_ref();
        self.urgent |= self.stale && (changed || arrived) && column.is_some_and(|c| c.lost(messages));
        // Al cambiar el idioma, los de ejemplo se rehacen aunque no llegue nada.
        self.urgent |= self.job.is_none() && column.is_some_and(|c| c.sample && c.english != is_english());
        let pause = column.filter(|c| c.entering > 0.).map_or(Duration::ZERO, |c| {
            STEP + READ.mul_f32((c.entering / c.size.1.max(1) as f32).min(1.0))
        });
        let due = self.urgent || (self.stale && self.elapsed >= pause);
        if due && self.job.is_none() && (!self.moving || self.urgent) && self.size.0 > 0 && self.size.1 > 0 {
            (self.stale, self.urgent) = (false, false);
            self.prepare(messages.clone(), live);
        }
        self.moving
    }

    fn prepare(&mut self, messages: Arc<Vec<ChatMessage>>, live: bool) {
        let (style, size) = (self.style.clone(), self.size);
        let (mut shown, mut rows) = (None, Vec::new());
        if let Some(column) = &mut self.column
            && column.style == style
            && column.size.0 == size.0
        {
            shown = Some((column.keys.clone(), column.sample));
            // Comparte los bitmaps. Conserva las claves para poder detectar
            // borrados de moderación mientras se prepara la nueva columna.
            rows = column.rows.clone();
        }
        let pool = self.column.as_mut().and_then(|column| column.pool.take());
        let (tx, rx) = sync_channel(1);
        self.job = Some(rx);
        DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::Utility)).exec_async(move || {
            let _ = tx.send(objc2::rc::autoreleasepool(|_| build(style, size, &messages, live, shown, rows, pool)));
        });
    }

    /// Añade sus capas. En directo (`live`) nunca pinta los mensajes de ejemplo.
    pub fn draw(&mut self, source: &Source, style: &ChatFeed, live: bool, layers: &mut Vec<Layer>) {
        // En píxeles enteros: el texto se ve tan nítido como se rasterizó.
        let (mut x, mut y) = (source.x.round(), source.y.round());
        let (mut w, mut h) = (source.w.round(), source.h.round());
        if style.background == ChatBackground::Panel {
            layers.push(Layer {
                fx: LayerFx {
                    shape: Some(Shape { w, h, radius: style.bg_radius, border: 0.0, border_rgb: 0 }),
                    ..LayerFx::default()
                },
                ..Layer::at(LayerContent::Color(style.bg_rgb), x, y, w, h, source.opacity * style.bg_opacity)
            });
            let pad = (style.size * 0.6).round();
            (x, y, w, h) = (x + pad, y + pad, w - pad * 2.0, h - pad * 2.0);
        }
        let size = (w.clamp(0.0, 8000.0) as u32, h.clamp(0.0, 8000.0) as u32);
        if self.size != size || self.style != *style {
            self.size = size;
            self.style = style.clone();
            self.urgent = true;
        }
        let (Some(column), Some(image)) = (&self.column, &self.image) else {
            self.moving = false;
            return;
        };
        if (live && column.sample) || w <= 0.0 || h <= 0.0 {
            self.moving = false;
            self.outgoing = None;
            return;
        }
        let bottom = y + h;
        let ih = image.buffer.height() as f32;
        let replace = column.replaces_all(&image.buffer);
        let distance = if replace { (style.size * 0.75).min(32.) } else { column.entering };
        let duration = if self.outgoing.is_some() { slide_time(ih * 0.45) } else { slide_time(distance) };
        let t = if distance > 0. {
            (self.elapsed.as_secs_f32() / duration.as_secs_f32()).min(1.)
        } else {
            1.
        };
        self.moving = t < 1.;
        // Una sola traslación subpíxel para todas las filas. El recorte
        // también desplaza las UV para no estirar el texto al entrar.
        let mut part = |raster: &std::rc::Rc<Raster>, top: f32, from: f32, to: f32, opacity: f32, edge: Option<(f32, f32)>| {
            let (iw, ih) = (raster.buffer.width() as f32, raster.buffer.height() as f32);
            let above = (y - top - from).max(0.);
            let below = (top + to - bottom).max(0.);
            let (from, to) = (from.max(y - top), to.min(bottom - top));
            if to <= from || opacity <= 0.0 {
                return;
            }
            // Sólo mientras se está recortando texto en movimiento. El
            // fundido desaparece junto con el recorte, sin apagar la base.
            let feather = |clipped: f32| (clipped * 1.5).min(style.size * 1.15) / (to - from);
            let fade = if let Some((clear, opaque)) = edge {
                let local = |v: f32| (v - top - from) / (to - from);
                Some((local(clear), local(opaque)))
            } else if self.moving && below > 0. {
                Some((1., 1. - feather(below)))
            } else if self.moving && above > 0. && opacity < 1. {
                Some((0., feather(above)))
            } else {
                None
            };
            layers.push(Layer {
                content: LayerContent::Frame(LayerFrame::Raster(raster.clone())),
                x,
                y: top + from,
                w: iw.min(w),
                h: to - from,
                opacity: source.opacity * opacity,
                region: [0.0, from / ih, w.min(iw) / iw, to / ih],
                fx: LayerFx { fade, ..Default::default() },
            });
        };
        if !self.moving {
            self.outgoing = None;
            part(image, bottom - ih, column.leaving, ih, 1., None);
        } else if let Some((old, from)) = &self.outgoing {
            // Una ráfaga sustituye toda la columna. Un borde suave avanza
            // de abajo arriba sin superponer letras ni apagar todo el chat.
            let height = old.buffer.height() as f32;
            let span = (height - from).max(ih).min(h);
            let feather = (style.size * 3.).min(span * 0.4);
            let edge = bottom + feather - (span + 2. * feather) * super::super::core::ease(t);
            part(old, bottom - height - distance * glide(t), *from, height, 1., Some((edge, edge - feather)));
            part(image, bottom - ih, 0., ih, 1., Some((edge, edge + feather)));
        } else {
            let top = bottom - ih + distance * (1. - glide(t));
            let stay = ih - column.entering;
            part(image, top, 0., column.leaving, 1. - glide(t / 0.70), None);
            part(image, top, column.leaving, stay, 1., None);
            part(image, top, stay, ih, glide(t / 0.87), None);
        }
    }
}

/// Junta los últimos mensajes que caben en `size`. `shown` son las claves de la
/// columna anterior (y si eran de ejemplo); sin ella, aparecen sin animación.
fn build(
    style: ChatFeed,
    size: (u32, u32),
    messages: &[ChatMessage],
    live: bool,
    shown: Option<(Vec<u64>, bool)>,
    mut cache: Vec<Row>,
    mut pool: Option<BufferPool>,
) -> Column {
    let wanted = |message: &&ChatMessage| style.platforms.includes(message.platform);
    let sample = !live && !messages.iter().any(|m| wanted(&m));
    let english = is_english();
    let samples;
    let messages = if sample {
        samples = sample_messages();
        samples.as_slice()
    } else {
        messages
    };
    let shown = shown.filter(|(_, was_sample)| *was_sample == sample).map(|(keys, _)| keys);
    let newest = shown.as_ref().map(|keys| keys.iter().copied().max().unwrap_or(0));
    let (width, limit, gap) = (size.0 as usize, size.1 as usize, style.gap.round() as usize);

    // Del más nuevo al más antiguo: los que caben y, si entra alguno, los que se van.
    let (mut column, mut rows, mut keys) = (Vec::new(), Vec::new(), Vec::new());
    let (mut height, mut entering, mut leaving) = (0, 0, 0);
    let mut full = false;
    let mut logos = Logos::default();
    for message in messages.iter().rev().filter(wanted) {
        let key = message.content.key;
        let was_shown = shown.as_ref().is_some_and(|keys| keys.contains(&key));
        if full && !was_shown {
            continue;
        }
        let row = match cache.iter().position(|row| row.message == *message) {
            Some(i) => cache.swap_remove(i),
            None => {
                let logo = if style.logos { logos.get(message.platform) } else { None };
                let image = message_card(message, &style, width as f64, logo).and_then(|card| {
                    Bitmap::draw(card.size.0 as usize, card.size.1 as usize, |ctx| paint_card(ctx, &card))
                });
                Row { message: message.clone(), image: image.map(Arc::new) }
            }
        };
        if let Some(image) = row.image.clone() {
            let h = image.height().min(limit);
            full |= !keys.is_empty() && height + h > limit;
            if !full {
                height += h + gap;
                entering += if newest.is_some_and(|newest| key > newest) { h + gap } else { 0 };
                keys.push(key);
                column.push((image, h));
            } else if was_shown && entering > 0 && entering < height {
                leaving += h + gap;
                column.push((image, h));
            }
        }
        rows.push(row);
        if full && (entering == 0 || entering == height) {
            break;
        }
    }
    let buffer = stack(&column, width, height + leaving, gap, &mut pool);
    Column { style, size, buffer, pool, leaving: leaving as f32, entering: entering as f32, keys, sample, english, rows }
}

/// Una imagen con las de `rows`, la primera abajo del todo.
fn stack(
    rows: &[(Arc<Bitmap>, usize)], width: usize, height: usize, gap: usize, pool: &mut Option<BufferPool>,
) -> Option<PixelBuffer> {
    if rows.is_empty() {
        *pool = None;
        return None;
    }
    if pool.as_ref().is_none_or(|p| (p.width, p.height) != (width as u32, height as u32)) {
        *pool = BufferPool::new(width as u32, height as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709);
    }
    let mut buffer = pool.as_ref()?.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        let plane = lock.plane_mut(0)?;
        // Las filas se sobrescriben enteras. Sólo hay que limpiar márgenes y separaciones.
        let mut bottom = height;
        for (image, h) in rows {
            let top = bottom.checked_sub(*h)?;
            let len = image.width().min(width) * 4;
            for y in 0..*h {
                let row = &image.row(y)?[..len];
                let start = (top + y) * plane.stride;
                let dest = plane.data.get_mut(start..start + width * 4)?;
                dest[..len].copy_from_slice(row);
                dest[len..].fill(0);
            }
            bottom = top.saturating_sub(gap);
            plane.data.get_mut(bottom * plane.stride..top * plane.stride)?.fill(0);
        }
    }
    Some(buffer.into_shared())
}

/// Un mensaje: el logo de su plataforma, el nombre y el texto seguido, en líneas
/// de como mucho `width` píxeles.
fn message_card(message: &ChatMessage, style: &ChatFeed, width: f64, logo: Option<CFRetained<CGImage>>) -> Option<Card> {
    let chat = &message.content;
    let size = style.size as f64;
    // Un Super Chat lleva siempre su color.
    let fill = match (chat.background, style.background) {
        (Some(rgb), _) => Some((rgb, 1.0)),
        (None, ChatBackground::Bubbles) => Some((style.bg_rgb, style.bg_opacity as f64)),
        (None, _) => None,
    };
    let (text_rgb, name_rgb) = match chat.background {
        Some(_) => (chat.color, chat.color),
        None => (style.rgb, style.name_rgb.unwrap_or(chat.color)),
    };
    let shadow = if style.shadow && chat.background.is_none() { size * 0.2 } else { 0.0 };
    // Sin fondo, sólo el hueco para que la sombra no se corte.
    let (pad_x, pad_y) = match fill {
        Some(_) => ((size * 0.5).round(), (size * 0.32).round()),
        None => (shadow.ceil(), (shadow * 0.75).ceil()),
    };
    let design = match style.font {
        CountdownFont::System => None,
        CountdownFont::Mono => Some(NSFontDescriptorSystemDesignMonospaced()),
        CountdownFont::Rounded => Some(NSFontDescriptorSystemDesignRounded()),
        CountdownFont::Serif => Some(NSFontDescriptorSystemDesignSerif()),
    };
    let (font, bold) = (LineFont::system(size, false, design)?, LineFont::system(size, true, design)?);
    let name = line_block(chat.name.trim(), &bold, name_rgb);
    let logo_size = (size * 0.9).round();
    let name_x = if logo.is_some() { logo_size + (size * 0.3).round() } else { 0.0 };
    let (name_w, name_h) =
        name.as_ref().map_or((0.0, 0.0), |name| (name.extent.size.width.ceil(), name.extent.size.height.ceil()));
    let lead = name_x + name_w + (size * 0.12).round();

    let (text, emotes) = chat_text(chat);
    let inner = (width - pad_x * 2.0).max(size);
    let mut lines = chat_lines(&format!("{LEAD} {text}"), size, inner, lead, |text| line_block(text, &font, text_rgb));
    let first = lines.first_mut()?;
    first.height = first.height.max(name_h).max(if logo.is_some() { logo_size } else { 0.0 });
    let first = first.height;
    let w = (lines.iter().map(|line| line.width).fold(0.0, f64::max) + pad_x * 2.0).min(width).ceil();
    let h = (lines.iter().map(|line| line.height).sum::<f64>() + pad_y * 2.0).ceil();

    let fills = fill.map(|(rgb, alpha)| Fill::whole((w, h), rgb, alpha, style.bg_radius as f64));
    let mut card = Card { size: (w, h), fills: fills.into_iter().collect(), images: Vec::new(), texts: Vec::new(), shadow };
    // Centrados en la primera línea.
    let at = |x: f64, height: f64| CGPoint::new(pad_x + x, h - pad_y - ((first - height) / 2.0).round() - height);
    if let Some(logo) = logo {
        let area = CGRect::new(at(0.0, logo_size), CGSize::new(logo_size, logo_size));
        card.images.push(CardImage::contained(logo, area));
    }
    card.texts.extend(name.map(|name| (name, at(name_x, name_h))));
    card.add_lines(lines, emotes, pad_x, pad_y);
    Some(card)
}

/// Los logos ya descodificados.
#[derive(Default)]
struct Logos(Vec<(Platform, Option<CFRetained<CGImage>>)>);

impl Logos {
    fn get(&mut self, platform: Platform) -> Option<CFRetained<CGImage>> {
        if let Some((_, logo)) = self.0.iter().find(|(p, _)| *p == platform) {
            return logo.clone();
        }
        let file: &[u8] = match platform {
            Platform::Twitch => include_bytes!("../../../resources/platforms/twitch.png"),
            Platform::YouTube => include_bytes!("../../../resources/platforms/youtube.png"),
            _ => return None,
        };
        let logo = platform::cg::decode_image(file);
        self.0.push((platform, logo.clone()));
        logo
    }
}

/// Lo que se ve al colocar la fuente y elegir su estilo si el chat está vacío,
/// en el idioma de la interfaz. Nunca sale en el directo ni en la grabación.
fn sample_messages() -> Vec<ChatMessage> {
    [
        (Platform::Twitch, "ana_dev", 0xFF8FB1, tr("¡Hola a todos! 👋", "Hi everyone! 👋")),
        (Platform::YouTube, "@carlos", 0x7FB2FF, tr("¿Qué toca hoy?", "What's on today?")),
        (Platform::Twitch, "lucia", 0x6FE3C1, tr("Qué ganas de empezar 🔥", "Can't wait to get started 🔥")),
        (
            Platform::YouTube,
            "@pablo",
            0xFFC46B,
            tr("Se ve y se oye perfecto, gracias por el directo", "Looks and sounds perfect, thanks for the stream"),
        ),
        (Platform::Twitch, "marta", 0xC4A1FF, tr("Saludos desde Barcelona", "Greetings from Barcelona")),
        (
            Platform::YouTube,
            tr("@ejemplo", "@example"),
            0xFF9D7A,
            tr(
                "Así se verá tu chat. Estos mensajes no salen en el directo.",
                "This is how your chat will look. These messages never go out on stream.",
            ),
        ),
    ]
    .into_iter()
    .zip(1..)
    .map(|((platform, name, color, text), key)| ChatMessage {
        platform,
        content: ChatHighlight { key, name: name.into(), color, text: text.into(), ..Default::default() }.into(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    fn message(key: u64, platform: Platform, text: &str) -> ChatMessage {
        let content = ChatHighlight { key, name: "ana".into(), color: 0xFF8FB1, text: text.into(), ..Default::default() };
        ChatMessage { platform, content: content.into() }
    }

    fn twitch(keys: std::ops::Range<u64>) -> Vec<ChatMessage> {
        keys.map(|key| message(key, Platform::Twitch, "hola")).collect()
    }

    /// Una columna a partir de la anterior, en el mismo hilo.
    fn next(previous: Option<Column>, style: &ChatFeed, messages: &[ChatMessage], live: bool) -> Column {
        let (shown, rows, pool) = previous.map_or((None, Vec::new(), None), |c| (Some((c.keys, c.sample)), c.rows, c.pool));
        objc2::rc::autoreleasepool(|_| build(style.clone(), (400, 300), messages, live, shown, rows, pool))
    }

    #[test]
    fn column_shows_the_latest_messages_of_the_chosen_platforms() {
        let mut messages = twitch(1..40);
        messages.push(message(40, Platform::YouTube, "hola"));
        let mut style = ChatFeed::default();
        let both = next(None, &style, &messages, true);
        assert_eq!(both.keys.first(), Some(&40), "el último, abajo");
        assert!(both.keys.len() > 2 && both.keys.len() < 20, "sólo los que caben: {:?}", both.keys);
        assert!(both.entering == 0.0 && both.leaving == 0.0, "al aparecer no se anima");
        let buffer = both.buffer.as_ref().unwrap();
        assert!(buffer.width() == 400 && buffer.height() <= 300 + style.gap as usize);
        style.platforms = crate::config::ChatPlatforms::YouTube;
        assert_eq!(next(None, &style, &messages, true).keys, [40]);
        style.platforms = crate::config::ChatPlatforms::Twitch;
        assert_eq!(next(None, &style, &messages, true).keys.first(), Some(&39));
    }

    #[test]
    fn new_messages_enter_and_old_ones_leave() {
        let style = ChatFeed::default();
        let first = next(None, &style, &twitch(1..40), true);
        let visible = first.keys.len();
        let row = first.buffer.as_ref().unwrap().height() as f32 / visible as f32;
        let second = next(Some(first), &style, &twitch(1..42), true);
        assert_eq!((second.entering, second.leaving), (row * 2.0, row * 2.0));
        assert_eq!(second.keys, (42 - visible as u64..42).rev().collect::<Vec<_>>());
        // Cada mensaje se rasteriza una vez: la siguiente columna reutiliza los demás.
        assert!(second.rows.len() >= visible);
        // Al borrar uno (moderación) se recoloca sin animación.
        let mut left = twitch(1..42);
        left.remove(38);
        let third = next(Some(second), &style, &left, true);
        assert!(third.entering == 0.0 && third.leaving == 0.0 && !third.keys.contains(&39));
    }

    #[test]
    fn recycled_columns_clear_gaps_and_margins() {
        let style = ChatFeed::default();
        let pixels = |column: &Column| {
            let frame = column.buffer.as_ref().unwrap();
            let lock = frame.lock_read().unwrap();
            let plane = lock.plane(0).unwrap();
            let mut bytes = Vec::new();
            for y in 0..plane.height {
                bytes.extend_from_slice(plane.row(y, frame.width() * 4));
            }
            bytes
        };
        let narrow = twitch(1..5);
        let reference = pixels(&next(None, &style, &narrow, true));
        let wide = (1..5).map(|key| message(key, Platform::Twitch, "Mucho más ancho")).collect::<Vec<_>>();
        let mut column = next(None, &style, &wide, true);
        for _ in 0..4 {
            column = next(Some(column), &style, &narrow, true);
            assert!(pixels(&column) == reference);
            column = next(Some(column), &style, &wide, true);
        }
    }

    #[test]
    fn deleted_messages_leave_at_once() {
        let style = ChatFeed::default();
        let messages = twitch(10..40);
        let column = next(None, &style, &messages, true);
        let shown = column.keys[1];
        assert!(!column.lost(&messages) && !column.lost(&twitch(10..80)));
        assert!(!column.lost(&twitch(60..90)), "los que han quedado atrás no corren prisa");
        assert!(column.lost(&messages.iter().filter(|m| m.content.key != shown).cloned().collect::<Vec<_>>()));
        assert!(column.lost(&[]), "chat vaciado");
    }

    #[test]
    fn samples_never_go_live() {
        let style = ChatFeed::default();
        let idle = next(None, &style, &[], false);
        assert!(idle.sample && !idle.keys.is_empty());
        let live = next(Some(idle), &style, &[], true);
        assert!(!live.sample && live.keys.is_empty() && live.buffer.is_none());
        // Tampoco la columna de ejemplo que ya estuviera preparada.
        let mut feed = Feed::new(&style);
        let source = Source::new("Chat", crate::config::SourceKind::ChatFeed(style.clone()), (1920, 1080));
        let empty = Arc::new(Vec::new());
        let mut layers = Vec::new();
        feed.draw(&source, &style, false, &mut layers);
        settle(&mut feed, &empty, false);
        feed.draw(&source, &style, false, &mut layers);
        assert_eq!(layers.len(), 1, "quieta es una sola capa");
        layers.clear();
        feed.draw(&source, &style, true, &mut layers);
        assert!(layers.is_empty());
    }

    /// Espera a que llegue la columna que se prepara en segundo plano.
    fn settle(feed: &mut Feed, messages: &Arc<Vec<ChatMessage>>, live: bool) {
        let start = Instant::now();
        while !feed.update(messages, live, false, Instant::now()) {
            assert!(start.elapsed() < Duration::from_secs(20), "no llega la columna");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn idle_feed_does_not_ask_for_frames() {
        let style = ChatFeed::default();
        let source = Source::new("Chat", crate::config::SourceKind::ChatFeed(style.clone()), (1920, 1080));
        let (messages, more) = (Arc::new(twitch(1..5)), Arc::new(twitch(1..6)));
        let mut feed = Feed::new(&style);
        let mut layers = Vec::new();
        feed.draw(&source, &style, true, &mut layers);
        settle(&mut feed, &messages, true);
        feed.draw(&source, &style, true, &mut layers);
        assert!(!feed.update(&messages, true, false, Instant::now()) && feed.job.is_none(), "en reposo no prepara ni compone nada");
        // Un mensaje nuevo se anima y vuelve al reposo.
        feed.update(&more, true, true, Instant::now());
        settle(&mut feed, &more, true);
        let start = feed.since;
        feed.update(&more, true, false, start + Duration::from_millis(160));
        layers.clear();
        feed.draw(&source, &style, true, &mut layers);
        assert!(layers.len() == 2 && feed.moving, "los que se quedan y el que entra");
        let (x, y, w, h) = source.rect();
        for layer in &layers {
            assert!(layer.x >= x && layer.y >= y && layer.x + layer.w <= x + w && layer.y + layer.h <= y + h + 0.01);
        }
        feed.update(&more, true, false, start + Duration::from_secs(1));
        feed.draw(&source, &style, true, &mut layers);
        assert!(!feed.update(&more, true, false, Instant::now()));
    }

    #[test]
    fn motion_obeys_video_time_and_releases_the_previous_column() {
        let style = ChatFeed::default();
        let mut source = Source::new("Chat", SourceKind::ChatFeed(style.clone()), (1280, 720));
        source.set_rect((0., 0., 400., 300.));
        let mut feed = Feed::new(&style);
        let mut layers = Vec::new();
        let mut messages = Arc::new(twitch(1..20));
        feed.draw(&source, &style, true, &mut layers);
        settle(&mut feed, &messages, true);
        feed.draw(&source, &style, true, &mut layers);
        let before = layers.last().unwrap().y + layers.last().unwrap().h;
        messages = Arc::new(twitch(1..21));
        feed.update(&messages, true, true, Instant::now());
        settle(&mut feed, &messages, true);
        let start = feed.since;
        let mut last = before;
        for ms in [0, 0, 40, 90, 150, 150, 220, 300] {
            let tick = start + Duration::from_millis(ms);
            let frame = |feed: &mut Feed| {
                feed.update(&messages, true, false, tick);
                let mut layers = Vec::new();
                feed.draw(&source, &style, true, &mut layers);
                assert!(layers.iter().all(|l| l.y >= 0. && l.y + l.h <= 300.01));
                if ms == 150 {
                    assert!(layers.last().unwrap().fx.fade.is_some());
                }
                // Coordenada de la base de las filas que se quedan.
                let staying = layers.iter().max_by(|a, b| a.h.total_cmp(&b.h)).unwrap();
                assert_eq!(staying.opacity, 1.);
                staying.y + staying.h
            };
            let y = frame(&mut feed);
            assert_eq!(y, frame(&mut feed), "mismo tick, misma posición");
            assert!(y <= last + 0.001, "a los {ms} ms: {last} → {y}");
            last = y;
        }
        feed.update(&messages, true, false, start + Duration::from_secs(1));
        feed.draw(&source, &style, true, &mut layers);
        let old = std::rc::Rc::downgrade(feed.image.as_ref().unwrap());
        layers.clear();
        // La ráfaga ya ha expulsado del historial toda la columna anterior.
        messages = Arc::new(twitch(100..160));
        feed.update(&messages, true, true, start + Duration::from_secs(1));
        settle(&mut feed, &messages, true);
        let start = feed.since;
        feed.update(&messages, true, false, start + Duration::from_millis(200));
        feed.draw(&source, &style, true, &mut layers);
        assert_eq!(layers.len(), 2);
        let edge = |layer: &Layer| layer.y + layer.h * layer.fx.fade.unwrap().0;
        assert!((edge(&layers[0]) - edge(&layers[1])).abs() < 0.001);
        layers.clear();
        feed.update(&messages, true, false, start + Duration::from_secs(1));
        feed.draw(&source, &style, true, &mut layers);
        assert!(old.upgrade().is_none());
        assert_eq!(layers.len(), 1);
        assert!(!feed.moving && layers[0].fx.fade.is_none());
    }

    /// `MIDULIVE_CHAT_PNG=/carpeta cargo test -- --ignored chat_feed_png`: guarda cada estilo para verlo
    /// y mide lo que cuesta preparar la columna.
    #[test]
    #[ignore]
    fn chat_feed_png() {
        let dir = std::env::var("MIDULIVE_CHAT_PNG").expect("MIDULIVE_CHAT_PNG");
        for (name, preset) in ChatFeed::PRESETS {
            let style = ChatFeed::default().with_preset(preset);
            let column = objc2::rc::autoreleasepool(|_| build(style.clone(), (538, 648), &[], false, None, Vec::new(), None));
            platform::ci::write_png(column.buffer.as_ref().unwrap(), &format!("{dir}/{name}.png")).unwrap();
        }
        let style = ChatFeed::default();
        let text = "Este es un mensaje de longitud normal para medir cuánto cuesta prepararlo";
        let messages: Vec<_> = (1..60).map(|key| message(key, Platform::Twitch, text)).collect();
        let start = Instant::now();
        let mut column = next(None, &style, &messages[..30], true);
        println!("columna nueva ({} mensajes): {:?}", column.keys.len(), start.elapsed());
        let start = Instant::now();
        for end in 31..59 {
            column = next(Some(column), &style, &messages[..end], true);
        }
        println!("un mensaje más: {:?}", start.elapsed() / 28);
    }
}
