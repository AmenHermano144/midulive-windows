//! Fuente «Alertas de Twitch»: suscripciones y regalos.
//!
//! Sus capas no entran en la salida común del lienzo: `compose_at` las aparta y
//! el bucle de render las pone encima de una copia del frame que sólo reciben
//! los codificadores de Twitch (y el preview, donde la interfaz las marca).

use super::*;
use crate::config::{TwitchAlert, TwitchAlertEvent, TwitchAlertStyle};
use platform::consts::NSFontDescriptorSystemDesignMonospaced;
use std::sync::Arc;
use std::time::Instant;

const ALERT_ENTRANCE: std::time::Duration = std::time::Duration::from_millis(700);
const ALERT_EXIT: std::time::Duration = std::time::Duration::from_millis(300);

impl ChatPose {
    fn alert_entrance(elapsed: std::time::Duration) -> Self {
        const STIFFNESS: f32 = 8.0;
        let t = elapsed.as_secs_f32() / ALERT_ENTRANCE.as_secs_f32();
        if t >= 1.0 {
            return Self::RESTED;
        }
        let spring = |t: f32| (1.0 + STIFFNESS * t) * (-STIFFNESS * t).exp();
        Self { drop: (spring(t) - spring(1.0)) / (1.0 - spring(1.0)), opacity: super::super::core::ease(t * 3.0) }
    }

    /// Baja y se desvanece desde donde estuviera; `None` cuando ya se ha ido.
    fn leaving(self, elapsed: std::time::Duration) -> Option<Self> {
        let t = elapsed.as_secs_f32() / ALERT_EXIT.as_secs_f32();
        (t < 1.0).then(|| Self { drop: self.drop + (1.0 - self.drop) * t * t, opacity: self.opacity * (1.0 - super::super::core::ease(t)) })
    }
}

/// La alerta que se ve y su animación.
#[derive(Default)]
pub(super) struct Shown {
    current: Option<Arc<TwitchAlert>>,
    /// Cuándo empieza a entrar (al acabar de irse la anterior).
    since: Option<Instant>,
    /// La que se está yendo, desde cuándo y dónde estaba.
    leaving: Option<(Arc<TwitchAlert>, Instant, ChatPose)>,
    /// Queda por componer el estado final reposado (ya dentro o ya fuera).
    pub(super) settling: bool,
}

impl Shown {
    fn entrance(&self, clock: Instant) -> ChatPose {
        self.since.map_or(ChatPose::RESTED, |since| ChatPose::alert_entrance(clock.saturating_duration_since(since)))
    }

    /// La que toca pintar y dónde: la que se va o, en cuanto deja el sitio, la actual.
    fn shown(&self, clock: Instant) -> Option<(Arc<TwitchAlert>, ChatPose)> {
        if let Some((alert, since, from)) = &self.leaving
            && let Some(pose) = from.leaving(clock.saturating_duration_since(*since))
        {
            return Some((alert.clone(), pose));
        }
        self.current.as_ref().map(|alert| (alert.clone(), self.entrance(clock)))
    }

    pub(super) fn animating(&self, clock: Instant) -> bool {
        match &self.current {
            Some(_) => self.since.is_some_and(|since| clock < since + ALERT_ENTRANCE),
            None => self.leaving.as_ref().is_some_and(|(_, since, _)| clock < *since + ALERT_EXIT),
        }
    }

    fn set(&mut self, alert: Option<Arc<TwitchAlert>>, clock: Instant) {
        if self.current == alert {
            return;
        }
        // La misma alerta con su foto ya descargada no vuelve a entrar.
        let same = matches!((&self.current, &alert), (Some(old), Some(new)) if old.key == new.key);
        if !same {
            let pose = self.entrance(clock);
            if let Some(old) = self.current.take().filter(|_| pose.opacity > 0.0) {
                self.leaving = Some((old, clock, pose));
            }
            let free = self.leaving.as_ref().map_or(clock, |(_, since, _)| clock.max(*since + ALERT_EXIT));
            self.since = alert.is_some().then_some(free);
            self.settling = true;
        }
        self.current = alert;
    }
}

