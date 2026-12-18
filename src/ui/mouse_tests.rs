//! Interacción real con el ratón: los eventos pasan por el hit-testing y el
//! despacho de GPUI, igual que en la app, sobre una ventana headless.

use super::main_view::HOLD_TO_TOGGLE;
use super::test_support::{frame, local_dest, open_shell, test_config};
use crate::config::{Canvas, Config, Source, SourceKind};
use gpui_kit::{
    AppContext as _, Bounds, Modifiers, MouseButton, Pixels, TestAppContext, VisualTestContext, point, px, size,
};

fn config_with_box() -> (Config, u64) {
    let mut config = test_config("mouse-test");
    let canvas = (config.video.width, config.video.height);
    let mut source = Source::new("Caja", SourceKind::Color { rgb: 0xFF0000 }, canvas);
    (source.x, source.y, source.w, source.h) = (200., 200., 480., 270.);
    let id = source.id;
    config.scenes[0].sources.push(source);
    (config, id)
}

/// Punto de pantalla correspondiente a una coordenada de lienzo.
fn on_screen(rect: Bounds<Pixels>, canvas: (u32, u32), x: f32, y: f32) -> gpui_kit::Point<Pixels> {
    let k = f32::from(rect.size.width) / canvas.0 as f32;
    point(rect.origin.x + px(x * k), rect.origin.y + px(y * k))
}

