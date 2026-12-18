//! Páginas web fuera de pantalla con WebView2 (fuentes de navegador).
//!
//! Cada página vive en su propio hilo STA con bucle de mensajes (WebView2 lo
//! exige). La vista se aloja por composición (`CompositionController`) en un
//! `ContainerVisual` de Windows.UI.Composition que no está en ninguna ventana:
//! nada aparece en pantalla, en la barra de tareas ni en Alt-Tab, y la página
//! nunca recibe foco ni ratón. Ese visual se captura con
//! Windows.Graphics.Capture (`CreateFromVisual`) directamente en la GPU, con
//! alfa: el fondo de la vista es transparente y los overlays se componen
//! sobre la escena.
//!
//! WGC sólo entrega frames cuando el contenido cambia; aquí se limitan a los
//! fps pedidos.

use crate::d3d::{Gpu, gpu};
use crate::frame::{BGRA, BufferPool, PixelBuffer};
use parking_lot::Mutex;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CoreWebView2EnvironmentOptions,
    CreateCoreWebView2CompositionControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DownloadStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler, TrySuspendCompletedHandler,
};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::System::DispatcherQueueController;
use windows::UI::Composition::{Compositor, ContainerVisual, Visual};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW,
    PostQuitMessage, PostThreadMessageW, RegisterClassExW, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_USER, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows_core::{IInspectable, Interface, PCWSTR, PWSTR};

/// Mensaje de hilo con una orden para la página (`wparam` = orden).
const WM_PAGE: u32 = WM_APP + 0x57;
const CMD_SLEEP: usize = 0;
const CMD_WAKE: usize = 1;
const CMD_RELOAD: usize = 2;
const CMD_CLOSE: usize = 3;

/// Lo que puede tardar en arrancar el proceso del navegador (la primera vez,
/// con la carpeta de datos vacía, ronda el segundo).
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SIZE: u32 = 8192;

/// Todas las páginas comparten proceso de navegador: los argumentos tienen que
/// ser idénticos (si no, WebView2 rechaza el entorno). Sin las banderas de
/// segundo plano Chromium frenaría temporizadores y animaciones de una vista
/// que no está en ninguna ventana visible.
const BROWSER_ARGS: &str = "--autoplay-policy=no-user-gesture-required --disable-background-timer-throttling \
     --disable-renderer-backgrounding --disable-backgrounding-occluded-windows \
     --disable-features=CalculateNativeWinOcclusion";

/// Como el CSS por defecto de las fuentes de navegador de OBS.
const DEFAULT_CSS: &str = "body { background-color: rgba(0, 0, 0, 0); margin: 0 auto; overflow: hidden; }";

thread_local! {
    /// Marca los hilos que están dentro de `on_frame` (ver `crate::outside_callback`).
    static IN_FRAME: Cell<u32> = const { Cell::new(0) };
}

/// WebView2 Runtime instalado (viene con Windows 11 y con Edge en Windows 10).
pub fn available() -> bool {
    let mut version = PWSTR::null();
    // SAFETY: carpeta nula (el runtime instalado) y salida local; la cadena la
    // reserva el cargador con CoTaskMemAlloc y `take_pwstr` la libera.
    let found = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) }.is_ok();
    if version.is_null() {
        return false;
    }
    found && !webview2_com::take_pwstr(version).is_empty()
}

/// Estado compartido entre la página, su hilo y el de captura.
struct Shared {
    awake: AtomicBool,
    closed: AtomicBool,
    crashed: AtomicBool,
    frames: AtomicU64,
}

/// Hilo de la página y su aviso de fin.
struct Worker {
    thread: JoinHandle<()>,
    done: mpsc::Receiver<()>,
}

impl Worker {
    /// Espera a que el hilo termine (como mucho `CLOSE_TIMEOUT`); si no, lo suelta.
    fn finish(self) {
        match self.done.recv_timeout(CLOSE_TIMEOUT) {
            Err(mpsc::RecvTimeoutError::Timeout) => {
                log::warn!("WebView2: la página no se cerró en {CLOSE_TIMEOUT:?}; se abandona su hilo");
            }
            _ => {
                let _ = self.thread.join();
            }
        }
    }
}

/// Una página abierta. Al soltarla se cierra (y su proceso de render).
pub struct WebPage {
    shared: Arc<Shared>,
    thread_id: u32,
    worker: Option<Worker>,
}

