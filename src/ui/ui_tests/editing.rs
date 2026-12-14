//! Deshacer y rehacer, copiar y pegar, y columnas redimensionables del panel inferior.

use super::{frame, open, test_config};
use crate::config::{MouseAction, MouseBinding, SourceKind};
use crate::ui::test_support;
use gpui_kit::{AppContext as _, TestAppContext, px, size};

#[gpui_kit::test]
fn undo_and_redo_canvas_scene_and_source_edits(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    main.update(cx, |m, cx| {
        let first = m.config.active_scene;
        assert!(!m.can_undo());
        let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0x112233 }, cx);
        m.fit_to_canvas(id, cx); // Parte de «añadir»: no es un paso aparte.
        m.test_drag((960., 540.), (1060., 640.), false, cx);
        m.source_mut(id).unwrap().visible = false;
        m.scene_changed(cx);

        m.undo(cx);
        assert!(m.source(id).unwrap().visible);
        m.undo(cx);
        assert_eq!(m.source(id).unwrap().x, 0., "deshace el arrastre en el lienzo");
        assert_eq!(m.selected, Some(id), "selecciona lo que ha cambiado");
        m.undo(cx);
        assert!(m.source(id).is_none(), "deshace añadir la fuente");
        assert!(!m.can_undo());

        m.redo(cx);
        m.redo(cx);
        m.redo(cx);
        assert!(!m.can_redo());
        let s = m.source(id).unwrap();
        assert_eq!((s.x, s.visible), (100., false));

        // Escenas: crear y renombrar.
        m.add_scene(cx);
        let second = m.config.active_scene;
        m.rename_scene("Pantalla completa".into(), cx);
        m.undo(cx);
        assert_eq!(m.config.active_scene().name, "Escena 2");
        m.undo(cx);
        assert_eq!(m.config.scenes.len(), 1);
        assert_eq!(m.config.active_scene, first, "vuelve a la escena que había");
        m.redo(cx);
        assert_eq!(m.config.active_scene, second);
    });
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
}

#[gpui_kit::test]
fn copy_and_paste_sources_and_scenes(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| {
            let first = m.config.active_scene;
            let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0x112233 }, cx);
            assert!(!m.has_clip());

            m.copy_source(id, window, cx);
            m.paste(cx);
            let sources = &m.config.active_scene().sources;
            assert_eq!(sources.len(), 2);
            let copy = &sources[1];
            assert_ne!(copy.id, id);
            assert_eq!(copy.name, "Color (copia)");
            assert_eq!((copy.x, copy.y), (24., 24.), "desplazada para que se vea");
            assert_eq!(m.selected, Some(copy.id));
            let original_ids = [id, copy.id];

            m.copy_scene(first, window, cx);
            m.paste(cx);
            assert_eq!(m.config.scenes.len(), 2);
            assert_ne!(m.config.active_scene, first);
            let pasted = m.config.active_scene();
            assert_eq!(pasted.name, "Escena (copia)");
            assert_eq!(pasted.sources.len(), 2);
            assert!(pasted.sources.iter().all(|s| !original_ids.contains(&s.id)), "ids nuevos");
            assert_ne!(pasted.sources[0].id, pasted.sources[1].id);

            // Pegar también se deshace.
            m.undo(cx);
            assert_eq!(m.config.scenes.len(), 1);
            assert_eq!(m.config.active_scene, first);
            m.undo(cx);
            assert_eq!(m.config.active_scene().sources.len(), 1);
        });
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
}