#[gpui_kit::test]
fn dragging_in_the_preview_selects_moves_and_resizes(cx: &mut TestAppContext) {
    let (config, id) = config_with_box();
    let canvas = (config.video.width, config.video.height);
    let (handle, shell) = open_shell(cx, config, Some(size(px(1320.), px(860.))));
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    // Dos frames: el primero registra la geometría del preview.
    for _ in 0..2 {
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    }
    let rect = shell.read_with(cx, |shell, cx| shell.preview_video_rect(cx)).expect("preview laid out");
    assert!(f32::from(rect.size.width) > 300., "el preview debe tener tamaño útil: {rect:?}");
    let k = canvas.0 as f32 / f32::from(rect.size.width); // px de lienzo por px de pantalla

    let mut cx = VisualTestContext::from_window(handle, cx);
    let none = Modifiers::default();

    // 1) Clic en vacío: nada seleccionado.
    cx.simulate_click(on_screen(rect, canvas, 1500., 900.), none);
    main.read_with(&cx, |m, _| assert_eq!(m.selected, None));

    // 2) Arrastrar la caja 80 px de pantalla a la derecha y 40 hacia abajo.
    let start = on_screen(rect, canvas, 440., 335.);
    let end = point(start.x + px(80.), start.y + px(40.));
    cx.simulate_mouse_down(start, MouseButton::Left, none);
    cx.simulate_mouse_move(end, Some(MouseButton::Left), none);
    cx.simulate_mouse_up(end, MouseButton::Left, none);
    main.read_with(&cx, |m, _| {
        assert_eq!(m.selected, Some(id), "el clic sobre la caja la selecciona");
        let s = m.source(id).unwrap();
        assert!((s.x - (200. + 80. * k)).abs() <= 2., "x = {}", s.x);
        assert!((s.y - (200. + 40. * k)).abs() <= 2., "y = {}", s.y);
        assert_eq!((s.w, s.h), (480., 270.), "mover no cambia el tamaño");
    });

    // 3) Tirador inferior derecho: agrandar manteniendo la proporción 16:9.
    let (x, y, w, h) = main.read_with(&cx, |m, _| {
        let s = m.source(id).unwrap();
        (s.x, s.y, s.w, s.h)
    });
    let corner = on_screen(rect, canvas, x + w, y + h);
    let dragged = point(corner.x + px(60.), corner.y + px(10.));
    cx.simulate_mouse_down(corner, MouseButton::Left, none);
    cx.simulate_mouse_move(dragged, Some(MouseButton::Left), none);
    cx.simulate_mouse_up(dragged, MouseButton::Left, none);
    main.read_with(&cx, |m, _| {
        let s = m.source(id).unwrap();
        assert!((s.w - (w + 60. * k)).abs() <= 2., "ancho = {}", s.w);
        assert!((s.w / s.h - 16. / 9.).abs() < 0.01, "proporción = {}", s.w / s.h);
        assert_eq!((s.x, s.y), (x, y), "la esquina opuesta queda fija");
    });

    // 4) Clic fuera de la caja: se deselecciona.
    cx.simulate_click(on_screen(rect, canvas, 1800., 1000.), none);
    main.read_with(&cx, |m, _| assert_eq!(m.selected, None));
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn stream_shortcut_starts_and_stops_the_broadcast(cx: &mut TestAppContext) {
    let (mut config, _) = config_with_box();
    config.video.width = 640;
    config.video.height = 360;
    // Destino local sin servidor: basta para comprobar que la emisión arranca y se detiene.
    config.destinations = vec![local_dest()];
    let (handle, shell) = open_shell(cx, config, None);
    cx.update(|cx| cx.bind_keys([gpui_kit::KeyBinding::new("cmd-shift-s", super::ToggleStream, None)]));
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();

    let mut cx = VisualTestContext::from_window(handle, cx);
    cx.simulate_keystrokes("cmd-shift-s");
    main.read_with(&cx, |m, _| assert!(m.engine.is_streaming(), "Ctrl+Mayús+S debe iniciar la transmisión"));
    cx.simulate_keystrokes("cmd-shift-s");
    main.read_with(&cx, |m, _| assert!(!m.engine.is_streaming(), "Ctrl+Mayús+S de nuevo la detiene"));
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn holding_the_stream_button_starts_and_stops_the_broadcast(cx: &mut TestAppContext) {
    let (mut config, _) = config_with_box();
    config.video.width = 640;
    config.video.height = 360;
    config.destinations = vec![local_dest()];
    let (handle, shell) = open_shell(cx, config, Some(size(px(1320.), px(860.))));
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();

    let mut cx = VisualTestContext::from_window(handle, cx);
    let button = cx.debug_bounds("toggle-stream").expect("el botón «Iniciar transmisión» está en pantalla");
    assert!(f32::from(button.size.width) > 100. && f32::from(button.size.height) > 24., "{button:?}");
    // Mantiene pulsado `held` y suelta.
    let hold = |cx: &mut VisualTestContext, at, held| {
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
        cx.executor().advance_clock(held);
        cx.run_until_parked();
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    };

    // Un clic, o soltar antes de tiempo, no inicia nada.
    cx.simulate_click(button.center(), Modifiers::default());
    hold(&mut cx, button.center(), HOLD_TO_TOGGLE / 2);
    main.read_with(&cx, |m, _| assert!(!m.engine.is_streaming(), "un clic no basta para emitir"));

    hold(&mut cx, button.center(), HOLD_TO_TOGGLE);
    main.read_with(&cx, |m, _| assert!(m.engine.is_streaming(), "mantener pulsado inicia la transmisión"));

    // El botón pasa a «Detener transmisión» en el mismo sitio: tampoco basta un clic.
    cx.update(|window, cx| frame(window, cx));
    let button = cx.debug_bounds("toggle-stream").expect("el botón sigue en pantalla");
    cx.simulate_click(button.center(), Modifiers::default());
    main.read_with(&cx, |m, _| assert!(m.engine.is_streaming(), "un clic no detiene la transmisión"));
    hold(&mut cx, button.center(), HOLD_TO_TOGGLE);
    main.read_with(&cx, |m, _| assert!(!m.engine.is_streaming(), "mantener pulsado la detiene"));
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

/// Una columna del panel que se reutiliza mientras el panel se rehace (p. ej.
/// el mezclador cuando cambian los destinos en directo) sigue respondiendo a
/// los clics: sus zonas activas se trasladan con ella.
#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn a_reused_dock_column_keeps_its_clicks(cx: &mut TestAppContext) {
    let (mut config, _) = config_with_box();
    config.audio.mic_device = Some("AppleUSBAudioEngine:Acme:Micro de prueba:0000:1".into());
    let menu_space = 32. * (crate::engine::devices::list_microphones().len() + 2) as f32;
    config.ui.dock_height = 268. + menu_space;
    let (handle, shell) = open_shell(cx, config, Some(size(px(1320.), px(860. + menu_space))));
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let mut cx = VisualTestContext::from_window(handle, cx);
    // Sin `refresh`: los frames normales reutilizan lo que no está sucio.
    let draw = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        })
    };
    draw(&mut cx);
    draw(&mut cx);
    let button = cx.debug_bounds("mixer-mic-device").expect("selector de micrófono en el mezclador");
    for _ in 0..3 {
        // Un frame que rehace el panel y otro que lo reutiliza entero.
        let before = shell.read_with(&cx, |shell, cx| shell.dock_panel_renders(cx));
        shell.update(&mut cx, |s, cx| s.notify_dock(cx));
        draw(&mut cx);
        draw(&mut cx);
        assert_eq!(shell.read_with(&cx, |shell, cx| shell.dock_panel_renders(cx)), before, "las columnas se reutilizan");
    }
    assert_eq!(cx.debug_bounds("mixer-mic-device"), Some(button), "en el mismo sitio");
    cx.simulate_click(button.center(), Modifiers::default());
    draw(&mut cx);
    draw(&mut cx);
    let first = point(button.origin.x + px(40.), button.origin.y + button.size.height + px(20.));
    cx.simulate_click(first, Modifiers::default());
    main.read_with(&cx, |m, _| assert_eq!(m.config.audio.mic_device, None, "el clic llega al menú del mezclador"));
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn choosing_the_microphone_from_the_mixer(cx: &mut TestAppContext) {
    // Micro desactivado (no se abre ningún dispositivo) y elegido uno que no está conectado.
    let (mut config, _) = config_with_box();
    config.audio.mic_device = Some("AppleUSBAudioEngine:Acme:Micro de prueba:0000:1".into());
    // El menú se desplaza para caber en la ventana. Deja sitio bajo el botón
    // también en equipos con varios micrófonos físicos o virtuales.
    let menu_space = 32. * (crate::engine::devices::list_microphones().len() + 2) as f32;
    config.ui.dock_height = 268. + menu_space;
    let (handle, shell) = open_shell(cx, config, Some(size(px(1320.), px(860. + menu_space))));
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let mut cx = VisualTestContext::from_window(handle, cx);
    let draw = |cx: &mut VisualTestContext| cx.update(|window, cx| frame(window, cx));
    draw(&mut cx);
    draw(&mut cx);
    let button = cx.debug_bounds("mixer-mic-device").expect("selector de micrófono en el mezclador");
    cx.simulate_click(button.center(), Modifiers::default());
    draw(&mut cx);
    draw(&mut cx);
    // La primera opción del menú (justo debajo del botón) es siempre «Predeterminado del sistema».
    let first = point(button.origin.x + px(40.), button.origin.y + button.size.height + px(20.));
    cx.simulate_click(first, Modifiers::default());
    main.read_with(&cx, |m, _| assert_eq!(m.config.audio.mic_device, None, "el clic elige el predeterminado"));
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn dragging_the_dock_edge_changes_its_height(cx: &mut TestAppContext) {
    let (config, _) = config_with_box();
    let (handle, shell) = open_shell(cx, config, Some(size(px(1320.), px(860.))));
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let mut cx = VisualTestContext::from_window(handle, cx);
    let draw = |cx: &mut VisualTestContext| cx.update(|window, cx| frame(window, cx));
    let height = |cx: &mut VisualTestContext| main.read_with(cx, |m, _| m.config.ui.dock_height);
    draw(&mut cx);
    let window_h = cx.update(|window, _| f32::from(window.viewport_size().height));
    let none = Modifiers::default();
    // Borde superior del panel inferior: 268 px de paneles + 28 de barra de estado.
    let drag = |cx: &mut VisualTestContext, from: f32, to: f32| {
        let x = px(600.);
        cx.simulate_mouse_down(point(x, px(from)), MouseButton::Left, none);
        cx.simulate_mouse_move(point(x, px(from - 4.)), Some(MouseButton::Left), none);
        cx.simulate_mouse_move(point(x, px(to)), Some(MouseButton::Left), none);
        cx.simulate_mouse_up(point(x, px(to)), MouseButton::Left, none);
        draw(cx);
    };
    let edge = window_h - 268. - 28.;

    // Subir el borde 100 px agranda el panel 100 px.
    drag(&mut cx, edge, edge - 100.);
    assert_eq!(height(&mut cx), 368.);

    // No baja del mínimo.
    drag(&mut cx, edge - 100., window_h - 10.);
    assert_eq!(height(&mut cx), 160.);

    // Ni deja el preview sin sitio.
    drag(&mut cx, window_h - 160. - 28., 0.);
    assert_eq!(height(&mut cx), window_h - 40. - 28. - 140.);

    // Doble clic: altura por defecto.
    let edge = point(px(600.), px(140. + 40.));
    cx.simulate_event(gpui_kit::MouseDownEvent { position: edge, button: MouseButton::Left, modifiers: none, click_count: 1, first_mouse: false });
    cx.simulate_event(gpui_kit::MouseUpEvent { position: edge, button: MouseButton::Left, modifiers: none, click_count: 1 });
    cx.simulate_event(gpui_kit::MouseDownEvent { position: edge, button: MouseButton::Left, modifiers: none, click_count: 2, first_mouse: false });
    cx.simulate_event(gpui_kit::MouseUpEvent { position: edge, button: MouseButton::Left, modifiers: none, click_count: 2 });
    assert_eq!(height(&mut cx), 0.);
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

/// Con los dos lienzos a la vista van uno al lado del otro, a la misma altura,
/// y un clic en cualquiera de ellos lo convierte en el que se edita.
#[gpui_kit::test]
fn clicking_a_canvas_in_the_preview_edits_it(cx: &mut TestAppContext) {
    let (mut config, _) = config_with_box();
    config.vertical.enabled = true;
    let (handle, shell) = open_shell(cx, config, Some(size(px(1320.), px(860.))));
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    for _ in 0..2 {
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    }
    let rect = |canvas| shell.read_with(cx, |shell, cx| shell.preview_canvas_rect(canvas, cx)).expect("lienzo visible");
    let (horizontal, vertical) = (rect(Canvas::Main), rect(Canvas::Vertical));
    assert_eq!(horizontal.size.height, vertical.size.height, "misma altura");
    assert!(horizontal.right() < vertical.left(), "uno al lado del otro: {horizontal:?} {vertical:?}");
    let aspect = |r: Bounds<Pixels>| f32::from(r.size.width) / f32::from(r.size.height);
    assert!((aspect(horizontal) - 16. / 9.).abs() < 0.01 && (aspect(vertical) - 9. / 16.).abs() < 0.01);

    let mut cx = VisualTestContext::from_window(handle, cx);
    cx.simulate_click(vertical.center(), Modifiers::default());
    main.read_with(&cx, |m, _| assert_eq!(m.editing_canvas(), Canvas::Vertical));
    cx.simulate_click(horizontal.center(), Modifiers::default());
    main.read_with(&cx, |m, _| assert_eq!(m.editing_canvas(), Canvas::Main));
}
