//! Segmentación de personas (quitar el fondo de la cámara) con Windows ML.
//!
//! Usa el runtime de Windows ML que trae el sistema (`Windows.AI.MachineLearning`,
//! en la GPU con DirectML si se puede) y el modelo Selfie Segmentation de
//! MediaPipe exportado a ONNX, embebido en el ejecutable (ver
//! `resources/models/README.md`). El frame se reduce y se pasa a RGB en la CPU:
//! la entrada del modelo es diminuta y eso cuesta menos que subirlo a la GPU.

use crate::frame::{BGRA, BufferPool, ColorMatrix, GRAY8, NV12_FULL, NV12_VIDEO, PixelBuffer, Plane};
use std::cell::RefCell;
use std::sync::OnceLock;
use windows::AI::MachineLearning::{
    ILearningModelFeatureDescriptor, LearningModel, LearningModelBinding, LearningModelDevice, LearningModelDeviceKind,
    LearningModelSession, TensorFeatureDescriptor, TensorFloat,
};
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference};
use windows_core::{HSTRING, Interface};

/// Un modelo embebido y el tamaño de su entrada (NCHW, RGB 0..1) y de su
/// salida (probabilidad de persona 0..1, misma resolución).
struct ModelSpec {
    name: &'static str,
    bytes: &'static [u8],
    width: usize,
    height: usize,
}

/// 256×144: la proporción de las cámaras (16:9), con menos píxeles que el cuadrado.
const LANDSCAPE: ModelSpec = ModelSpec {
    name: "selfie_segmentation_landscape",
    bytes: include_bytes!("../../../resources/models/selfie_segmentation_landscape.onnx"),
    width: 256,
    height: 144,
};

/// 256×256: más resolución vertical (pelo, hombros) a costa de casi el doble de cálculo.
const SQUARE: ModelSpec = ModelSpec {
    name: "selfie_segmentation",
    bytes: include_bytes!("../../../resources/models/selfie_segmentation.onnx"),
    width: 256,
    height: 256,
};

/// Dispositivos que se prueban, en orden. DirectML puede fallar con drivers
/// viejos o en máquinas virtuales: entonces se calcula en la CPU.
const DEVICES: [(LearningModelDeviceKind, &str); 2] =
    [(LearningModelDeviceKind::DirectXHighPerformance, "GPU (DirectML)"), (LearningModelDeviceKind::Cpu, "CPU")];

/// Calcula la máscara de la persona de cada frame.
pub struct PersonSegmenter {
    // Orden de destrucción: el binding antes que la sesión, la sesión antes que el modelo.
    binding: LearningModelBinding,
    session: LearningModelSession,
    _model: LearningModel,
    input_name: HSTRING,
    output_name: HSTRING,
    correlation: HSTRING,
    width: usize,
    height: usize,
    on_gpu: bool,
    scratch: RefCell<Scratch>,
}

impl PersonSegmenter {
    /// `fast`: modelo ligero (en directo); si no, el de más calidad.
    pub fn new(fast: bool) -> Option<Self> {
        crate::com::ensure_mta();
        let spec = if fast { &LANDSCAPE } else { &SQUARE };
        let model = match load_model(spec) {
            Ok(model) => model,
            Err(e) => {
                log::warn!("Windows ML: no se pudo cargar el modelo {}: {e}", spec.name);
                return None;
            }
        };
        let (input_name, output_name) = match feature_names(&model, spec) {
            Ok(names) => names,
            Err(e) => {
                log::warn!("Windows ML: el modelo {} no es el esperado: {e}", spec.name);
                return None;
            }
        };
        let mut scratch = Scratch::new(spec.width, spec.height);
        for (kind, label) in DEVICES {
            let (binding, session) = match create_session(&model, kind) {
                Ok(pair) => pair,
                Err(e) => {
                    log::warn!("Windows ML: no se pudo crear la sesión en {label}: {e}");
                    continue;
                }
            };
            let segmenter = Self {
                binding,
                session,
                _model: model.clone(),
                input_name: input_name.clone(),
                output_name: output_name.clone(),
                correlation: HSTRING::new(),
                width: spec.width,
                height: spec.height,
                on_gpu: kind != LearningModelDeviceKind::Cpu,
                scratch: RefCell::new(scratch),
            };
            // La primera evaluación compila el grafo (en DirectML, decenas de ms):
            // se hace aquí para no dar un tirón con el primer frame y para
            // descubrir ya si este dispositivo funciona.
            let warmup = segmenter.evaluate(&mut segmenter.scratch.borrow_mut());
            match warmup {
                Ok(true) => {
                    log::info!("Windows ML: segmentación con {} en {label}", spec.name);
                    return Some(segmenter);
                }
                Ok(false) => log::warn!("Windows ML: {label} no devolvió una máscara válida"),
                Err(e) => log::warn!("Windows ML: no se pudo evaluar el modelo en {label}: {e}"),
            }
            scratch = segmenter.scratch.into_inner();
        }
        log::warn!("Windows ML: no hay ningún dispositivo que pueda ejecutar la segmentación");
        None
    }

