//! Captura de pantallas y ventanas con Windows.Graphics.Capture.
//!
//! Los frames llegan como texturas BGRA del dispositivo D3D11 compartido; se
//! copian en la GPU a una reserva propia (así el frame de WGC vuelve enseguida
//! a su pool) y se entregan como [`PixelBuffer`] de la GPU.

use crate::d3d::gpu;
use crate::frame::{BGRA, BufferPool, PixelBuffer};
use parking_lot::Mutex;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW,
};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetWindow, GetWindowLongPtrW,
    GetWindowPlacement, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    MONITORINFOF_PRIMARY, WINDOWPLACEMENT, WS_CHILD, WS_EX_TOOLWINDOW,
};
use windows_core::{BOOL, IInspectable, Interface, PCWSTR, PWSTR};

/// Una pantalla. `uuid` identifica el monitor aunque cambie su posición o su
/// handle (ruta del dispositivo); `id` es un número derivado de ella.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub id: u32,
    pub uuid: String,
    /// Nombre del monitor («DELL U2723QE»).
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Una ventana de nivel superior visible.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// El HWND (cabe en 32 bits en Windows de 64).
    pub id: u32,
    pub title: String,
    /// Nombre de la aplicación (descripción del ejecutable o su nombre).
    pub app: String,
    pub pid: u32,
    pub width: u32,
    pub height: u32,
}