impl WebPage {
    /// Abre `url` a `width`×`height` px con `css` inyectado en cada carga y
    /// entrega una captura BGRA premultiplicada por frame a `on_frame`.
    ///
    /// Bloquea hasta que la vista existe y ha empezado a navegar (unos cientos
    /// de ms; más la primera vez que arranca el navegador).
    pub fn open(url: &str, width: u32, height: u32, css: &str, fps: u32, on_frame: impl Fn(PixelBuffer) + Send + Sync + 'static) -> Result<Self, String> {
        let url = normalize_url(url).ok_or_else(|| format!("URL no válida: «{url}»"))?;
        if !(1..=MAX_SIZE).contains(&width) || !(1..=MAX_SIZE).contains(&height) {
            return Err(format!("tamaño de página no válido: {width}×{height}"));
        }
        if !available() {
            return Err("WebView2 Runtime no está instalado".into());
        }
        let gpu = gpu().ok_or("no hay dispositivo Direct3D 11")?;
        let buffers = BufferPool::gpu_copies(width, height, BGRA).ok_or("no se pudo reservar memoria de vídeo para la página")?;
        let fps = fps.clamp(1, 60);
        let shared = Arc::new(Shared {
            awake: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            crashed: AtomicBool::new(false),
            frames: AtomicU64::new(0),
        });
        let sink = Arc::new(FrameSink {
            gpu,
            buffers,
            width,
            height,
            interval: Duration::from_secs(1) / fps,
            next_due: Mutex::new(None),
            shared: shared.clone(),
            on_frame: Box::new(on_frame),
        });
        let params = Params { url, width, height, script: style_script(css), sink, shared: shared.clone() };

        let thread_id = Arc::new(AtomicU32::new(0));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let id = thread_id.clone();
        let thread = std::thread::Builder::new()
            .name("midulive-web".into())
            .spawn(move || {
                crate::from_system(|| run(params, ready_tx, &id));
                let _ = done_tx.send(());
            })
            .map_err(|e| format!("no se pudo crear el hilo de la página: {e}"))?;
        let worker = Worker { thread, done: done_rx };

        let outcome = match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("WebView2 no respondió en {OPEN_TIMEOUT:?}")),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("el hilo de la página terminó sin abrirla".into()),
        };
        let page = Self { shared, thread_id: thread_id.load(Ordering::Acquire), worker: Some(worker) };
        // Si falló, soltar la página cierra el hilo (si sigue vivo) y espera a que termine.
        outcome.map(|()| page)
    }

    fn post(&self, command: usize) {
        if self.thread_id == 0 {
            return;
        }
        // SAFETY: sin punteros; si el hilo ya terminó, la llamada sólo falla.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_PAGE, WPARAM(command), LPARAM(0)) };
    }

    /// Captura (o deja de capturar) frames: sin nadie que los use no se gasta GPU.
    /// Dormida, la página se oculta y se suspende (temporizadores y render parados).
    pub fn set_awake(&self, awake: bool) {
        if self.shared.awake.swap(awake, Ordering::AcqRel) != awake {
            self.post(if awake { CMD_WAKE } else { CMD_SLEEP });
        }
    }

    /// Vuelve a cargar la página.
    pub fn reload(&self) {
        self.post(CMD_RELOAD);
    }

    /// El proceso de render de la página murió (o dejó de responder).
    pub fn crashed(&self) -> bool {
        self.shared.crashed.load(Ordering::Acquire)
    }

    /// Frames entregados desde que se abrió.
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Acquire)
    }
}

impl Drop for WebPage {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.post(CMD_CLOSE);
        if let Some(worker) = self.worker.take() {
            // Desde `on_frame` no se puede esperar: cerrar la sesión de captura
            // espera a que termine ese mismo callback.
            crate::outside_callback(&IN_FRAME, "midulive-web-close", move || worker.finish());
        }
    }
}

/// Recibe los frames de WGC (en sus hilos), los limita a los fps pedidos y los
/// copia en la GPU a imágenes propias.
struct FrameSink {
    gpu: &'static Gpu,
    buffers: BufferPool,
    width: u32,
    height: u32,
    interval: Duration,
    next_due: Mutex<Option<Instant>>,
    shared: Arc<Shared>,
    on_frame: Box<dyn Fn(PixelBuffer) + Send + Sync>,
}

impl FrameSink {
    fn arrived(&self, pool: &Direct3D11CaptureFramePool) {
        let Ok(frame) = pool.TryGetNextFrame() else { return };
        if self.shared.awake.load(Ordering::Acquire)
            && !self.shared.closed.load(Ordering::Acquire)
            && self.due()
            && let Some(buffer) = self.copy(&frame)
        {
            self.shared.frames.fetch_add(1, Ordering::AcqRel);
            (self.on_frame)(buffer);
        }
        let _ = frame.Close();
    }

