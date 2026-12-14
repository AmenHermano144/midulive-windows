//! Coste de CPU de cada repintado de la ventana (layout, prepaint y paint, sin
//! GPU) en los casos frecuentes: frames del preview, vúmetros y el tick de cada
//! segundo en directo, con y sin diálogos abiertos.
//!
//! `cargo test --release ui_frame_costs -- --ignored --nocapture`

use super::open_shell;
use crate::config::{Platform, Scene, Source, SourceKind};
use crate::ui::{dialogs, gpu, settings};
use gpui_kit::component::WindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::time::Instant;

#[gpui_kit::test]
#[ignore = "medición de rendimiento"]
fn ui_frame_costs(cx: &mut TestAppContext) {
    let mut config = super::test_config();
    let canvas = (config.video.width, config.video.height);
    // Un perfil grande: 8 escenas de 10 fuentes y todos los destinos con clave
    // (`BENCH_SCENES` y `BENCH_SOURCES` lo cambian).
    let scenes: u32 = std::env::var("BENCH_SCENES").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
    let sources: u32 = std::env::var("BENCH_SOURCES").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    config.scenes.clear();
    for s in 0..scenes.max(1) {
        let mut scene = Scene::new(format!("Escena {s}"));
        for i in 0..sources {
            let kind = if i % 2 == 0 {
                SourceKind::Color { rgb: 0x101010 * i }
            } else {
                SourceKind::Text { text: format!("Texto {i}"), size: 48., rgb: 0xFFFFFF }
            };
            let mut source = Source::new(format!("Fuente {i}"), kind, canvas);
            (source.x, source.y, source.w, source.h) = (i as f32 * 40., i as f32 * 30., 400., 120.);
            scene.sources.push(source);
        }
        config.scenes.push(scene);
    }
    config.active_scene = config.scenes[0].id;
    for dest in &mut config.destinations {
        if dest.server.is_empty() {
            dest.server = "rtmp://127.0.0.1:9/live".into();
        }
        dest.key = "clave".into();
    }
    assert!(config.destinations.iter().any(|d| d.platform == Platform::Twitch));
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |s, _| s.main().clone());
    let meters = shell.read_with(cx, |s, _| s.dock_meters());
    let draw = super::drawer(handle);
    // `BENCH_N` y `BENCH_ONLY` (prefijo de la etiqueta) permiten perfilar un caso con `sample`.
    let n: u32 = std::env::var("BENCH_N").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    let only = std::env::var("BENCH_ONLY").ok();
    let measure = |label: &str, cx: &mut TestAppContext, step: &dyn Fn(&mut TestAppContext)| {
        if only.as_deref().is_some_and(|only| !label.starts_with(only)) {
            return;
        }
        for _ in 0..20 {
            step(cx);
            draw(cx);
        }
        let start = Instant::now();
        for _ in 0..n {
            step(cx);
            draw(cx);
        }
        let us = start.elapsed().as_secs_f64() * 1e6 / f64::from(n);
        println!("{label:<40} {us:>8.1} µs/frame");
    };
    let preview = |cx: &mut TestAppContext| shell.update(cx, |s, cx| s.notify_preview(cx));
    measure("frame del preview", cx, &preview);
    measure("vúmetros", cx, &|cx| meters.update(cx, |_, cx| cx.notify()));
    measure("cambio de la app (tick en directo)", cx, &|cx| main.update(cx, |_, cx| cx.notify()));
    measure("tick de 1 s (reposo)", cx, &|cx| main.update(cx, |m, cx| m.tick(cx)));

    let source = main.read_with(cx, |m, _| m.config.active_scene().sources[1].id);
    cx.update_window(handle, |_, window, cx| main.update(cx, |m, cx| dialogs::edit_source(m, source, window, cx)))
        .unwrap();
    measure("preview + editor de fuente abierto", cx, &preview);
    cx.update_window(handle, |_, window, cx| window.close_dialog(cx)).unwrap();

    cx.update_window(handle, |_, window, cx| gpu::open(main.clone(), window, cx)).unwrap();
    measure("preview + diálogo de GPU abierto", cx, &preview);
    cx.update_window(handle, |_, window, cx| window.close_dialog(cx)).unwrap();

    cx.update_window(handle, |_, window, cx| main.update(cx, |m, cx| settings::open_tab(m, 1, window, cx)))
        .unwrap();
    measure("preview + ajustes (emisión) abiertos", cx, &preview);
    cx.update_window(handle, |_, window, cx| window.close_dialog(cx)).unwrap();

    // En directo (a un servidor que no responde: el destino reintenta).
    main.update(cx, |m, _| {
        let dest = m.config.destinations.iter_mut().find(|d| d.platform == Platform::Instagram).unwrap();
        dest.server = "rtmp://127.0.0.1:9/live".into();
        dest.enabled = true;
        m.engine.start_stream(&m.config).unwrap();
    });
    measure("tick de 1 s (en directo)", cx, &|cx| main.update(cx, |m, cx| m.tick(cx)));
    main.update(cx, |m, _| m.engine.shutdown());
}
