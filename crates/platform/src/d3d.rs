//! Dispositivo Direct3D 11 compartido por captura, composición, preview y
//! codificación, y las superficies (texturas) que circulan entre ellos.
//!
//! Hay un único dispositivo por proceso con la protección multihilo de D3D11
//! activada: así Media Foundation y Windows.Graphics.Capture pueden usarlo
//! desde sus hilos. Las secuencias de llamadas que dependen del estado del
//! contexto (fijar shaders, vistas…) van dentro de [`Gpu::context`], que toma
//! el mismo cerrojo que usan ellos.
//!
//! Orden de cerrojos: con el del dispositivo tomado no se pide ningún otro
//! (ni el de las cachés de aquí ni el `OnceLock` de la subida de un frame), y
//! con uno propio tomado no se suelta ningún recurso de D3D11 (soltarlo puede
//! necesitar el del dispositivo). Si no, dos hilos se bloquean entre sí.

use crate::frame::{BGRA, GRAY8, NV12_FULL, NV12_VIDEO};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::OnceLock;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D11_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter, IDXGIAdapter1,
    IDXGIDevice, IDXGIFactory1, IDXGIFactory6,
};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows_core::Interface;

/// El dispositivo D3D11 del proceso.
pub struct Gpu {
    pub(crate) device: ID3D11Device,
    context: ID3D11DeviceContext,
    multithread: ID3D11Multithread,
    pub(crate) device3: Option<ID3D11Device3>,
    /// Admite texturas NV12 como destino de render (vistas por plano).
    pub(crate) nv12_targets: bool,
    info: AdapterInfo,
    manager: OnceLock<Option<(IMFDXGIDeviceManager, u32)>>,
    staging: Mutex<Vec<(StagingKey, ID3D11Texture2D)>>,
    uploads: Mutex<HashMap<(u32, u32, u32), Vec<Surface>>>,
}

// SAFETY: el dispositivo se crea con la protección multihilo de D3D11 activada:
// el runtime serializa cada llamada al contexto inmediato, y las secuencias que
// comparten estado se hacen dentro de `Gpu::context` (el mismo cerrojo). Los
// objetos de D3D11 no están ligados al hilo que los creó.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

type StagingKey = (DXGI_FORMAT, u32, u32);

/// Contexto inmediato con el cerrojo del dispositivo tomado (`Enter`/`Leave`).
pub struct Context<'a> {
    gpu: &'a Gpu,
}

impl std::ops::Deref for Context<'_> {
    type Target = ID3D11DeviceContext;
    fn deref(&self) -> &ID3D11DeviceContext {
        &self.gpu.context
    }
}

impl Drop for Context<'_> {
    fn drop(&mut self) {
        // SAFETY: empareja el `Enter` de `Gpu::context` en este mismo hilo.
        unsafe { self.gpu.multithread.Leave() };
    }
}

/// El dispositivo del proceso (se crea la primera vez). `None` si no hay
/// ninguna GPU con Direct3D 11 (p. ej. una máquina virtual sin aceleración).
pub fn gpu() -> Option<&'static Gpu> {
    static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
    GPU.get_or_init(|| match Gpu::create() {
        Ok(gpu) => {
            log::info!("Direct3D 11: {} (NV12 como destino: {})", gpu.info.name, gpu.nv12_targets);
            Some(gpu)
        }
        Err(e) => {
            log::error!("No se pudo crear el dispositivo Direct3D 11: {e}");
            None
        }
    })
    .as_ref()
}

/// Adaptador preferido: el de alto rendimiento (la gráfica dedicada en
/// portátiles híbridos, donde están NVENC/AMF), o el primero que no sea software.
fn preferred_adapter() -> Option<IDXGIAdapter1> {
    // SAFETY: llamadas de fábrica DXGI sin punteros propios.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        if let Ok(factory6) = factory.cast::<IDXGIFactory6>()
            && let Ok(adapter) = factory6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
            && !is_software(&adapter)
        {
            return Some(adapter);
        }
        (0..8).filter_map(|i| factory.EnumAdapters1(i).ok()).find(|a| !is_software(a))
    }
}