    /// ¿Se evalúa en la GPU (DirectML)? Si no, en la CPU.
    pub fn on_gpu(&self) -> bool {
        self.on_gpu
    }

    /// Máscara (`GRAY8`, 255 = persona) de `frame`, a la resolución del modelo.
    pub fn segment(&self, frame: &PixelBuffer) -> Result<Option<PixelBuffer>, String> {
        let mut scratch = self.scratch.borrow_mut();
        let scratch = &mut *scratch;
        if frame.width() < 2 || frame.height() < 2 {
            return Ok(None);
        }
        scratch.fill_input(frame)?;
        if !self.evaluate(scratch).map_err(|e| format!("Windows ML: {e}"))? {
            return Ok(None);
        }
        Ok(scratch.mask())
    }

    /// Evalúa el modelo con `scratch.input` y deja la probabilidad en
    /// `scratch.output`. `false` si la salida no tiene el tamaño esperado.
    fn evaluate(&self, scratch: &mut Scratch) -> windows_core::Result<bool> {
        let shape = [1, 3, self.height as i64, self.width as i64];
        let input = TensorFloat::CreateFromShapeArrayAndDataArray(&shape, &scratch.input)?;
        self.binding.Bind(&self.input_name, &input)?;
        let result = self.session.Evaluate(&self.binding, &self.correlation)?;
        if !result.Succeeded()? {
            return Err(windows_core::Error::from_hresult(windows_core::HRESULT(result.ErrorStatus()?)));
        }
        let output = result.Outputs()?.Lookup(&self.output_name)?.cast::<TensorFloat>()?;
        let view = output.GetAsVectorView()?;
        if view.Size()? as usize != scratch.output.len() {
            return Ok(false);
        }
        let copied = view.GetMany(0, &mut scratch.output)?;
        Ok(copied as usize == scratch.output.len())
    }
}

/// Hay modelo y Windows ML para quitar el fondo.
pub fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        crate::com::ensure_mta();
        match load_model(&LANDSCAPE) {
            Ok(_) => true,
            Err(e) => {
                log::warn!("Windows ML no está disponible: {e}");
                false
            }
        }
    })
}

fn load_model(spec: &ModelSpec) -> windows_core::Result<LearningModel> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(spec.bytes)?;
    writer.StoreAsync()?.join()?;
    // Sin soltar el stream, cerrar el writer lo cerraría también.
    writer.DetachStream()?;
    stream.Seek(0)?;
    let reference = RandomAccessStreamReference::CreateFromStream(&stream)?;
    LearningModel::LoadFromStreamAsync(&reference)?.join()
}

/// Nombres de la entrada y la salida, comprobando que sus formas son las de `spec`.
fn feature_names(model: &LearningModel, spec: &ModelSpec) -> Result<(HSTRING, HSTRING), String> {
    let input = model.InputFeatures().and_then(|features| features.GetAt(0)).map_err(|e| e.to_string())?;
    let output = model.OutputFeatures().and_then(|features| features.GetAt(0)).map_err(|e| e.to_string())?;
    Ok((check_feature(&input, spec, 3)?, check_feature(&output, spec, 1)?))
}

