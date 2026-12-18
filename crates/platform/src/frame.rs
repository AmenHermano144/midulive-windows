//! Imágenes que circulan entre captura, composición, codificación y preview.
//!
//! Un [`PixelBuffer`] vive en la GPU (textura de D3D11: capturas de pantalla,
//! salidas del compositor) o en memoria (cámaras, vídeos, textos, imágenes).
//! Cada lado se obtiene del otro sólo cuando hace falta y una vez por imagen:
//! la subida a la GPU la hace el compositor al dibujarla; la lectura a memoria,
//! quien la pida (preview, avisos, codificador por software).
//!
//! Los formatos se identifican con los mismos códigos de cuatro letras que
//! usaba CoreVideo: el resto del código no depende de DXGI.

use crate::d3d::{Surface, SurfaceUse, gpu};
use parking_lot::Mutex;
use std::sync::{Arc, OnceLock, Weak};

/// BGRA de 8 bits, alfa premultiplicado.
pub const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// NV12 4:2:0 en rango vídeo (16-235).
pub const NV12_VIDEO: u32 = u32::from_be_bytes(*b"420v");
/// NV12 4:2:0 en rango completo (0-255).
pub const NV12_FULL: u32 = u32::from_be_bytes(*b"420f");
/// Un canal de 8 bits (máscaras).
pub const GRAY8: u32 = u32::from_be_bytes(*b"L008");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

fn is_nv12(fourcc: u32) -> bool {
    fourcc == NV12_VIDEO || fourcc == NV12_FULL
}

/// Planos en memoria: (desplazamiento, bytes por fila, ancho, alto) de cada uno.
#[derive(Clone)]
pub(crate) struct CpuData {
    data: Vec<u8>,
    planes: arrayvec::ArrayVec<(usize, usize, usize, usize), 2>,
}

impl CpuData {
    fn layout(fourcc: u32, width: usize, height: usize) -> Option<(usize, arrayvec::ArrayVec<(usize, usize, usize, usize), 2>)> {
        let mut planes = arrayvec::ArrayVec::new();
        let size = if is_nv12(fourcc) {
            let stride = width.next_multiple_of(2);
            let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
            planes.push((0, stride, width, height));
            planes.push((stride * height, stride, cw, ch));
            stride * height + stride * ch
        } else if fourcc == BGRA {
            planes.push((0, width * 4, width, height));
            width * 4 * height
        } else if fourcc == GRAY8 {
            planes.push((0, width, width, height));
            width * height
        } else {
            return None;
        };
        Some((size, planes))
    }

    fn new(fourcc: u32, width: usize, height: usize) -> Option<Self> {
        let (size, planes) = Self::layout(fourcc, width, height)?;
        Some(Self { data: vec![0; size], planes })
    }

    fn with_data(fourcc: u32, width: usize, height: usize, data: Vec<u8>) -> Option<Self> {
        let (size, planes) = Self::layout(fourcc, width, height)?;
        (data.len() >= size).then_some(Self { data, planes })
    }

    fn plane(&self, index: usize) -> Option<Plane<'_>> {
        let &(offset, stride, width, height) = self.planes.get(index)?;
        let end = (offset + stride * height).min(self.data.len());
        Some(Plane { data: &self.data[offset..end], stride, width, height })
    }

    fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        let &(offset, stride, width, height) = self.planes.get(index)?;
        let end = (offset + stride * height).min(self.data.len());
        Some(PlaneMut { data: &mut self.data[offset..end], stride, width, height })
    }
}

enum Storage {
    Cpu(CpuData),
    Gpu(Surface),
}

pub(crate) struct PoolShared {
    free: Mutex<Vec<Storage>>,
}

struct Frame {
    width: u32,
    height: u32,
    fourcc: u32,
    matrix: ColorMatrix,
    storage: Option<Storage>,
    /// Copia en la GPU de una imagen en memoria (la primera vez que se dibuja).
    uploaded: OnceLock<Option<Surface>>,
    /// Copia en memoria de una imagen de la GPU (la primera vez que se lee).
    readback: OnceLock<Option<CpuData>>,
    pool: Option<Weak<PoolShared>>,
}