    /// ¿Toca entregar ya? Mantiene la cadencia si los frames llegan a tiempo y
    /// la reinicia si se ha quedado atrás (página quieta o dormida).
    fn due(&self) -> bool {
        let now = Instant::now();
        let mut next = self.next_due.lock();
        if let Some(due) = *next
            && now + self.interval / 4 < due
        {
            return false;
        }
        let base = match *next {
            Some(due) if now < due + self.interval => due,
            _ => now,
        };
        *next = Some(base + self.interval);
        true
    }

    fn copy(&self, frame: &Direct3D11CaptureFrame) -> Option<PixelBuffer> {
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface().ok()?.cast().ok()?;
        // SAFETY: la superficie de un frame de WGC es una textura de D3D11 del
        // dispositivo del pool (el nuestro).
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.ok()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: GetDesc rellena una estructura propia.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width < self.width || desc.Height < self.height || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return None;
        }
        let surface = self.buffers.next_surface()?;
        surface.copy_region_from(self.gpu, &texture, 0, 0);
        Some(self.buffers.wrap(surface))
    }
}

/// Lo que necesita el hilo de la página para abrirla.
struct Params {
    url: String,
    width: u32,
    height: u32,
    script: String,
    sink: Arc<FrameSink>,
    shared: Arc<Shared>,
}

/// Vista ya creada y su captura. Vive en el hilo de la página.
struct Host {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    capture: Capture,
}

struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    _item: GraphicsCaptureItem,
}

impl Host {
    fn set_awake(&self, awake: bool) {
        // SAFETY: objetos COM vivos usados desde su hilo STA.
        unsafe {
            if awake {
                if let Ok(webview) = self.webview.cast::<ICoreWebView2_3>() {
                    let _ = webview.Resume();
                }
                let _ = self.controller.SetIsVisible(true);
            } else {
                // TrySuspend exige la vista oculta.
                let _ = self.controller.SetIsVisible(false);
                if let Ok(webview) = self.webview.cast::<ICoreWebView2_3>() {
                    let done = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
                    let _ = webview.TrySuspend(&done);
                }
            }
        }
    }

    fn reload(&self) {
        // SAFETY: vista viva usada desde su hilo STA.
        if let Err(e) = unsafe { self.webview.Reload() } {
            log::warn!("WebView2: no se pudo recargar la página: {e}");
        }
    }

    fn close(self) {
        let _ = self.capture.session.Close();
        let _ = self.capture.pool.Close();
        // SAFETY: controlador vivo usado desde su hilo STA; después no se vuelve a usar.
        let _ = unsafe { self.controller.Close() };
    }
}

/// Ventana oculta que hace de padre de la vista (nunca se muestra).
struct HostWindow(HWND);

impl HostWindow {
    fn create(width: u32, height: u32) -> Result<Self, String> {
        static CLASS: OnceLock<Option<Vec<u16>>> = OnceLock::new();
        let class = CLASS
            .get_or_init(|| {
                let name = crate::wide("MiduliveWebHost");
                // SAFETY: módulo del propio ejecutable; la clase apunta a un nombre
                // que vive lo que el proceso (en el OnceLock) y a un procedimiento estático.
                unsafe {
                    let instance = GetModuleHandleW(None).ok()?;
                    let wc = WNDCLASSEXW {
                        cbSize: size_of::<WNDCLASSEXW>() as u32,
                        lpfnWndProc: Some(host_proc),
                        hInstance: instance.into(),
                        lpszClassName: PCWSTR(name.as_ptr()),
                        ..Default::default()
                    };
                    (RegisterClassExW(&wc) != 0).then_some(name)
                }
            })
            .as_ref()
            .ok_or("no se pudo registrar la clase de ventana de las páginas")?;
        // SAFETY: clase registrada arriba; ventana emergente que nunca se muestra
        // (sin WS_VISIBLE ni ShowWindow), fuera de cualquier pantalla y sin activarse.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                -32000,
                -32000,
                width as i32,
                height as i32,
                None,
                None,
                Some(instance.into()),
                None,
            )
        }
        .map_err(|e| format!("no se pudo crear la ventana de la página: {e}"))?;
        Ok(Self(hwnd))
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // SAFETY: ventana propia creada en este mismo hilo.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: reenvía los argumentos que el sistema acaba de pasar.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Deshace `CoInitializeEx` al salir del hilo.
struct ComScope;

impl Drop for ComScope {
    fn drop(&mut self) {
        // SAFETY: empareja el CoInitializeEx correcto de este hilo.
        unsafe { CoUninitialize() };
    }
}

/// Contexto compartido por los callbacks de WebView2 (todos en el hilo de la página).
struct Context {
    params: Params,
    window: HostWindow,
    root: ContainerVisual,
    host: RefCell<Option<Host>>,
    ready: RefCell<Option<mpsc::Sender<Result<(), String>>>>,
}