fn is_software(adapter: &IDXGIAdapter1) -> bool {
    // SAFETY: GetDesc1 rellena una estructura propia.
    unsafe { adapter.GetDesc1() }.is_ok_and(|d| (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0)
}

impl Gpu {
    fn create() -> windows_core::Result<Self> {
        let adapter = preferred_adapter().and_then(|a| a.cast::<IDXGIAdapter>().ok());
        let levels: [D3D_FEATURE_LEVEL; 3] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let mut device = None;
        let mut context = None;
        // SAFETY: punteros de salida locales; el adaptador (si hay) vive toda la llamada.
        unsafe {
            let driver = if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE
            };
            D3D11CreateDevice(
                adapter.as_ref(),
                driver,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device: ID3D11Device = device.ok_or_else(|| windows_core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let context = context.ok_or_else(|| windows_core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let multithread: ID3D11Multithread = context.cast()?;
        // SAFETY: activa la protección multihilo antes de compartir el dispositivo.
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
        let device3 = device.cast::<ID3D11Device3>().ok();
        let nv12_targets = device3.is_some() && {
            let needed = (D3D11_FORMAT_SUPPORT_TEXTURE2D.0 | D3D11_FORMAT_SUPPORT_RENDER_TARGET.0) as u32;
            // SAFETY: consulta de soporte de formato sin punteros propios.
            unsafe { device.CheckFormatSupport(DXGI_FORMAT_NV12) }.is_ok_and(|s| s & needed == needed)
        };
        let info = adapter_info(&device);
        Ok(Self {
            device,
            context,
            multithread,
            device3,
            nv12_targets,
            info,
            manager: OnceLock::new(),
            staging: Mutex::new(Vec::new()),
            uploads: Mutex::new(HashMap::new()),
        })
    }

    /// Nombre de la GPU («NVIDIA GeForce RTX 4070»…).
    pub fn name(&self) -> &str {
        &self.info.name
    }

    /// Todos los datos del adaptador.
    pub fn adapter(&self) -> &AdapterInfo {
        &self.info
    }

    /// LUID del adaptador (identifica la GPU en los contadores de rendimiento).
    pub fn luid(&self) -> u64 {
        self.info.luid
    }

    /// Id de fabricante PCI (0x10DE NVIDIA, 0x1002 AMD, 0x8086 Intel).
    pub fn vendor_id(&self) -> u32 {
        self.info.vendor_id
    }

    /// El contexto inmediato con el cerrojo del dispositivo tomado.
    pub(crate) fn context(&self) -> Context<'_> {
        // SAFETY: `Leave` lo llama el `Drop` del guardia en el mismo hilo.
        unsafe { self.multithread.Enter() };
        Context { gpu: self }
    }

    /// Gestor DXGI de Media Foundation para este dispositivo (los codificadores
    /// por hardware leen las texturas del compositor sin copiarlas).
    pub(crate) fn device_manager(&self) -> Option<&IMFDXGIDeviceManager> {
        self.manager
            .get_or_init(|| {
                if !crate::com::media_foundation() {
                    return None;
                }
                let mut token = 0u32;
                // SAFETY: punteros de salida locales; el dispositivo vive lo que el proceso.
                unsafe {
                    let mut manager = None;
                    MFCreateDXGIDeviceManager(&mut token, &mut manager).ok()?;
                    let manager: IMFDXGIDeviceManager = manager?;
                    manager.ResetDevice(&self.device, token).ok()?;
                    Some((manager, token))
                }
            })
            .as_ref()
            .map(|(manager, _)| manager)
    }

    /// Envía al driver lo encolado (no espera a que termine).
    pub(crate) fn flush(&self) {
        let ctx = self.context();
        // SAFETY: sin punteros.
        unsafe { ctx.Flush() };
    }

    /// Textura de lectura por CPU del mismo formato y tamaño (se reutilizan).
    fn staging(&self, format: DXGI_FORMAT, width: u32, height: u32) -> Option<ID3D11Texture2D> {
        let key = (format, width, height);
        {
            let mut cache = self.staging.lock();
            if let Some(i) = cache.iter().position(|(k, _)| *k == key) {
                let (_, tex) = cache.remove(i);
                cache.push((key, tex.clone()));
                return Some(tex);
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let tex = create_texture(&self.device, &desc, None)?;
        let evicted = {
            let mut cache = self.staging.lock();
            let evicted = (cache.len() >= 6).then(|| cache.remove(0));
            cache.push((key, tex.clone()));
            evicted
        };
        // Fuera del cerrojo de la caché (ver el orden de cerrojos).
        drop(evicted);
        Some(tex)
    }

    /// Copia `texture` a memoria. Devuelve las filas de cada plano (sin relleno).
    pub(crate) fn read_texture(&self, texture: &ID3D11Texture2D) -> Option<(Vec<u8>, usize)> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: GetDesc rellena una estructura propia.
        unsafe { texture.GetDesc(&mut desc) };
        let staging = self.staging(desc.Format, desc.Width, desc.Height)?;
        let (bytes_per_pixel, rows) = match desc.Format {
            DXGI_FORMAT_NV12 => (1, desc.Height as usize + desc.Height.div_ceil(2) as usize),
            DXGI_FORMAT_R8_UNORM => (1, desc.Height as usize),
            DXGI_FORMAT_R8G8_UNORM => (2, desc.Height as usize),
            _ => (4, desc.Height as usize),
        };
        let row = desc.Width as usize * bytes_per_pixel;
        let ctx = self.context();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: misma descripción en origen y destino; `mapped` es local y la
        // memoria mapeada se lee sólo hasta `Unmap`, sin pasar de `RowPitch * filas`.
        unsafe {
            ctx.CopyResource(&staging, texture);
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).ok()?;
            let pitch = mapped.RowPitch as usize;
            let mut out = vec![0u8; row * rows];
            let base = mapped.pData as *const u8;
            for y in 0..rows {
                std::ptr::copy_nonoverlapping(base.add(y * pitch), out.as_mut_ptr().add(y * row), row);
            }
            ctx.Unmap(&staging, 0);
            Some((out, row))
        }
    }

    /// Textura de subida (destino de `UpdateSubresource`) reutilizada si la hay.
    pub(crate) fn upload_surface(&self, fourcc: u32, width: u32, height: u32) -> Option<Surface> {
        let reused = self.uploads.lock().get_mut(&(fourcc, width, height)).and_then(Vec::pop);
        if let Some(surface) = reused {
            return Some(surface);
        }
        Surface::create(self, fourcc, width, height, SurfaceUse::Upload)
    }

    /// Devuelve una textura de subida para la siguiente imagen del mismo formato.
    pub(crate) fn recycle_upload(&self, surface: Surface) {
        let surplus = {
            let mut uploads = self.uploads.lock();
            let free = uploads.entry((surface.fourcc, surface.width, surface.height)).or_default();
            if free.len() < 4 {
                free.push(surface);
                None
            } else {
                Some(surface)
            }
        };
        // Fuera del cerrojo de la caché (ver el orden de cerrojos).
        drop(surplus);
    }

    /// Suelta las texturas de subida y de lectura que no se usan.
    pub fn trim(&self) {
        let uploads = std::mem::take(&mut *self.uploads.lock());
        let staging = std::mem::take(&mut *self.staging.lock());
        drop((uploads, staging));
    }

    pub(crate) fn dxgi_device(&self) -> Option<IDXGIDevice> {
        self.device.cast().ok()
    }
}

/// Datos del adaptador (para los informes que piden los servicios, como Twitch).
#[derive(Clone, Debug, Default)]
pub struct AdapterInfo {
    pub name: String,
    pub luid: u64,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_video_memory: u64,
    pub shared_system_memory: u64,
    /// Versión del driver («32.0.15.6094»), si se puede leer.
    pub driver_version: Option<String>,
}

fn adapter_info(device: &ID3D11Device) -> AdapterInfo {
    // SAFETY: consultas de solo lectura del adaptador del dispositivo.
    unsafe {
        let Ok(dxgi) = device.cast::<IDXGIDevice>() else { return AdapterInfo::default() };
        let Ok(adapter) = dxgi.GetAdapter() else { return AdapterInfo::default() };
        let Ok(adapter1) = adapter.cast::<IDXGIAdapter1>() else { return AdapterInfo::default() };
        let desc: DXGI_ADAPTER_DESC1 = adapter1.GetDesc1().unwrap_or_default();
        let luid = ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | desc.AdapterLuid.LowPart as u64;
        // La versión del driver de modo usuario: 4 campos de 16 bits.
        let driver_version = adapter.CheckInterfaceSupport(&IDXGIDevice::IID).ok().map(|v| {
            let v = v as u64;
            format!("{}.{}.{}.{}", v >> 48, (v >> 32) & 0xFFFF, (v >> 16) & 0xFFFF, v & 0xFFFF)
        });
        AdapterInfo {
            name: crate::from_wide(&desc.Description),
            luid,
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            dedicated_video_memory: desc.DedicatedVideoMemory as u64,
            shared_system_memory: desc.SharedSystemMemory as u64,
            driver_version,
        }
    }
}

pub(crate) fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
    initial: Option<&D3D11_SUBRESOURCE_DATA>,
) -> Option<ID3D11Texture2D> {
    let mut tex = None;
    // SAFETY: `desc` e `initial` son referencias válidas durante la llamada; si
    // hay datos iniciales, apuntan a filas de `SysMemPitch` bytes de la altura de la textura.
    match unsafe { device.CreateTexture2D(desc, initial.map(std::ptr::from_ref), Some(&mut tex)) } {
        Ok(()) => tex,
        Err(e) => {
            log::warn!("D3D11: no se pudo crear una textura {}×{} ({:?}): {e}", desc.Width, desc.Height, desc.Format);
            None
        }
    }
}

/// Para qué se crea una superficie.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SurfaceUse {
    /// Destino de render del compositor (y entrada de codificadores y preview).
    Render,
    /// Copia de un frame capturado por la GPU (sólo se lee en shaders).
    Copy,
    /// Imagen subida desde la CPU.
    Upload,
}

/// Una imagen en la GPU: una textura (BGRA, R8 o NV12) o, si el driver no
/// admite NV12 como destino de render (o es una subida desde CPU), sus dos
/// planos en dos texturas (R8 + R8G8).
pub(crate) struct Surface {
    pub textures: [Option<ID3D11Texture2D>; 2],
    pub srv: [Option<ID3D11ShaderResourceView>; 2],
    pub rtv: [Option<ID3D11RenderTargetView>; 2],
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
}

// SAFETY: ver `Gpu`: recursos de un dispositivo con protección multihilo.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

impl Surface {
    pub fn create(gpu: &Gpu, fourcc: u32, width: u32, height: u32, usage: SurfaceUse) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        let nv12 = fourcc == NV12_VIDEO || fourcc == NV12_FULL;
        let (default_usage, bind) = match usage {
            SurfaceUse::Render => (D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0),
            SurfaceUse::Copy | SurfaceUse::Upload => (D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE.0),
        };
        let desc = |format: DXGI_FORMAT, w: u32, h: u32, bind: i32| D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: default_usage,
            BindFlags: bind as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut surface = Self { textures: [None, None], srv: [None, None], rtv: [None, None], fourcc, width, height };
        // NV12 en una sola textura (la que leen y escriben los MFT de vídeo) si
        // el driver la admite: como destino de render o como copia de un frame
        // decodificado. Si no, dos texturas (R8 + R8G8).
        let native = match usage {
            SurfaceUse::Render => gpu.nv12_targets,
            SurfaceUse::Copy => gpu.device3.is_some(),
            SurfaceUse::Upload => false,
        };
        if nv12 && native && width % 2 == 0 && height % 2 == 0 {
            let device3 = gpu.device3.as_ref()?;
            let tex = create_texture(&gpu.device, &desc(DXGI_FORMAT_NV12, width, height, bind), None)?;
            for (plane, format) in [(0u32, DXGI_FORMAT_R8_UNORM), (1, DXGI_FORMAT_R8G8_UNORM)] {
                let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC1 {
                    Format: format,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC1_0 {
                        Texture2D: D3D11_TEX2D_SRV1 { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: plane },
                    },
                };
                let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC1 {
                    Format: format,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_RENDER_TARGET_VIEW_DESC1_0 { Texture2D: D3D11_TEX2D_RTV1 { MipSlice: 0, PlaneSlice: plane } },
                };
                let mut srv = None;
                let mut rtv = None;
                // SAFETY: descripciones locales válidas para un plano de la textura NV12.
                unsafe {
                    device3.CreateShaderResourceView1(&tex, Some(&srv_desc), Some(&mut srv)).ok()?;
                    if usage == SurfaceUse::Render {
                        device3.CreateRenderTargetView1(&tex, Some(&rtv_desc), Some(&mut rtv)).ok()?;
                    }
                }
                surface.srv[plane as usize] = srv.and_then(|v| v.cast().ok());
                surface.rtv[plane as usize] = rtv.and_then(|v| v.cast().ok());
            }
            surface.textures[0] = Some(tex);
            return Some(surface);
        }
        let planes: &[(DXGI_FORMAT, u32, u32)] = if nv12 {
            &[(DXGI_FORMAT_R8_UNORM, width, height), (DXGI_FORMAT_R8G8_UNORM, width.div_ceil(2), height.div_ceil(2))]
        } else if fourcc == GRAY8 {
            &[(DXGI_FORMAT_R8_UNORM, width, height)]
        } else if fourcc == BGRA {
            &[(DXGI_FORMAT_B8G8R8A8_UNORM, width, height)]
        } else {
            return None;
        };
        for (i, &(format, w, h)) in planes.iter().enumerate() {
            let tex = create_texture(&gpu.device, &desc(format, w, h, bind), None)?;
            let mut srv = None;
            // SAFETY: vista por defecto de una textura 2D propia.
            unsafe { gpu.device.CreateShaderResourceView(&tex, None, Some(&mut srv)).ok()? };
            surface.srv[i] = srv;
            if usage == SurfaceUse::Render {
                let mut rtv = None;
                // SAFETY: vista por defecto de una textura 2D propia con BIND_RENDER_TARGET.
                unsafe { gpu.device.CreateRenderTargetView(&tex, None, Some(&mut rtv)).ok()? };
                surface.rtv[i] = rtv;
            }
            surface.textures[i] = Some(tex);
        }
        Some(surface)
    }

    /// Una sola textura NV12 (la que aceptan los codificadores por hardware).
    pub fn native_nv12(&self) -> Option<&ID3D11Texture2D> {
        let nv12 = self.fourcc == NV12_VIDEO || self.fourcc == NV12_FULL;
        (nv12 && self.textures[1].is_none()).then(|| self.textures[0].as_ref()).flatten()
    }

    /// Tamaño de cada plano (el croma de NV12 a media resolución).
    pub fn plane_size(&self, plane: usize) -> (u32, u32) {
        let nv12 = self.fourcc == NV12_VIDEO || self.fourcc == NV12_FULL;
        if plane == 1 && nv12 { (self.width.div_ceil(2), self.height.div_ceil(2)) } else { (self.width, self.height) }
    }

    /// Escribe filas de CPU en el plano `plane` (sólo superficies de dos texturas).
    pub fn upload_plane(&self, gpu: &Gpu, plane: usize, data: &[u8], stride: usize) -> bool {
        let Some(tex) = self.textures.get(plane).and_then(Option::as_ref) else { return false };
        let (_, h) = self.plane_size(plane);
        if data.len() < stride.saturating_mul(h.saturating_sub(1) as usize) {
            return false;
        }
        let ctx = gpu.context();
        // SAFETY: `data` tiene al menos `stride * (alto - 1)` bytes más la última
        // fila (comprobado por quien llama con el tamaño del plano) y vive toda la llamada.
        unsafe { ctx.UpdateSubresource(tex, 0, None, data.as_ptr().cast(), stride as u32, 0) };
        true
    }

    /// Copia en la GPU un subrecurso de otra textura del mismo tamaño y formato
    /// (los decodificadores entregan frames de un array de texturas).
    pub fn copy_subresource_from(&self, gpu: &Gpu, source: &ID3D11Texture2D, subresource: u32) {
        let Some(tex) = &self.textures[0] else { return };
        let region = D3D11_BOX { left: 0, top: 0, front: 0, right: self.width, bottom: self.height, back: 1 };
        let ctx = gpu.context();
        // SAFETY: mismo formato y la caja cabe en el origen (lo garantiza quien
        // llama con el tamaño del frame); `subresource` existe en `source`.
        unsafe { ctx.CopySubresourceRegion(tex, 0, 0, 0, 0, source, subresource, Some(&region)) };
    }

    /// Copia parte de `source` (desde `(x, y)`) en esta superficie.
    pub fn copy_region_from(&self, gpu: &Gpu, source: &ID3D11Texture2D, x: u32, y: u32) {
        let Some(tex) = &self.textures[0] else { return };
        let region = D3D11_BOX { left: x, top: y, front: 0, right: x + self.width, bottom: y + self.height, back: 1 };
        let ctx = gpu.context();
        // SAFETY: la caja cabe en el origen (la recorta quien llama a su tamaño).
        unsafe { ctx.CopySubresourceRegion(tex, 0, 0, 0, 0, source, 0, Some(&region)) };
    }

    /// Lee la superficie a memoria: planos sin relleno, uno detrás de otro.
    pub fn read(&self, gpu: &Gpu) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for tex in self.textures.iter().flatten() {
            let (data, _) = gpu.read_texture(tex)?;
            out.extend_from_slice(&data);
        }
        Some(out)
    }
}