/// Capas que sólo van a Twitch, para ponerlas encima del frame común.
pub struct TwitchLayers {
    pub layers: Vec<Layer>,
    /// Es una prueba del editor: sólo para el preview.
    pub preview_only: bool,
}

impl Compositor {
    /// Muestra (o quita) una alerta en las fuentes «Alertas de Twitch».
    pub fn set_twitch_alert(&mut self, alert: Option<Arc<TwitchAlert>>) {
        self.alert.set(alert, self.clock);
    }

    /// Las capas de Twitch del último `compose` (y las olvida).
    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        let layers = std::mem::take(&mut self.twitch_layers);
        let preview_only = std::mem::take(&mut self.twitch_preview_only);
        (!layers.is_empty()).then_some(TwitchLayers { layers, preview_only })
    }

    pub fn recycle_alert_layers(&mut self, mut layers: Vec<Layer>) {
        layers.clear();
        self.twitch_layers = layers;
    }

    /// Sólo para un programa que alimenta exclusivamente a Twitch. Las
    /// pruebas se siguen dibujando en una copia privada para el preview.
    pub fn append_live_alert(&mut self, layers: &mut Vec<Layer>) {
        if !self.twitch_preview_only {
            layers.append(&mut self.twitch_layers);
        }
    }

    /// Hay una alerta que pintar (o que se está yendo).
    pub fn needs_alert_variant(&self, twitch_only: bool) -> bool {
        self.alert.shown(self.clock).is_some_and(|(alert, _)| !twitch_only || alert.test)
    }

    pub(super) fn compose_twitch_alerts(&mut self, source: &Source, style: &TwitchAlertStyle) {
        let shown = self.alert.shown(self.clock).filter(|(alert, _)| alert.test || style.shows(alert.event));
        let Some((alert, pose)) = shown else {
            // Ya se ha ido (o no había): sobra su tarjeta.
            self.cache.borrow_mut().remove(&source.id);
            return;
        };
        let wrap = source.w.max(160.0);
        let drawing = Instant::now();
        let mut drawn = false;
        let image = self.cached(source, ImageDetail::TwitchAlert(alert.clone(), wrap), |this| {
            drawn = true;
            appkit_text(|| this.rasterize_card_pooled(&alert_card(&alert, style, wrap)?))
        });
        // Lo que tarda en dibujarse no se descuenta de su entrada: no la empieza a saltos.
        if drawn && let Some(since) = &mut self.alert.since {
            *since += drawing.elapsed();
        }
        let Some(frame) = image else { return };
        let (iw, ih) = (frame.buffer.width() as f32, frame.buffer.height() as f32);
        if iw < 1.0 || ih < 1.0 {
            return;
        }
        self.note_size(source.id, (iw, ih));
        // Centrada en su rectángulo; si no cabe, se reduce.
        let fit = (source.w / iw).min(source.h / ih).min(1.0);
        let (w, h) = (iw * fit, ih * fit);
        let x = source.x + (source.w - w) / 2.0;
        let y = source.y + (source.h - h) / 2.0 + pose.drop * (h * 0.4).clamp(16.0, 64.0);
        let opacity = source.opacity * pose.opacity;
        let size = style.size.clamp(8.0, 400.0) * fit;
        let shadow_opacity = opacity * style.bg_opacity.clamp(0.0, 1.0);
        push_card(&mut self.twitch_layers, frame, (x, y, w, h), size, opacity, shadow_opacity);
        self.twitch_preview_only |= alert.test;
    }
}

fn alert_font(font: CountdownFont, size: f64, weight: f64) -> Retained<NSFont> {
    let base = NSFont::systemFontOfSize_weight(size, weight);
    let design = match font {
        CountdownFont::System => return base,
        CountdownFont::Mono => NSFontDescriptorSystemDesignMonospaced(),
        CountdownFont::Rounded => NSFontDescriptorSystemDesignRounded(),
        CountdownFont::Serif => NSFontDescriptorSystemDesignSerif(),
    };
    let Some(descriptor) = base.fontDescriptor().fontDescriptorWithDesign(design) else { return base };
    NSFont::fontWithDescriptor_size(&descriptor, size).unwrap_or(base)
}

