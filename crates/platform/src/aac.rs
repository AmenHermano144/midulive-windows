//! Codificador AAC-LC con el MFT de Media Foundation.
//!
//! Usa el codificador AAC de Microsoft (`CLSID_AACMFTEncoder`, síncrono), que
//! sólo admite PCM de 16 bits a 44,1 o 48 kHz y bitrates de 96, 128, 160 o
//! 192 kbps. Si la frecuencia de salida no es la de entrada, el PCM pasa antes
//! por un conversor polifásico (sinc con ventana de Kaiser) alineado en el
//! tiempo: la muestra de salida `n` es la señal en `n / output_rate`, así que
//! no añade retardo a [`AacEncoder::leading_frames`].

use std::collections::VecDeque;
use windows::Win32::Foundation::{E_INVALIDARG, E_UNEXPECTED};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

/// Retardo del codificador de Microsoft en frames de salida (a 44,1 y 48 kHz):
/// lo que tarda una muestra de entrada en aparecer en el audio decodificado,
/// contando desde el primer paquete que entrega. Es 0: el MFT retiene los dos
/// primeros bloques y descarta él mismo el frame de cebado del MDCT, así que el
/// paquete `k` decodifica exactamente los frames `k·1024..(k+1)·1024` de la
/// entrada. Medido con `tests::measures_encoder_delay` (un impulso codificado y
/// decodificado con el decodificador AAC de Microsoft, que da 1024 frames por
/// paquete) y comprobado con el decodificador de FFmpeg sobre los mismos
/// paquetes en ADTS: el pico sale en el mismo frame que entró, a 48 y 44,1 kHz.
const ENCODER_DELAY: u32 = 0;

/// Bitrates que admite el MFT, en bytes por segundo.
const BYTE_RATES: [u32; 4] = [12_000, 16_000, 20_000, 24_000];

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos.
pub struct AacEncoder {
    transform: IMFTransform,
    channels: usize,
    frames_per_packet: usize,
    output_rate: u32,
    resampler: Option<Resampler>,
    resampled: Vec<f32>,
    output: IMFSample,
    output_buffer: IMFMediaBuffer,
    /// Frames de salida entregados al MFT (para las marcas de tiempo).
    position: i64,
    packets: VecDeque<Vec<u8>>,
    current: Vec<u8>,
}

// SAFETY: el MFT se crea en el MTA, no está ligado a un hilo y todos los usos
// pasan por `&mut self` (nunca desde dos hilos a la vez).
unsafe impl Send for AacEncoder {}

