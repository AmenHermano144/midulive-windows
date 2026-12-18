// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Midulive: alternativa nativa a OBS para Windows. Todo el código `unsafe` (FFI
//! con las APIs del sistema) vive en `crates/platform`, tras APIs seguras.
#![forbid(unsafe_code)]
// Sin ventana de consola al abrir la app; las opciones de línea de comandos se
// enganchan a la consola desde la que se lanzan (ver `platform::process::attach_console`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod i18n;
mod config;
mod engine;
mod logging;
mod oauth;
mod obs_import;
mod selftest;
mod twitch;
mod update;
mod youtube;
mod ui;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cli = [update::FINISH_FLAG, "--import-obs", "--selftest"].iter().any(|f| flag(&args, f));
    if cli {
        platform::process::attach_console();
    }
    logging::init();
    log::info!(
        "Midulive {} · {} ({}) · {}",
        env!("CARGO_PKG_VERSION"),
        platform::process::os_name(),
        platform::process::os_version(),
        platform::process::cpu_brand(),
    );
    if flag(&args, update::FINISH_FLAG) {
        let code = update::finish(&args);
        logging::flush();
        std::process::exit(code);
    }
    if flag(&args, "--import-obs") {
        std::process::exit(obs_import::cli(&args));
    }
    if flag(&args, "--selftest") {
        let code = selftest::run(&args);
        logging::flush();
        std::process::exit(code);
    }
    ui::run();
}

/// ¿Está la opción `name` entre los argumentos?
fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// El valor de la opción `name` (el argumento que la sigue).
fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}
