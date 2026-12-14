//! CoreGraphics: espacios de color, contextos de mapa de bits, trazados y pantallas.

use objc2_app_kit::NSBitmapImageRep;
use objc2_core_foundation::{CFRetained, CFString, CGRect};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextGetBytesPerRow, CGBitmapContextGetData, CGColor, CGColorSpace, CGContext, CGImage,
    CGPath,
};
use objc2_foundation::NSData;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::LazyLock;

struct CachedSpace(Option<CFRetained<CGColorSpace>>);

// SAFETY: CGColorSpace es inmutable y thread-safe en CoreGraphics.
unsafe impl Send for CachedSpace {}
// SAFETY: ver `Send`.
unsafe impl Sync for CachedSpace {}

static SRGB: LazyLock<CachedSpace> =
    LazyLock::new(|| CachedSpace(CGColorSpace::with_name(Some(crate::consts::kCGColorSpaceSRGB()))));

static LINEAR_SRGB: LazyLock<CachedSpace> =
    LazyLock::new(|| CachedSpace(CGColorSpace::with_name(Some(crate::consts::kCGColorSpaceExtendedLinearSRGB()))));

/// Espacio de color sRGB.
pub fn srgb() -> Option<CFRetained<CGColorSpace>> {
    SRGB.0.clone()
}

/// Espacio sRGB lineal extendido (el de trabajo de CoreImage).
pub fn extended_linear_srgb() -> Option<CFRetained<CGColorSpace>> {
    LINEAR_SRGB.0.clone()
}

/// Rojo, verde y azul (de 0 a 1) de un color 0xRRGGBB.
#[inline]
pub fn rgb_components(rgb: u32) -> [f64; 3] {
    [16, 8, 0].map(|shift| ((rgb >> shift) & 0xFF) as f64 / 255.0)
}

/// Color sRGB 0xRRGGBB con opacidad `alpha`.
pub fn srgb_color(rgb: u32, alpha: f64) -> CFRetained<CGColor> {
    let [r, g, b] = rgb_components(rgb);
    CGColor::new_srgb(r, g, b, alpha)
}

/// Contexto de mapa de bits con memoria propia (la reserva CoreGraphics).
pub fn bitmap_context(
    width: usize,
    height: usize,
    bits_per_component: usize,
    color_space: &CGColorSpace,
    bitmap_info: u32,
) -> Option<CFRetained<CGContext>> {
    // SAFETY: con datos nulos y paso 0, CoreGraphics reserva y gestiona la
    // memoria del contexto; los parámetros no válidos devuelven nulo.
    unsafe {
        CGBitmapContextCreate(std::ptr::null_mut(), width, height, bits_per_component, 0, Some(color_space), bitmap_info)
    }
}

/// Imagen BGRA premultiplicada en sRGB, en memoria normal.
pub struct Bitmap {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl Bitmap {
    /// La imagen que dibuje `paint`, sobre fondo transparente.
    pub fn draw(width: usize, height: usize, paint: impl FnOnce(&CGContext)) -> Option<Self> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return None;
        }
        // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little = BGRA premultiplicado.
        let ctx = bitmap_context(width, height, 8, &*srgb()?, 2 | (2 << 12))?;
        paint(&ctx);
        CGContext::flush(Some(&ctx));
        let (base, stride) = (CGBitmapContextGetData(Some(&ctx)).cast::<u8>(), CGBitmapContextGetBytesPerRow(Some(&ctx)));
        let row = width * 4;
        if base.is_null() || stride < row {
            return None;
        }
        let mut data = Vec::with_capacity(row * height);
        for y in 0..height {
            // SAFETY: CoreGraphics reserva `stride` × alto bytes para el contexto, que
            // sigue vivo y en el que ya no dibuja nadie.
            data.extend_from_slice(unsafe { std::slice::from_raw_parts(base.add(y * stride), row) });
        }
        Some(Self { width, height, data })
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Los píxeles de la fila `y`, contando desde arriba.
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        self.data.chunks_exact(self.width * 4).nth(y)
    }
}

/// Imagen a partir de los bytes de un archivo (PNG, JPEG, WebP, GIF…).
pub fn decode_image(bytes: &[u8]) -> Option<CFRetained<CGImage>> {
    objc2::rc::autoreleasepool(|_| NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(bytes))?.CGImage().map(Into::into))
}

/// Rectángulo con las esquinas redondeadas (el radio se limita a media caja).
pub fn rounded_rect(rect: CGRect, radius: f64) -> CFRetained<CGPath> {
    let finite = rect.origin.x.is_finite()
        && rect.origin.y.is_finite()
        && rect.size.width.is_finite()
        && rect.size.height.is_finite();
    let rect = if finite {
        objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(
                rect.origin.x + rect.size.width.min(0.0),
                rect.origin.y + rect.size.height.min(0.0),
            ),
            objc2_core_foundation::CGSize::new(rect.size.width.abs(), rect.size.height.abs()),
        )
    } else {
        objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(0.0, 0.0),
        )
    };
    let max = (rect.size.width.min(rect.size.height) / 2.0).max(0.0);
    let radius = if radius.is_finite() { radius.clamp(0.0, max) } else { 0.0 };
    // SAFETY: rectángulo normalizado y finito, radio dentro de lo que admite
    // CoreGraphics y sin transformación (puntero nulo permitido).
    unsafe { CGPath::with_rounded_rect(rect, radius, radius, std::ptr::null()) }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
}

#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFUUIDCreateString(alloc: *const c_void, uuid: *const c_void) -> *mut CFString;
    fn CFRelease(cf: *const c_void);
}

/// Pantallas activas (`CGDirectDisplayID`), hasta 16.
pub fn active_displays() -> Vec<u32> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: `ids` tiene sitio para `ids.len()` identificadores y `count` es local.
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) } != 0 {
        return Vec::new();
    }
    ids[..(count as usize).min(ids.len())].to_vec()
}

/// UUID de una pantalla (vacío si no lo tiene).
pub fn display_uuid(id: u32) -> String {
    // SAFETY: devuelve un CFUUID con +1 (o nulo), que se suelta tras usarlo;
    // CFUUIDCreateString devuelve un CFString con +1 que pasa a CFRetained.
    unsafe {
        let uuid = CGDisplayCreateUUIDFromDisplayID(id);
        if uuid.is_null() {
            return String::new();
        }
        let text = CFUUIDCreateString(std::ptr::null(), uuid);
        CFRelease(uuid);
        NonNull::new(text).map(|p| CFRetained::from_raw(p).to_string()).unwrap_or_default()
    }
}