impl Context {
    /// Avisa a `open` (una sola vez).
    fn report(&self, result: Result<(), String>) {
        if let Some(ready) = self.ready.borrow_mut().take() {
            let _ = ready.send(result);
        }
    }

    /// La apertura falló: se avisa y se sale del bucle de mensajes.
    fn fail(&self, error: String) {
        log::warn!("WebView2: {error}");
        self.report(Err(error));
        // SAFETY: sin punteros; sólo encola WM_QUIT en este hilo.
        unsafe { PostQuitMessage(0) };
    }
}

/// Cuerpo del hilo de una página: prepara COM, la composición y la ventana,
/// pide el entorno de WebView2 y bombea mensajes hasta que la cierran.
fn run(params: Params, ready: mpsc::Sender<Result<(), String>>, thread_id: &AtomicU32) {
    // SAFETY: inicialización de COM de este hilo, emparejada por `ComScope`.
    if let Err(e) = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok() {
        let _ = ready.send(Err(format!("COM (STA) no disponible: {e}")));
        return;
    }
    let _com = ComScope;
    let mut msg = MSG::default();
    // SAFETY: sólo afecta a este hilo; `msg` es local. PeekMessage crea la cola
    // de mensajes del hilo antes de publicar su id (PostThreadMessage falla sin ella).
    unsafe {
        // Píxeles físicos: la vista no se escala con los DPI del monitor.
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        thread_id.store(GetCurrentThreadId(), Ordering::Release);
    }

    let setup = || -> Result<(DispatcherQueueController, Compositor, Rc<Context>), String> {
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        };
        // SAFETY: estructura local; la cola queda ligada a este hilo, que bombea mensajes.
        let queue = unsafe { CreateDispatcherQueueController(options) }.map_err(|e| format!("DispatcherQueue: {e}"))?;
        let compositor = Compositor::new().map_err(|e| format!("Compositor: {e}"))?;
        let root = compositor.CreateContainerVisual().map_err(|e| format!("ContainerVisual: {e}"))?;
        root.SetSize(windows_numerics::Vector2 { X: params.width as f32, Y: params.height as f32 })
            .map_err(|e| format!("ContainerVisual: {e}"))?;
        let window = HostWindow::create(params.width, params.height)?;
        let context =
            Rc::new(Context { params, window, root, host: RefCell::new(None), ready: RefCell::new(Some(ready.clone())) });
        Ok((queue, compositor, context))
    };
    let (_queue, _compositor, context) = match setup() {
        Ok(parts) => parts,
        Err(e) => {
            log::warn!("WebView2: {e}");
            let _ = ready.send(Err(e));
            return;
        }
    };
    drop(ready);
    if let Err(e) = create_environment(&context) {
        context.fail(e);
    }

    loop {
        // SAFETY: `msg` es local; bucle de mensajes estándar de este hilo.
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            break;
        }
        if msg.hwnd.is_invalid() && msg.message == WM_PAGE {
            command(&context, msg.wParam.0);
            continue;
        }
        // SAFETY: mensaje recién sacado de la cola de este hilo.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if let Some(host) = context.host.borrow_mut().take() {
        host.close();
    }
    context.report(Err("la página se cerró mientras se abría".into()));
}

fn command(context: &Context, command: usize) {
    crate::from_system(|| {
        let host = context.host.borrow();
        match command {
            CMD_CLOSE => {
                drop(host);
                if let Some(host) = context.host.borrow_mut().take() {
                    host.close();
                }
                // SAFETY: sin punteros; encola WM_QUIT en este hilo.
                unsafe { PostQuitMessage(0) };
            }
            CMD_SLEEP | CMD_WAKE => {
                if let Some(host) = host.as_ref() {
                    host.set_awake(command == CMD_WAKE);
                }
            }
            CMD_RELOAD => {
                if let Some(host) = host.as_ref() {
                    host.reload();
                }
            }
            _ => {}
        }
    });
}

/// Carpeta de datos compartida por todas las páginas.
fn user_data_folder() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let folder = base.join("Midulive").join("WebView2");
    if let Err(e) = std::fs::create_dir_all(&folder) {
        log::warn!("WebView2: no se pudo crear {}: {e}", folder.display());
    }
    folder
}

fn create_environment(context: &Rc<Context>) -> Result<(), String> {
    let options: ICoreWebView2EnvironmentOptions = CoreWebView2EnvironmentOptions::default().into();
    let args = crate::wide(BROWSER_ARGS);
    let folder = crate::wide(&user_data_folder().to_string_lossy());
    let ctx = context.clone();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, environment| {
        crate::from_system(|| {
            if let Err(e) = environment_created(&ctx, result, environment) {
                ctx.fail(e);
            }
        });
        Ok(())
    }));
    // SAFETY: cadenas terminadas en nulo que viven toda la llamada (WebView2 las
    // copia); el callback llega por el bucle de mensajes de este hilo.
    unsafe {
        options.SetAdditionalBrowserArguments(PCWSTR(args.as_ptr())).map_err(|e| format!("opciones de WebView2: {e}"))?;
        CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), PCWSTR(folder.as_ptr()), &options, &handler)
            .map_err(|e| format!("no se pudo crear el entorno de WebView2: {e}"))
    }
}