fn hr(e: windows_core::Error) -> i32 {
    e.code().0
}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    /// Si `output_rate` no es `sample_rate`, se convierte la frecuencia.
    pub fn new(sample_rate: u32, output_rate: u32, channels: u32, frames_per_packet: u32, bitrate_bps: u32) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !matches!(output_rate, 44_100 | 48_000)
            || !matches!(channels, 1 | 2 | 6)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(E_INVALIDARG.0);
        }
        if !crate::com::media_foundation() {
            return Err(MF_E_PLATFORM_NOT_INITIALIZED.0);
        }
        let resampler = if sample_rate == output_rate {
            None
        } else {
            Some(Resampler::new(sample_rate, output_rate, channels as usize).ok_or(E_INVALIDARG.0)?)
        };
        let wanted = bitrate_bps / 8;
        let byte_rate = BYTE_RATES.into_iter().min_by_key(|&r| r.abs_diff(wanted)).unwrap_or(16_000);
        // SAFETY: llamadas COM con argumentos locales que viven toda la llamada.
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER).map_err(hr)?;
            let input = MFCreateMediaType().map_err(hr)?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(hr)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, output_rate).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, output_rate * channels * 2).map_err(hr)?;

            let output = MFCreateMediaType().map_err(hr)?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(hr)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, output_rate).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, byte_rate).map_err(hr)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(hr)?;
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29).map_err(hr)?;

            // El MFT pide la entrada antes que la salida; se prueba también al revés.
            let typed = transform
                .SetInputType(0, &input, 0)
                .and_then(|()| transform.SetOutputType(0, &output, 0))
                .or_else(|_| transform.SetOutputType(0, &output, 0).and_then(|()| transform.SetInputType(0, &input, 0)));
            if let Err(e) = typed {
                log::warn!("AAC: el codificador no acepta {channels} canales a {output_rate} Hz y {byte_rate} B/s: {e}");
                return Err(hr(e));
            }
            let info = transform.GetOutputStreamInfo(0).map_err(hr)?;
            let output_buffer = MFCreateMemoryBuffer(info.cbSize.max(8192)).map_err(hr)?;
            let output = MFCreateSample().map_err(hr)?;
            output.AddBuffer(&output_buffer).map_err(hr)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(hr)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(hr)?;
            Ok(Self {
                transform,
                channels: channels as usize,
                frames_per_packet: frames_per_packet as usize,
                output_rate,
                resampler,
                resampled: Vec::new(),
                output,
                output_buffer,
                position: 0,
                packets: VecDeque::new(),
                current: Vec::new(),
            })
        }
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        ENCODER_DELAY
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve el paquete AAC crudo, o `None` si el codificador aún lo retiene.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        if pcm.len() != self.frames_per_packet * self.channels {
            return Err(E_INVALIDARG.0);
        }
        let mut resampled = std::mem::take(&mut self.resampled);
        let samples = match &mut self.resampler {
            Some(resampler) => {
                resampled.clear();
                resampler.process(pcm, &mut resampled);
                &resampled[..]
            }
            None => pcm,
        };
        let fed = if samples.is_empty() { Ok(()) } else { self.feed(samples) };
        self.resampled = resampled;
        fed?;
        self.collect()?;
        match self.packets.pop_front() {
            Some(packet) => {
                self.current = packet;
                Ok(Some(&self.current))
            }
            None => Ok(None),
        }
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {
        // SAFETY: mensaje sin parámetros a un MFT válido.
        if let Err(e) = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) } {
            log::warn!("AAC: no se pudo vaciar el codificador: {e}");
        }
        self.packets.clear();
        self.position = 0;
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
    }

    /// Entrega PCM float (ya a la frecuencia de salida) al MFT como enteros de 16 bits.
    fn feed(&mut self, samples: &[f32]) -> Result<(), i32> {
        let frames = (samples.len() / self.channels) as i64;
        let bytes = samples.len() * 2;
        let rate = i64::from(self.output_rate);
        // SAFETY: el búfer tiene `bytes` bytes y se escribe sólo dentro de ellos
        // mientras está bloqueado; la muestra es propia.
        let sample = unsafe {
            let buffer = MFCreateMemoryBuffer(bytes as u32).map_err(hr)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).map_err(hr)?;
            let out = std::slice::from_raw_parts_mut(data, bytes);
            for (dst, &s) in out.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
                let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                *dst = v.to_le_bytes();
            }
            let _ = buffer.Unlock();
            buffer.SetCurrentLength(bytes as u32).map_err(hr)?;
            let sample = MFCreateSample().map_err(hr)?;
            sample.AddBuffer(&buffer).map_err(hr)?;
            sample.SetSampleTime(self.position * 10_000_000 / rate).map_err(hr)?;
            sample.SetSampleDuration(frames * 10_000_000 / rate).map_err(hr)?;
            sample
        };
        self.position += frames;
        for attempt in 0..2 {
            // SAFETY: muestra válida para el flujo 0.
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => return Ok(()),
                Err(e) if e.code() == MF_E_NOTACCEPTING && attempt == 0 => self.collect()?,
                Err(e) => return Err(hr(e)),
            }
        }
        Err(E_UNEXPECTED.0)
    }

    /// Saca del MFT todos los paquetes listos.
    fn collect(&mut self) -> Result<(), i32> {
        loop {
            // SAFETY: el búfer de salida es propio y se lee sólo entre `Lock` y
            // `Unlock`, hasta su longitud actual; `ManuallyDrop` se toma una vez.
            unsafe {
                self.output_buffer.SetCurrentLength(0).map_err(hr)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(self.output.clone())),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                drop(std::mem::ManuallyDrop::take(&mut buffers[0].pSample));
                drop(std::mem::ManuallyDrop::take(&mut buffers[0].pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(hr(e)),
                }
                let mut data = std::ptr::null_mut();
                let mut len = 0u32;
                self.output_buffer.Lock(&mut data, None, Some(&mut len)).map_err(hr)?;
                if len > 0 && !data.is_null() {
                    self.packets.push_back(std::slice::from_raw_parts(data, len as usize).to_vec());
                }
                let _ = self.output_buffer.Unlock();
            }
        }
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: mensaje sin parámetros a un MFT válido.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    }
}

/// Conversor de frecuencia polifásico (sinc con ventana de Kaiser) para
/// relaciones racionales `up / down`. La salida `n` corresponde exactamente al
/// instante `n · down / up` de la entrada (sin retardo; el anticipo de `HALF`
/// frames sólo retrasa cuándo está disponible).
struct Resampler {
    channels: usize,
    up: usize,
    down: usize,
    table: Vec<f32>,
    /// Entrada pendiente (intercalada); `input[0]` es el frame `origin`.
    input: Vec<f32>,
    origin: i64,
    /// Frame de entrada y fase (en `1/up`) de la siguiente salida.
    base: i64,
    phase: usize,
}

