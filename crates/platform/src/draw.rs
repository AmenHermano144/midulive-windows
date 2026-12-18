//! Dibujo 2D en memoria con Direct2D, DirectWrite y WIC: textos, cuentas
//! atrás, tarjetas del chat y de alertas, e imágenes de archivo.
//!
//! El lienzo usa el origen abajo a la izquierda, como CoreGraphics en la
//! versión de macOS: así el código que coloca las tarjetas no cambia. Todo se
//! dibuja en BGRA premultiplicado, con el texto en escala de grises (sin
//! ClearType, que sobre fondo transparente deja bordes de color) y emojis en color.
//!
//! Las fábricas (Direct2D multihilo, DirectWrite compartida, WIC libre de hilo)
//! son únicas por proceso y los formatos de texto se cachean por fuente: medir
//! palabras sueltas del chat sólo crea un `IDWriteTextLayout`.

use crate::frame::{BGRA, GRAY8, NV12_FULL, NV12_VIDEO, PixelBuffer, ReadLock};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_PROPERTIES, D2D1_DEBUG_LEVEL_NONE, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_OPTIONS, D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
    D2D1_LAYER_OPTIONS1_NONE, D2D1_LAYER_PARAMETERS1, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DeviceContext,
    ID2D1Factory1, ID2D1Geometry, ID2D1Layer, ID2D1RenderTarget, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat, IDWriteTextLayout, IDWriteTypography,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory2, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppPBGRA, IWICBitmap,
    IWICBitmapFrameDecode, IWICImagingFactory, IWICPalette, WICBitmapCacheOnLoad, WICBitmapDitherTypeNone, WICBitmapEncoderNoCache,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToUInt16};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};
use windows_core::{BOOL, Interface, PCWSTR, w};

/// Lado máximo de un lienzo o de una imagen decodificada.
const MAX_SIDE: usize = 16384;
/// Ancho de maquetación de los textos de una línea: nunca se corta.
const LAYOUT_EXTENT: f32 = 1.0e6;
/// Opacidad de la sombra de [`Canvas::set_shadow`].
const SHADOW_OPACITY: f32 = 0.9;
/// Fuentes distintas en caché antes de vaciarla (los tamaños pueden variar en continuo).
const FONT_CACHE_LIMIT: usize = 256;

/// Objeto COM que se comparte entre hilos.
struct Shared<T>(T);

// SAFETY: sólo envuelve objetos libres de hilo: la fábrica de Direct2D creada
// con `D2D1_FACTORY_TYPE_MULTI_THREADED` (serializa ella misma), la de
// DirectWrite compartida, la de WIC (`CLSID_WICImagingFactory2`, modelo
// «Both») y sus mapas de bits, y los formatos/tipografías de DirectWrite, que
// no se modifican después de configurarlos y sólo se leen al crear maquetas.
unsafe impl<T> Send for Shared<T> {}
unsafe impl<T> Sync for Shared<T> {}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// `Some` del resultado, o `None` dejando constancia del error.
fn logged<T>(what: &str, result: windows_core::Result<T>) -> Option<T> {
    result.map_err(|e| log::warn!("{what}: {e}")).ok()
}

fn d2d() -> Option<&'static ID2D1Factory1> {
    static FACTORY: OnceLock<Option<Shared<ID2D1Factory1>>> = OnceLock::new();
    FACTORY
        .get_or_init(|| {
            let options = D2D1_FACTORY_OPTIONS { debugLevel: D2D1_DEBUG_LEVEL_NONE };
            // SAFETY: `options` vive durante la llamada; la fábrica multihilo es segura desde cualquier hilo.
            let factory = unsafe { D2D1CreateFactory::<ID2D1Factory1>(D2D1_FACTORY_TYPE_MULTI_THREADED, Some(&options)) };
            logged("No se pudo crear la fábrica de Direct2D", factory).map(Shared)
        })
        .as_ref()
        .map(|f| &f.0)
}

fn dwrite() -> Option<&'static IDWriteFactory> {
    static FACTORY: OnceLock<Option<Shared<IDWriteFactory>>> = OnceLock::new();
    FACTORY
        .get_or_init(|| {
            // SAFETY: sin punteros; la fábrica compartida es segura desde cualquier hilo.
            let factory = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) };
            logged("No se pudo crear la fábrica de DirectWrite", factory).map(Shared)
        })
        .as_ref()
        .map(|f| &f.0)
}

/// La fábrica de WIC del proceso. Une antes el hilo que llama al MTA.
fn wic() -> Option<&'static IWICImagingFactory> {
    static FACTORY: OnceLock<Option<Shared<IWICImagingFactory>>> = OnceLock::new();
    crate::com::ensure_mta();
    FACTORY
        .get_or_init(|| {
            // La fábrica vive en el MTA: se mantiene vivo aunque salgan todos sus
            // hilos (si no, COM lo desmonta y descarga WIC con la fábrica en uso).
            // SAFETY: sin punteros; la cookie no se devuelve nunca (dura lo que el proceso).
            if let Err(e) = unsafe { CoIncrementMTAUsage() } {
                log::warn!("No se pudo fijar el MTA de COM: {e}");
            }
            // SAFETY: COM ya está iniciado en este hilo; la fábrica 2 de WIC es libre de hilo.
            let factory = unsafe { CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory2, None, CLSCTX_INPROC_SERVER) };
            logged("No se pudo crear la fábrica de WIC", factory).map(Shared)
        })
        .as_ref()
        .map(|f| &f.0)
}

/// Familia tipográfica, como los «diseños» de fuente del sistema en macOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontDesign {
    /// Segoe UI Variable / Segoe UI.
    System,
    /// Cascadia Mono / Consolas.
    Mono,
    /// La más redondeada disponible (Arial Rounded MT, si no Segoe UI).
    Rounded,
    /// Cambria (cifras tabulares) / Georgia.
    Serif,
}