fn environment_created(
    context: &Rc<Context>,
    result: windows_core::Result<()>,
    environment: Option<ICoreWebView2Environment>,
) -> Result<(), String> {
    result.map_err(|e| format!("no se pudo crear el entorno de WebView2: {e}"))?;
    let environment = environment.ok_or("WebView2 no devolvió el entorno")?;
    let environment: ICoreWebView2Environment3 =
        environment.cast().map_err(|e| format!("WebView2 demasiado antiguo (sin composición): {e}"))?;
    let ctx = context.clone();
    let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(move |result, controller| {
        crate::from_system(|| {
            let opened = result
                .map_err(|e| format!("no se pudo crear la vista: {e}"))
                .and_then(|()| controller.ok_or_else(|| "WebView2 no devolvió la vista".to_string()))
                .and_then(|controller| controller_created(&ctx, controller));
            if let Err(e) = opened {
                ctx.fail(e);
            }
        });
        Ok(())
    }));
    // SAFETY: ventana propia de este hilo, viva mientras exista el contexto.
    unsafe { environment.CreateCoreWebView2CompositionController(context.window.0, &handler) }
        .map_err(|e| format!("no se pudo crear la vista: {e}"))
}

fn controller_created(context: &Rc<Context>, composition: ICoreWebView2CompositionController) -> Result<(), String> {
    let params = &context.params;
    let err = |what: &'static str| move |e: windows_core::Error| format!("WebView2 ({what}): {e}");
    let controller: ICoreWebView2Controller = composition.cast().map_err(err("controlador"))?;
    // SAFETY: objetos COM recién creados, usados desde su hilo STA; los
    // manejadores son objetos COM propios que WebView2 retiene mientras los usa.
    let webview = unsafe {
        // Un píxel por px de CSS sea cual sea la escala del monitor.
        if let Ok(controller3) = controller.cast::<ICoreWebView2Controller3>() {
            controller3.SetBoundsMode(COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS).map_err(err("escala"))?;
            controller3.SetShouldDetectMonitorScaleChanges(false).map_err(err("escala"))?;
            controller3.SetRasterizationScale(1.0).map_err(err("escala"))?;
        }
        let bounds = RECT { left: 0, top: 0, right: params.width as i32, bottom: params.height as i32 };
        controller.SetBounds(bounds).map_err(err("tamaño"))?;
        let controller2: ICoreWebView2Controller2 = controller.cast().map_err(err("fondo"))?;
        controller2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 }).map_err(err("fondo"))?;
        let root: IInspectable = context.root.cast().map_err(err("visual"))?;
        composition.SetRootVisualTarget(&root.cast::<windows_core::IUnknown>().map_err(err("visual"))?).map_err(err("visual"))?;
        controller.SetIsVisible(true).map_err(err("visibilidad"))?;

        let webview = controller.CoreWebView2().map_err(err("vista"))?;
        configure(&webview, &params.shared);
        webview
    };

    let capture = start_capture(&context.root, params)?;
    *context.host.borrow_mut() = Some(Host { controller, webview: webview.clone(), capture });

    // Se navega cuando el script de estilos ya está registrado: así se aplica
    // también al primer documento.
    let ctx = context.clone();
    let added = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, _id| {
        crate::from_system(|| {
            if let Err(e) = result {
                log::warn!("WebView2: no se pudo inyectar el CSS: {e}");
            }
            let Some(webview) = ctx.host.borrow().as_ref().map(|h| h.webview.clone()) else { return };
            let url = crate::wide(&ctx.params.url);
            // SAFETY: cadena terminada en nulo viva durante la llamada; vista de este hilo.
            match unsafe { webview.Navigate(PCWSTR(url.as_ptr())) } {
                Ok(()) => ctx.report(Ok(())),
                Err(e) => ctx.fail(format!("no se pudo abrir «{}»: {e}", ctx.params.url)),
            }
        });
        Ok(())
    }));
    let script = crate::wide(&params.script);
    // SAFETY: cadena terminada en nulo viva durante la llamada (WebView2 la copia).
    unsafe { webview.AddScriptToExecuteOnDocumentCreated(PCWSTR(script.as_ptr()), &added) }.map_err(err("CSS"))
}