/// Windows.Graphics.Capture está disponible (Windows 10 1903 o posterior).
pub fn supported() -> bool {
    winrt_ready();
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Une el hilo al MTA y lo mantiene vivo para todo el proceso. Las fábricas de
/// WinRT quedan en cachés estáticas y las sesiones sobreviven a los hilos que
/// las crean: si el último hilo del MTA termina, COM lo destruye bajo ellas y
/// el siguiente `CoInitializeEx` falla dentro de combase.
fn winrt_ready() {
    static PINNED: OnceLock<()> = OnceLock::new();
    crate::com::ensure_mta();
    PINNED.get_or_init(|| {
        // SAFETY: sin punteros; la cookie no se devuelve nunca (el MTA vive lo que el proceso).
        if let Err(e) = unsafe { CoIncrementMTAUsage() } {
            log::warn!("CoIncrementMTAUsage falló: {e}");
        }
    });
}

/// Pantallas conectadas, la principal primero.
pub fn displays() -> Vec<Display> {
    monitors().into_iter().map(|(_, display)| display).collect()
}

/// Ventanas que se pueden capturar (visibles, no herramientas ni la propia app).
pub fn windows() -> Vec<Window> {
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: `collect_window` sólo usa `lparam` como `&mut Vec<HWND>` durante
    // la enumeración, que es síncrona: el vector sigue vivo y sin otros préstamos.
    if let Err(e) = unsafe { EnumWindows(Some(collect_window), LPARAM(&raw mut handles as isize)) } {
        log::warn!("EnumWindows falló: {e}");
    }
    // SAFETY: sin punteros.
    let own = unsafe { GetCurrentProcessId() };
    let mut apps: HashMap<u32, String> = HashMap::new();
    handles
        .into_iter()
        .filter_map(|hwnd| {
            let (pid, width, height) = capturable(hwnd, own)?;
            let app = apps.entry(pid).or_insert_with(|| app_name(pid)).clone();
            Some(Window { id: hwnd.0 as usize as u32, title: window_text(hwnd), app, pid, width, height })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Display { id: u32, cursor: bool },
    Window { id: u32, cursor: bool },
}

/// Pantallas con su HMONITOR, en el orden de [`displays`].
fn monitors() -> Vec<(HMONITOR, Display)> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: `collect_monitor` sólo usa `lparam` como `&mut Vec<HMONITOR>`
    // durante la enumeración síncrona, con el vector vivo.
    if !unsafe { EnumDisplayMonitors(None, None, Some(collect_monitor), LPARAM(&raw mut handles as isize)) }.as_bool() {
        log::warn!("EnumDisplayMonitors falló");
    }
    let targets = display_targets();
    let mut found: Vec<(HMONITOR, Display, (i32, i32))> = Vec::new();
    for monitor in handles {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `cbSize` declara la estructura extendida, que es la que se pasa.
        if !unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
            continue;
        }
        let gdi_name = crate::from_wide(&info.szDevice);
        let Some((width, height)) = current_mode(&info.szDevice) else {
            continue;
        };
        let (uuid, name) = match targets.get(&gdi_name) {
            Some((path, friendly)) => (path.clone(), friendly.clone()),
            None => (gdi_name.clone(), String::new()),
        };
        let rect = info.monitorInfo.rcMonitor;
        let display = Display {
            id: stable_id(&uuid),
            uuid,
            name,
            width,
            height,
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        };
        found.push((monitor, display, (rect.left, rect.top)));
    }
    found.sort_by_key(|(_, display, origin)| (!display.primary, *origin));
    found
        .into_iter()
        .enumerate()
        .map(|(i, (monitor, mut display, _))| {
            if display.name.is_empty() {
                display.name = format!("Pantalla {}", i + 1);
            }
            (monitor, display)
        })
        .collect()
}

unsafe extern "system" fn collect_monitor(monitor: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` es el `&mut Vec<HMONITOR>` de `monitors`, vivo durante la enumeración.
    let handles = unsafe { &mut *(lparam.0 as *mut Vec<HMONITOR>) };
    handles.push(monitor);
    true.into()
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` es el `&mut Vec<HWND>` de `windows`, vivo durante la enumeración.
    let handles = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    handles.push(hwnd);
    true.into()
}

/// Tamaño en píxeles del modo actual del dispositivo GDI (`\\.\DISPLAY1`): no
/// depende de la conciencia de DPI del hilo que llama.
fn current_mode(gdi_name: &[u16]) -> Option<(u32, u32)> {
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: `gdi_name` termina en nulo (búfer de GetMonitorInfoW) y `mode` es local con `dmSize` fijado.
    if !unsafe { EnumDisplaySettingsW(PCWSTR(gdi_name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool() {
        return None;
    }
    (mode.dmPelsWidth > 0 && mode.dmPelsHeight > 0).then_some((mode.dmPelsWidth, mode.dmPelsHeight))
}

/// Ruta del dispositivo y nombre de cada monitor activo, por nombre GDI de su origen.
fn display_targets() -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();
    // La configuración puede cambiar entre las dos llamadas: se reintenta.
    for _ in 0..4 {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        // SAFETY: salidas locales.
        if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) } != ERROR_SUCCESS {
            return out;
        }
        paths.resize(path_count as usize, DISPLAYCONFIG_PATH_INFO::default());
        modes.resize(mode_count as usize, DISPLAYCONFIG_MODE_INFO::default());
        // SAFETY: los vectores tienen exactamente los elementos que indican los contadores.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != ERROR_SUCCESS {
            log::warn!("QueryDisplayConfig falló: {status:?}");
            return out;
        }
        paths.truncate(path_count as usize);
        break;
    }
    for path in &paths {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: cada cabecera declara el tipo y el tamaño de la estructura local que la contiene.
        let ok =
            unsafe { DisplayConfigGetDeviceInfo(&mut source.header) == 0 && DisplayConfigGetDeviceInfo(&mut target.header) == 0 };
        if !ok {
            continue;
        }
        let device_path = crate::from_wide(&target.monitorDevicePath);
        if device_path.is_empty() {
            continue;
        }
        // En modo espejo un origen tiene varios destinos: vale el primero.
        out.entry(crate::from_wide(&source.viewGdiDeviceName))
            .or_insert_with(|| (device_path, crate::from_wide(&target.monitorFriendlyDeviceName)));
    }
    out
}

/// FNV-1a de 32 bits (nunca 0).
fn stable_id(text: &str) -> u32 {
    let hash = text.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    hash.max(1)
}