#[gpui_kit::test]
fn dock_columns_resize_and_are_remembered(cx: &mut TestAppContext) {
    let mut config = test_config();
    config.ui.dock_columns = vec![260., 300., 300., 300., 220.];
    let (handle, shell) = test_support::open_shell(cx, config, Some(size(px(1320.), px(860.))));
    for _ in 0..2 {
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    }
    let (main, columns) = shell.read_with(cx, |shell, cx| (shell.main().clone(), shell.dock_columns(cx)));

    // Se restauran los anchos guardados: las columnas fijas tal cual y el resto llena la ventana.
    let sizes: Vec<f32> = columns.read_with(cx, |c, _| c.sizes().iter().map(|w| f32::from(*w)).collect());
    assert_eq!(sizes.len(), 5);
    assert_eq!((sizes[0], sizes[4]), (260., 220.), "{sizes:?}");
    assert!((sizes.iter().sum::<f32>() - (1320. - 8.)).abs() <= 1., "{sizes:?}");
    assert!((sizes[1] - sizes[2]).abs() <= 1. && (sizes[2] - sizes[3]).abs() <= 1., "{sizes:?}");

    // Arrastrar un divisor guarda los anchos; los mínimos se respetan.
    cx.update_window(handle, |_, window, cx| {
        columns.update(cx, |c, cx| c.resize_panel(0, px(320.), window, cx));
    })
    .unwrap();
    let saved = main.read_with(cx, |m, _| m.config.ui.dock_columns.clone());
    assert_eq!(saved[0], 320., "{saved:?}");
    cx.update_window(handle, |_, window, cx| {
        columns.update(cx, |c, cx| c.resize_panel(0, px(20.), window, cx));
        frame(window, cx);
    })
    .unwrap();
    let saved = main.read_with(cx, |m, _| m.config.ui.dock_columns.clone());
    assert_eq!(saved[0], 140., "{saved:?}");
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn mouse_buttons_are_learned_and_run_their_action(cx: &mut TestAppContext) {
    let (_, main) = open(cx);
    main.update(cx, |m, cx| {
        let first = m.config.active_scene;
        // Sin asignar, un botón no hace nada.
        m.mouse_button_pressed(4, cx);
        assert!(m.config.mouse_buttons.is_empty());

        m.learn_mouse_button(true, cx);
        m.mouse_button_pressed(4, cx);
        assert!(!m.mouse_learning, "se asigna el primer botón que se pulsa");
        assert_eq!(m.config.mouse_buttons, vec![MouseBinding { button: 4, action: MouseAction::NextScene }]);
        assert_eq!(m.config.active_scene, first, "asignarlo no lo ejecuta");

        m.mouse_button_pressed(4, cx);
        assert_eq!(m.config.active_scene, first, "con una sola escena no cambia");
        m.add_scene(cx);
        let second = m.config.active_scene;
        m.add_scene(cx);
        let third = m.config.active_scene;
        m.mouse_button_pressed(4, cx);
        assert_eq!(m.config.active_scene, first, "de la última vuelve a la primera");

        m.set_mouse_action(4, MouseAction::PreviousScene, cx);
        m.mouse_button_pressed(4, cx);
        assert_eq!(m.config.active_scene, third, "de la primera va a la última");

        m.set_mouse_action(4, MouseAction::LastScene, cx);
        m.run_mouse_action(MouseAction::Scene(second), cx);
        m.mouse_button_pressed(4, cx);
        assert_eq!(m.config.active_scene, third, "vuelve a la de antes");
        m.mouse_button_pressed(4, cx);
        assert_eq!(m.config.active_scene, second, "y otra vez alterna");

        let muted = m.config.audio.mic_muted;
        m.set_mouse_action(4, MouseAction::ToggleMic, cx);
        m.mouse_button_pressed(4, cx);
        assert_eq!(m.config.audio.mic_muted, !muted);

        // Un botón ya asignado no se duplica al volver a asignarlo.
        m.learn_mouse_button(true, cx);
        m.mouse_button_pressed(4, cx);
        assert_eq!(m.config.mouse_buttons.len(), 1);
        assert_eq!(m.config.audio.mic_muted, !muted, "mientras se asigna, no ejecuta su acción");

        m.remove_mouse_button(4, cx);
        assert!(m.config.mouse_buttons.is_empty());
    });
}

#[gpui_kit::test]
fn sources_reorder_by_dragging_them_in_the_list(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    let ids = main.update(cx, |m, cx| {
        ["Fondo", "Cámara", "Título"].map(|name| m.add_source(name.into(), SourceKind::Color { rgb: 0 }, cx))
    });
    let order = |main: &gpui_kit::Entity<crate::ui::main_view::MainView>, cx: &mut gpui_kit::VisualTestContext| {
        main.read_with(cx, |m, _| m.config.active_scene().sources.iter().map(|s| s.id).collect::<Vec<_>>())
    };
    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let drag = |cx: &mut gpui_kit::VisualTestContext, from: usize, to: usize| {
        cx.update(frame);
        let row = |cx: &mut gpui_kit::VisualTestContext, ix: usize| {
            cx.debug_bounds(format!("source-row-{ix}").leak()).expect("fila de la fuente").center()
        };
        let (start, end) = (row(cx, from), row(cx, to));
        let none = gpui_kit::Modifiers::none();
        cx.simulate_mouse_down(start, gpui_kit::MouseButton::Left, none);
        for step in 1..=4 {
            let t = step as f32 / 4.;
            let at = gpui_kit::point(start.x, start.y + (end.y - start.y) * t);
            cx.simulate_mouse_move(at, gpui_kit::MouseButton::Left, none);
        }
        cx.simulate_mouse_up(end, gpui_kit::MouseButton::Left, none);
    };
    let [fondo, camara, titulo] = ids;
    // La lista muestra delante lo último: «Título», «Cámara», «Fondo».
    drag(&mut cx, 2, 0);
    assert_eq!(order(&main, &mut cx), [camara, titulo, fondo], "«Fondo» sube y queda delante");
    drag(&mut cx, 0, 1);
    assert_eq!(order(&main, &mut cx), [camara, fondo, titulo], "y baja un puesto");
    main.update(&mut cx, |m, cx| {
        assert_eq!(m.selected, Some(fondo), "queda elegida la que se arrastra");
        m.undo(cx);
        assert_eq!(m.config.active_scene().sources.iter().map(|s| s.id).collect::<Vec<_>>(), [camara, titulo, fondo]);
        m.engine.shutdown();
    });
}
