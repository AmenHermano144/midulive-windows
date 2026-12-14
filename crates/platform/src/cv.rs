//! `CVPixelBuffer`: buffers compartibles entre hilos, pools y acceso seguro a
//! su memoria desde la CPU.
//!
//! Lectura: `PixelBuffer::lock_read` bloquea la dirección base (sólo lectura)
//! y da cada plano como `&[u8]` mientras dura el bloqueo.
//!
//! Escritura: sólo sobre un `PixelBufferMut`, un buffer recién sacado del pool
//! del que no existe ninguna otra referencia. Así nadie puede leerlo mientras
//! se escribe; al terminar se convierte en un `PixelBuffer` para publicarlo.
//!
//! Hardware: la GPU (Metal), los codificadores o la captura también escriben en
//! IOSurfaces, fuera del modelo de memoria de Rust (como un archivo mapeado
//! que modifica otro proceso). Regla de uso: un buffer se publica, y por tanto
//! se lee desde la CPU, sólo cuando el hardware ha terminado de escribirlo (el
//! compositor espera a que acabe el trabajo de Metal antes de publicar).

use crate::cf::{as_cfdict, dict, set_bool, set_i32};
use crate::consts;
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_graphics::{CGBitmapContextCreate, CGBlendMode, CGColorSpace, CGContext, CGImage};
use objc2_core_video::{
    CVAttachmentMode, CVBuffer, CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetDataSize,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane, CVPixelBufferIsPlanar,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool, CVPixelBufferPoolFlushFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use std::ptr::NonNull;

/// CVPixelBuffer con conteo de referencias, compartible entre hilos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelBuffer(pub CFRetained<CVPixelBuffer>);

// SAFETY: CVPixelBuffer es thread-safe para retain/release y para sus
// consultas; desde la CPU, un buffer compartido sólo se lee (`lock_read`): la
// escritura exige un `PixelBufferMut`, que es la única referencia al buffer.
unsafe impl Send for PixelBuffer {}
// SAFETY: ver `Send`.
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    pub fn width(&self) -> usize {
        CVPixelBufferGetWidth(&self.0)
    }

    pub fn height(&self) -> usize {
        CVPixelBufferGetHeight(&self.0)
    }

    pub fn pixel_format(&self) -> u32 {
        CVPixelBufferGetPixelFormatType(&self.0)
    }

    pub fn is_planar(&self) -> bool {
        CVPixelBufferIsPlanar(&self.0)
    }

    /// ¿Declara matriz BT.601? (Por defecto se asume BT.709.)
    pub fn is_bt601(&self) -> bool {
        self.has_attachment(consts::kCVImageBufferYCbCrMatrixKey(), consts::kCVImageBufferYCbCrMatrix_ITU_R_601_4())
    }

    /// ¿Declara primarios Display P3 (cámaras Continuity/iPhone o vídeos P3)?
    pub fn is_p3(&self) -> bool {
        self.has_attachment(consts::kCVImageBufferColorPrimariesKey(), consts::kCVImageBufferColorPrimaries_P3_D65())
    }

    /// ¿Lleva el adjunto `key` con el valor `value`?
    #[inline]
    fn has_attachment(&self, key: &CFString, value: &CFString) -> bool {
        // SAFETY: buffer y clave válidos; el puntero del modo de adjunto puede
        // ser nulo (no interesa).
        let attachment = unsafe { CVBuffer::attachment(&self.0, key, std::ptr::null_mut()) };
        attachment.is_some_and(|v| v.downcast_ref::<CFString>() == Some(value))
    }

    /// Bloquea la memoria para leerla. Se desbloquea al soltar el guardián.
    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        // `then` (no `then_some`): el guardián sólo existe si el bloqueo se tomó.
        lock(&self.0, CVPixelBufferLockFlags::ReadOnly).then(|| ReadLock { buf: &self.0 })
    }
}