/// Clases de ventanas del propio escritorio que nunca interesa capturar.
const SHELL_CLASSES: &[&str] = &["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "Windows.UI.Core.CoreWindow"];

/// Ejecutables del shell con ventanas de nivel superior (menú Inicio, búsqueda, teclado táctil…).
const SHELL_EXES: &[&str] = &[
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "searchui.exe",
    "textinputhost.exe",
    "lockapp.exe",
];

/// Tamaño mínimo para listar una ventana (descarta ventanas auxiliares).
const MIN_WINDOW: (u32, u32) = (120, 80);

/// `(pid, ancho, alto)` si la ventana se puede capturar.
fn capturable(hwnd: HWND, own_pid: u32) -> Option<(u32, u32, u32)> {
    // SAFETY: consultas de solo lectura sobre un HWND recién enumerado; si ya
    // no existe, las funciones fallan sin efectos.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if style & WS_CHILD.0 != 0 || ex_style & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()) {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32).is_ok() && cloaked != 0
        {
            return None;
        }
    }
    let class = class_name(hwnd);
    if SHELL_CLASSES.contains(&class.as_str()) {
        return None;
    }
    let (width, height) = window_size(hwnd)?;
    if width < MIN_WINDOW.0 || height < MIN_WINDOW.1 {
        return None;
    }
    let pid = window_pid(content_window(hwnd, &class));
    if pid == 0 || pid == own_pid {
        return None;
    }
    if let Some(exe) = exe_path(pid)
        && let Some(file) = std::path::Path::new(&exe).file_name().and_then(|f| f.to_str())
        && SHELL_EXES.contains(&file.to_ascii_lowercase().as_str())
    {
        return None;
    }
    Some((pid, width, height))
}

/// Las apps UWP viven en una `ApplicationFrameWindow` de ApplicationFrameHost:
/// el proceso que interesa es el de su `CoreWindow` hija.
fn content_window(hwnd: HWND, class: &str) -> HWND {
    if class != "ApplicationFrameWindow" {
        return hwnd;
    }
    // SAFETY: cadena constante terminada en nulo; HWND de solo lectura.
    unsafe { FindWindowExW(Some(hwnd), None, windows_core::w!("Windows.UI.Core.CoreWindow"), PCWSTR::null()) }
        .ok()
        .filter(|child| !child.is_invalid())
        .unwrap_or(hwnd)
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: salida local.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: búfer local; la función respeta su longitud.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..len.clamp(0, 256) as usize])
}

fn window_text(hwnd: HWND) -> String {
    // SAFETY: sin punteros.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    // SAFETY: búfer local; la función respeta su longitud.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..copied.clamp(0, len) as usize])
}

/// Tamaño visible en píxeles (sin la sombra). Si está minimizada, el que tendrá al restaurarla.
fn window_size(hwnd: HWND) -> Option<(u32, u32)> {
    let mut rect = RECT::default();
    // SAFETY: estructuras locales del tamaño que se declara.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            GetWindowPlacement(hwnd, &mut placement).ok()?;
            rect = placement.rcNormalPosition;
        } else {
            DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut rect).cast(), size_of::<RECT>() as u32).ok()?;
        }
    }
    let width = u32::try_from(rect.right - rect.left).ok()?;
    let height = u32::try_from(rect.bottom - rect.top).ok()?;
    Some((width, height))
}

fn exe_path(pid: u32) -> Option<String> {
    // SAFETY: el handle se cierra antes de salir; el búfer es local y `len` su capacidad.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        result.ok()?;
        Some(String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]))
    }
}

/// Descripción del ejecutable («Google Chrome») o, si no tiene, su nombre sin extensión.
fn app_name(pid: u32) -> String {
    let Some(exe) = exe_path(pid) else {
        return String::new();
    };
    if let Some(description) = file_description(&exe) {
        return description;
    }
    std::path::Path::new(&exe).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn file_description(path: &str) -> Option<String> {
    let wpath = crate::wide(path);
    // SAFETY: ruta terminada en nulo.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wpath.as_ptr()), None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    // SAFETY: `data` tiene los `size` bytes que se declaran.
    unsafe { GetFileVersionInfoW(PCWSTR(wpath.as_ptr()), None, size, data.as_mut_ptr().cast()) }.ok()?;
    let mut languages: Vec<(u16, u16)> = query_version(&data, "\\VarFileInfo\\Translation")
        .map(|t| {
            t.as_chunks::<4>().0.iter().map(|&[a, b, c, d]| (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]))).collect()
        })
        .unwrap_or_default();
    languages.extend([(0x0409, 0x04b0), (0x0409, 0x04e4), (0x0000, 0x04b0)]);
    languages.into_iter().find_map(|(lang, codepage)| {
        let value = query_version(&data, &format!("\\StringFileInfo\\{lang:04x}{codepage:04x}\\FileDescription"))?;
        let text: Vec<u16> = value.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
        let text = crate::from_wide(&text).trim().to_string();
        (!text.is_empty()).then_some(text)
    })
}