const HALF: usize = 32;
const TAPS: usize = 2 * HALF;
const KAISER_BETA: f64 = 8.6;

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-12 {
            break;
        }
    }
    sum
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

impl Resampler {
    fn new(from: u32, to: u32, channels: usize) -> Option<Self> {
        let g = gcd(from as usize, to as usize);
        let (up, down) = (to as usize / g, from as usize / g);
        if up > 4096 {
            return None;
        }
        // Corte un 5 % por debajo del Nyquist menor.
        let cutoff = 0.95 * (up as f64 / down as f64).min(1.0);
        let norm = bessel_i0(KAISER_BETA);
        let mut table = vec![0f32; up * TAPS];
        for phase in 0..up {
            let frac = phase as f64 / up as f64;
            let row = &mut table[phase * TAPS..(phase + 1) * TAPS];
            let mut coefs = [0f64; TAPS];
            for (k, c) in coefs.iter_mut().enumerate() {
                let d = HALF as f64 - 1.0 - k as f64 + frac;
                let x = cutoff * d;
                let sinc = if x.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                let t = d / HALF as f64;
                let window = if t.abs() >= 1.0 { 0.0 } else { bessel_i0(KAISER_BETA * (1.0 - t * t).sqrt()) / norm };
                *c = sinc * window;
            }
            let sum: f64 = coefs.iter().sum();
            for (dst, c) in row.iter_mut().zip(coefs) {
                *dst = (c / sum) as f32;
            }
        }
        let mut resampler = Self { channels, up, down, table, input: Vec::new(), origin: 0, base: 0, phase: 0 };
        resampler.reset();
        Some(resampler)
    }

    fn reset(&mut self) {
        // Antes del primer frame, silencio.
        self.input.clear();
        self.input.resize((HALF - 1) * self.channels, 0.0);
        self.origin = -(HALF as i64 - 1);
        self.base = 0;
        self.phase = 0;
    }

    fn process(&mut self, pcm: &[f32], out: &mut Vec<f32>) {
        let ch = self.channels;
        self.input.extend_from_slice(pcm);
        let end = self.origin + (self.input.len() / ch) as i64;
        while self.base + (HALF as i64) < end {
            let start = (self.base - HALF as i64 + 1 - self.origin) as usize;
            let coefs = &self.table[self.phase * TAPS..(self.phase + 1) * TAPS];
            for c in 0..ch {
                let mut acc = 0f32;
                for (k, &h) in coefs.iter().enumerate() {
                    acc += self.input[(start + k) * ch + c] * h;
                }
                out.push(acc);
            }
            self.phase += self.down;
            self.base += (self.phase / self.up) as i64;
            self.phase %= self.up;
        }
        let keep = (self.base - HALF as i64 + 1 - self.origin).max(0) as usize;
        self.input.drain(..keep * ch);
        self.origin += keep as i64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, seconds: f32) -> Vec<f32> {
        let frames = (rate as f32 * seconds) as usize;
        (0..frames)
            .flat_map(|i| {
                let v = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin();
                [v, v]
            })
            .collect()
    }

    fn encode_all(encoder: &mut AacEncoder, pcm: &[f32]) -> Vec<Vec<u8>> {
        pcm.as_chunks::<2048>().0.iter().filter_map(|block| encoder.encode(block).unwrap().map(<[u8]>::to_vec)).collect()
    }