/// Nombre de `feature` si es un tensor de `[1, channels, alto, ancho]`.
fn check_feature(feature: &ILearningModelFeatureDescriptor, spec: &ModelSpec, channels: i64) -> Result<HSTRING, String> {
    let name = feature.Name().map_err(|e| e.to_string())?;
    let tensor = feature.cast::<TensorFeatureDescriptor>().map_err(|_| format!("{name} no es un tensor"))?;
    let shape = tensor.Shape().map_err(|e| e.to_string())?;
    let mut dims = [0i64; 4];
    if shape.Size().map_err(|e| e.to_string())? != 4 || shape.GetMany(0, &mut dims).map_err(|e| e.to_string())? != 4 {
        return Err(format!("{name} no tiene 4 dimensiones"));
    }
    let expected = [1, channels, spec.height as i64, spec.width as i64];
    if dims != expected {
        return Err(format!("{name} es {dims:?} y se esperaba {expected:?}"));
    }
    Ok(name)
}

fn create_session(model: &LearningModel, kind: LearningModelDeviceKind) -> windows_core::Result<(LearningModelBinding, LearningModelSession)> {
    let device = LearningModelDevice::Create(kind)?;
    let session = LearningModelSession::CreateFromModelOnDevice(model, &device)?;
    let binding = LearningModelBinding::CreateFromSession(&session)?;
    Ok((binding, session))
}

/// Una muestra bilineal en un eje: los dos índices vecinos y el peso del segundo.
#[derive(Clone, Copy, Default)]
struct Tap {
    i0: usize,
    i1: usize,
    t: f32,
}

/// Muestras de `dst` puntos repartidos sobre `full` píxeles (centros alineados),
/// en una rejilla `sub` veces más pequeña de `len` píxeles (la croma de NV12).
fn build_taps(taps: &mut Vec<Tap>, full: usize, dst: usize, sub: usize, len: usize) {
    taps.clear();
    let scale = full as f32 / dst as f32 / sub as f32;
    let last = len.saturating_sub(1) as f32;
    taps.extend((0..dst).map(|d| {
        let pos = ((d as f32 + 0.5) * scale - 0.5).clamp(0.0, last);
        let i0 = pos as usize;
        Tap { i0, i1: (i0 + 1).min(len.saturating_sub(1)), t: pos - i0 as f32 }
    }));
}

/// Coeficientes de YCbCr (8 bits) a RGB (0..255).
#[derive(Clone, Copy)]
struct YuvToRgb {
    y_offset: f32,
    y_scale: f32,
    c_scale: f32,
    rv: f32,
    gu: f32,
    gv: f32,
    bu: f32,
}

impl YuvToRgb {
    fn new(video_range: bool, bt601: bool) -> Self {
        let (y_offset, y_scale, c_scale) =
            if video_range { (16.0, 255.0 / 219.0, 255.0 / 224.0) } else { (0.0, 1.0, 1.0) };
        let (rv, gu, gv, bu) =
            if bt601 { (1.402, 0.344_136, 0.714_136, 1.772) } else { (1.5748, 0.187_324, 0.468_124, 1.8556) };
        Self { y_offset, y_scale, c_scale, rv, gu, gv, bu }
    }

    fn rgb(&self, y: f32, u: f32, v: f32) -> [f32; 3] {
        let y = (y - self.y_offset) * self.y_scale;
        let (u, v) = ((u - 128.0) * self.c_scale, (v - 128.0) * self.c_scale);
        [y + self.rv * v, y - self.gu * u - self.gv * v, y + self.bu * u]
    }
}

/// Memoria que se reutiliza de un frame a otro.
struct Scratch {
    /// Tamaño de la entrada y la salida del modelo.
    width: usize,
    height: usize,
    /// Formato y tamaño del frame para el que están calculadas las muestras.
    source: (u32, usize, usize),
    columns: Vec<Tap>,
    rows: Vec<Tap>,
    chroma_columns: Vec<Tap>,
    chroma_rows: Vec<Tap>,
    input: Vec<f32>,
    output: Vec<f32>,
    pool: Option<BufferPool>,
}

