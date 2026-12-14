// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Capa segura sobre los frameworks de macOS que usa Midulive.
//!
//! Todo el código `unsafe` del proyecto vive en este crate: llamadas FFI
//! (VideoToolbox, AudioToolbox, CoreMedia, IOKit, libc), métodos de
//! Objective-C que `objc2` todavía marca como `unsafe` (no auditados),
//! delegados (`define_class!`) y el acceso a la memoria de los `CVPixelBuffer`.
//!
//! Cada función pública es segura con cualquier argumento: los requisitos de
//! cada llamada se comprueban o se garantizan aquí, y cada bloque `unsafe`
//! explica por qué es correcto. La aplicación (`midulive`) declara
//! `#![forbid(unsafe_code)]` y sólo usa estas APIs.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod aac;
pub mod av;
pub mod capture;
pub mod cf;
pub mod cg;
pub mod ci;
pub mod cm;
pub mod consts;
pub mod cv;
pub mod fs;
pub mod input;
pub mod iokit;
pub mod metal;
pub mod process;
pub mod text;
pub mod vision;
pub mod vt;
pub mod web;

use std::cell::Cell;
use std::thread::LocalKey;

/// Ejecuta código de Rust llamado desde el sistema (callbacks, delegados,
/// bloques) dentro de un `autoreleasepool`. Un pánico no puede atravesar marcos
/// de C/Objective-C: si ocurre, el hook ya lo ha registrado en disco y se
/// devuelve el valor de reserva sin tumbar la emisión.
pub(crate) fn from_system_or<R>(default: R, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| objc2::rc::autoreleasepool(|_| f()))) {
        Ok(value) => value,
        Err(_) => default,
    }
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
