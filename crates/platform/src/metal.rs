//! Metal: descriptores y comandos de render con índices y tamaños comprobados.

use crate::cf::{as_cfdict, dict, set_i32};
use crate::cv::PixelBuffer;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassColorAttachmentDescriptor,
    MTLRenderPassDescriptor, MTLRenderPipelineColorAttachmentDescriptor, MTLRenderPipelineDescriptor,
    MTLSamplerState, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use std::ffi::c_void;
use std::ptr::NonNull;

/// Índices de buffer, textura y sampler admitidos por Metal en cada etapa.
const MAX_BUFFER_INDEX: usize = 31;
const MAX_TEXTURE_INDEX: usize = 128;
const MAX_SAMPLER_INDEX: usize = 16;
/// Tamaño máximo de `setVertexBytes`/`setFragmentBytes`.
const MAX_INLINE_BYTES: usize = 4096;
/// Dimensión máxima de textura 2D en Apple Silicon / macOS Metal.
const MAX_TEXTURE_SIZE: usize = 16384;

/// Primer adjunto de color de un pipeline.
pub fn pipeline_color_attachment(
    descriptor: &MTLRenderPipelineDescriptor,
) -> Retained<MTLRenderPipelineColorAttachmentDescriptor> {
    // SAFETY: el índice 0 siempre existe (hay 8 adjuntos de color).
    unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
}

/// Primer adjunto de color de un pase de render.
pub fn pass_color_attachment(descriptor: &MTLRenderPassDescriptor) -> Retained<MTLRenderPassColorAttachmentDescriptor> {
    // SAFETY: el índice 0 siempre existe (hay 8 adjuntos de color).
    unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
}

/// Descriptor de textura 2D sin mipmaps (`None` si el tamaño no es válido para Metal).
pub fn texture_2d_descriptor(
    format: MTLPixelFormat,
    width: usize,
    height: usize,
) -> Option<Retained<MTLTextureDescriptor>> {
    if !(1..=MAX_TEXTURE_SIZE).contains(&width) || !(1..=MAX_TEXTURE_SIZE).contains(&height) {
        return None;
    }
    // SAFETY: dimensiones validadas en `1..=16384` (Metal aborta con 0 o > 16384).
    Some(unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, width, height, false)
    })
}

/// Textura privada de la GPU en la que se dibuja y que luego se lee.
pub fn private_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    format: MTLPixelFormat,
    width: usize,
    height: usize,
) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    let descriptor = texture_2d_descriptor(format, width, height)?;
    descriptor.setStorageMode(MTLStorageMode::Private);
    descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget);
    device.newTextureWithDescriptor(&descriptor)
}

/// Textura Metal obtenida de `MetalTextureCache`, que retiene el `CVMetalTexture`
/// subyacente mientras la GPU la necesite.
#[derive(Clone)]
pub struct CachedTexture {
    _cv: CFRetained<CVMetalTexture>,
    pub texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// Caché de CoreVideo (`CVMetalTextureCache`) que reutiliza las texturas Metal
/// asociadas a cada plano de un `IOSurface` entre frames.
pub struct MetalTextureCache {
    cache: CFRetained<CVMetalTextureCache>,
}

impl MetalTextureCache {
    pub fn new(device: &ProtocolObject<dyn MTLDevice>) -> Option<Self> {
        let mut raw: *mut CVMetalTextureCache = std::ptr::null_mut();
        // SAFETY: dispositivo válido y puntero de salida a una variable local.
        let status = unsafe { CVMetalTextureCache::create(None, None, device, None, NonNull::from(&mut raw)) };
        let ptr = NonNull::new(raw)?;
        // SAFETY: `CVMetalTextureCacheCreate` devuelve la caché retenida (+1).
        let cache = unsafe { CFRetained::from_raw(ptr) };
        (status == 0).then_some(Self { cache })
    }