impl Scratch {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            source: (0, 0, 0),
            columns: Vec::new(),
            rows: Vec::new(),
            chroma_columns: Vec::new(),
            chroma_rows: Vec::new(),
            input: vec![0.0; 3 * width * height],
            output: vec![0.0; width * height],
            pool: None,
        }
    }

    /// Reduce `frame` a la entrada del modelo (bilineal) en RGB 0..1, planos separados.
    fn fill_input(&mut self, frame: &PixelBuffer) -> Result<(), String> {
        let format = frame.pixel_format();
        let (fw, fh) = (frame.width(), frame.height());
        let lock = frame.lock_read().ok_or("no se pudieron leer los píxeles del frame")?;
        let luma = lock.plane(0).ok_or("el frame no tiene píxeles")?;
        let source = (format, fw, fh);
        if self.source != source {
            let (w, h) = (self.width, self.height);
            build_taps(&mut self.columns, fw, w, 1, fw);
            build_taps(&mut self.rows, fh, h, 1, fh);
            build_taps(&mut self.chroma_columns, fw, w, 2, fw.div_ceil(2));
            build_taps(&mut self.chroma_rows, fh, h, 2, fh.div_ceil(2));
            self.source = source;
        }
        match format {
            NV12_VIDEO | NV12_FULL => {
                let chroma = lock.plane(1).ok_or("al frame NV12 le falta el plano de croma")?;
                let convert = YuvToRgb::new(format == NV12_VIDEO, frame.is_bt601());
                check_plane(&luma, fw, fh, 1)?;
                check_plane(&chroma, fw.div_ceil(2), fh.div_ceil(2), 2)?;
                self.fill_nv12(&luma, &chroma, convert);
            }
            BGRA => {
                check_plane(&luma, fw, fh, 4)?;
                self.fill_bgra(&luma);
            }
            _ => return Err(format!("formato de frame no admitido: {frame:?}")),
        }
        Ok(())
    }

    fn fill_nv12(&mut self, luma: &Plane<'_>, chroma: &Plane<'_>, convert: YuvToRgb) {
        let width = self.width;
        let n = self.output.len();
        let (r_plane, rest) = self.input.split_at_mut(n);
        let (g_plane, b_plane) = rest.split_at_mut(n);
        for (y, (row, crow)) in self.rows.iter().zip(&self.chroma_rows).enumerate() {
            let (y0, y1) = (&luma.data[row.i0 * luma.stride..], &luma.data[row.i1 * luma.stride..]);
            let (c0, c1) = (&chroma.data[crow.i0 * chroma.stride..], &chroma.data[crow.i1 * chroma.stride..]);
            for (x, (col, ccol)) in self.columns.iter().zip(&self.chroma_columns).enumerate() {
                let yv = bilinear(y0[col.i0], y0[col.i1], y1[col.i0], y1[col.i1], col.t, row.t);
                let (u0, u1) = (2 * ccol.i0, 2 * ccol.i1);
                let u = bilinear(c0[u0], c0[u1], c1[u0], c1[u1], ccol.t, crow.t);
                let v = bilinear(c0[u0 + 1], c0[u1 + 1], c1[u0 + 1], c1[u1 + 1], ccol.t, crow.t);
                let [r, g, b] = convert.rgb(yv, u, v);
                let i = y * width + x;
                r_plane[i] = (r / 255.0).clamp(0.0, 1.0);
                g_plane[i] = (g / 255.0).clamp(0.0, 1.0);
                b_plane[i] = (b / 255.0).clamp(0.0, 1.0);
            }
        }
    }

    fn fill_bgra(&mut self, plane: &Plane<'_>) {
        let width = self.width;
        let n = self.output.len();
        let (r_plane, rest) = self.input.split_at_mut(n);
        let (g_plane, b_plane) = rest.split_at_mut(n);
        for (y, row) in self.rows.iter().enumerate() {
            let (p0, p1) = (&plane.data[row.i0 * plane.stride..], &plane.data[row.i1 * plane.stride..]);
            for (x, col) in self.columns.iter().enumerate() {
                let (a, b) = (col.i0 * 4, col.i1 * 4);
                let channel = |c: usize| bilinear(p0[a + c], p0[b + c], p1[a + c], p1[b + c], col.t, row.t) / 255.0;
                let i = y * width + x;
                b_plane[i] = channel(0);
                g_plane[i] = channel(1);
                r_plane[i] = channel(2);
            }
        }
    }

    /// La probabilidad de `output` como máscara `GRAY8` de una reserva propia.
    fn mask(&mut self) -> Option<PixelBuffer> {
        let (width, height) = (self.width, self.height);
        if self.pool.is_none() {
            self.pool = BufferPool::new(width as u32, height as u32, GRAY8, ColorMatrix::Bt709);
        }
        let Some(mut target) = self.pool.as_ref().and_then(BufferPool::next_mut) else {
            log::warn!("Windows ML: no se pudo reservar la máscara de {width}×{height}");
            return None;
        };
        {
            let mut lock = target.lock()?;
            let plane = lock.plane_mut(0)?;
            let stride = plane.stride;
            for (row, values) in self.output.chunks_exact(width).enumerate() {
                let start = row * stride;
                let Some(out) = plane.data.get_mut(start..start + width) else { break };
                for (o, &v) in out.iter_mut().zip(values) {
                    *o = if v.is_finite() { (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8 } else { 0 };
                }
            }
        }
        Some(target.into_shared())
    }
}

