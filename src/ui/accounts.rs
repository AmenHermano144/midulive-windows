//! Lo común a las cuentas de Twitch y YouTube en la interfaz.

use super::main_view::MainView;
use super::palette;
use super::twitch::lucide;
use crate::i18n::tr;
use anyhow::anyhow;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Ejecuta `f` en un hilo propio llamado `name` (las peticiones HTTP bloquean)
/// y espera su resultado.
pub(super) async fn blocking_named<T: Send + 'static>(
    name: &'static str,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new().name(name.into()).spawn(move || {
        let _ = tx.send_blocking(f());
    })?;
    rx.recv().await.map_err(|_| anyhow!(tr("La petición se interrumpió", "The request was interrupted")))?
}

/// Aviso para `set_on_refresh`: guarda en la configuración los tokens que
/// renueva un hilo de fondo mientras `alive` diga que la sesión es la misma.
/// Se guardan enseguida porque en Twitch el refresh token sólo vale una vez.
pub(super) fn store_refreshes<T: 'static>(
    cx: &mut Context<T>,
    alive: impl Fn(&T) -> bool + 'static,
    store: fn(&T, &mut App, String, String),
) -> impl Fn(String, String) + Send + Sync + 'static {
    let (refresh_tx, refresh_rx) = async_channel::bounded::<(String, String)>(8);
    cx.spawn(async move |this, cx| {
        while let Ok((access, refresh)) = refresh_rx.recv().await {
            let stored = this
                .update(cx, |this, cx| {
                    if !alive(this) {
                        return false;
                    }
                    store(this, cx, access, refresh);
                    true
                })
                .unwrap_or(false);
            if !stored {
                break;
            }
        }
    })
    .detach();
    move |access, refresh| {
        let _ = refresh_tx.try_send((access, refresh));
    }
}

/// Espera `task` y entrega su resultado al panel sólo si `alive` sigue siendo
/// cierto: lo que llega de una sesión anterior se descarta.
pub(super) fn spawn_guarded<T: 'static, R: 'static>(
    cx: &mut Context<T>,
    task: impl Future<Output = R> + 'static,
    alive: impl FnOnce(&T) -> bool + 'static,
    done: impl FnOnce(&mut T, R, &mut Context<T>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let result = task.await;
        this.update(cx, |this, cx| {
            if alive(this) {
                done(this, result, cx);
            }
        })
        .ok();
    })
    .detach();
}

// ----- Ajustes → Emisión: bloques «Conectar con …» -----

fn status_box(color: Hsla, cx: &App) -> Div {
    h_flex().gap_2().px_3().py_2().rounded(cx.theme().radius).bg(color.opacity(0.1))
}

/// Acción de un botón sobre la cuenta (conectar, cancelar, desconectar…).
pub(super) fn on_click<T: 'static>(
    entity: &Entity<T>,
    f: fn(&mut T, &mut Context<T>),
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |_, _, cx| entity.update(cx, |t, cx| f(t, cx))
}

/// Estado de la cuenta conectada: punto de color, título y detalle. Cada
/// cuenta añade detrás sus botones.
pub(super) fn account_row(color: Hsla, title: impl IntoElement, detail: impl IntoElement, cx: &App) -> Div {
    status_box(color, cx)
        .child(div().flex_none().size(px(8.)).rounded_full().bg(color))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_sm().font_semibold().child(title))
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child(detail)),
        )
}

/// Abre el panel lateral, donde están el chat y la información del stream.
pub(super) fn show_panel_button(id: &'static str, tooltip: &'static str, main: &Entity<MainView>) -> Button {
    let main = main.clone();
    Button::new(id).ghost().small().icon(lucide("panel-right")).tooltip(tooltip).on_click(move |_, _, cx| {
        main.update(cx, |m, cx| {
            m.config.ui.twitch_panel = true;
            m.settings_changed(cx);
        })
    })
}

/// Botón de conectar con su explicación y, si el último intento falló, el error.
pub(super) fn connect_prompt(button: Button, hint: impl IntoElement, error: Option<String>) -> AnyElement {
    v_flex()
        .gap_1p5()
        .child(h_flex().gap_3().child(button).child(hint))
        .when_some(error, |el, error| el.child(div().text_xs().text_color(palette::live()).child(error)))
        .into_any_element()
}

/// Recuadro mientras se autoriza en el navegador; cada cuenta añade debajo sus botones.
pub(super) fn waiting_box(message: &'static str, cx: &App) -> Div {
    v_flex()
        .gap_2()
        .px_3()
        .py_2p5()
        .rounded(cx.theme().radius)
        .bg(palette::accent().opacity(0.1))
        .child(div().text_sm().child(message))
}

/// Autorizado: falta leer el canal y la clave de emisión.
pub(super) fn finishing_box(cx: &App) -> Div {
    status_box(palette::accent(), cx).child(div().text_sm().child(tr(
        "Autorizado. Obteniendo tu canal y la clave de emisión…",
        "Authorized. Getting your channel and stream key…",
    )))
}