/// Bytes de un valor del bloque de versión (dentro de `data`).
fn query_version<'a>(data: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let wkey = crate::wide(key);
    let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `data` es un bloque de GetFileVersionInfoW y la clave termina en nulo.
    if !unsafe { VerQueryValueW(data.as_ptr().cast(), PCWSTR(wkey.as_ptr()), &mut ptr, &mut len) }.as_bool() || ptr.is_null() {
        return None;
    }
    // `len` cuenta caracteres en los valores de texto y bytes en los binarios:
    // se toma como mucho lo que queda del bloque desde `ptr`.
    let offset = (ptr as usize).checked_sub(data.as_ptr() as usize)?;
    let available = data.len().checked_sub(offset)?;
    let bytes = (len as usize).saturating_mul(2).min(available);
    Some(&data[offset..offset + bytes])
}

/// HWND a partir del id de [`Window`] (los handles de ventana se extienden con signo).
fn hwnd_from_id(id: u32) -> HWND {
    HWND(id as i32 as isize as *mut core::ffi::c_void)
}

fn qpc_frequency() -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut frequency = 0i64;
        // SAFETY: salida local.
        let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
        frequency
    })
}

/// Instante de `SystemRelativeTime` (QPC en unidades de 100 ns) en el reloj de
/// `Instant`, acotado al último segundo.
fn captured_at(time: TimeSpan) -> Instant {
    let now = Instant::now();
    let frequency = qpc_frequency();
    let mut counter = 0i64;
    // SAFETY: salida local.
    if frequency <= 0 || unsafe { QueryPerformanceCounter(&mut counter) }.is_err() {
        return now;
    }
    let now_100ns = (i128::from(counter) * 10_000_000 / i128::from(frequency)) as i64;
    let age = now_100ns.saturating_sub(time.Duration).clamp(0, 10_000_000);
    now.checked_sub(Duration::from_nanos(age as u64 * 100)).unwrap_or(now)
}

const BUFFERS: i32 = 2;
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

thread_local! {
    /// Profundidad de callbacks de WGC en este hilo (ver `crate::deliver`).
    static IN_CALLBACK: Cell<u32> = const { Cell::new(0) };
}

/// Estado compartido entre la captura y sus callbacks.
struct Shared {
    closed: AtomicBool,
    /// La captura se soltó: no se entregan más frames.
    stopped: AtomicBool,
    /// Intervalo mínimo entre frames entregados, en microsegundos.
    interval_us: AtomicU64,
    last_frame: Mutex<Option<Instant>>,
}

/// El `IDirect3DDevice` de WinRT para recrear el pool desde los callbacks.
struct WinrtDevice(IDirect3DDevice);

// SAFETY: el objeto de CreateDirect3D11DeviceFromDXGIDevice es ágil (no está
// ligado a un apartamento) y envuelve un dispositivo D3D11 con protección multihilo.
unsafe impl Send for WinrtDevice {}

/// Estado del callback de frames (uno a la vez, bajo su cerrojo).
struct Receiver {
    device: WinrtDevice,
    size: SizeInt32,
    reserve: Option<BufferPool>,
    next_due: Option<Instant>,
    on_frame: Box<dyn Fn(PixelBuffer, Instant) + Send + Sync>,
}

/// Captura en marcha. Al soltarla se cierra la sesión.
pub struct ScreenStream {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
    closed_token: i64,
    shared: Arc<Shared>,
    /// Ventana capturada y su proceso: `Closed` de WGC no siempre llega (lo
    /// vigila un hook en el hilo que creó el elemento, que puede no tener bucle
    /// de mensajes), así que `closed` comprueba también que siga existiendo.
    window: Option<(HWND, u32)>,
}

// SAFETY: el HWND es sólo un identificador que se consulta con funciones de
// Win32 válidas desde cualquier hilo; los objetos de WinRT son ágiles.
unsafe impl Send for ScreenStream {}
unsafe impl Sync for ScreenStream {}