/// Tarjeta de la alerta: la foto del autor (o un círculo de su color con su
/// inicial), su nombre y qué ha hecho, y debajo su mensaje partido en líneas de
/// como mucho `max_width` píxeles.
fn alert_card(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0) as f64;
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.9).round();
    let (beside, below) = ((size * 0.45).round(), (size * 0.4).round());
    let name_font = alert_font(style.font, size, NSFontWeightBold());
    let title_font = alert_font(style.font, size * 0.62, NSFontWeightSemibold());
    let text_size = size * 0.72;
    let text_font = alert_font(style.font, text_size, NSFontWeightMedium());
    let initial_font = NSFont::boldSystemFontOfSize(size * 0.95);
    let name = text_block(alert.name.trim(), &name_font, style.rgb)?;
    let icon = match alert.event {
        TwitchAlertEvent::Subscription | TwitchAlertEvent::Resubscription => "⭐",
        TwitchAlertEvent::Gift => "🎁",
    };
    let title = text_block(&format!("{icon} {}", alert.title.trim()), &title_font, style.rgb);
    let dims = |block: &TextBlock| (block.extent.size.width.ceil(), block.extent.size.height.ceil());
    let (name_w, name_h) = dims(&name);
    let (title_w, title_h) = title.as_ref().map_or((0.0, 0.0), dims);
    let header_h = avatar.max(name_h + title_h);
    let header_w = avatar + beside + name_w.max(title_w);
    let (text, emotes) = if style.message { rich_text(&alert.text, &alert.emotes) } else { Default::default() };
    let inner = (max_width as f64 - pad_x * 2.0).max(size * 4.0);
    let lines = chat_lines(&text, text_size, inner, 0.0, |text| text_block(text, &text_font, style.rgb));
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f64::max);
    let lines_h: f64 = lines.iter().map(|line| line.height).sum();
    let spacing = if lines.is_empty() { 0.0 } else { below };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    // Se coloca de arriba abajo; el origen de la tarjeta está abajo.
    let at = |x: f64, top: f64, height: f64| CGPoint::new(x, h - top - height);
    let alpha = style.bg_opacity.clamp(0.0, 1.0) as f64;
    let mut fills = vec![Fill::whole((w, h), style.bg_rgb, alpha, size * CHAT_RADIUS)];
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
    let circle = CGRect::new(at(pad_x, circle_top, avatar), CGSize::new(avatar, avatar));
    fills.push(Fill { rect: circle, rgb: alert.color, alpha: 1.0, radius: avatar / 2.0 });
    if let Some(image) = alert.avatar.as_deref().and_then(platform::cg::decode_image) {
        images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
    } else if let Some(letter) = chat_initial(&alert.name).and_then(|c| text_block(&c, &initial_font, CHAT_BACKGROUND)) {
        let (lw, lh) = dims(&letter);
        let origin = at(pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round(), lh);
        texts.push((letter, origin));
    }
    // Nombre y título, juntos y centrados junto al círculo.
    let left = pad_x + avatar + beside;
    let top = pad_y + ((header_h - name_h - title_h) / 2.0).round();
    texts.push((name, at(left, top, name_h)));
    if let Some(title) = title {
        texts.push((title, at(left, top + name_h, title_h)));
    }
    let mut card = Card { size: (w, h), fills, images, texts, shadow: 0.0 };
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}

