//! Utilidades comunes de las pruebas de la UI en ventana headless.

use super::main_view::Shell;
use crate::config::{Config, Destination, Platform};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, Pixels, Size, TestAppContext, Window, WindowBounds,
    WindowOptions, point, px,
};

/// Fuerza layout, prepaint y paint de un frame completo (detecta pánicos de render).
pub fn frame(window: &mut Window, cx: &mut App) {
    window.refresh();
    let _ = window.draw(cx);
}

/// Pinta frames de `handle` sin `refresh`: como en la app, se reutiliza lo que
/// no está sucio.
pub fn drawer(handle: AnyWindowHandle) -> impl Fn(&mut TestAppContext) {
    move |cx| {
        cx.update_window(handle, |_, window, cx| {
            let _ = window.draw(cx);
        })
        .unwrap()
    }
}

/// Perfil aislado (`tag` separa el directorio de cada grupo de pruebas): nunca
/// toca la configuración real ni abre dispositivos.
pub fn test_config(tag: &str) -> Config {
    let dir = std::env::temp_dir().join(format!("midulive-{tag}-{}", std::process::id()));
    crate::config::use_test_dir(dir);
    let mut config = Config::default();
    config.audio.mic_enabled = false;
    config.audio.system_enabled = false;
    config
}

/// Abre la ventana principal, de `size` y en el origen si se indica. No pinta
/// ningún frame: hay pruebas que preparan el estado antes del primero.
pub fn open_shell(cx: &mut TestAppContext, config: Config, size: Option<Size<Pixels>>) -> (AnyWindowHandle, Entity<Shell>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_reduce_motion(true);
    });
    let options = WindowOptions {
        window_bounds: size.map(|size| WindowBounds::Windowed(Bounds { origin: point(px(0.), px(0.)), size })),
        ..WindowOptions::default()
    };
    cx.update(|cx| gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Shell::new(config, window, cx))))
        .expect("open window")
}

/// Destino RTMP local que no responde: basta para que la emisión arranque.
pub fn local_dest() -> Destination {
    let mut dest = Destination::new(Platform::Custom);
    dest.server = "rtmp://127.0.0.1:9/live".into();
    dest.key = "prueba".into();
    dest.enabled = true;
    dest
}