impl Drop for Frame {
    fn drop(&mut self) {
        if let Some(Some(surface)) = self.uploaded.take()
            && let Some(gpu) = gpu()
        {
            gpu.recycle_upload(surface);
        }
        let Some(storage) = self.storage.take() else { return };
        let Some(pool) = self.pool.as_ref().and_then(Weak::upgrade) else { return };
        let surplus = {
            let mut free = pool.free.lock();
            if free.len() < 8 {
                free.push(storage);
                None
            } else {
                Some(storage)
            }
        };
        // Fuera del cerrojo de la reserva: soltar una textura puede esperar al dispositivo.
        drop(surplus);
    }
}

impl Frame {
    fn cpu(&self) -> Option<&CpuData> {
        match self.storage.as_ref()? {
            Storage::Cpu(data) => Some(data),
            Storage::Gpu(surface) => self
                .readback
                .get_or_init(|| {
                    let data = surface.read(gpu()?)?;
                    CpuData::with_data(self.fourcc, self.width as usize, self.height as usize, data)
                })
                .as_ref(),
        }
    }

    fn surface(&self) -> Option<&Surface> {
        match self.storage.as_ref()? {
            Storage::Gpu(surface) => Some(surface),
            Storage::Cpu(data) => self
                .uploaded
                .get_or_init(|| {
                    let gpu = gpu()?;
                    let surface = gpu.upload_surface(self.fourcc, self.width, self.height)?;
                    for (i, &(offset, stride, _, height)) in data.planes.iter().enumerate() {
                        let end = (offset + stride * height).min(data.data.len());
                        if !surface.upload_plane(gpu, i, &data.data[offset..end], stride) {
                            return None;
                        }
                    }
                    Some(surface)
                })
                .as_ref(),
        }
    }
}

/// Imagen compartida e inmutable. Clonarla no copia los píxeles.
#[derive(Clone)]
pub struct PixelBuffer(Arc<Frame>);

impl PartialEq for PixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PixelBuffer {}

impl std::fmt::Debug for PixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fourcc = self.0.fourcc.to_be_bytes();
        write!(f, "PixelBuffer({}×{} {})", self.0.width, self.0.height, String::from_utf8_lossy(&fourcc))
    }
}

impl PixelBuffer {
    /// Imagen BGRA premultiplicada en memoria (filas de `width * 4` bytes).
    pub fn from_bgra(width: u32, height: u32, data: Vec<u8>) -> Option<Self> {
        Self::from_cpu(BGRA, width, height, ColorMatrix::Bt709, data)
    }

    /// Imagen en memoria del formato `fourcc` con los planos uno detrás de otro
    /// (filas sin relleno; en NV12, de ancho par).
    pub fn from_cpu(fourcc: u32, width: u32, height: u32, matrix: ColorMatrix, data: Vec<u8>) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        let cpu = CpuData::with_data(fourcc, width as usize, height as usize, data)?;
        Some(Self(Arc::new(Frame {
            width,
            height,
            fourcc,
            matrix,
            storage: Some(Storage::Cpu(cpu)),
            uploaded: OnceLock::new(),
            readback: OnceLock::new(),
            pool: None,
        })))
    }

    pub(crate) fn from_surface(surface: Surface, matrix: ColorMatrix, pool: Option<Weak<PoolShared>>) -> Self {
        Self(Arc::new(Frame {
            width: surface.width,
            height: surface.height,
            fourcc: surface.fourcc,
            matrix,
            storage: Some(Storage::Gpu(surface)),
            uploaded: OnceLock::new(),
            readback: OnceLock::new(),
            pool,
        }))
    }

    pub fn width(&self) -> usize {
        self.0.width as usize
    }

    pub fn height(&self) -> usize {
        self.0.height as usize
    }

    pub fn pixel_format(&self) -> u32 {
        self.0.fourcc
    }

    pub fn is_planar(&self) -> bool {
        is_nv12(self.0.fourcc)
    }

    pub fn is_bt601(&self) -> bool {
        self.0.matrix == ColorMatrix::Bt601
    }

    /// Windows entrega las capturas ya en sRGB: nunca hay primarios P3.
    pub fn is_p3(&self) -> bool {
        false
    }

    /// ¿Está ya en la GPU? (Las de memoria se suben al dibujarlas.)
    pub fn is_gpu(&self) -> bool {
        matches!(self.0.storage, Some(Storage::Gpu(_)))
    }

    /// Acceso de lectura a los píxeles. En una imagen de la GPU la primera
    /// llamada la copia a memoria (espera a la GPU): no usar en caliente.
    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        self.0.cpu().map(|cpu| ReadLock { cpu })
    }

    /// Prepara la copia en memoria ahora (en el hilo que llama), para que la
    /// lectura posterior desde otro hilo no espere a la GPU.
    pub fn prefetch_cpu(&self) -> bool {
        self.0.cpu().is_some()
    }

    /// Sube ahora a la GPU una imagen en memoria (en el hilo que llama), para
    /// que el compositor no tenga que hacerlo al dibujarla.
    pub fn prepare_gpu(&self) -> bool {
        self.0.surface().is_some()
    }

    /// Referencia débil: sirve para saber si la imagen sigue viva sin retenerla.
    pub fn downgrade(&self) -> WeakPixelBuffer {
        WeakPixelBuffer(Arc::downgrade(&self.0))
    }

    pub(crate) fn surface(&self) -> Option<&Surface> {
        self.0.surface()
    }

}