impl ScreenStream {
    /// Empieza a capturar `target` (como mucho `max_fps` frames por segundo:
    /// los demás se descartan). `on_frame` recibe cada frame y su instante, en
    /// un hilo del sistema.
    pub fn start(
        target: &Target,
        max_fps: u32,
        on_frame: impl Fn(PixelBuffer, Instant) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        if !supported() {
            return Err("Windows.Graphics.Capture no está disponible en este sistema".into());
        }
        let gpu = gpu().ok_or("No hay dispositivo Direct3D 11")?;
        let dxgi = gpu.dxgi_device().ok_or("El dispositivo Direct3D 11 no expone IDXGIDevice")?;
        // SAFETY: `dxgi` es un IDXGIDevice válido del dispositivo del proceso.
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|d| d.cast())
            .map_err(|e| format!("No se pudo crear el dispositivo WinRT: {e}"))?;
        let Item { item, cursor, window } = create_item(target)?;
        let size = item.Size().map_err(|e| format!("Tamaño de la captura: {e}"))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, PIXEL_FORMAT, BUFFERS, size)
            .map_err(|e| format!("No se pudo crear el pool de frames: {e}"))?;
        let session = pool.CreateCaptureSession(&item).map_err(|e| format!("No se pudo crear la sesión de captura: {e}"))?;
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        if allow_borderless()
            && let Err(e) = session.SetIsBorderRequired(false)
        {
            log::debug!("WGC: no se pudo quitar el borde amarillo: {e}");
        }

        let shared = Arc::new(Shared {
            closed: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            interval_us: AtomicU64::new(interval_us(max_fps)),
            last_frame: Mutex::new(None),
        });
        let receiver = Mutex::new(Receiver {
            device: WinrtDevice(device),
            size,
            reserve: None,
            next_due: None,
            on_frame: Box::new(on_frame),
        });
        let frame_shared = shared.clone();
        let frame_token = pool
            .FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                crate::deliver(&IN_CALLBACK, || {
                    if let Some(pool) = pool.as_ref() {
                        frame_arrived(pool, &frame_shared, &receiver);
                    }
                });
                Ok(())
            }))
            .map_err(|e| format!("No se pudo registrar FrameArrived: {e}"))?;
        let closed_shared = shared.clone();
        let closed_token = match item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            crate::deliver(&IN_CALLBACK, || closed_shared.closed.store(true, Ordering::Release));
            Ok(())
        })) {
            Ok(token) => token,
            Err(e) => {
                let _ = pool.RemoveFrameArrived(frame_token);
                let _ = session.Close();
                let _ = pool.Close();
                return Err(format!("No se pudo registrar Closed: {e}"));
            }
        };
        let stream = Self { item, pool, session, frame_token, closed_token, shared, window };
        stream.apply_min_interval(max_fps);
        stream.session.StartCapture().map_err(|e| format!("No se pudo empezar la captura: {e}"))?;
        Ok(stream)
    }

    /// Cambia el límite de frames por segundo.
    pub fn set_max_fps(&self, fps: u32) {
        self.shared.interval_us.store(interval_us(fps), Ordering::Relaxed);
        self.apply_min_interval(fps);
    }

    /// Windows 11 24H2 o posterior: que WGC no componga más frames de los que se usan.
    fn apply_min_interval(&self, fps: u32) {
        let interval = TimeSpan { Duration: interval_us(fps) as i64 * 10 };
        if let Err(e) = self.session.SetMinUpdateInterval(interval) {
            log::trace!("WGC sin MinUpdateInterval: {e}");
        }
    }

    /// El sistema cerró la captura (ventana cerrada, pantalla desconectada).
    pub fn closed(&self) -> bool {
        if self.shared.closed.load(Ordering::Acquire) {
            return true;
        }
        let Some((hwnd, pid)) = self.window else {
            return false;
        };
        // SAFETY: IsWindow acepta cualquier valor.
        let gone = !unsafe { IsWindow(Some(hwnd)) }.as_bool() || window_pid(hwnd) != pid;
        if gone {
            self.shared.closed.store(true, Ordering::Release);
        }
        gone
    }

    /// Cuándo llegó el último frame (WGC sólo entrega frames cuando cambia la
    /// imagen: una pantalla quieta no manda nada). `None` si aún no ha llegado ninguno.
    pub fn last_frame(&self) -> Option<Instant> {
        *self.shared.last_frame.lock()
    }
}

