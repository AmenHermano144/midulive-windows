//! Botones extra del ratón capturados en todo el sistema, también con la app en
//! segundo plano (en directo se está en el editor o en el navegador).
//!
//! Un hook de bajo nivel (`WH_MOUSE_LL`) se queda con las pulsaciones de los
//! botones asignados: si sólo escuchara, el navegador también iría atrás o
//! adelante. Windows no pide permiso para instalarlo.
//!
//! Los botones se numeran como en la versión de macOS (y así siguen valiendo
//! las asignaciones guardadas): 2 la rueda, 3 y 4 los laterales (XBUTTON1/2).

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, MSG, MSLLHOOKSTRUCT, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_MOUSE_LL, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

/// Primer botón que se puede asignar (la rueda). Los anteriores son los principales.
pub const FIRST_EXTRA_BUTTON: i64 = 2;

/// Captura de los botones extra del ratón. El hilo del hook vive lo que la app:
/// sin botones asignados (ni aprendiendo) deja pasar todas las pulsaciones.
pub struct MouseButtonHook {
    /// Bit `n`: el botón `n` se captura.
    buttons: Arc<AtomicU64>,
    /// Se captura el siguiente botón extra que se pulse, sea cual sea.
    learning: Arc<AtomicBool>,
}

struct State {
    buttons: Arc<AtomicU64>,
    learning: Arc<AtomicBool>,
    on_press: Box<dyn Fn(i64) + Send + Sync>,
}

impl State {
    fn captures(&self, button: i64) -> bool {
        (FIRST_EXTRA_BUTTON..64).contains(&button)
            && (self.learning.load(Ordering::Relaxed) || self.buttons.load(Ordering::Relaxed) & 1 << button != 0)
    }
}

/// Sólo hay un hook por proceso (la ventana principal es única).
static STATE: OnceLock<State> = OnceLock::new();

impl MouseButtonHook {
    /// `on_press` recibe el número de botón de cada pulsación capturada, en el
    /// hilo del hook: debe volver enseguida o Windows salta el hook.
    pub fn start(on_press: impl Fn(i64) + Send + Sync + 'static) -> Self {
        let buttons = Arc::new(AtomicU64::new(0));
        let learning = Arc::new(AtomicBool::new(false));
        let state = State { buttons: buttons.clone(), learning: learning.clone(), on_press: Box::new(on_press) };
        if STATE.set(state).is_err() {
            log::warn!("Botones del ratón: ya hay un hook instalado");
            let current = STATE.get().expect("estado del hook");
            return Self { buttons: current.buttons.clone(), learning: current.learning.clone() };
        }
        let spawned = std::thread::Builder::new().name("midulive-mouse".into()).spawn(run);
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo del ratón: {e}");
        }
        Self { buttons, learning }
    }

    /// Botones que se capturan. Los principales y los que no caben en la
    /// máscara se ignoran.
    pub fn set_buttons(&self, buttons: impl IntoIterator<Item = i64>) {
        let mask = buttons
            .into_iter()
            .filter(|b| (FIRST_EXTRA_BUTTON..64).contains(b))
            .fold(0u64, |mask, b| mask | 1 << b);
        self.buttons.store(mask, Ordering::Relaxed);
    }

    /// Mientras aprende, cualquier botón extra se captura y se notifica.
    pub fn set_learning(&self, on: bool) {
        self.learning.store(on, Ordering::Relaxed);
    }
}

fn run() {
    // SAFETY: el procedimiento cumple el contrato de HOOKPROC; el hook se
    // instala para el escritorio (sin módulo ni hilo) y su hilo bombea mensajes.
    let hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(hook_proc), None, 0) } {
        Ok(hook) => hook,
        Err(e) => {
            log::warn!("Botones del ratón: no se pudo instalar el hook: {e}");
            return;
        }
    };
    log::info!("Botones del ratón: capturando");
    let mut msg = MSG::default();
    // SAFETY: bucle de mensajes estándar del hilo con un MSG local.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnhookWindowsHookEx(hook);
    }
}

/// Número de botón (como en macOS) de un mensaje de ratón, y si es pulsación.
fn button_of(message: u32, data: u32) -> Option<(i64, bool)> {
    let x = || if (data >> 16) & 0xFFFF == 1 { 3 } else { 4 };
    match message {
        WM_MBUTTONDOWN => Some((2, true)),
        WM_MBUTTONUP => Some((2, false)),
        WM_XBUTTONDOWN => Some((x(), true)),
        WM_XBUTTONUP => Some((x(), false)),
        _ => None,
    }
}

/// SAFETY: Windows la llama en el hilo de `run` con `lparam` apuntando a un
/// `MSLLHOOKSTRUCT` válido cuando `code == HC_ACTION`.
unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let next = || unsafe { CallNextHookEx(None, code, wparam, lparam) };
    if code != HC_ACTION as i32 {
        return next();
    }
    let swallow = crate::from_system_or(false, || {
        let Some(state) = STATE.get() else { return false };
        // SAFETY: ver el comentario de la función.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let Some((button, down)) = button_of(wparam.0 as u32, info.mouseData) else { return false };
        if !state.captures(button) {
            return false;
        }
        if down {
            (state.on_press)(button);
        }
        // Ni la pulsación ni su soltar llegan a otras apps.
        true
    });
    if swallow { LRESULT(1) } else { next() }
}

/// Windows no pide permiso para capturar el ratón.
pub fn has_permission() -> bool {
    true
}

/// No hay panel de permisos que abrir.
pub const PERMISSION_SETTINGS_URL: &str = "ms-settings:mousetouchpad";

pub fn request_permission() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_buttons_like_macos() {
        assert_eq!(button_of(WM_MBUTTONDOWN, 0), Some((2, true)));
        assert_eq!(button_of(WM_XBUTTONDOWN, 1 << 16), Some((3, true)));
        assert_eq!(button_of(WM_XBUTTONUP, 2 << 16), Some((4, false)));
        assert_eq!(button_of(0x0201, 0), None);
    }
}