/// Ver [`PixelBuffer::downgrade`].
#[derive(Clone)]
pub struct WeakPixelBuffer(Weak<Frame>);

impl WeakPixelBuffer {
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }

    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Plane<'_> {
    /// Fila `y`, como mucho `len` bytes (sin salirse del plano).
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        let start = y.saturating_mul(self.stride).min(self.data.len());
        let end = start.saturating_add(len.min(self.stride)).min(self.data.len());
        &self.data[start..end]
    }
}

pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

pub struct ReadLock<'a> {
    cpu: &'a CpuData,
}

impl ReadLock<'_> {
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        self.cpu.plane(index)
    }
}

/// Imagen en memoria recién sacada de un pool, todavía de un solo dueño:
/// se puede escribir. [`PixelBufferMut::into_shared`] la congela.
pub struct PixelBufferMut(Frame);

impl PixelBufferMut {
    pub fn width(&self) -> usize {
        self.0.width as usize
    }

    pub fn height(&self) -> usize {
        self.0.height as usize
    }

    pub fn lock(&mut self) -> Option<WriteLock<'_>> {
        match self.0.storage.as_mut()? {
            Storage::Cpu(cpu) => Some(WriteLock { cpu }),
            Storage::Gpu(_) => None,
        }
    }

    pub fn into_shared(self) -> PixelBuffer {
        PixelBuffer(Arc::new(self.0))
    }
}

pub struct WriteLock<'a> {
    cpu: &'a mut CpuData,
}

impl WriteLock<'_> {
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        self.cpu.plane_mut(index)
    }
}

/// Reserva de imágenes del mismo tamaño y formato. Las que se sueltan vuelven
/// a la reserva (hasta 8) y la siguiente las reutiliza.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    fourcc: u32,
    matrix: ColorMatrix,
    usage: Option<SurfaceUse>,
    shared: Arc<PoolShared>,
}