/// Plano de un buffer bloqueado: `data` cubre `stride * height` bytes.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Plane<'_> {
    /// Los primeros `len` bytes de la fila `y` (menos si no caben).
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        let start = y.saturating_mul(self.stride).min(self.data.len());
        let end = start.saturating_add(len.min(self.stride)).min(self.data.len());
        &self.data[start..end]
    }
}

/// Plano de un buffer bloqueado para escribir: `data` cubre `stride * height` bytes.
pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Geometría de un plano (o del buffer entero si no es planar) con la memoria bloqueada.
struct RawPlane {
    base: NonNull<u8>,
    len: usize,
    stride: usize,
    width: usize,
    height: usize,
}

/// Sólo con la dirección base bloqueada (si no, CoreVideo devuelve nulo o una
/// dirección que puede dejar de ser válida).
fn raw_plane(buf: &CVPixelBuffer, plane: usize) -> Option<RawPlane> {
    let planar = CVPixelBufferIsPlanar(buf);
    let (base, stride, width, height) = if planar {
        if plane >= CVPixelBufferGetPlaneCount(buf) {
            return None;
        }
        (
            CVPixelBufferGetBaseAddressOfPlane(buf, plane),
            CVPixelBufferGetBytesPerRowOfPlane(buf, plane),
            CVPixelBufferGetWidthOfPlane(buf, plane),
            CVPixelBufferGetHeightOfPlane(buf, plane),
        )
    } else {
        if plane != 0 {
            return None;
        }
        (
            CVPixelBufferGetBaseAddress(buf),
            CVPixelBufferGetBytesPerRow(buf),
            CVPixelBufferGetWidth(buf),
            CVPixelBufferGetHeight(buf),
        )
    };
    let base = NonNull::new(base.cast::<u8>())?;
    let mut len = stride.checked_mul(height)?;
    if !planar {
        // Nunca más allá de lo que CoreVideo dice que ocupa el buffer.
        let size = CVPixelBufferGetDataSize(buf);
        if size > 0 {
            len = len.min(size);
        }
    }
    Some(RawPlane { base, len, stride, width, height })
}

fn lock(buf: &CVPixelBuffer, flags: CVPixelBufferLockFlags) -> bool {
    // SAFETY: buffer válido; cada bloqueo se empareja con un desbloqueo en el Drop del guardián.
    unsafe { CVPixelBufferLockBaseAddress(buf, flags) == 0 }
}

fn unlock(buf: &CVPixelBuffer, flags: CVPixelBufferLockFlags) {
    // SAFETY: desbloquea el bloqueo tomado al crear el guardián, con los mismos flags.
    unsafe { CVPixelBufferUnlockBaseAddress(buf, flags) };
}

/// Memoria de un buffer bloqueada para lectura.
pub struct ReadLock<'a> {
    buf: &'a CVPixelBuffer,
}

impl ReadLock<'_> {
    /// El plano `index` (0 en buffers no planares).
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        let raw = raw_plane(self.buf, index)?;
        // SAFETY: la dirección base está bloqueada mientras viva `self` y
        // CoreVideo garantiza `stride * height` bytes legibles por plano. Desde
        // la CPU sólo se escribe en buffers únicos (`PixelBufferMut`), así que
        // nadie más lo modifica mientras dura el préstamo.
        let data = unsafe { std::slice::from_raw_parts(raw.base.as_ptr(), raw.len) };
        Some(Plane { data, stride: raw.stride, width: raw.width, height: raw.height })
    }
}

impl Drop for ReadLock<'_> {
    fn drop(&mut self) {
        unlock(self.buf, CVPixelBufferLockFlags::ReadOnly);
    }
}

/// Buffer recién creado del que no existe ninguna otra referencia: el único
/// que se puede escribir desde la CPU.
#[derive(Debug)]
pub struct PixelBufferMut(CFRetained<CVPixelBuffer>);

