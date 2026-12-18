//! Información y ajustes del proceso: CPU, memoria, prioridad de hilos,
//! versión del sistema y evitar el reposo durante la emisión.

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, STILL_ACTIVE};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE, SetThreadExecutionState,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, GetCurrentProcess, GetCurrentThread, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, SetThreadPriority, THREAD_PRIORITY, THREAD_PRIORITY_ABOVE_NORMAL,
    THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
};

/// Ejecuta `work` en un hilo propio llamado `name` (con captura de pánicos).
/// Si el sistema no puede crear más hilos, lo ejecuta en el que llama para no
/// perder el cierre de sesiones nativas.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    use std::sync::{Arc, Mutex};
    let clean: String = name.chars().filter(|&c| c != '\0').collect();
    let slot = Arc::new(Mutex::new(Some(work)));
    let inner = slot.clone();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        let work = inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::com::ensure_mta();
            crate::from_system(work);
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}; se ejecuta en el hilo actual");
        let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::from_system(work);
        }
    }
}

fn filetime_secs(t: FILETIME) -> f64 {
    ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 1e7
}

/// Segundos de CPU (usuario + sistema) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: pseudo-handle del propio proceso y estructuras locales.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) }.is_err() {
        return 0.0;
    }
    filetime_secs(kernel) + filetime_secs(user)
}

/// Clase de prioridad de un hilo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    /// Plazos de cada frame o bloque de audio: MMCSS («Pro Audio» / «Capture»)
    /// y prioridad alta.
    UserInteractive,
    /// Trabajo que alguien espera (decodificar vídeo, enviar a la red).
    UserInitiated,
    /// Trabajo de fondo sin plazo estricto.
    Utility,
}

/// Fija la prioridad del hilo actual. Devuelve `false` si el sistema la rechaza.
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let priority: THREAD_PRIORITY = match qos {
        ThreadQos::UserInteractive => {
            // MMCSS da al hilo la prioridad de los hilos de audio y vídeo del
            // sistema y quita la holgura de los temporizadores.
            let mut index = 0u32;
            let task = crate::wide("Capture");
            // SAFETY: cadena terminada en nulo y salida local; el handle de MMCSS
            // se libera solo al terminar el hilo.
            let _ = unsafe { AvSetMmThreadCharacteristicsW(windows_core::PCWSTR(task.as_ptr()), &mut index) };
            THREAD_PRIORITY_HIGHEST
        }
        ThreadQos::UserInitiated => THREAD_PRIORITY_ABOVE_NORMAL,
        ThreadQos::Utility => THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: pseudo-handle del hilo actual.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) }.is_ok()
}

/// Memoria privada comprometida por el proceso (la columna «Memoria» del
/// Administrador de tareas), en bytes.
pub fn phys_footprint() -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: la estructura EX empieza por PROCESS_MEMORY_COUNTERS y `size` es su tamaño real.
    unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), std::ptr::from_mut(&mut counters).cast::<PROCESS_MEMORY_COUNTERS>(), size)
            .ok()?;
    }
    Some(counters.PrivateUsage as u64)
}

/// Si sigue en marcha el proceso `pid`.
pub fn is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: el handle se cierra antes de salir; `code` es local.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(handle);
        alive
    }
}

/// Versión de Windows («10.0.26100»), leída del propio kernel: `GetVersionEx`
/// miente a los ejecutables sin manifiesto de compatibilidad.
pub fn os_version() -> String {
    let (major, minor, build) = os_build();
    format!("{major}.{minor}.{build}")
}

/// (mayor, menor, compilación) de Windows.
pub fn os_build() -> (u32, u32, u32) {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: estructura local con su tamaño en el primer campo.
    if unsafe { RtlGetVersion(&mut info) }.is_err() {
        return (10, 0, 0);
    }
    (info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber)
}

/// Nombre comercial de Windows («Windows 11 Pro»), del registro.
pub fn os_name() -> String {
    let product = registry_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "ProductName").unwrap_or_default();
    // El registro sigue diciendo «Windows 10» en Windows 11.
    if os_build().2 >= 22000 { product.replacen("Windows 10", "Windows 11", 1) } else { product }
}

/// Modelo de la CPU («AMD Ryzen 7 7800X3D 8-Core Processor»).
pub fn cpu_brand() -> String {
    registry_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Núcleos lógicos.
pub fn cpu_count() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

/// Memoria física total en bytes.
pub fn total_memory() -> u64 {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: estructura local con su tamaño en el primer campo.
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return 0;
    }
    status.ullTotalPhys
}

/// Carga de memoria del sistema (0-100 %).
pub fn memory_load() -> u32 {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: estructura local con su tamaño en el primer campo.
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return 0;
    }
    status.dwMemoryLoad
}

pub(crate) fn registry_string(path: &str, value: &str) -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let (path, value) = (crate::wide(path), crate::wide(value));
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: cadenas terminadas en nulo; `buf` tiene `size` bytes escribibles.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            windows_core::PCWSTR(path.as_ptr()),
            windows_core::PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    rc.is_ok().then(|| crate::from_wide(&buf))
}

/// Mientras existe, Windows no suspende el equipo por inactividad (y, con
/// `keep_display`, tampoco apaga la pantalla: apagada, la captura se queda en negro).
pub struct Activity {
    previous: EXECUTION_STATE,
}

impl Activity {
    pub fn begin(keep_display: bool) -> Self {
        let mut flags = ES_CONTINUOUS | ES_SYSTEM_REQUIRED;
        if keep_display {
            flags |= ES_DISPLAY_REQUIRED;
        }
        // SAFETY: sin punteros; el estado es del hilo que llama (el del compositor, que vive toda la sesión).
        let previous = unsafe { SetThreadExecutionState(flags) };
        Self { previous }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        let restore = if self.previous.0 == 0 { ES_CONTINUOUS } else { self.previous | ES_CONTINUOUS };
        // SAFETY: sin punteros.
        unsafe { SetThreadExecutionState(restore) };
    }
}

/// Abre un archivo, carpeta o URL con la aplicación predeterminada.
pub fn open(target: &str) -> bool {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    crate::com::ensure_mta();
    let (verb, target) = (crate::wide("open"), crate::wide(target));
    // SAFETY: cadenas terminadas en nulo que viven toda la llamada.
    let result = unsafe {
        ShellExecuteW(
            None,
            windows_core::PCWSTR(verb.as_ptr()),
            windows_core::PCWSTR(target.as_ptr()),
            windows_core::PCWSTR::null(),
            windows_core::PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    result.0 as isize > 32
}

/// Abre el Explorador con `path` seleccionado.
pub fn reveal(path: &std::path::Path) -> bool {
    let mut arg = std::ffi::OsString::from("/select,");
    arg.push(path.as_os_str());
    std::process::Command::new("explorer.exe").arg(arg).spawn().is_ok()
}

#[allow(dead_code)]
fn close(handle: HANDLE) {
    // SAFETY: handle propio que no se vuelve a usar.
    let _ = unsafe { CloseHandle(handle) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_process_and_system_info() {
        assert!(cpu_time_secs() >= 0.0);
        assert!(phys_footprint().unwrap() > 0);
        assert!(is_alive(std::process::id()));
        assert!(os_build().0 >= 10);
        assert!(!cpu_brand().is_empty());
        assert!(total_memory() > 0);
    }
}