/// Tamaño de la tarjeta de una alerta (para pruebas).
#[cfg(test)]
pub fn alert_size(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<(f32, f32)> {
    appkit_text(|| alert_card(alert, style, max_width).map(|card| card.pixel_size()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Scene;
    use std::time::Duration;

    fn alert(key: u64) -> Arc<TwitchAlert> {
        Arc::new(TwitchAlert {
            key,
            name: "midudev".into(),
            color: 0xFF4500,
            title: "Suscripción de nivel 1 · 5 meses".into(),
            text: "¡Gracias por los directos!".into(),
            ..Default::default()
        })
    }

    fn scene() -> Scene {
        let mut scene = Scene::new("Prueba");
        scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0x202020 }, (1920, 1080)));
        let kind = SourceKind::TwitchAlerts(TwitchAlertStyle::default());
        scene.sources.push(Source::new("Alertas", kind, (1920, 1080)));
        scene
    }

    #[test]
    fn alerts_stay_out_of_the_common_frame() {
        objc2::rc::autoreleasepool(|_| {
            let mut comp = Compositor::new(MetalResources::prepare().unwrap());
            comp.set_canvas(1920, 1080);
            let scene = scene();
            let start = Instant::now();
            comp.set_clock(start);
            assert_eq!(comp.compose(&scene, |_| None).len(), 1, "sin alerta, sólo el color");
            assert!(comp.take_twitch_layers().is_none());

            comp.set_twitch_alert(Some(alert(1)));
            assert!(comp.animating(), "entra animada");
            comp.set_clock(start + Duration::from_secs(1));
            let layers = comp.compose(&scene, |_| None);
            assert_eq!(layers.len(), 1, "la alerta no entra en el frame común");
            let twitch = comp.take_twitch_layers().expect("capas de Twitch");
            assert_eq!(twitch.layers.len(), 2, "sombra y tarjeta");
            assert!(!twitch.preview_only);
            assert!(comp.take_twitch_layers().is_none(), "se toman una vez");

            // Se renderiza encima de la salida común, como en el bucle de render.
            let out = comp.render(&layers, Target::Program).unwrap();
            let mut variant = vec![comp.full_layer(out, 1.0)];
            variant.extend(twitch.layers);
            assert!(comp.render(&variant, Target::Program).is_some());

            let mut exclusive = comp.compose(&scene, |_| None);
            assert!(!comp.needs_alert_variant(true));
            comp.append_live_alert(&mut exclusive);
            assert_eq!(exclusive.len(), 3);
            assert!(comp.take_twitch_layers().is_none());
            assert!(comp.render(&exclusive, Target::Program).is_some());

            // Al quitarla sale animada y después ya no se pinta.
            comp.set_twitch_alert(None);
            assert!(comp.needs_alert_variant(false));
            comp.set_clock(start + Duration::from_secs(3));
            comp.compose(&scene, |_| None);
            assert!(comp.take_twitch_layers().is_none());
            assert!(!comp.needs_alert_variant(false));
        });
    }

    #[test]
    fn test_alerts_are_preview_only_and_ignore_the_filters() {
        objc2::rc::autoreleasepool(|_| {
            let mut comp = Compositor::new(MetalResources::prepare().unwrap());
            comp.set_canvas(1920, 1080);
            let mut scene = scene();
            let SourceKind::TwitchAlerts(style) = &mut scene.sources[1].kind else { unreachable!() };
            style.subscriptions = false;
            let start = Instant::now();
            comp.set_clock(start);
            comp.set_twitch_alert(Some(alert(1)));
            comp.set_clock(start + Duration::from_secs(1));
            comp.compose(&scene, |_| None);
            assert!(comp.take_twitch_layers().is_none(), "esta fuente no muestra suscripciones");

            comp.set_twitch_alert(Some(Arc::new(TwitchAlert { test: true, ..(*alert(2)).clone() })));
            comp.set_clock(start + Duration::from_secs(2));
            let mut exclusive = comp.compose(&scene, |_| None);
            assert!(comp.needs_alert_variant(true));
            comp.append_live_alert(&mut exclusive);
            assert_eq!(exclusive.len(), 1, "la prueba no entra ni en el programa exclusivo");
            assert!(comp.take_twitch_layers().expect("la prueba sí se ve").preview_only);
        });
    }

    #[test]
    fn card_grows_with_the_message() {
        let style = TwitchAlertStyle::default();
        let (w, h) = alert_size(&alert(1), &style, 800.0).expect("tarjeta");
        assert!(w > 200.0 && w <= 800.0, "{w}");
        let quiet = TwitchAlertStyle { message: false, ..style.clone() };
        let (_, short) = alert_size(&alert(1), &quiet, 800.0).unwrap();
        assert!(short < h, "sin mensaje es más baja: {short} vs {h}");
        let long = TwitchAlert { text: "Un mensaje muy largo que no cabe en una sola línea de la tarjeta de la alerta".repeat(2), ..(*alert(1)).clone() };
        let (lw, lh) = alert_size(&long, &style, 800.0).unwrap();
        assert!(lw <= 800.0 && lh > h, "se parte en líneas: {lw}×{lh}");
    }
}