/// Ajustes de la vista: sin diálogos, menús, ventanas nuevas ni descargas (nada
/// que pueda aparecer en pantalla), sin sonido y con aviso si el render muere.
///
/// # Safety
/// `webview` se usa desde su hilo STA.
unsafe fn configure(webview: &ICoreWebView2, shared: &Arc<Shared>) {
    let crashed = shared.clone();
    let failed = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        crate::from_system(|| {
            let Some(args) = args else { return };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            // SAFETY: salida local; argumentos válidos durante el evento.
            if unsafe { args.ProcessFailedKind(&mut kind) }.is_err() {
                return;
            }
            // Los de GPU, utilidades o iframes los recupera Chromium solo.
            if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
            {
                log::warn!("WebView2: el proceso de la página falló ({})", kind.0);
                crashed.crashed.store(true, Ordering::Release);
            }
        });
        Ok(())
    }));
    let popups = NewWindowRequestedEventHandler::create(Box::new(|_, args| {
        if let Some(args) = args {
            // SAFETY: argumentos válidos durante el evento.
            let _ = unsafe { args.SetHandled(true) };
        }
        Ok(())
    }));
    let downloads = DownloadStartingEventHandler::create(Box::new(|_, args| {
        if let Some(args) = args {
            // SAFETY: argumentos válidos durante el evento.
            let _ = unsafe { args.SetCancel(true) };
        }
        Ok(())
    }));
    let mut token = 0i64;
    // SAFETY: lo garantiza quien llama; los manejadores son objetos COM propios
    // que WebView2 retiene mientras viva la vista.
    unsafe {
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetAreDefaultScriptDialogsEnabled(false);
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
            let _ = settings.SetAreDevToolsEnabled(false);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsZoomControlEnabled(false);
        }
        if let Ok(webview8) = webview.cast::<ICoreWebView2_8>() {
            let _ = webview8.SetIsMuted(true);
        }
        if let Err(e) = webview.add_ProcessFailed(&failed, &mut token) {
            log::warn!("WebView2: sin aviso de fallos del render: {e}");
        }
        let _ = webview.add_NewWindowRequested(&popups, &mut token);
        if let Ok(webview4) = webview.cast::<ICoreWebView2_4>() {
            let _ = webview4.add_DownloadStarting(&downloads, &mut token);
        }
    }
}

/// Captura el visual raíz con Windows.Graphics.Capture en el dispositivo compartido.
fn start_capture(root: &ContainerVisual, params: &Params) -> Result<Capture, String> {
    let err = |what: &'static str| move |e: windows_core::Error| format!("captura de la página ({what}): {e}");
    let dxgi = params.sink.gpu.dxgi_device().ok_or("captura de la página: sin dispositivo DXGI")?;
    // SAFETY: dispositivo DXGI vivo del dispositivo D3D11 del proceso.
    let device: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }.and_then(|d| d.cast()).map_err(err("dispositivo"))?;
    let visual: Visual = root.cast().map_err(err("visual"))?;
    let item = GraphicsCaptureItem::CreateFromVisual(&visual).map_err(err("elemento"))?;
    let size = SizeInt32 { Width: params.width as i32, Height: params.height as i32 };
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)
        .map_err(err("pool"))?;
    let sink = params.sink.clone();
    pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
        crate::deliver(&IN_FRAME, || {
            if let Ok(pool) = pool.ok() {
                sink.arrived(pool);
            }
        });
        Ok(())
    }))
    .map_err(err("evento"))?;
    let session = pool.CreateCaptureSession(&item).map_err(err("sesión"))?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    // Windows 11 24H2+: WGC no compone más frames de los que se van a usar.
    let ticks = (params.sink.interval.as_nanos() / 100).min(i64::MAX as u128) as i64;
    let _ = session.SetMinUpdateInterval(TimeSpan { Duration: ticks });
    session.StartCapture().map_err(err("inicio"))?;
    Ok(Capture { session, pool, _item: item })
}

/// Script que añade el CSS por defecto y `css` al documento principal en
/// cuanto existe el DOM (después de los estilos de la página, como OBS).
fn style_script(css: &str) -> String {
    let mut sheet = String::from(DEFAULT_CSS);
    if !css.trim().is_empty() {
        sheet.push('\n');
        sheet.push_str(css);
    }
    format!(
        "(() => {{ if (window.top !== window) return; const css = {}; const add = () => {{ \
         const style = document.createElement('style'); style.textContent = css; \
         (document.head || document.documentElement).appendChild(style); }}; \
         if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', add, {{ once: true }}); \
         else add(); }})();",
        json_string(&sheet)
    )
}