// SAFETY: referencia única a un CVPixelBuffer (thread-safe); ver `PixelBuffer`.
unsafe impl Send for PixelBufferMut {}

impl PixelBufferMut {
    pub fn width(&self) -> usize {
        CVPixelBufferGetWidth(&self.0)
    }

    pub fn height(&self) -> usize {
        CVPixelBufferGetHeight(&self.0)
    }

    /// Bloquea la memoria para escribirla. Se desbloquea al soltar el guardián.
    pub fn lock(&mut self) -> Option<WriteLock<'_>> {
        // `then` (no `then_some`): el guardián sólo existe si el bloqueo se tomó.
        lock(&self.0, CVPixelBufferLockFlags(0)).then(|| WriteLock { buf: &self.0 })
    }

    /// Dibuja `image` cubriendo todo el buffer (BGRA premultiplicado), copiando
    /// sus píxeles tal cual (sin mezclar con lo que hubiera). `color_space` es el
    /// del contexto de destino.
    pub fn draw_image(&mut self, image: &CGImage, color_space: &CGColorSpace) -> bool {
        if CVPixelBufferGetPixelFormatType(&self.0) != kCVPixelFormatType_32BGRA {
            return false;
        }
        let Some(lock) = self.lock() else { return false };
        let Some(raw) = raw_plane(lock.buf, 0) else { return false };
        let (w, h) = (raw.width, raw.height);
        if w == 0
            || h == 0
            || w.checked_mul(4).is_none_or(|row| raw.stride < row)
            || raw.stride.checked_mul(h).is_none_or(|total| raw.len < total)
        {
            return false;
        }
        // SAFETY: la memoria (stride × alto bytes) está bloqueada para escribir
        // mientras viva `lock` y nadie más tiene el buffer. El contexto no sale
        // de esta función: se suelta antes que el bloqueo.
        // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little = BGRA premultiplicado.
        let context = unsafe {
            CGBitmapContextCreate(raw.base.as_ptr().cast(), w, h, 8, raw.stride, Some(color_space), 2 | (2 << 12))
        };
        let Some(context) = context else { return false };
        let rect = objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(w as f64, h as f64),
        );
        CGContext::set_blend_mode(Some(&context), CGBlendMode::Copy);
        CGContext::draw_image(Some(&context), rect, Some(image));
        CGContext::flush(Some(&context));
        drop(context);
        drop(lock);
        true
    }

    /// El buffer, ya escrito, para publicarlo.
    pub fn into_shared(self) -> PixelBuffer {
        PixelBuffer(self.0)
    }

    /// Para APIs del sistema que escriben en el buffer (CoreImage).
    pub(crate) fn raw(&mut self) -> &CVPixelBuffer {
        &self.0
    }
}

/// Memoria de un `PixelBufferMut` bloqueada para escritura.
pub struct WriteLock<'a> {
    buf: &'a CVPixelBuffer,
}

impl WriteLock<'_> {
    /// El plano `index` (0 en buffers no planares).
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        let raw = raw_plane(self.buf, index)?;
        // SAFETY: memoria bloqueada mientras viva `self`, de `stride * height`
        // bytes; el buffer es único (`PixelBufferMut`) y `&mut self` impide
        // tener dos planos mutables a la vez.
        let data = unsafe { std::slice::from_raw_parts_mut(raw.base.as_ptr(), raw.len) };
        Some(PlaneMut { data, stride: raw.stride, width: raw.width, height: raw.height })
    }
}

