//! Dibujo 2D en memoria con Direct2D, DirectWrite y WIC: textos, cuentas
//! atrás, tarjetas del chat y de alertas, e imágenes de archivo.
//!
//! El lienzo usa el origen abajo a la izquierda, como CoreGraphics en la
//! versión de macOS: así el código que coloca las tarjetas no cambia. Todo se
//! dibuja en BGRA premultiplicado, con el texto en escala de grises (sin
//! ClearType, que sobre fondo transparente deja bordes de color) y emojis en color.

use crate::frame::PixelBuffer;

/// Familia tipográfica, como los «diseños» de fuente del sistema en macOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontDesign {
    /// Segoe UI Variable / Segoe UI.
    System,
    /// Cascadia Mono / Consolas.
    Mono,
    /// La más redondeada disponible (Arial Rounded MT, si no Segoe UI).
    Rounded,
    /// Georgia / Cambria.
    Serif,
}

/// Peso de una fuente (100-900, como `DWRITE_FONT_WEIGHT`).
pub mod weight {
    pub const REGULAR: u16 = 400;
    pub const MEDIUM: u16 = 500;
    pub const SEMIBOLD: u16 = 600;
    pub const BOLD: u16 = 700;
    pub const BLACK: u16 = 900;
}

/// Una fuente de DirectWrite a un tamaño (en píxeles).
#[derive(Clone)]
pub struct Font {
    _private: (),
}

impl Font {
    /// `tabular`: cifras de ancho fijo (para cuentas atrás que no bailan).
    pub fn new(design: FontDesign, size: f64, weight: u16, tabular: bool) -> Option<Self> {
        let _ = (design, size, weight, tabular);
        None
    }

    pub fn size(&self) -> f64 {
        0.0
    }
}

/// Un texto ya maquetado en una línea (o en varias si trae saltos), con su color.
pub struct Text {
    _private: (),
}

impl Text {
    pub fn new(text: &str, font: &Font, rgb: u32) -> Option<Self> {
        let _ = (text, font, rgb);
        None
    }

    /// Caja del texto: avance total y alto de línea (ascendente + descendente).
    pub fn width(&self) -> f64 {
        0.0
    }

    pub fn height(&self) -> f64 {
        0.0
    }
}

/// Mide el ancho de `text` con `font` sin crear un [`Text`] completo.
pub fn measure(text: &str, font: &Font) -> f64 {
    let _ = (text, font);
    0.0
}

/// Imagen decodificada en memoria (BGRA premultiplicado), compartida.
#[derive(Clone)]
pub struct Image {
    _private: (),
}

impl Image {
    /// PNG, JPEG, GIF (primer frame), BMP, WebP, HEIC… lo que tenga WIC.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let _ = bytes;
        None
    }

    pub fn open(path: &str) -> Option<Self> {
        let _ = path;
        None
    }

    /// Tamaño en píxeles de una imagen en disco (sin decodificarla).
    pub fn size_of_file(path: &str) -> Option<(u32, u32)> {
        let _ = path;
        None
    }

    pub fn width(&self) -> usize {
        0
    }

    pub fn height(&self) -> usize {
        0
    }

    /// Fila `y` (de arriba abajo): `width * 4` bytes BGRA premultiplicados.
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        let _ = y;
        None
    }

    /// La imagen como `PixelBuffer` BGRA (copia).
    pub fn to_pixel_buffer(&self) -> Option<PixelBuffer> {
        None
    }
}

/// Lienzo BGRA premultiplicado con origen abajo a la izquierda.
pub struct Canvas {
    _private: (),
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Option<Self> {
        let _ = (width, height);
        None
    }

    /// Rectángulo redondeado relleno (`alpha` 0..1).
    pub fn fill_rounded_rect(&mut self, rect: Rect, radius: f64, rgb: u32, alpha: f64) {
        let _ = (rect, radius, rgb, alpha);
    }

    /// `image` estirada a `rect`, recortada a un rectángulo redondeado de radio `radius`.
    pub fn draw_image(&mut self, image: &Image, rect: Rect, radius: f64) {
        let _ = (image, rect, radius);
    }

    /// `text` con la esquina inferior izquierda de su caja en `(x, y)`.
    pub fn draw_text(&mut self, text: &Text, x: f64, y: f64) {
        let _ = (text, x, y);
    }

    /// Sombra negra (90 %) desenfocada `blur` px y desplazada `blur / 4` hacia
    /// abajo bajo las imágenes y textos que se dibujen después (0: sin sombra).
    pub fn set_shadow(&mut self, blur: f64) {
        let _ = blur;
    }

    /// El resultado como imagen.
    pub fn finish(self) -> Option<Image> {
        None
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
    let _ = (frame, path);
    Err("WIC no implementado".into())
}
