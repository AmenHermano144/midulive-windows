// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Capa segura sobre las APIs de Windows que usa Midulive.
//!
//! Todo el código `unsafe` del proyecto vive en este crate: Direct3D 11,
//! Media Foundation, WASAPI, Windows.Graphics.Capture, Direct2D/DirectWrite,
//! WIC, WebView2 y Win32. Cada función pública es segura con cualquier
//! argumento: los requisitos de cada llamada se comprueban aquí. La aplicación
//! (`midulive`) declara `#![forbid(unsafe_code)]` y sólo usa estas APIs.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod aac;
pub mod audio;
pub mod camera;
pub mod capture;
pub mod com;
pub mod d3d;
pub mod draw;
pub mod encode;
pub mod frame;
pub mod fs;
pub mod input;
pub mod media;
pub mod ml;
pub mod net;
pub mod process;
pub mod render;
pub mod sysinfo;
pub mod trust;
pub mod web;

use std::cell::Cell;
use std::thread::LocalKey;

/// Ejecuta código de Rust llamado desde el sistema (callbacks COM, hilos de
/// captura). Un pánico no puede atravesar marcos de C/COM: si ocurre, el hook
/// ya lo ha registrado en disco y se devuelve el valor de reserva sin tumbar
/// la emisión.
pub(crate) fn from_system_or<R>(default: R, f: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(default)
}

pub(crate) fn from_system(f: impl FnOnce()) {
    from_system_or((), f);
}

/// Ejecuta un callback del sistema (con `from_system`) marcando el hilo en
/// `depth` mientras dura. Quien suelte una sesión desde su propio callback lo
/// sabe así y no espera a la cola en la que está (ver `outside_callback`).
#[inline]
pub(crate) fn deliver(depth: &'static LocalKey<Cell<u32>>, f: impl FnOnce()) {
    /// Desmarca el hilo también si `f` entra en pánico.
    struct Guard(&'static LocalKey<Cell<u32>>);

    impl Drop for Guard {
        #[inline]
        fn drop(&mut self) {
            self.0.with(|n| n.set(n.get().saturating_sub(1)));
        }
    }

    depth.with(|n| n.set(n.get() + 1));
    let _guard = Guard(depth);
    from_system(f);
}

/// Ejecuta `teardown` aquí o, si el hilo está dentro de un callback marcado en
/// `depth`, en un hilo `name` aparte: esperar a la cola desde ella la bloquearía.
pub(crate) fn outside_callback(depth: &'static LocalKey<Cell<u32>>, name: &str, teardown: impl FnOnce() + Send + 'static) {
    if depth.with(Cell::get) == 0 {
        teardown();
    } else {
        process::spawn_detached(name, teardown);
    }
}

/// Texto UTF-16 terminado en nulo para las APIs `W` de Win32.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Texto de un búfer UTF-16 (hasta el primer nulo).
pub(crate) fn from_wide(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}