    pub fn texture(
        &self,
        buffer: &PixelBuffer,
        plane: usize,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
        usage: MTLTextureUsage,
    ) -> Option<CachedTexture> {
        if !(1..=MAX_TEXTURE_SIZE).contains(&width) || !(1..=MAX_TEXTURE_SIZE).contains(&height) {
            return None;
        }
        let attrs = dict();
        set_i32(&attrs, crate::consts::kCVMetalTextureUsage(), usage.bits() as i32);
        let mut raw: *mut CVMetalTexture = std::ptr::null_mut();
        // SAFETY: caché, buffer y diccionario válidos; `raw` es salida local.
        let status = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                &self.cache,
                &buffer.0,
                Some(as_cfdict(&attrs)),
                format,
                width,
                height,
                plane,
                NonNull::from(&mut raw),
            )
        };
        let ptr = NonNull::new(raw)?;
        // SAFETY: `CreateTextureFromImage` devuelve el `CVMetalTexture` con +1.
        let cv = unsafe { CFRetained::from_raw(ptr) };
        if status != 0 {
            return None;
        }
        let texture = CVMetalTextureGetTexture(&cv)?;
        Some(CachedTexture { _cv: cv, texture })
    }

    pub fn flush(&self) {
        self.cache.flush(0);
    }
}

/// Comandos de render seguros.
pub trait RenderEncoderExt {
    fn set_fragment_sampler(&self, sampler: &ProtocolObject<dyn MTLSamplerState>, index: usize);
    /// Copia `value` (≤ 4 KB) al buffer `index` del vertex shader.
    fn set_vertex_value<T: Copy>(&self, value: &T, index: usize);
    /// Copia `value` (≤ 4 KB) al buffer `index` del fragment shader.
    fn set_fragment_value<T: Copy>(&self, value: &T, index: usize);
    fn set_fragment_texture(&self, texture: Option<&ProtocolObject<dyn MTLTexture>>, index: usize);
    /// Dibuja `count` vértices como triángulos. Los vértices los genera el
    /// shader del pipeline: `count` debe corresponder con lo que espera.
    fn draw_triangles(&self, start: usize, count: usize);
}

fn bytes<T: Copy>(value: &T) -> (NonNull<c_void>, usize) {
    let size = size_of::<T>();
    assert!(size > 0 && size <= MAX_INLINE_BYTES, "Metal: {size} bytes en línea");
    (NonNull::from(value).cast(), size)
}

impl RenderEncoderExt for ProtocolObject<dyn MTLRenderCommandEncoder> {
    fn set_fragment_sampler(&self, sampler: &ProtocolObject<dyn MTLSamplerState>, index: usize) {
        assert!(index < MAX_SAMPLER_INDEX);
        // SAFETY: sampler válido e índice dentro del rango de Metal.
        unsafe { self.setFragmentSamplerState_atIndex(Some(sampler), index) };
    }

    fn set_vertex_value<T: Copy>(&self, value: &T, index: usize) {
        assert!(index < MAX_BUFFER_INDEX);
        let (ptr, size) = bytes(value);
        // SAFETY: `ptr` apunta a `size` bytes legibles (≤ 4 KB) que Metal copia
        // durante la llamada; índice dentro del rango.
        unsafe { self.setVertexBytes_length_atIndex(ptr, size, index) };
    }

    fn set_fragment_value<T: Copy>(&self, value: &T, index: usize) {
        assert!(index < MAX_BUFFER_INDEX);
        let (ptr, size) = bytes(value);
        // SAFETY: ver `set_vertex_value`.
        unsafe { self.setFragmentBytes_length_atIndex(ptr, size, index) };
    }

    fn set_fragment_texture(&self, texture: Option<&ProtocolObject<dyn MTLTexture>>, index: usize) {
        assert!(index < MAX_TEXTURE_INDEX);
        // SAFETY: textura válida (o ninguna) e índice dentro del rango.
        unsafe { self.setFragmentTexture_atIndex(texture, index) };
    }

    fn draw_triangles(&self, start: usize, count: usize) {
        if count == 0 || !count.is_multiple_of(3) {
            return;
        }
        // SAFETY: sólo encola trabajo para la GPU y no toca memoria de la CPU;
        // `count` es positivo y múltiplo de 3.
        unsafe { self.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, start, count) };
    }
}