impl Drop for ScreenStream {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        let (item, pool, session) = (self.item.clone(), self.pool.clone(), self.session.clone());
        let (frame_token, closed_token) = (self.frame_token, self.closed_token);
        crate::outside_callback(&IN_CALLBACK, "Cierre de captura", move || {
            let _ = pool.RemoveFrameArrived(frame_token);
            let _ = item.RemoveClosed(closed_token);
            let _ = session.Close();
            let _ = pool.Close();
        });
    }
}

fn interval_us(fps: u32) -> u64 {
    1_000_000 / u64::from(fps.clamp(1, 1000))
}

/// Pide una vez por proceso capturar sin el borde amarillo (Windows 11). En
/// apps sin empaquetar se concede sin preguntar; en Windows 10 falla y se ignora.
fn allow_borderless() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        match GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless).and_then(|op| op.join()) {
            Ok(_) => true,
            Err(e) => {
                log::debug!("WGC: sin acceso a captura sin borde: {e}");
                false
            }
        }
    })
}

/// Elemento de captura de un [`Target`].
struct Item {
    item: GraphicsCaptureItem,
    cursor: bool,
    /// Si es una ventana, su HWND y su proceso.
    window: Option<(HWND, u32)>,
}

fn create_item(target: &Target) -> Result<Item, String> {
    let interop = windows_core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| format!("IGraphicsCaptureItemInterop no disponible: {e}"))?;
    match *target {
        Target::Display { id, cursor } => {
            let (monitor, _) = monitors().into_iter().find(|(_, d)| d.id == id).ok_or("La pantalla ya no está conectada")?;
            // SAFETY: HMONITOR recién enumerado; si se desconecta entretanto, la llamada falla.
            let item = unsafe { interop.CreateForMonitor::<GraphicsCaptureItem>(monitor) }
                .map_err(|e| format!("No se pudo capturar la pantalla: {e}"))?;
            Ok(Item { item, cursor, window: None })
        }
        Target::Window { id, cursor } => {
            let hwnd = hwnd_from_id(id);
            // SAFETY: IsWindow acepta cualquier valor.
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Err("La ventana ya no existe".into());
            }
            // SAFETY: HWND comprobado; si se cierra entretanto, la llamada falla.
            let item = unsafe { interop.CreateForWindow::<GraphicsCaptureItem>(hwnd) }
                .map_err(|e| format!("No se pudo capturar la ventana: {e}"))?;
            Ok(Item { item, cursor, window: Some((hwnd, window_pid(hwnd))) })
        }
    }
}

fn frame_arrived(pool: &Direct3D11CaptureFramePool, shared: &Shared, receiver: &Mutex<Receiver>) {
    let Ok(frame) = pool.TryGetNextFrame() else {
        return;
    };
    let captured = frame.SystemRelativeTime().map(captured_at).unwrap_or_else(|_| Instant::now());
    *shared.last_frame.lock() = Some(captured);
    let mut receiver = receiver.lock();
    let Ok(size) = frame.ContentSize() else {
        return;
    };
    if size.Width <= 0 || size.Height <= 0 {
        return;
    }
    if size != receiver.size {
        // El pool tiene que tener el tamaño del contenido; este frame se descarta.
        let _ = frame.Close();
        receiver.size = size;
        if let Err(e) = pool.Recreate(&receiver.device.0, PIXEL_FORMAT, BUFFERS, size) {
            log::warn!("WGC: no se pudo recrear el pool a {}×{}: {e}", size.Width, size.Height);
            shared.closed.store(true, Ordering::Release);
        }
        return;
    }
    if shared.stopped.load(Ordering::Acquire) {
        return;
    }
    let interval = Duration::from_micros(shared.interval_us.load(Ordering::Relaxed));
    // Holgura para el temblor de los tiempos de presentación.
    let slack = (interval / 4).min(Duration::from_millis(2));
    if let Some(due) = receiver.next_due
        && captured + slack < due
    {
        return;
    }
    receiver.next_due = Some(match receiver.next_due {
        Some(due) if captured < due + interval => due + interval,
        _ => captured + interval,
    });
    let Some(buffer) = copy_frame(&frame, size, &mut receiver.reserve) else {
        return;
    };
    let _ = frame.Close();
    (receiver.on_frame)(buffer, captured);
}

