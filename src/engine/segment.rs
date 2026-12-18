//! Quitar el fondo de la cámara sin croma: un modelo de segmentación (Windows
//! ML, en la GPU con DirectML) calcula una máscara de la persona para cada frame nuevo, que se suaviza en el tiempo
//! donde la imagen está quieta. Sólo hay hilo (y consumo) mientras alguna fuente
//! visible lo pide.

use super::capture::{FrameSlot, MaskedSlot};
use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use platform::frame::GRAY8;
use platform::ml::PersonSegmenter;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    /// Calidad «rápida» (menos CPU) en vez de «equilibrada».
    pub fast: bool,
    stop: Arc<AtomicBool>,
}

impl Segmenter {
    /// `active`: si alguien usa los frames. Mientras no (ventana oculta y sin
    /// emisión ni grabación) no se calcula la máscara, que es lo caro.
    pub fn start(input: Arc<FrameSlot>, fast: bool, active: Arc<AtomicBool>) -> Self {
        let output = Arc::new(MaskedSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (out, flag) = (output.clone(), stop.clone());
        if let Err(e) = std::thread::Builder::new()
            .name("midulive-segment".into())
            .spawn(move || {
                platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
                run(input, out, flag, fast, active)
            })
        {
            log::warn!("No se pudo iniciar la segmentación: {e}");
        }
        Self { output, fast, stop }
    }
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(input: Arc<FrameSlot>, output: Arc<MaskedSlot>, stop: Arc<AtomicBool>, fast: bool, active: Arc<AtomicBool>) {
    // El modelo ligero gasta la mitad que el de calidad. Se crea y se usa sólo en este hilo.
    let Some(segmenter) = PersonSegmenter::new(fast) else {
        log::warn!("Quitar el fondo no está disponible: falta Windows ML o el modelo");
        return;
    };
    let mut matte = Matte::default();
    let mut generation = 0u64;
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let Some((frame, next)) = input.wait_newer(generation, Duration::from_millis(200)) else { continue };
        generation = next;
        if !active.load(Ordering::Relaxed) || !output.needed() {
            continue;
        }
        let mask = match segmenter.segment(&frame) {
            Ok(mask) => mask,
            Err(error) => {
                if !warned {
                    warned = true;
                    log::warn!("No se pudo segmentar el frame: {error}");
                }
                continue;
            }
        };
        if let Some(mask) = mask.and_then(|mask| matte.update(&mask, &frame)) {
            output.publish(frame, mask);
        }
    }
}

/// Peso de la máscara nueva donde la imagen está quieta: el modelo duda frame a
/// frame en lo ambiguo (el micro, un objeto con cara) y eso se ve como parpadeo.
const STILL_WEIGHT: f32 = 0.2;
/// Diferencia de luma (0-255) que se considera ruido del sensor…
const LUMA_NOISE: f32 = 6.0;
/// …y a partir de la que es movimiento real: ahí manda la máscara nueva, sin estela.
const LUMA_MOTION: f32 = 30.0;

/// Suavizado temporal de la máscara, a su resolución (unos cientos de KB).
#[derive(Default)]
struct Matte {
    width: usize,
    height: usize,
    /// Máscara suavizada (0..1).
    value: Vec<f32>,
    /// Luma del frame anterior, muestreada en la rejilla de la máscara.
    luma: Vec<u8>,
    /// Máscara y luma del frame actual, contiguas.
    mask_now: Vec<u8>,
    luma_now: Vec<u8>,
    columns: LumaColumns,
    pool: Option<BufferPool>,
}

impl Matte {
    /// Suaviza `mask` (un canal, del modelo) con la luma de `frame` y la deja en
    /// un `PixelBuffer` nuevo (el compositor la sube a la GPU).
    fn update(&mut self, mask: &PixelBuffer, frame: &PixelBuffer) -> Option<PixelBuffer> {
        let (w, h) = (mask.width(), mask.height());
        if w == 0 || h == 0 {
            return None;
        }
        if (w, h) != (self.width, self.height) {
            *self = Self { width: w, height: h, ..Self::default() };
        }
        self.mask_now.resize(w * h, 0);
        if let Some(lock) = mask.lock_read()
            && let Some(plane) = lock.plane(0)
        {
            for row in 0..h {
                let src = plane.row(row, w);
                self.mask_now[row * w..row * w + src.len()].copy_from_slice(src);
            }
        }
        let luma = sample_luma(frame, w, h, &mut self.luma_now, &mut self.columns).then_some(self.luma_now.as_slice());
        if self.value.len() != w * h {
            // Primer frame: sin historia que suavizar.
            self.value = self.mask_now.iter().map(|&m| m as f32 / 255.0).collect();
            self.luma = luma.map_or_else(|| vec![0; w * h], <[u8]>::to_vec);
        } else {
            smooth(&mut self.value, &mut self.luma, &self.mask_now, luma);
        }

        if self.pool.is_none() {
            self.pool = BufferPool::new(w as u32, h as u32, GRAY8, ColorMatrix::Bt709);
        }
        let mut target = self.pool.as_ref()?.next_mut()?;
        if let Some(mut lock) = target.lock()
            && let Some(plane) = lock.plane_mut(0)
        {
            let stride = plane.stride;
            for (row, values) in self.value.chunks_exact(w).enumerate() {
                let start = (row * stride).min(plane.data.len());
                let end = (start + w.min(stride)).min(plane.data.len());
                for (o, v) in plane.data[start..end].iter_mut().zip(values) {
                    *o = (v * 255.0 + 0.5) as u8;
                }
            }
        }
        Some(target.into_shared())
    }
}

/// Mezcla la máscara nueva con la acumulada: mucho donde la imagen está quieta
/// (quita el parpadeo) y nada donde se mueve (sin estela). Sin luma (formato
/// desconocido) se mezcla a medias.
fn smooth(value: &mut [f32], prev_luma: &mut [u8], mask: &[u8], luma: Option<&[u8]>) {
    for i in 0..value.len() {
        let weight = match luma {
            Some(luma) => {
                let delta = luma[i].abs_diff(prev_luma[i]) as f32;
                prev_luma[i] = luma[i];
                let motion = ((delta - LUMA_NOISE) / (LUMA_MOTION - LUMA_NOISE)).clamp(0.0, 1.0);
                STILL_WEIGHT + (1.0 - STILL_WEIGHT) * motion
            }
            None => 0.5,
        };
        value[i] += (mask[i] as f32 / 255.0 - value[i]) * weight;
    }
}

#[derive(Default)]
struct LumaColumns {
    frame_width: usize,
    offsets: Vec<usize>,
}

impl LumaColumns {
    fn for_grid(&mut self, frame_width: usize, grid_width: usize) -> &[usize] {
        if self.frame_width != frame_width || self.offsets.len() != grid_width {
            self.frame_width = frame_width;
            self.offsets.clear();
            self.offsets.extend((0..grid_width).map(|x| ((2 * x + 1) * frame_width / (2 * grid_width)).min(frame_width - 2)));
        }
        &self.offsets
    }
}

/// Luma del frame en una rejilla de `w`×`h` (media de 2×2 píxeles, que reduce el
/// ruido del sensor). Lee el plano Y de NV12 o los colores de BGRA.
fn sample_luma(frame: &PixelBuffer, w: usize, h: usize, out: &mut Vec<u8>, columns: &mut LumaColumns) -> bool {
    let (fw, fh) = (frame.width(), frame.height());
    if fw < 2 || fh < 2 {
        return false;
    }
    out.resize(w * h, 0);
    let planar = frame.is_planar();
    let bgra = frame.pixel_format() == platform::frame::BGRA;
    let Some(lock) = frame.lock_read() else { return false };
    let Some(plane) = lock.plane(0) else { return false };
    let stride = plane.stride;
    let bytes_per_pixel = if planar { 1 } else { 4 };
    if !(planar || bgra) || stride < fw * bytes_per_pixel || plane.data.len() < (fh - 1) * stride + fw * bytes_per_pixel {
        return false;
    }
    // Columnas de origen de cada punto de la rejilla: iguales en todas las filas.
    let cols = columns.for_grid(fw, w);
    let row = |fy: usize| plane.row(fy, fw * bytes_per_pixel);
    for (y, out) in out.chunks_exact_mut(w).enumerate() {
        let fy = ((2 * y + 1) * fh / (2 * h)).min(fh - 2);
        let (top, bottom) = (row(fy), row(fy + 1));
        if planar {
            for (o, &fx) in out.iter_mut().zip(cols) {
                let sum = top[fx] as u32 + top[fx + 1] as u32 + bottom[fx] as u32 + bottom[fx + 1] as u32;
                *o = (sum / 4) as u8;
            }
        } else {
            let luma = |px: &[u8]| (px[0] as u32 * 29 + px[1] as u32 * 150 + px[2] as u32 * 77) >> 8;
            for (o, &fx) in out.iter_mut().zip(cols) {
                let (a, b) = (&top[fx * 4..fx * 4 + 8], &bottom[fx * 4..fx * 4 + 8]);
                let sum = luma(a) + luma(&a[4..]) + luma(b) + luma(&b[4..]);
                *o = (sum / 4) as u8;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "segmentación real con Windows ML"]
    fn vision_pauses_and_resumes_with_mask_demand() {
        let input = Arc::new(FrameSlot::default());
        let pool = BufferPool::new(640, 360, platform::frame::BGRA, ColorMatrix::Bt709).unwrap();
        let mut frame = pool.next_mut().unwrap();
        frame.lock().unwrap().plane_mut(0).unwrap().data.fill(255);
        let frame = frame.into_shared();
        let worker = Segmenter::start(input.clone(), true, Arc::new(AtomicBool::new(true)));
        let wait_for_mask = |previous| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            input.publish(frame.clone());
            while worker.output.generation() == previous {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        worker.output.acquire();
        wait_for_mask(0);
        worker.output.release();
        let paused = worker.output.generation();
        for _ in 0..10 {
            input.publish(frame.clone());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(worker.output.generation(), paused);
        worker.output.acquire();
        wait_for_mask(paused);
        worker.output.release();
    }

    /// El micro aparece y desaparece en frames alternos con la imagen quieta.
    #[test]
    fn still_flicker_settles_instead_of_blinking() {
        let (mut value, mut luma) = (vec![1.0], vec![100]);
        let mut seen = Vec::new();
        for i in 0..40 {
            let mask = if i % 2 == 0 { 0 } else { 255 };
            smooth(&mut value, &mut luma, &[mask], Some(&[102]));
            seen.push(value[0]);
        }
        let tail = &seen[20..];
        let (lo, hi) = tail.iter().fold((1.0f32, 0.0f32), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        assert!(hi - lo < 0.25, "oscila entre {lo} y {hi}");
    }

    #[test]
    fn motion_follows_the_new_mask_at_once() {
        let (mut value, mut luma) = (vec![1.0], vec![40]);
        smooth(&mut value, &mut luma, &[0], Some(&[160]));
        assert!(value[0] < 0.01, "estela: {}", value[0]);
        assert_eq!(luma[0], 160);
    }

    /// La rejilla de luma da exactamente lo mismo que muestrear píxel a píxel.
    #[test]
    fn luma_grid_matches_per_pixel_sampling() {
        let mut columns = LumaColumns::default();
        for format in [platform::frame::BGRA, platform::frame::NV12_VIDEO] {
            let (fw, fh) = (643, 361);
            let mut fresh = BufferPool::new(fw as u32, fh as u32, format, ColorMatrix::Bt709).unwrap().next_mut().unwrap();
            let planar = format != platform::frame::BGRA;
            let (bytes, stride) = {
                let mut lock = fresh.lock().unwrap();
                let plane = lock.plane_mut(0).unwrap();
                let mut seed = 0x2545_f491_u32;
                for byte in plane.data.iter_mut() {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    *byte = seed as u8;
                }
                (plane.data.to_vec(), plane.stride)
            };
            let frame = fresh.into_shared();
            let at = |x: usize, y: usize| -> u32 {
                if planar {
                    bytes[y * stride + x] as u32
                } else {
                    let px = &bytes[y * stride + x * 4..];
                    (px[0] as u32 * 29 + px[1] as u32 * 150 + px[2] as u32 * 77) >> 8
                }
            };
            for (w, h) in [(256, 192), (512, 384), (97, 55)] {
                let mut out = Vec::new();
                assert!(sample_luma(&frame, w, h, &mut out, &mut columns));
                for y in 0..h {
                    let fy = ((2 * y + 1) * fh / (2 * h)).min(fh - 2);
                    for x in 0..w {
                        let fx = ((2 * x + 1) * fw / (2 * w)).min(fw - 2);
                        let sum = at(fx, fy) + at(fx + 1, fy) + at(fx, fy + 1) + at(fx + 1, fy + 1);
                        assert_eq!(out[y * w + x], (sum / 4) as u8, "{format:#x} {w}×{h} en ({x}, {y})");
                    }
                }
            }
        }
    }

    #[test]
    fn sensor_noise_counts_as_still() {
        let (mut value, mut luma) = (vec![0.0], vec![50]);
        smooth(&mut value, &mut luma, &[255], Some(&[54]));
        assert!((value[0] - STILL_WEIGHT).abs() < 1e-6);
    }
}