impl BufferPool {
    /// Reserva en memoria.
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        Self::with_usage(width, height, pixel_format, matrix, None)
    }

    /// Reserva de destinos de render en la GPU (salidas del compositor).
    pub fn render_targets(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        gpu()?;
        Self::with_usage(width, height, pixel_format, matrix, Some(SurfaceUse::Render))
    }

    /// Reserva de copias de frames capturados en la GPU.
    pub(crate) fn gpu_copies(width: u32, height: u32, pixel_format: u32) -> Option<Self> {
        gpu()?;
        Self::with_usage(width, height, pixel_format, ColorMatrix::Bt709, Some(SurfaceUse::Copy))
    }

    /// Como [`BufferPool::gpu_copies`], con la matriz de color del origen (vídeos BT.601).
    pub(crate) fn gpu_copies_with_matrix(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        gpu()?;
        Self::with_usage(width, height, pixel_format, matrix, Some(SurfaceUse::Copy))
    }

    fn with_usage(width: u32, height: u32, fourcc: u32, matrix: ColorMatrix, usage: Option<SurfaceUse>) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        CpuData::layout(fourcc, width as usize, height as usize)?;
        Some(Self { width, height, fourcc, matrix, usage, shared: Arc::new(PoolShared { free: Mutex::new(Vec::new()) }) })
    }

    pub fn pixel_format(&self) -> u32 {
        self.fourcc
    }

    pub fn is_gpu(&self) -> bool {
        self.usage.is_some()
    }

    /// Suelta las imágenes libres que guarda la reserva.
    pub fn release_unused(&self) {
        let free = std::mem::take(&mut *self.shared.free.lock());
        drop(free);
    }

    fn storage(&self) -> Option<Storage> {
        if let Some(storage) = self.shared.free.lock().pop() {
            return Some(storage);
        }
        match self.usage {
            None => CpuData::new(self.fourcc, self.width as usize, self.height as usize).map(Storage::Cpu),
            Some(usage) => Surface::create(gpu()?, self.fourcc, self.width, self.height, usage).map(Storage::Gpu),
        }
    }

    fn frame(&self) -> Option<Frame> {
        Some(Frame {
            width: self.width,
            height: self.height,
            fourcc: self.fourcc,
            matrix: self.matrix,
            storage: Some(self.storage()?),
            uploaded: OnceLock::new(),
            readback: OnceLock::new(),
            pool: Some(Arc::downgrade(&self.shared)),
        })
    }

    /// La siguiente imagen libre (su contenido es el de su uso anterior).
    pub fn next(&self) -> Option<PixelBuffer> {
        self.frame().map(|f| PixelBuffer(Arc::new(f)))
    }

    /// La siguiente imagen libre para escribirla (sólo reservas en memoria).
    pub fn next_mut(&self) -> Option<PixelBufferMut> {
        if self.usage.is_some() {
            return None;
        }
        self.frame().map(PixelBufferMut)
    }

    /// Superficie libre para llenarla en la GPU y envolverla después en un
    /// `PixelBuffer` de esta reserva.
    pub(crate) fn next_surface(&self) -> Option<Surface> {
        match self.storage()? {
            Storage::Gpu(surface) => Some(surface),
            Storage::Cpu(_) => None,
        }
    }

    pub(crate) fn wrap(&self, surface: Surface) -> PixelBuffer {
        PixelBuffer::from_surface(surface, self.matrix, Some(Arc::downgrade(&self.shared)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_buffers_are_recycled_and_keep_their_layout() {
        let pool = BufferPool::new(6, 4, NV12_VIDEO, ColorMatrix::Bt709).unwrap();
        let mut a = pool.next_mut().unwrap();
        {
            let mut lock = a.lock().unwrap();
            let y = lock.plane_mut(0).unwrap();
            assert_eq!((y.width, y.height, y.stride), (6, 4, 6));
            y.data.fill(7);
            let uv = lock.plane_mut(1).unwrap();
            assert_eq!((uv.width, uv.height), (3, 2));
        }
        let a = a.into_shared();
        assert_eq!(a.lock_read().unwrap().plane(0).unwrap().row(3, 6), &[7; 6]);
        drop(a);
        let b = pool.next().unwrap();
        assert_eq!(b.lock_read().unwrap().plane(0).unwrap().data[0], 7, "reutiliza la memoria");
        assert!(b.is_planar() && !b.is_bt601());
    }

    #[test]
    fn gpu_frames_read_back_what_was_uploaded() {
        let Some(_) = gpu() else { return };
        let mut data = vec![0u8; 8 * 2 * 4];
        data[0..4].copy_from_slice(&[1, 2, 3, 255]);
        let frame = PixelBuffer::from_bgra(8, 2, data).unwrap();
        let surface = frame.surface().unwrap();
        let back = surface.read(gpu().unwrap()).unwrap();
        assert_eq!(&back[0..4], &[1, 2, 3, 255]);
    }
}