/// Copia el contenido del frame a una superficie propia.
fn copy_frame(frame: &Direct3D11CaptureFrame, size: SizeInt32, reserve: &mut Option<BufferPool>) -> Option<PixelBuffer> {
    let gpu = gpu()?;
    let access: IDirect3DDxgiInterfaceAccess = frame.Surface().and_then(|s| s.cast()).ok()?;
    // SAFETY: la superficie de un frame de WGC envuelve una ID3D11Texture2D.
    let texture: ID3D11Texture2D = match unsafe { access.GetInterface() } {
        Ok(texture) => texture,
        Err(e) => {
            log::warn!("WGC: el frame no tiene textura D3D11: {e}");
            return None;
        }
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc rellena una estructura local.
    unsafe { texture.GetDesc(&mut desc) };
    let width = (size.Width as u32).min(desc.Width);
    let height = (size.Height as u32).min(desc.Height);
    if reserve.as_ref().is_none_or(|r| r.width != width || r.height != height) {
        *reserve = BufferPool::gpu_copies(width, height, BGRA);
    }
    let pool = reserve.as_ref()?;
    let surface = pool.next_surface()?;
    surface.copy_region_from(gpu, &texture, 0, 0);
    Some(pool.wrap(surface))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use windows::Win32::Foundation::{LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_TOPMOST, MSG, PostMessageW, PostQuitMessage,
        RegisterClassExW, SWP_NOACTIVATE, SWP_NOSIZE, SetWindowPos, WM_CLOSE, WM_DESTROY, WNDCLASSEXW, WS_EX_TOPMOST,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    unsafe extern "system" fn test_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_DESTROY {
            // SAFETY: sin punteros.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        // SAFETY: reenvía los argumentos recibidos.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Ventana propia en un hilo con su bucle de mensajes.
    struct TestWindow {
        id: u32,
        thread: std::thread::JoinHandle<()>,
    }

    impl TestWindow {
        fn open() -> Option<Self> {
            let (tx, rx) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                // SAFETY: clase y ventana de prueba con un procedimiento propio;
                // `msg` es local y el bucle termina con WM_QUIT (WM_DESTROY).
                unsafe {
                    let instance = GetModuleHandleW(None).unwrap_or_default();
                    let class = WNDCLASSEXW {
                        cbSize: size_of::<WNDCLASSEXW>() as u32,
                        lpfnWndProc: Some(test_proc),
                        hInstance: instance.into(),
                        hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                        lpszClassName: windows_core::w!("MiduliveCaptureTest"),
                        ..Default::default()
                    };
                    RegisterClassExW(&class);
                    let hwnd = CreateWindowExW(
                        WS_EX_TOPMOST,
                        windows_core::w!("MiduliveCaptureTest"),
                        windows_core::w!("Midulive capture test"),
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        100,
                        100,
                        320,
                        240,
                        None,
                        None,
                        Some(instance.into()),
                        None,
                    );
                    let Ok(hwnd) = hwnd else {
                        let _ = tx.send(None);
                        return;
                    };
                    let _ = tx.send(Some(hwnd.0 as usize as u32));
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
            });
            let id = rx.recv().ok().flatten()?;
            Some(Self { id, thread })
        }

        fn move_to(&self, x: i32, y: i32) {
            // SAFETY: HWND propio; si ya no existe, falla sin efectos.
            let _ = unsafe { SetWindowPos(hwnd_from_id(self.id), Some(HWND_TOPMOST), x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE) };
        }

        fn close(self) {
            // SAFETY: HWND propio; WM_CLOSE lo destruye en su hilo.
            let _ = unsafe { PostMessageW(Some(hwnd_from_id(self.id)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            let _ = self.thread.join();
        }
    }

    #[test]
    fn capture_lists_displays_primary_first_with_unique_ids() {
        let list = displays();
        println!("{list:#?}");
        if list.is_empty() {
            return;
        }
        assert!(list[0].primary, "la principal va primero");
        assert_eq!(list.iter().filter(|d| d.primary).count(), 1);
        let mut ids: Vec<u32> = list.iter().map(|d| d.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), list.len(), "ids únicos");
        for display in &list {
            assert_ne!(display.id, 0);
            assert_eq!(display.id, stable_id(&display.uuid));
            assert!(display.width > 0 && display.height > 0 && !display.name.is_empty());
        }
        assert_eq!(displays(), list, "estable entre llamadas");
    }

    #[test]
    fn capture_lists_windows_of_other_processes() {
        let window = TestWindow::open();
        let list = windows();
        for w in &list {
            println!("{:>10} {:>6} {:>5}×{:<5} {:30} {}", w.id, w.pid, w.width, w.height, w.app, w.title);
        }
        // SAFETY: sin punteros.
        let own = unsafe { GetCurrentProcessId() };
        for w in &list {
            assert_ne!(w.pid, own, "excluye la propia app");
            assert!(w.width >= MIN_WINDOW.0 && w.height >= MIN_WINDOW.1);
        }
        if let Some(window) = window {
            assert!(list.iter().all(|w| w.id != window.id));
            window.close();
        }
    }

    #[test]
    fn capture_primary_display_delivers_bgra_frames_of_its_size() {
        if !supported() {
            return;
        }
        let Some(display) = displays().into_iter().next() else {
            return;
        };
        /// Ancho, alto, formato, en la GPU y con instante no futuro.
        type Seen = (usize, usize, u32, bool, bool);
        let frames: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let sink = frames.clone();
        let target = Target::Display { id: display.id, cursor: true };
        let stream = ScreenStream::start(&target, 30, move |frame, at| {
            let past = at <= Instant::now();
            sink.lock().push((frame.width(), frame.height(), frame.pixel_format(), frame.is_gpu(), past));
        })
        .expect("empieza la captura");
        let window = TestWindow::open();
        let started = Instant::now();
        let mut step = 0;
        while started.elapsed() < Duration::from_millis(1500) {
            if let Some(window) = &window {
                step += 1;
                window.move_to(100 + (step % 20) * 10, 100 + (step % 7) * 10);
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let got = frames.lock().clone();
        println!("{} frames de {}×{}", got.len(), display.width, display.height);
        assert!(!got.is_empty(), "llega al menos un frame");
        assert!(got.len() <= 60, "respeta el límite de fps ({})", got.len());
        for &(w, h, format, on_gpu, past) in &got {
            assert_eq!((w, h), (display.width as usize, display.height as usize));
            assert_eq!(format, BGRA);
            assert!(on_gpu && past);
        }
        assert!(stream.last_frame().is_some());
        assert!(!stream.closed());
        drop(stream);
        if let Some(window) = window {
            window.close();
        }
    }

    #[test]
    fn capture_of_a_destroyed_window_reports_closed() {
        if !supported() || displays().is_empty() {
            return;
        }
        let Some(window) = TestWindow::open() else {
            return;
        };
        let frames = Arc::new(AtomicU64::new(0));
        let counter = frames.clone();
        let target = Target::Window { id: window.id, cursor: false };
        let stream = ScreenStream::start(&target, 60, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .expect("empieza la captura de la ventana");
        std::thread::sleep(Duration::from_millis(400));
        println!("{} frames de la ventana", frames.load(Ordering::Relaxed));
        assert!(!stream.closed());
        window.close();
        let started = Instant::now();
        while !stream.closed() && started.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(stream.closed(), "Closed llega al destruir la ventana");
    }

    #[test]
    fn capture_rejects_unknown_targets() {
        if !supported() {
            return;
        }
        assert!(ScreenStream::start(&Target::Display { id: 0, cursor: false }, 30, |_, _| {}).is_err());
        assert!(ScreenStream::start(&Target::Window { id: 0, cursor: false }, 30, |_, _| {}).is_err());
    }

    #[test]
    fn capture_converts_qpc_times_into_recent_instants() {
        let mut counter = 0i64;
        // SAFETY: salida local.
        unsafe { QueryPerformanceCounter(&mut counter) }.unwrap();
        let now_100ns = (i128::from(counter) * 10_000_000 / i128::from(qpc_frequency())) as i64;
        let before = Instant::now();
        let at = captured_at(TimeSpan { Duration: now_100ns - 100_000 });
        assert!(at <= before && before.duration_since(at) < Duration::from_millis(50));
        let ancient = captured_at(TimeSpan { Duration: 0 });
        assert!(Instant::now().duration_since(ancient) <= Duration::from_millis(1100));
        assert_eq!(stable_id("x"), stable_id("x"));
    }
}