fn bilinear(a: u8, b: u8, c: u8, d: u8, tx: f32, ty: f32) -> f32 {
    let top = a as f32 + (b as f32 - a as f32) * tx;
    let bottom = c as f32 + (d as f32 - c as f32) * tx;
    top + (bottom - top) * ty
}

/// Comprueba que el plano tiene `height` filas de `width` muestras de `bytes` bytes.
fn check_plane(plane: &Plane<'_>, width: usize, height: usize, bytes: usize) -> Result<(), String> {
    let row = width * bytes;
    if height == 0 || plane.stride < row || plane.data.len() < (height - 1) * plane.stride + row {
        return Err(format!("plano de {} bytes demasiado pequeño para {width}×{height}", plane.data.len()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const WIDTH: usize = 640;
    const HEIGHT: usize = 360;

    fn nv12(y: u8) -> PixelBuffer {
        let mut data = vec![y; WIDTH * HEIGHT];
        data.resize(WIDTH * HEIGHT * 3 / 2, 128);
        PixelBuffer::from_cpu(NV12_VIDEO, WIDTH as u32, HEIGHT as u32, ColorMatrix::Bt709, data).unwrap()
    }

    fn bgra(value: u8) -> PixelBuffer {
        let pixels = [value, value, value, 255].repeat(WIDTH * HEIGHT);
        PixelBuffer::from_bgra(WIDTH as u32, HEIGHT as u32, pixels).unwrap()
    }

    /// BGRA → NV12 en rango vídeo BT.709 (lo que entrega una cámara).
    fn to_nv12(frame: &PixelBuffer) -> PixelBuffer {
        let (w, h) = (frame.width(), frame.height());
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        let stride = w.next_multiple_of(2);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut data = vec![0u8; stride * h + stride * ch];
        let rgb = |x: usize, y: usize| {
            let p = &plane.data[y * plane.stride + x * 4..];
            [p[2] as f32, p[1] as f32, p[0] as f32]
        };
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = rgb(x, y);
                let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                data[y * stride + x] = (16.0 + luma * 219.0 / 255.0).round() as u8;
            }
        }
        for y in 0..ch {
            for x in 0..cw {
                let [r, g, b] = rgb((2 * x).min(w - 1), (2 * y).min(h - 1));
                let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                let u = (b - luma) / 1.8556 * 224.0 / 255.0 + 128.0;
                let v = (r - luma) / 1.5748 * 224.0 / 255.0 + 128.0;
                let at = stride * h + y * stride + 2 * x;
                data[at] = u.round().clamp(0.0, 255.0) as u8;
                data[at + 1] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        PixelBuffer::from_cpu(NV12_VIDEO, w as u32, h as u32, ColorMatrix::Bt709, data).unwrap()
    }

    fn mask_bytes(mask: &PixelBuffer) -> Vec<u8> {
        assert_eq!(mask.pixel_format(), GRAY8);
        let lock = mask.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        (0..mask.height()).flat_map(|y| plane.row(y, mask.width()).to_vec()).collect()
    }

    fn mean(values: &[u8]) -> f64 {
        values.iter().map(|&v| v as f64).sum::<f64>() / values.len() as f64
    }

    /// Fracción de píxeles por encima de 128 en el rectángulo (en fracciones del tamaño).
    fn above(mask: &PixelBuffer, x0: f64, y0: f64, x1: f64, y1: f64) -> f64 {
        let (w, h) = (mask.width(), mask.height());
        let bytes = mask_bytes(mask);
        let (xs, xe) = ((x0 * w as f64) as usize, (x1 * w as f64) as usize);
        let (ys, ye) = ((y0 * h as f64) as usize, (y1 * h as f64) as usize);
        let region: Vec<u8> = (ys..ye).flat_map(|y| bytes[y * w + xs..y * w + xe].to_vec()).collect();
        region.iter().filter(|&&v| v > 128).count() as f64 / region.len() as f64
    }

    fn portrait() -> PixelBuffer {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/portrait.jpg");
        crate::draw::Image::open(path).expect("portrait.jpg").to_pixel_buffer().unwrap()
    }

    fn expected_size(fast: bool) -> (usize, usize) {
        if fast { (LANDSCAPE.width, LANDSCAPE.height) } else { (SQUARE.width, SQUARE.height) }
    }

    #[test]
    fn ml_is_available() {
        assert!(available());
    }

    #[test]
    fn ml_solid_frames_are_background() {
        for fast in [true, false] {
            let segmenter = PersonSegmenter::new(fast).expect("segmentador");
            println!("fast={fast}: GPU={}", segmenter.on_gpu());
            for (label, frame) in [("negro NV12", nv12(16)), ("blanco NV12", nv12(235)), ("negro BGRA", bgra(0)), ("blanco BGRA", bgra(255))] {
                let mask = segmenter.segment(&frame).unwrap().expect("máscara");
                assert_eq!((mask.width(), mask.height()), expected_size(fast));
                let m = mean(&mask_bytes(&mask));
                println!("fast={fast} {label}: media {m:.1}");
                assert!(m < 40.0, "{label}: media {m}");
            }
        }
    }

    #[test]
    fn ml_tiny_frame_gives_nothing() {
        let segmenter = PersonSegmenter::new(true).expect("segmentador");
        let frame = PixelBuffer::from_bgra(1, 1, vec![0; 4]).unwrap();
        assert!(segmenter.segment(&frame).unwrap().is_none());
    }

    #[test]
    fn ml_portrait_is_segmented() {
        let photo = portrait();
        for fast in [true, false] {
            let segmenter = PersonSegmenter::new(fast).expect("segmentador");
            for (label, frame) in [("BGRA", photo.clone()), ("NV12", to_nv12(&photo))] {
                let mask = segmenter.segment(&frame).unwrap().expect("máscara");
                assert_eq!((mask.width(), mask.height()), expected_size(fast));
                let center = above(&mask, 0.35, 0.3, 0.65, 0.8);
                let corners = [
                    above(&mask, 0.0, 0.0, 0.1, 0.1),
                    above(&mask, 0.9, 0.0, 1.0, 0.1),
                    above(&mask, 0.0, 0.9, 0.05, 1.0),
                    above(&mask, 0.95, 0.9, 1.0, 1.0),
                ];
                println!("fast={fast} {label}: centro {center:.2}, esquinas {corners:.2?}");
                assert!(center > 0.9, "{label}: centro {center}");
                assert!(corners.iter().all(|&c| c < 0.1), "{label}: esquinas {corners:?}");
            }

            let frame = to_nv12(&photo);
            const RUNS: u32 = 50;
            let start = Instant::now();
            let mut last = None;
            for _ in 0..RUNS {
                last = segmenter.segment(&frame).unwrap();
            }
            let per_frame = start.elapsed().as_secs_f64() * 1000.0 / RUNS as f64;
            let device = if segmenter.on_gpu() { "GPU" } else { "CPU" };
            let name = if fast { LANDSCAPE.name } else { SQUARE.name };
            println!("fast={fast} ({name}): {per_frame:.2} ms/frame en {device}");
            let path = std::env::temp_dir().join(format!("midulive-ml-mask-{}.png", if fast { "fast" } else { "quality" }));
            let path = path.to_string_lossy().into_owned();
            crate::draw::write_png(&last.unwrap(), &path).unwrap();
            println!("máscara: {path}");
        }
    }
}