impl Drop for WriteLock<'_> {
    fn drop(&mut self) {
        unlock(self.buf, CVPixelBufferLockFlags(0));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

/// Pool de buffers con IOSurface compatibles con Metal.
pub struct BufferPool {
    pool: CFRetained<CVPixelBufferPool>,
    pub width: u32,
    pub height: u32,
    matrix: ColorMatrix,
}

// SAFETY: CVPixelBufferPool es thread-safe y todos los métodos toman `&self`.
unsafe impl Send for BufferPool {}
// SAFETY: ver `Send`.
unsafe impl Sync for BufferPool {}

/// Atributos de los buffers de un pool: formato, tamaño, IOSurface y Metal.
/// VideoToolbox recibe los mismos como atributos de origen de sus sesiones.
pub(crate) fn buffer_attributes(width: u32, height: u32, pixel_format: u32) -> crate::cf::Dict {
    let attrs = dict();
    set_i32(&attrs, consts::kCVPixelBufferPixelFormatTypeKey(), pixel_format as i32);
    set_i32(&attrs, consts::kCVPixelBufferWidthKey(), width as i32);
    set_i32(&attrs, consts::kCVPixelBufferHeightKey(), height as i32);
    set_bool(&attrs, consts::kCVPixelBufferMetalCompatibilityKey(), true);
    attrs.set(consts::kCVPixelBufferIOSurfacePropertiesKey(), &dict());
    attrs
}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        let attrs = buffer_attributes(width, height, pixel_format);
        let mut pool: *mut CVPixelBufferPool = std::ptr::null_mut();
        // SAFETY: diccionario válido y puntero de salida a una variable local.
        let status = unsafe { CVPixelBufferPool::create(None, None, Some(as_cfdict(&attrs)), NonNull::from(&mut pool)) };
        let pool = NonNull::new(pool)?;
        // SAFETY: Create devuelve el pool con +1 (aunque falle después, se suelta).
        let pool = unsafe { CFRetained::from_raw(pool) };
        if status != 0 {
            return None;
        }
        Some(Self { pool, width, height, matrix })
    }

    pub fn release_unused(&self) {
        self.pool.flush(CVPixelBufferPoolFlushFlags::ExcessBuffers);
    }

    /// Un buffer para la GPU (o para leerlo); ver `next_mut` para escribirlo desde la CPU.
    pub fn next(&self) -> Option<PixelBuffer> {
        self.create().map(PixelBuffer)
    }

    /// Un buffer nuevo, único, para escribirlo desde la CPU antes de publicarlo.
    pub fn next_mut(&self) -> Option<PixelBufferMut> {
        self.create().map(PixelBufferMut)
    }

    fn create(&self) -> Option<CFRetained<CVPixelBuffer>> {
        let mut buf: *mut CVPixelBuffer = std::ptr::null_mut();
        // SAFETY: pool válido y puntero de salida a una variable local.
        let status = unsafe { CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut buf)) };
        let buf = NonNull::new(buf)?;
        // SAFETY: CreatePixelBuffer devuelve el buffer con +1.
        let buf = unsafe { CFRetained::from_raw(buf) };
        if status != 0 {
            return None;
        }
        let mode = CVAttachmentMode::ShouldPropagate;
        let matrix = match self.matrix {
            ColorMatrix::Bt601 => consts::kCVImageBufferYCbCrMatrix_ITU_R_601_4(),
            ColorMatrix::Bt709 => consts::kCVImageBufferYCbCrMatrix_ITU_R_709_2(),
        };
        // SAFETY: claves del framework con valores CFString del framework, el
        // tipo que documenta cada una.
        unsafe {
            CVBuffer::set_attachment(&buf, consts::kCVImageBufferYCbCrMatrixKey(), matrix, mode);
            let primaries = consts::kCVImageBufferColorPrimaries_ITU_R_709_2();
            CVBuffer::set_attachment(&buf, consts::kCVImageBufferColorPrimariesKey(), primaries, mode);
            // El compositor trabaja en sRGB sin aplicar la OETF de cámara BT.709:
            // etiquetar como sRGB (1-13-1) evita el lavado de contraste en QuickTime y preview.
            let transfer = consts::kCVImageBufferTransferFunction_sRGB();
            CVBuffer::set_attachment(&buf, consts::kCVImageBufferTransferFunctionKey(), transfer, mode);
        }
        Some(buf)
    }
}