impl FontDesign {
    /// Nombre de la familia instalada para este diseño (comprobada una vez).
    fn family(self) -> &'static str {
        static FAMILIES: OnceLock<[&'static str; 4]> = OnceLock::new();
        let families = FAMILIES.get_or_init(|| {
            let collection = system_fonts();
            let pick = |candidates: &[&'static str]| {
                candidates.iter().copied().find(|name| collection.as_ref().is_some_and(|c| has_family(c, name)))
            };
            let system = pick(&["Segoe UI Variable Text", "Segoe UI"]).unwrap_or("Segoe UI");
            [
                system,
                pick(&["Cascadia Mono", "Consolas"]).unwrap_or("Consolas"),
                pick(&["Arial Rounded MT Bold"]).unwrap_or(system),
                pick(&["Cambria", "Georgia"]).unwrap_or("Cambria"),
            ]
        });
        families[self as usize]
    }
}

fn system_fonts() -> Option<IDWriteFontCollection> {
    let factory = dwrite()?;
    let mut collection = None;
    // SAFETY: `collection` es un puntero de salida válido durante la llamada.
    logged("No se pudo leer la colección de fuentes", unsafe { factory.GetSystemFontCollection(&mut collection, false) })?;
    collection
}

fn has_family(collection: &IDWriteFontCollection, name: &str) -> bool {
    let wide = crate::wide(name);
    let (mut index, mut exists) = (0u32, BOOL(0));
    // SAFETY: `wide` termina en nulo y vive durante la llamada; las salidas son locales válidas.
    unsafe { collection.FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists) }.is_ok() && exists.as_bool()
}

/// Peso de una fuente (100-900, como `DWRITE_FONT_WEIGHT`).
pub mod weight {
    pub const REGULAR: u16 = 400;
    pub const MEDIUM: u16 = 500;
    pub const SEMIBOLD: u16 = 600;
    pub const BOLD: u16 = 700;
    pub const BLACK: u16 = 900;
}

struct FontInner {
    format: Shared<IDWriteTextFormat>,
    /// Cifras tabulares ('tnum'): se aplica a cada maqueta.
    typography: Option<Shared<IDWriteTypography>>,
    size: f64,
}

/// Una fuente de DirectWrite a un tamaño (en píxeles).
#[derive(Clone)]
pub struct Font(Arc<FontInner>);

type FontKey = (FontDesign, u64, u16, bool);

impl Font {
    /// `tabular`: cifras de ancho fijo (para cuentas atrás que no bailan).
    pub fn new(design: FontDesign, size: f64, weight: u16, tabular: bool) -> Option<Self> {
        static CACHE: OnceLock<Mutex<HashMap<FontKey, Font>>> = OnceLock::new();
        if !size.is_finite() || size <= 0.0 || size > 10_000.0 {
            return None;
        }
        let weight = weight.clamp(1, 999);
        let key = (design, size.to_bits(), weight, tabular);
        let cache = CACHE.get_or_init(Default::default);
        if let Some(font) = cache.lock().get(&key) {
            return Some(font.clone());
        }
        let font = Self(Arc::new(Self::create(design, size, weight, tabular)?));
        let mut cache = cache.lock();
        if cache.len() >= FONT_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(key, font.clone());
        Some(font)
    }