    #[test]
    fn encodes_a_second_of_sine_at_48k() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).unwrap();
        let packets = encode_all(&mut encoder, &sine(48_000, 1.0));
        println!("48 kHz: {} paquetes, {} bytes", packets.len(), packets.iter().map(Vec::len).sum::<usize>());
        assert!((44..=47).contains(&packets.len()), "{} paquetes", packets.len());
        assert!(packets.iter().all(|p| !p.is_empty() && p.len() < 1536));
        assert!(encoder.encode(&[0.0; 10]).is_err());
        encoder.reset();
        assert!(encode_all(&mut encoder, &sine(48_000, 0.5)).len() >= 20);
    }

    #[test]
    fn encodes_at_44100_from_48k() {
        let mut encoder = AacEncoder::new(48_000, 44_100, 2, 1024, 128_000).unwrap();
        let packets = encode_all(&mut encoder, &sine(48_000, 1.0));
        println!("44,1 kHz: {} paquetes", packets.len());
        assert!((40..=44).contains(&packets.len()), "{} paquetes", packets.len());
        assert!(packets.iter().all(|p| !p.is_empty() && p.len() < 1536));
    }

    #[test]
    fn resampler_keeps_amplitude_and_timing() {
        let mut r = Resampler::new(48_000, 44_100, 1).unwrap();
        let input: Vec<f32> = (0..48_000).map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin()).collect();
        let mut out = Vec::new();
        for block in input.chunks(1024) {
            r.process(block, &mut out);
        }
        assert!(out.len() >= 44_100 - HALF && out.len() <= 44_100);
        for (n, &y) in out.iter().enumerate().skip(100).take(40_000) {
            let expected = (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / 44_100.0).sin();
            assert!((y - expected).abs() < 2e-3, "muestra {n}: {y} frente a {expected}");
        }
    }

    /// Decodifica paquetes AAC crudos con el decodificador de Microsoft (canal 0).
    fn decode(encoder: &AacEncoder, packets: &[Vec<u8>]) -> Vec<f32> {
        // SAFETY: pruebas; llamadas COM con argumentos locales.
        unsafe {
            let decoder: IMFTransform = CoCreateInstance(&CLSID_MSAACDecMFT, None, CLSCTX_INPROC_SERVER).unwrap();
            let encoded = encoder.transform.GetOutputCurrentType(0).unwrap();
            let input = MFCreateMediaType().unwrap();
            encoded.CopyAllItems(&input).unwrap();
            decoder.SetInputType(0, &input, 0).unwrap();
            let mut float = false;
            for i in 0.. {
                let media = decoder.GetOutputAvailableType(0, i).unwrap();
                let subtype = media.GetGUID(&MF_MT_SUBTYPE).unwrap();
                if subtype == MFAudioFormat_Float || subtype == MFAudioFormat_PCM {
                    float = subtype == MFAudioFormat_Float;
                    decoder.SetOutputType(0, &media, 0).unwrap();
                    break;
                }
            }
            let channels = encoded.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap() as usize;
            let size = decoder.GetOutputStreamInfo(0).unwrap().cbSize.max(65_536);
            let mut out = Vec::new();
            let pull = |out: &mut Vec<f32>| loop {
                let buffer = MFCreateMemoryBuffer(size).unwrap();
                let sample = MFCreateSample().unwrap();
                sample.AddBuffer(&buffer).unwrap();
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(sample)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let result = decoder.ProcessOutput(0, &mut buffers, &mut status);
                drop(std::mem::ManuallyDrop::take(&mut buffers[0].pSample));
                drop(std::mem::ManuallyDrop::take(&mut buffers[0].pEvents));
                if result.is_err() {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut len = 0;
                buffer.Lock(&mut data, None, Some(&mut len)).unwrap();
                let bytes = std::slice::from_raw_parts(data, len as usize);
                let step = if float { 4 } else { 2 } * channels;
                for frame in bytes.chunks_exact(step) {
                    out.push(if float {
                        f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]])
                    } else {
                        f32::from(i16::from_le_bytes([frame[0], frame[1]])) / 32768.0
                    });
                }
                buffer.Unlock().unwrap();
            };
            for (i, packet) in packets.iter().enumerate() {
                let buffer = MFCreateMemoryBuffer(packet.len() as u32).unwrap();
                let mut data = std::ptr::null_mut();
                buffer.Lock(&mut data, None, None).unwrap();
                std::ptr::copy_nonoverlapping(packet.as_ptr(), data, packet.len());
                buffer.Unlock().unwrap();
                buffer.SetCurrentLength(packet.len() as u32).unwrap();
                let sample = MFCreateSample().unwrap();
                sample.AddBuffer(&buffer).unwrap();
                sample.SetSampleTime(i as i64 * 213_333).unwrap();
                decoder.ProcessInput(0, &sample, 0).unwrap();
                pull(&mut out);
            }
            decoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).unwrap();
            pull(&mut out);
            out
        }
    }

    /// Cómo se obtuvo `ENCODER_DELAY`: un impulso en el frame `at` se codifica,
    /// se decodifica y se busca el pico. Su posición menos `at` es el retardo
    /// (comprobando que el decodificador da 1024 frames por paquete, sin
    /// descartar el primero).
    #[test]
    fn measures_encoder_delay() {
        for (rate, at) in [(48_000u32, 4800usize), (44_100, 4410)] {
            let mut encoder = AacEncoder::new(48_000, rate, 2, 1024, 128_000).unwrap();
            let mut pcm = vec![0f32; 48_000 * 2];
            let input_at = at * 48_000 / rate as usize;
            pcm[input_at * 2] = 0.9;
            pcm[input_at * 2 + 1] = 0.9;
            let packets = encode_all(&mut encoder, &pcm);
            let decoded = decode(&encoder, &packets);
            assert_eq!(decoded.len(), packets.len() * 1024, "el decodificador no descarta frames");
            let peak = decoded.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).unwrap().0;
            let delay = peak as i64 - at as i64;
            println!("{rate} Hz: impulso en {at}, pico decodificado en {peak}: retardo {delay} frames");
            assert!((delay - i64::from(encoder.leading_frames())).abs() <= 2, "retardo medido {delay}");
        }
    }
}