/// Literal de cadena JSON (válido en JavaScript, también dentro de `<script>`).
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// URL navegable: http(s), `file:`, `data:` y `about:` tal cual; una ruta
/// absoluta de Windows se convierte en `file:///`. `None` si no es válida.
fn normalize_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_control) {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    for scheme in ["http://", "https://"] {
        if let Some(rest) = lower.strip_prefix(scheme) {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            return (!host.is_empty() && !url.contains(char::is_whitespace)).then(|| url.to_string());
        }
    }
    if lower.starts_with("file:") {
        return (url.len() > "file:///".len()).then(|| url.to_string());
    }
    if lower.starts_with("data:") || lower.starts_with("about:") {
        return Some(url.to_string());
    }
    file_url(url)
}

/// `C:\a b\x.html` → `file:///C:/a%20b/x.html`; `\\srv\share\x` → `file://srv/share/x`.
fn file_url(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
    let unc = path.starts_with("\\\\") || path.starts_with("//");
    if !drive && !unc {
        return None;
    }
    let normalized = path.replace('\\', "/");
    let (prefix, rest) = if unc { ("file://", normalized.trim_start_matches('/')) } else { ("file:///", normalized.as_str()) };
    if rest.len() < 2 {
        return None;
    }
    let mut out = String::from(prefix);
    for byte in rest.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' | b'!' | b'$' | b'&' | b'\''
            | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b'@' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_validated_and_paths_become_file_urls() {
        assert_eq!(normalize_url("https://example.com/a?b").as_deref(), Some("https://example.com/a?b"));
        assert_eq!(normalize_url("  http://localhost:8080 ").as_deref(), Some("http://localhost:8080"));
        assert_eq!(normalize_url("C:\\Overlays\\mi alerta#1.html").as_deref(), Some("file:///C:/Overlays/mi%20alerta%231.html"));
        assert_eq!(normalize_url("D:/x/ñ.html").as_deref(), Some("file:///D:/x/%C3%B1.html"));
        assert_eq!(normalize_url("\\\\nas\\share\\a.html").as_deref(), Some("file://nas/share/a.html"));
        assert_eq!(normalize_url("file:///C:/a.html").as_deref(), Some("file:///C:/a.html"));
        assert!(normalize_url("data:text/html,<p>hola</p>").is_some());
        for bad in ["", "   ", "http://", "https:// x", "relativo/a.html", "ftp:x", "C:", "file://", "http://a\nb"] {
            assert_eq!(normalize_url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn css_is_escaped_into_the_script() {
        assert_eq!(json_string("a\"b\\c\n</style>"), "\"a\\\"b\\\\c\\n\\u003c/style>\"");
        let script = style_script("div { color: red; }");
        assert!(script.contains("margin: 0 auto"));
        assert!(script.contains("div { color: red; }"));
        assert!(style_script("").contains("overflow: hidden"));
    }

    const PAGE: &str = "<!doctype html><html><head><style>\
        #box { position: absolute; left: 0; top: 0; width: 100px; height: 100px; background: red; }\
        #spin { position: absolute; left: 300px; top: 200px; width: 40px; height: 40px; background: blue;\
                animation: move 1s linear infinite; }\
        #half { position: absolute; left: 0; top: 150px; width: 50px; height: 50px; background: rgba(0, 0, 255, 0.5); }\
        @keyframes move { from { transform: translateX(0); } to { transform: translateX(200px); } }\
        </style></head><body><div id=\"box\"></div><div id=\"spin\"></div><div id=\"half\"></div></body></html>";

    struct Probe {
        page: WebPage,
        last: Arc<Mutex<Option<PixelBuffer>>>,
    }

    fn open(css: &str) -> Option<Probe> {
        if !available() || gpu().is_none() {
            eprintln!("WebView2 o Direct3D 11 no disponibles: se omite la prueba");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pagina de prueba.html");
        std::fs::write(&file, PAGE).unwrap();
        // El archivo se lee al navegar; la carpeta se mantiene viva con `keep`.
        let path = dir.keep().join("pagina de prueba.html");
        let last = Arc::new(Mutex::new(None));
        let sink = last.clone();
        let started = Instant::now();
        let page = WebPage::open(&path.to_string_lossy(), 640, 360, css, 30, move |frame| {
            *sink.lock() = Some(frame);
        })
        .expect("abre la página");
        eprintln!("open: {:?}", started.elapsed());
        Some(Probe { page, last })
    }

    fn wait_frame(probe: &Probe, timeout: Duration, ready: impl Fn(&PixelBuffer) -> bool) -> Option<PixelBuffer> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let Some(frame) = probe.last.lock().clone()
                && ready(&frame)
            {
                return Some(frame);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// BGRA del píxel (x, y).
    fn pixel(frame: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let lock = frame.lock_read().expect("lectura del frame");
        let plane = lock.plane(0).unwrap();
        let row = plane.row(y, plane.width * 4);
        [row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]]
    }

    fn visible_windows_of_process() -> usize {
        use windows::Win32::Foundation::{HWND, LPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible};
        unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> windows_core::BOOL {
            // SAFETY: `data` es el puntero a la tupla local de abajo, viva durante
            // EnumWindows; el nombre de la clase se lee en un búfer local.
            unsafe {
                let (pid, count) = &mut *(data.0 as *mut (u32, usize));
                let mut owner = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut owner));
                let mut class = [0u16; 64];
                let len = GetClassNameW(hwnd, &mut class).max(0) as usize;
                // Sólo las de las páginas: otras pruebas del proceso abren ventanas propias.
                let ours = matches!(String::from_utf16_lossy(&class[..len]).as_str(), "MiduliveWebHost" | "Chrome_WidgetWin_0" | "Chrome_WidgetWin_1");
                if owner == *pid && ours && IsWindowVisible(hwnd).as_bool() {
                    *count += 1;
                }
            }
            true.into()
        }
        let mut state = (std::process::id(), 0usize);
        // SAFETY: el callback sólo usa `state` durante la llamada.
        let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut state as *mut _ as isize)) };
        state.1
    }

    #[test]
    fn web_page_renders_transparent_frames_with_alpha() {
        let Some(probe) = open("") else { return };
        let frame = wait_frame(&probe, Duration::from_secs(5), |f| pixel(f, 50, 50) == [0, 0, 255, 255])
            .expect("llega un frame con el cuadrado rojo en 5 s");
        assert_eq!((frame.width(), frame.height()), (640, 360));
        assert!(frame.is_gpu());
        assert_eq!(pixel(&frame, 50, 50), [0, 0, 255, 255], "rojo opaco");
        assert_eq!(pixel(&frame, 99, 99), [0, 0, 255, 255], "un píxel por px de CSS");
        let [b, g, r, a] = pixel(&frame, 25, 175);
        assert!(a.abs_diff(128) <= 2 && b.abs_diff(a) <= 2 && g == 0 && r == 0, "alfa premultiplicado: {:?}", [b, g, r, a]);
        for (x, y) in [(100, 50), (50, 100), (150, 50), (600, 20), (50, 300), (639, 359)] {
            assert_eq!(pixel(&frame, x, y)[3], 0, "transparente en ({x}, {y})");
        }
        assert_eq!(visible_windows_of_process(), 0, "ninguna ventana visible");
        assert!(!probe.page.crashed());

        // La animación sigue: llegan frames a unos 30 fps.
        let cpu = crate::process::cpu_time_secs();
        let before = probe.page.frames();
        std::thread::sleep(Duration::from_secs(2));
        let delivered = probe.page.frames() - before;
        let cpu = crate::process::cpu_time_secs() - cpu;
        eprintln!(
            "frames en 2 s: {delivered} ({:.1} fps); CPU del proceso: {:.2} ms/frame ({:.1} % de un núcleo)",
            delivered as f64 / 2.0,
            cpu * 1000.0 / delivered.max(1) as f64,
            cpu / 2.0 * 100.0
        );
        assert!((30..=75).contains(&delivered), "≈30 fps: {delivered} frames en 2 s");

        // Dormida no entrega nada; despierta, vuelve.
        probe.page.set_awake(false);
        std::thread::sleep(Duration::from_millis(300));
        let asleep = probe.page.frames();
        std::thread::sleep(Duration::from_secs(1));
        assert!(probe.page.frames() <= asleep + 1, "dormida no entrega frames");
        probe.page.set_awake(true);
        let start = Instant::now();
        while probe.page.frames() < asleep + 5 && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(probe.page.frames() >= asleep + 5, "despierta vuelve a entregar frames");

        probe.page.reload();
        std::thread::sleep(Duration::from_millis(500));
        let frames = probe.page.frames();
        std::thread::sleep(Duration::from_millis(500));
        assert!(probe.page.frames() > frames, "tras recargar sigue animada");

        let closing = Instant::now();
        drop(probe);
        assert!(closing.elapsed() < Duration::from_millis(2500), "cerrar no bloquea: {:?}", closing.elapsed());
    }

    #[test]
    fn web_page_applies_injected_css() {
        let Some(probe) = open("div#box { background: lime !important; }") else { return };
        let frame = wait_frame(&probe, Duration::from_secs(5), |f| pixel(f, 50, 50) == [0, 255, 0, 255]);
        assert!(frame.is_some(), "el CSS inyectado pinta el cuadrado de verde");
    }

    #[test]
    fn web_page_rejects_invalid_urls() {
        assert!(WebPage::open("no es una url", 640, 360, "", 30, |_| {}).is_err());
        assert!(WebPage::open("https://example.com", 0, 360, "", 30, |_| {}).is_err());
    }
}