    fn create(design: FontDesign, size: f64, weight: u16, tabular: bool) -> Option<FontInner> {
        let factory = dwrite()?;
        let family = crate::wide(design.family());
        // SAFETY: `family` termina en nulo y vive durante la llamada; el resto son valores.
        let format = unsafe {
            factory.CreateTextFormat(
                PCWSTR(family.as_ptr()),
                None::<&IDWriteFontCollection>,
                DWRITE_FONT_WEIGHT(i32::from(weight)),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size as f32,
                w!("en-us"),
            )
        };
        let format = logged("No se pudo crear el formato de texto", format)?;
        // SAFETY: el formato es nuevo y todavía no se comparte.
        logged("No se pudo desactivar el corte de líneas", unsafe { format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP) })?;
        let typography = if tabular {
            // SAFETY: llamadas sin punteros sobre objetos recién creados.
            let typography = unsafe {
                factory.CreateTypography().and_then(|t| {
                    t.AddFontFeature(DWRITE_FONT_FEATURE { nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, parameter: 1 })?;
                    Ok(t)
                })
            };
            Some(Shared(logged("No se pudieron activar las cifras tabulares", typography)?))
        } else {
            None
        };
        Some(FontInner { format: Shared(format), typography, size })
    }

    pub fn size(&self) -> f64 {
        self.0.size
    }

    /// Maqueta `text` en una línea (salvo saltos explícitos) y sus métricas.
    fn layout(&self, text: &str) -> Option<(IDWriteTextLayout, DWRITE_TEXT_METRICS)> {
        if text.is_empty() {
            return None;
        }
        let factory = dwrite()?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: `wide` y el formato viven durante la llamada; DirectWrite copia el texto.
        let layout = logged("No se pudo maquetar el texto", unsafe {
            factory.CreateTextLayout(&wide, &*self.0.format, LAYOUT_EXTENT, LAYOUT_EXTENT)
        })?;
        if let Some(typography) = &self.0.typography {
            let range = DWRITE_TEXT_RANGE { startPosition: 0, length: wide.len() as u32 };
            // SAFETY: la maqueta es local; la tipografía no se modifica.
            logged("No se pudieron aplicar las cifras tabulares", unsafe { layout.SetTypography(&**typography, range) })?;
        }
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` es un puntero de salida válido durante la llamada.
        logged("No se pudo medir el texto", unsafe { layout.GetMetrics(&mut metrics) })?;
        Some((layout, metrics))
    }
}

/// Un texto ya maquetado en una línea (o en varias si trae saltos), con su color.
pub struct Text {
    layout: IDWriteTextLayout,
    rgb: u32,
    width: f64,
    height: f64,
}

impl Text {
    pub fn new(text: &str, font: &Font, rgb: u32) -> Option<Self> {
        let (layout, metrics) = font.layout(text)?;
        Some(Self {
            layout,
            rgb,
            width: f64::from(metrics.widthIncludingTrailingWhitespace),
            height: f64::from(metrics.height),
        })
    }

    /// Caja del texto: avance total y alto de línea (ascendente + descendente).
    pub fn width(&self) -> f64 {
        self.width
    }

    pub fn height(&self) -> f64 {
        self.height
    }
}

/// Mide el ancho de `text` con `font` sin crear un [`Text`] completo.
pub fn measure(text: &str, font: &Font) -> f64 {
    font.layout(text).map_or(0.0, |(_, metrics)| f64::from(metrics.widthIncludingTrailingWhitespace))
}

struct ImageData {
    width: usize,
    height: usize,
    /// Filas de `width * 4` bytes, de arriba abajo.
    data: Vec<u8>,
}

/// Imagen decodificada en memoria (BGRA premultiplicado), compartida.
#[derive(Clone)]
pub struct Image(Arc<ImageData>);

impl Image {
    /// Imagen a partir de píxeles BGRA premultiplicados (`width * height * 4` bytes).
    pub(crate) fn from_bgra(width: usize, height: usize, data: Vec<u8>) -> Option<Self> {
        let valid = (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height) && data.len() == width * height * 4;
        valid.then(|| Self(Arc::new(ImageData { width, height, data })))
    }

    /// PNG, JPEG, GIF (primer frame), BMP, WebP, HEIC… lo que tenga WIC.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        let factory = wic()?;
        // SAFETY: el stream lee de `bytes`, que vive hasta el final de esta función;
        // los píxeles se copian a memoria propia antes de soltar decodificador y stream.
        let frame = unsafe {
            factory.CreateStream().and_then(|stream| {
                stream.InitializeFromMemory(bytes)?;
                let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
                decoder.GetFrame(0)
            })
        };
        let frame = frame.map_err(|e| log::warn!("No se pudo decodificar la imagen: {e}")).ok()?;
        decode_frame(factory, &frame)
    }

    pub fn open(path: &str) -> Option<Self> {
        let bytes = std::fs::read(path).map_err(|e| log::warn!("No se pudo leer {path}: {e}")).ok()?;
        Self::decode(&bytes)
    }

    /// Tamaño en píxeles de una imagen en disco (sin decodificarla), ya girada
    /// según su orientación EXIF.
    pub fn size_of_file(path: &str) -> Option<(u32, u32)> {
        let factory = wic()?;
        let wide = crate::wide(path);
        // SAFETY: `wide` termina en nulo y vive durante la llamada; las salidas son locales válidas.
        let (width, height, frame) = unsafe {
            let decoder = factory
                .CreateDecoderFromFilename(PCWSTR(wide.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                .ok()?;
            let frame = decoder.GetFrame(0).ok()?;
            let (mut width, mut height) = (0u32, 0u32);
            frame.GetSize(&mut width, &mut height).ok()?;
            (width, height, frame)
        };
        if width == 0 || height == 0 {
            return None;
        }
        Some(if (5..=8).contains(&orientation(&frame)) { (height, width) } else { (width, height) })
    }

    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    /// Fila `y` (de arriba abajo): `width * 4` bytes BGRA premultiplicados.
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        let len = self.0.width * 4;
        (y < self.0.height).then(|| &self.0.data[y * len..(y + 1) * len])
    }

    /// La imagen como `PixelBuffer` BGRA (copia).
    pub fn to_pixel_buffer(&self) -> Option<PixelBuffer> {
        PixelBuffer::from_bgra(self.0.width as u32, self.0.height as u32, self.0.data.clone())
    }
}

/// Píxeles del primer frame en BGRA premultiplicado, con la orientación EXIF aplicada.
fn decode_frame(factory: &IWICImagingFactory, frame: &IWICBitmapFrameDecode) -> Option<Image> {
    // SAFETY: objetos locales; `CopyPixels` escribe como mucho `pixels.len()` bytes.
    let pixels = unsafe {
        let converter = logged("No se pudo crear el conversor de WIC", factory.CreateFormatConverter())?;
        let converted = converter.Initialize(
            frame,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeCustom,
        );
        logged("No se pudo convertir la imagen a BGRA", converted)?;
        let (mut width, mut height) = (0u32, 0u32);
        logged("No se pudo leer el tamaño de la imagen", converter.GetSize(&mut width, &mut height))?;
        let (w, h) = (width as usize, height as usize);
        if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
            log::warn!("Imagen de {w}×{h} fuera de rango");
            return None;
        }
        let mut pixels = vec![0u8; w * h * 4];
        logged("No se pudieron leer los píxeles", converter.CopyPixels(std::ptr::null(), width * 4, &mut pixels))?;
        (w, h, pixels)
    };
    let (w, h, data) = orient(pixels, orientation(frame));
    Image::from_bgra(w, h, data)
}

/// Orientación EXIF del frame (1-8; 1 si no tiene).
fn orientation(frame: &IWICBitmapFrameDecode) -> u16 {
    // SAFETY: el lector es local; cada `PROPVARIANT` se libera con `PropVariantClear`.
    unsafe {
        let Ok(reader) = frame.GetMetadataQueryReader() else { return 1 };
        for query in [w!("System.Photo.Orientation"), w!("/app1/ifd/{ushort=274}"), w!("/ifd/{ushort=274}")] {
            let mut value = PROPVARIANT::default();
            if reader.GetMetadataByName(query, &mut value).is_err() {
                continue;
            }
            let orientation = PropVariantToUInt16(&value);
            let _ = PropVariantClear(&mut value);
            if let Ok(o @ 1..=8) = orientation {
                return o;
            }
        }
        1
    }
}

/// Gira/refleja `(ancho, alto, píxeles)` según la orientación EXIF `o`.
fn orient((w, h, data): (usize, usize, Vec<u8>), o: u16) -> (usize, usize, Vec<u8>) {
    if !(2..=8).contains(&o) {
        return (w, h, data);
    }
    let (dw, dh) = if o >= 5 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; data.len()];
    for y in 0..dh {
        for x in 0..dw {
            let (sx, sy) = match o {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x),
            };
            let (s, d) = ((sy * w + sx) * 4, (y * dw + x) * 4);
            out[d..d + 4].copy_from_slice(&data[s..s + 4]);
        }
    }
    (dw, dh, out)
}

/// Lienzo BGRA premultiplicado con origen abajo a la izquierda.
///
/// Direct2D dibuja en un mapa de bits de WIC (la «capa»). Lo que lleva sombra
/// se dibuja en una capa aparte: al cambiar de tramo la capa se lee, se le pone
/// debajo la sombra hecha a partir de su alfa y se compone sobre `composed`.
/// Sin sombras hay un único tramo y nada que componer.
pub struct Canvas {
    width: usize,
    height: usize,
    bitmap: Shared<IWICBitmap>,
    dc: ID2D1DeviceContext,
    brush: ID2D1SolidColorBrush,
    /// Entre `BeginDraw` y `EndDraw`.
    drawing: bool,
    /// Algo dibujado en la capa desde la última lectura.
    dirty: bool,
    /// Sombra de lo que se dibuje a partir de ahora (0: sin sombra).
    shadow: f64,
    /// Sombra del tramo que hay ahora en la capa.
    layer_shadow: f64,
    /// Tramos ya compuestos (`None` mientras no haya ninguno).
    composed: Option<Vec<u8>>,
    failed: bool,
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Option<Self> {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return None;
        }
        let (wic, d2d) = (wic()?, d2d()?);
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        // SAFETY: tamaños comprobados; `props` y el color viven durante cada llamada.
        let created = unsafe {
            (|| -> windows_core::Result<_> {
                let bitmap = wic.CreateBitmap(width as u32, height as u32, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
                let dc: ID2D1DeviceContext = d2d.CreateWicBitmapRenderTarget(&bitmap, &props)?.cast()?;
                dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                let brush = dc.CreateSolidColorBrush(&color(0xFFFFFF, 1.0), None)?;
                dc.BeginDraw();
                dc.Clear(Some(&color(0, 0.0)));
                Ok((bitmap, dc, brush))
            })()
        };
        let (bitmap, dc, brush) = logged("No se pudo crear el lienzo de Direct2D", created)?;
        Some(Self {
            width,
            height,
            bitmap: Shared(bitmap),
            dc,
            brush,
            drawing: true,
            dirty: false,
            shadow: 0.0,
            layer_shadow: 0.0,
            composed: None,
            failed: false,
        })
    }

    /// Rectángulo de Direct2D (origen arriba) para `rect` (origen abajo).
    fn flip(&self, rect: Rect) -> D2D_RECT_F {
        let bottom = self.height as f64 - rect.y;
        D2D_RECT_F { left: rect.x as f32, top: (bottom - rect.h) as f32, right: (rect.x + rect.w) as f32, bottom: bottom as f32 }
    }

    /// Prepara la capa para dibujar algo con sombra `shadow`: si el tramo
    /// actual tiene otra, lo compone antes.
    fn begin_item(&mut self, shadow: f64) -> bool {
        if self.failed {
            return false;
        }
        if self.layer_shadow != shadow {
            if self.dirty && !self.flush() {
                return false;
            }
            self.layer_shadow = shadow;
        }
        if !self.drawing {
            // SAFETY: el destino no está dibujando (`drawing` es falso).
            unsafe {
                self.dc.BeginDraw();
                self.dc.Clear(Some(&color(0, 0.0)));
            }
            self.drawing = true;
        }
        self.dirty = true;
        true
    }

    /// Termina de dibujar la capa, la lee y la compone sobre lo anterior. La
    /// capa queda fuera de `BeginDraw` (la siguiente pieza la reabre limpia).
    fn flush(&mut self) -> bool {
        if !self.dirty {
            return true;
        }
        self.dirty = false;
        self.drawing = false;
        let mut layer = vec![0u8; self.width * self.height * 4];
        // SAFETY: `EndDraw` cierra el `BeginDraw` abierto (`drawing` era verdadero
        // al haber algo dibujado); `CopyPixels` escribe como mucho `layer.len()` bytes.
        let read = unsafe {
            self.dc.EndDraw(None, None).and_then(|()| self.bitmap.CopyPixels(std::ptr::null(), self.width as u32 * 4, &mut layer))
        };
        if logged("No se pudo leer el lienzo", read).is_none() {
            self.failed = true;
            return false;
        }
        if self.composed.is_none() && self.layer_shadow <= 0.0 {
            self.composed = Some(layer);
            return true;
        }
        let composed = self.composed.get_or_insert_with(|| vec![0u8; layer.len()]);
        if self.layer_shadow > 0.0 {
            cast_shadow(composed, &layer, self.width, self.height, self.layer_shadow);
        }
        blend_over(composed, &layer);
        true
    }

    /// Rectángulo redondeado relleno (`alpha` 0..1).
    pub fn fill_rounded_rect(&mut self, rect: Rect, radius: f64, rgb: u32, alpha: f64) {
        if !valid(rect) || !self.begin_item(0.0) {
            return;
        }
        let r = self.flip(rect);
        let radius = radius.clamp(0.0, rect.w.min(rect.h) / 2.0) as f32;
        // SAFETY: el destino está dentro de `BeginDraw`; los argumentos viven durante cada llamada.
        unsafe {
            self.brush.SetColor(&color(rgb, alpha));
            if radius > 0.0 {
                self.dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &self.brush);
            } else {
                self.dc.FillRectangle(&r, &self.brush);
            }
        }
    }

    /// `image` estirada a `rect`, recortada a un rectángulo redondeado de radio `radius`.
    pub fn draw_image(&mut self, image: &Image, rect: Rect, radius: f64) {
        if !valid(rect) || !self.begin_item(self.shadow) {
            return;
        }
        let Some(d2d) = d2d() else { return };
        let dest = self.flip(rect);
        let radius = radius.clamp(0.0, rect.w.min(rect.h) / 2.0) as f32;
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let size = D2D_SIZE_U { width: image.0.width as u32, height: image.0.height as u32 };
        // SAFETY: `image.0.data` tiene `height` filas de `width * 4` bytes y Direct2D
        // las copia en `CreateBitmap`; el destino está dentro de `BeginDraw` y cada
        // `PushLayer` se cierra con su `PopLayer`. La máscara del `D2D1_LAYER_PARAMETERS1`
        // se recupera con `ManuallyDrop::into_inner` para soltar su referencia.
        let drawn = unsafe {
            (|| -> windows_core::Result<()> {
                let target: &ID2D1RenderTarget = &self.dc;
                let bitmap = target.CreateBitmap(size, Some(image.0.data.as_ptr().cast()), size.width * 4, &props)?;
                if radius <= 0.0 {
                    self.dc.DrawBitmap(&bitmap, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                    return Ok(());
                }
                let mask = d2d.CreateRoundedRectangleGeometry(&D2D1_ROUNDED_RECT { rect: dest, radiusX: radius, radiusY: radius })?;
                let params = D2D1_LAYER_PARAMETERS1 {
                    contentBounds: D2D_RECT_F { left: -f32::MAX, top: -f32::MAX, right: f32::MAX, bottom: f32::MAX },
                    geometricMask: ManuallyDrop::new(Some(mask.cast::<ID2D1Geometry>()?)),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: windows_numerics::Matrix3x2::identity(),
                    opacity: 1.0,
                    opacityBrush: ManuallyDrop::new(None),
                    layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                };
                self.dc.PushLayer(&params, None::<&ID2D1Layer>);
                self.dc.DrawBitmap(&bitmap, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                self.dc.PopLayer();
                drop(ManuallyDrop::into_inner(params.geometricMask));
                Ok(())
            })()
        };
        logged("No se pudo dibujar la imagen", drawn);
    }

    /// `text` con la esquina inferior izquierda de su caja en `(x, y)`.
    pub fn draw_text(&mut self, text: &Text, x: f64, y: f64) {
        if !(x.is_finite() && y.is_finite()) || !self.begin_item(self.shadow) {
            return;
        }
        let origin = windows_numerics::Vector2 { X: x as f32, Y: (self.height as f64 - y - text.height) as f32 };
        // SAFETY: el destino está dentro de `BeginDraw`; maqueta y pincel viven durante la llamada.
        unsafe {
            self.brush.SetColor(&color(text.rgb, 1.0));
            self.dc.DrawTextLayout(origin, &text.layout, &self.brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        }
    }

    /// Sombra negra (90 %) desenfocada `blur` px y desplazada `blur / 4` hacia
    /// abajo bajo las imágenes y textos que se dibujen después (0: sin sombra).
    pub fn set_shadow(&mut self, blur: f64) {
        self.shadow = if blur.is_finite() && blur > 0.0 { blur } else { 0.0 };
    }

    /// El resultado como imagen.
    pub fn finish(mut self) -> Option<Image> {
        if !self.flush() || self.failed {
            return None;
        }
        let data = self.composed.take().unwrap_or_else(|| vec![0u8; self.width * self.height * 4]);
        Image::from_bgra(self.width, self.height, data)
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        if self.drawing {
            // SAFETY: cierra el `BeginDraw` pendiente; el resultado ya no importa.
            let _ = unsafe { self.dc.EndDraw(None, None) };
        }
    }
}

fn valid(rect: Rect) -> bool {
    [rect.x, rect.y, rect.w, rect.h].iter().all(|v| v.is_finite()) && rect.w > 0.0 && rect.h > 0.0
}

fn color(rgb: u32, alpha: f64) -> D2D1_COLOR_F {
    let channel = |shift: u32| ((rgb >> shift) & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F { r: channel(16), g: channel(8), b: channel(0), a: alpha.clamp(0.0, 1.0) as f32 }
}

/// `src` sobre `dst` (BGRA premultiplicado).
fn blend_over(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        match s[3] {
            0 => {}
            255 => d.copy_from_slice(s),
            a => {
                let inv = 255 - u32::from(a);
                for (dc, &sc) in d.iter_mut().zip(s) {
                    *dc = (u32::from(sc) + (u32::from(*dc) * inv + 127) / 255).min(255) as u8;
                }
            }
        }
    }
}

/// Oscurece `dst` con la sombra de `layer`: su alfa desplazado `blur / 4` px
/// hacia abajo y desenfocado con tres pasadas de caja (≈ gaussiana).
fn cast_shadow(dst: &mut [u8], layer: &[u8], width: usize, height: usize, blur: f64) {
    let Some((x0, y0, x1, y1)) = alpha_bounds(layer, width, height) else { return };
    let radius = ((blur / 2.0).round() as usize).max(1);
    let offset = (blur / 4.0).round() as usize;
    let pad = radius * 3;
    let (rx0, rx1) = (x0.saturating_sub(pad), (x1 + pad + 1).min(width));
    let (ry0, ry1) = ((y0 + offset).saturating_sub(pad), (y1 + offset + pad + 1).min(height));
    if rx0 >= rx1 || ry0 >= ry1 {
        return;
    }
    let (rw, rh) = (rx1 - rx0, ry1 - ry0);
    let mut alpha = vec![0f32; rw * rh];
    for ry in 0..rh {
        let Some(sy) = (ry0 + ry).checked_sub(offset) else { continue };
        let row = &layer[(sy * width + rx0) * 4..(sy * width + rx1) * 4];
        for (a, px) in alpha[ry * rw..(ry + 1) * rw].iter_mut().zip(row.chunks_exact(4)) {
            *a = f32::from(px[3]) / 255.0;
        }
    }
    let mut line = Vec::with_capacity(rw.max(rh));
    for _ in 0..3 {
        box_blur(&mut alpha, &mut line, rw, rh, 1, rw, radius);
        box_blur(&mut alpha, &mut line, rh, rw, rw, 1, radius);
    }
    for ry in 0..rh {
        let row = &mut dst[((ry0 + ry) * width + rx0) * 4..((ry0 + ry) * width + rx1) * 4];
        for (px, &a) in row.chunks_exact_mut(4).zip(&alpha[ry * rw..(ry + 1) * rw]) {
            let s = (a * SHADOW_OPACITY).clamp(0.0, 1.0);
            if s <= 0.0 {
                continue;
            }
            let keep = 1.0 - s;
            for c in &mut px[..3] {
                *c = (f32::from(*c) * keep).round() as u8;
            }
            px[3] = (s * 255.0 + f32::from(px[3]) * keep).round().min(255.0) as u8;
        }
    }
}

/// Caja `(x0, y0, x1, y1)` (inclusiva) de los píxeles con alfa.
fn alpha_bounds(layer: &[u8], width: usize, height: usize) -> Option<(usize, usize, usize, usize)> {
    let mut bounds: Option<(usize, usize, usize, usize)> = None;
    for y in 0..height {
        let row = &layer[y * width * 4..(y + 1) * width * 4];
        let Some(first) = row.chunks_exact(4).position(|px| px[3] != 0) else { continue };
        let last = row.chunks_exact(4).rposition(|px| px[3] != 0).unwrap_or(first);
        bounds = Some(match bounds {
            None => (first, y, last, y),
            Some((x0, y0, x1, _)) => (x0.min(first), y0, x1.max(last), y),
        });
    }
    bounds
}

/// Media móvil de radio `radius` sobre `lines` líneas de `len` valores
/// (separados `step`, y cada línea `line_step`), con ceros fuera.
fn box_blur(values: &mut [f32], line: &mut Vec<f32>, len: usize, lines: usize, step: usize, line_step: usize, radius: usize) {
    let norm = 1.0 / (2 * radius + 1) as f32;
    for l in 0..lines {
        let base = l * line_step;
        line.clear();
        line.extend((0..len).map(|i| values[base + i * step]));
        let mut sum: f32 = line[..(radius + 1).min(len)].iter().sum();
        for i in 0..len {
            values[base + i * step] = (sum * norm).max(0.0);
            if i + radius + 1 < len {
                sum += line[i + radius + 1];
            }
            if i >= radius {
                sum -= line[i - radius];
            }
        }
    }
}

/// Rectángulo en coordenadas del lienzo (origen abajo a la izquierda).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }
}

/// Guarda un frame (BGRA o NV12, de la GPU o de memoria) como PNG.
pub fn write_png(frame: &PixelBuffer, path: &str) -> Result<(), String> {
    let (width, height) = (frame.width(), frame.height());
    let lock = frame.lock_read().ok_or("no se pudieron leer los píxeles del frame")?;
    let format = frame.pixel_format();
    let pixels = match format {
        BGRA => unpremultiplied(&lock, width, height),
        NV12_VIDEO | NV12_FULL => nv12_to_bgra(&lock, width, height, format == NV12_VIDEO, frame.is_bt601()),
        GRAY8 => gray_to_bgra(&lock, width, height),
        _ => None,
    }
    .ok_or_else(|| format!("formato de frame no admitido: {frame:?}"))?;
    encode_png(&pixels, width, height, path).map_err(|e| format!("no se pudo escribir {path}: {e}"))
}

/// BGRA con alfa recto (el que guarda PNG).
fn unpremultiplied(lock: &ReadLock<'_>, width: usize, height: usize) -> Option<Vec<u8>> {
    let plane = lock.plane(0)?;
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = plane.row(y, width * 4);
        if row.len() < width * 4 {
            return None;
        }
        for px in row.chunks_exact(4) {
            let a = u32::from(px[3]);
            if a == 0 || a == 255 {
                out.extend_from_slice(if a == 0 { &[0, 0, 0, 0] } else { px });
                continue;
            }
            let straight = |c: u8| ((u32::from(c) * 255 + a / 2) / a).min(255) as u8;
            out.extend_from_slice(&[straight(px[0]), straight(px[1]), straight(px[2]), px[3]]);
        }
    }
    Some(out)
}

/// NV12 → BGRA opaco. `video_range`: luma 16-235 y croma 16-240; la matriz,
/// BT.601 o BT.709.
fn nv12_to_bgra(lock: &ReadLock<'_>, width: usize, height: usize, video_range: bool, bt601: bool) -> Option<Vec<u8>> {
    let (luma, chroma) = (lock.plane(0)?, lock.plane(1)?);
    let (kr, kb) = if bt601 { (0.299f32, 0.114f32) } else { (0.2126, 0.0722) };
    let kg = 1.0 - kr - kb;
    let (y_off, y_scale, c_scale) = if video_range { (16.0, 1.0 / 219.0, 1.0 / 224.0) } else { (0.0, 1.0 / 255.0, 1.0 / 255.0) };
    let to_u8 = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let (ys, uv) = (luma.row(y, width), chroma.row(y / 2, width.div_ceil(2) * 2));
        if ys.len() < width || uv.len() < width.div_ceil(2) * 2 {
            return None;
        }
        for (x, &yv) in ys.iter().enumerate() {
            let l = (f32::from(yv) - y_off) * y_scale;
            let cb = (f32::from(uv[x / 2 * 2]) - 128.0) * c_scale;
            let cr = (f32::from(uv[x / 2 * 2 + 1]) - 128.0) * c_scale;
            let r = l + 2.0 * (1.0 - kr) * cr;
            let b = l + 2.0 * (1.0 - kb) * cb;
            let g = (l - kr * r - kb * b) / kg;
            out.extend_from_slice(&[to_u8(b), to_u8(g), to_u8(r), 255]);
        }
    }
    Some(out)
}

fn gray_to_bgra(lock: &ReadLock<'_>, width: usize, height: usize) -> Option<Vec<u8>> {
    let plane = lock.plane(0)?;
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = plane.row(y, width);
        if row.len() < width {
            return None;
        }
        for &v in row {
            out.extend_from_slice(&[v, v, v, 255]);
        }
    }
    Some(out)
}

/// Codifica `pixels` (BGRA con alfa recto) como PNG en `path`.
fn encode_png(pixels: &[u8], width: usize, height: usize, path: &str) -> windows_core::Result<()> {
    let factory = wic().ok_or_else(|| windows_core::Error::new(windows_core::HRESULT(-1), "WIC no está disponible"))?;
    let wide = crate::wide(path);
    // SAFETY: `wide` termina en nulo y vive durante la llamada; `pixels` tiene
    // `height` filas de `width * 4` bytes; los objetos son locales.
    unsafe {
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_WRITE.0)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut options) = (None, None);
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let frame = frame.ok_or_else(|| windows_core::Error::new(windows_core::HRESULT(-1), "WIC no creó el frame"))?;
        frame.Initialize(options.as_ref())?;
        frame.SetSize(width as u32, height as u32)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        if format != GUID_WICPixelFormat32bppBGRA {
            return Err(windows_core::Error::new(windows_core::HRESULT(-1), "el codificador PNG no acepta BGRA"));
        }
        frame.WritePixels(height as u32, width as u32 * 4, pixels)?;
        frame.Commit()?;
        encoder.Commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::ColorMatrix;

    fn pixel(image: &Image, x: usize, y: usize) -> [u8; 4] {
        let row = image.row(y).unwrap();
        [row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]]
    }

    fn pixels(image: &Image) -> impl Iterator<Item = [u8; 4]> + '_ {
        image.0.data.chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]])
    }

    fn gradient(width: usize, height: usize) -> Image {
        let mut data = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                data.extend_from_slice(&[(x * 255 / width) as u8, (y * 255 / height) as u8, 200, 255]);
            }
        }
        Image::from_bgra(width, height, data).unwrap()
    }

    #[test]
    fn draw_fonts_of_every_design_load() {
        for design in [FontDesign::System, FontDesign::Mono, FontDesign::Rounded, FontDesign::Serif] {
            let font = Font::new(design, 24.0, weight::REGULAR, false).unwrap_or_else(|| panic!("{design:?}"));
            assert_eq!(font.size(), 24.0);
            assert!(measure("Hola", &font) > 10.0, "{design:?} ({})", design.family());
            println!("{design:?} → {}", design.family());
        }
        assert!(Font::new(FontDesign::System, 0.0, weight::BOLD, false).is_none());
        assert!(Font::new(FontDesign::System, f64::NAN, weight::BOLD, false).is_none());
    }

    #[test]
    fn draw_tabular_digits_have_fixed_width() {
        let tabular = Font::new(FontDesign::System, 48.0, weight::BOLD, true).unwrap();
        let (a, b) = (measure("11:11", &tabular), measure("00:00", &tabular));
        assert!((a - b).abs() < 0.01, "tabulares: {a} vs {b}");
        let proportional = Font::new(FontDesign::Serif, 48.0, weight::BOLD, false).unwrap();
        println!("proporcionales: {} vs {}", measure("11:11", &proportional), measure("00:00", &proportional));
    }

    #[test]
    fn draw_text_metrics() {
        let font = Font::new(FontDesign::System, 20.0, weight::REGULAR, false).unwrap();
        let short = Text::new("Hola", &font, 0xFFFFFF).unwrap();
        let long = Text::new("Hola, ¿qué tal el directo?", &font, 0xFFFFFF).unwrap();
        assert!(long.width() > short.width() * 2.0);
        assert!((1.2..=1.5).contains(&(short.height() / 20.0)), "alto {}", short.height());
        assert!((measure("Hola", &font) - short.width()).abs() < 0.01);
        assert!(Text::new("", &font, 0).is_none());
        assert_eq!(measure("", &font), 0.0);
        assert!(measure("a ", &font) > measure("a", &font), "incluye los espacios finales");
        let two_lines = Text::new("uno\ndos", &font, 0).unwrap();
        assert!(two_lines.height() > short.height() * 1.8);
    }

    #[test]
    fn draw_rounded_rect_has_transparent_corners() {
        let mut canvas = Canvas::new(100, 60).unwrap();
        canvas.fill_rounded_rect(Rect::new(0.0, 0.0, 100.0, 60.0), 20.0, 0x3366CC, 1.0);
        let image = canvas.finish().unwrap();
        assert_eq!((image.width(), image.height()), (100, 60));
        assert_eq!(pixel(&image, 0, 0)[3], 0);
        assert_eq!(pixel(&image, 99, 59)[3], 0);
        assert_eq!(pixel(&image, 50, 30), [0xCC, 0x66, 0x33, 255]);
    }

    #[test]
    fn draw_y_axis_points_up() {
        let mut canvas = Canvas::new(40, 40).unwrap();
        canvas.fill_rounded_rect(Rect::new(0.0, 0.0, 40.0, 10.0), 0.0, 0xFF0000, 1.0);
        let image = canvas.finish().unwrap();
        assert_eq!(pixel(&image, 20, 35), [0, 0, 255, 255], "abajo");
        assert_eq!(pixel(&image, 20, 5)[3], 0, "arriba");
    }

    #[test]
    fn draw_text_with_color_emoji() {
        let font = Font::new(FontDesign::System, 40.0, weight::REGULAR, false).unwrap();
        let text = Text::new("Hola 👋", &font, 0xFFFFFF).unwrap();
        let mut canvas = Canvas::new(text.width().ceil() as usize, text.height().ceil() as usize).unwrap();
        canvas.draw_text(&text, 0.0, 0.0);
        let image = canvas.finish().unwrap();
        let colored = pixels(&image).any(|[b, _, r, a]| a > 200 && (i32::from(r) - i32::from(b)).abs() > 60);
        assert!(colored, "el emoji sale en color");
        let antialiased = pixels(&image).filter(|p| (20..230).contains(&p[3])).count();
        assert!(antialiased > 20, "bordes suavizados ({antialiased})");
    }

    #[test]
    fn draw_images_are_clipped_and_shadowed() {
        let photo = gradient(64, 64);
        let mut canvas = Canvas::new(80, 80).unwrap();
        canvas.draw_image(&photo, Rect::new(10.0, 10.0, 60.0, 60.0), 30.0);
        let image = canvas.finish().unwrap();
        assert_eq!(pixel(&image, 11, 11)[3], 0, "fuera del círculo");
        assert_eq!(pixel(&image, 40, 40)[3], 255);

        let font = Font::new(FontDesign::System, 32.0, weight::BOLD, false).unwrap();
        let text = Text::new("Hola", &font, 0xFFFFFF).unwrap();
        let (w, h) = (text.width().ceil() as usize + 40, text.height().ceil() as usize + 40);
        let mut canvas = Canvas::new(w, h).unwrap();
        canvas.set_shadow(8.0);
        canvas.draw_text(&text, 20.0, 20.0);
        let image = canvas.finish().unwrap();
        let white = |[_, _, r, a]: [u8; 4]| a > 200 && r > 200;
        let glyphs_end = (0..h).filter(|&y| (0..w).any(|x| white(pixel(&image, x, y)))).max().unwrap();
        let below = (glyphs_end + 1..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| pixel(&image, x, y));
        let shadow = below.filter(|&[b, g, r, a]| a > 20 && a < 250 && r < 40 && g < 40 && b < 40).count();
        assert!(shadow > 10, "sombra oscura bajo el texto ({shadow})");
    }

    #[test]
    fn draw_png_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roundtrip.png");
        let path = path.to_str().unwrap();
        let (w, h) = (37usize, 21usize);
        let mut data = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let a = if (x + y) % 3 == 0 { 200u32 } else { 255 };
                let c = |v: usize| ((v as u32 % 256) * a / 255) as u8;
                data.extend_from_slice(&[c(x * 7), c(y * 11), c(x * y), a as u8]);
            }
        }
        let frame = PixelBuffer::from_bgra(w as u32, h as u32, data.clone()).unwrap();
        write_png(&frame, path).unwrap();
        assert_eq!(Image::size_of_file(path), Some((w as u32, h as u32)));
        let back = Image::open(path).unwrap();
        assert_eq!((back.width(), back.height()), (w, h));
        for (a, b) in back.0.data.iter().zip(&data) {
            assert!(a.abs_diff(*b) <= 2, "{a} vs {b}");
        }
        assert!(Image::size_of_file(dir.path().join("no.png").to_str().unwrap()).is_none());
        assert!(Image::decode(b"no es una imagen").is_none());
    }

    #[test]
    fn draw_png_from_nv12() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nv12.png");
        let (w, h) = (4usize, 2usize);
        // Blanco y negro en rango vídeo, croma neutro.
        let mut data = vec![235u8, 235, 16, 16, 235, 235, 16, 16];
        data.extend_from_slice(&[128, 128, 128, 128]);
        let frame = PixelBuffer::from_cpu(NV12_VIDEO, w as u32, h as u32, ColorMatrix::Bt709, data).unwrap();
        write_png(&frame, path.to_str().unwrap()).unwrap();
        let back = Image::open(path.to_str().unwrap()).unwrap();
        assert_eq!(pixel(&back, 0, 0), [255, 255, 255, 255]);
        assert_eq!(pixel(&back, 3, 1), [0, 0, 0, 255]);
    }

    #[test]
    fn draw_exif_orientation() {
        let src: Vec<u8> = (0..6u8).flat_map(|i| [i, 0, 0, 255]).collect();
        // 3×2: 0 1 2 / 3 4 5. Con orientación 6 (girar 90° a la derecha): 3 0 / 4 1 / 5 2.
        let (w, h, out) = orient((3, 2, src), 6);
        assert_eq!((w, h), (2, 3));
        let order: Vec<u8> = out.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(order, [3, 0, 4, 1, 5, 2]);
    }

    #[test]
    fn draw_measures_from_several_threads() {
        let threads: Vec<_> = (0..4)
            .map(|i| {
                std::thread::spawn(move || {
                    let font = Font::new(FontDesign::System, 18.0 + i as f64, weight::MEDIUM, i % 2 == 0).unwrap();
                    let mut total = 0.0;
                    for n in 0..300 {
                        total += measure(&format!("palabra{n}"), &font);
                    }
                    let mut canvas = Canvas::new(64, 32).unwrap();
                    canvas.draw_text(&Text::new("12:34", &font, 0xFFFFFF).unwrap(), 0.0, 0.0);
                    assert!(canvas.finish().is_some());
                    total
                })
            })
            .collect();
        for t in threads {
            assert!(t.join().unwrap() > 0.0);
        }
    }

    #[test]
    fn draw_sample_chat_card() {
        let name_font = Font::new(FontDesign::System, 18.0, weight::BOLD, false).unwrap();
        let body_font = Font::new(FontDesign::System, 18.0, weight::REGULAR, false).unwrap();
        let (w, h) = (420.0, 110.0);
        let mut canvas = Canvas::new(w as usize, h as usize).unwrap();
        canvas.fill_rounded_rect(Rect::new(8.0, 8.0, w - 16.0, h - 16.0), 16.0, 0x18181B, 0.92);
        canvas.set_shadow(6.0);
        canvas.draw_image(&gradient(96, 96), Rect::new(24.0, h - 68.0, 44.0, 44.0), 22.0);
        let name = Text::new("midudev", &name_font, 0xA970FF).unwrap();
        canvas.draw_text(&name, 82.0, h - 26.0 - name.height());
        let mut x = 82.0;
        for word in ["¡Hola", "a", "todos!", "👋🔥⭐🎁"] {
            let text = Text::new(&format!("{word} "), &body_font, 0xF4F4F5).unwrap();
            canvas.draw_text(&text, x, 24.0);
            x += text.width();
        }
        canvas.draw_image(&gradient(28, 28), Rect::new(x, 26.0, 24.0, 24.0), 0.0);
        let image = canvas.finish().unwrap();
        let path = std::env::temp_dir().join("midulive-draw-chat-card.png");
        write_png(&image.to_pixel_buffer().unwrap(), path.to_str().unwrap()).unwrap();
        println!("tarjeta de ejemplo: {}", path.display());
    }
}
