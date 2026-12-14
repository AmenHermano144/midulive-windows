//! VideoToolbox: sesión de compresión con callback seguro.

use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::CVPixelBuffer;
use objc2_video_toolbox::{VTCompressionSession, VTEncodeInfoFlags, VTSessionCopyProperty, VTSessionSetProperty};
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Recibe cada muestra codificada (o el estado de error de VideoToolbox).
type Output = dyn Fn(Result<&CMSampleBuffer, i32>) + Send + Sync;

/// Sesión de compresión. Al soltarla se drenan los frames pendientes (salvo
/// que esté invalidada o colgada) y sus callbacks terminan antes del `drop`.
pub struct CompressionSession {
    session: CFRetained<VTCompressionSession>,
    /// `Box<Arc<Output>>` cedido a VideoToolbox como `refcon`.
    output: NonNull<Arc<Output>>,
    /// Si ya se invalidó (o falló): al soltarla no se bloquea en `complete_frames`.
    invalidated: Arc<AtomicBool>,
}

// SAFETY: VTCompressionSession es thread-safe y el callback es Send + Sync.
unsafe impl Send for CompressionSession {}
// SAFETY: ver `Send`; todos los métodos toman `&self`.
unsafe impl Sync for CompressionSession {}

/// Marca los frames de precalentamiento: su salida no llega al callback.
static WARMUP: u8 = 0;

fn warmup_marker() -> *mut c_void {
    (&raw const WARMUP).cast_mut().cast()
}

thread_local! {
    /// Callbacks de VideoToolbox en curso en este hilo.
    static IN_CALLBACK: Cell<u32> = const { Cell::new(0) };
}

unsafe extern "C-unwind" fn output_callback(
    refcon: *mut c_void,
    source_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if source_refcon == warmup_marker() {
        return;
    }
    // SAFETY: `refcon` es el `Arc<Output>` de la sesión, vivo mientras haya
    // callbacks; se clona para que el cierre siga vivo aunque la sesión se
    // suelte durante la llamada (y se suelta después de desmarcar el hilo).
    let output = unsafe { Arc::clone(&*(refcon as *const Arc<Output>)) };
    // SAFETY: VideoToolbox pasa una muestra válida durante la llamada (o nula).
    let sample = unsafe { sample.as_ref() }.filter(|_| status == 0).ok_or(status);
    crate::deliver(&IN_CALLBACK, || output(sample));
}

impl CompressionSession {
    /// Crea la sesión. `on_output` se llama (en un hilo de VideoToolbox) con
    /// cada muestra codificada o con el estado de error si un frame falla.
    /// `source` (ancho, alto, formato de píxel) describe los frames que se le
    /// enviarán, como los de un `BufferPool` con esos valores: sin él,
    /// VideoToolbox compara cada frame con su lista completa de formatos.
    pub fn new(
        width: i32,
        height: i32,
        codec: u32,
        encoder_spec: Option<&CFDictionary>,
        source: Option<(u32, u32, u32)>,
        on_output: impl Fn(Result<&CMSampleBuffer, i32>) + Send + Sync + 'static,
    ) -> Result<Self, i32> {
        let source = source.map(|(w, h, format)| crate::cv::buffer_attributes(w, h, format));
        let output: Arc<Output> = Arc::new(on_output);
        let output = NonNull::from(Box::leak(Box::new(output)));
        let mut session: *mut VTCompressionSession = std::ptr::null_mut();
        // SAFETY: el callback recibe `output`, que vive hasta el Drop de la sesión
        // (o se libera aquí si no se crea); la salida es una variable local.
        let status = unsafe {
            VTCompressionSession::create(
                None,
                width,
                height,
                codec,
                encoder_spec,
                source.as_ref().map(crate::cf::as_cfdict),
                None,
                Some(output_callback),
                output.as_ptr().cast(),
                NonNull::from(&mut session),
            )
        };
        // SAFETY: Create devuelve la sesión con +1 (o nula), también si falla.
        let session = NonNull::new(session).map(|session| unsafe { CFRetained::from_raw(session) });
        match session {
            Some(session) if status == 0 => Ok(Self { session, output, invalidated: Arc::new(AtomicBool::new(false)) }),
            session => {
                // Una sesión que falló también se suelta, antes que el `output`
                // al que podría llamar.
                if let Some(session) = session {
                    // SAFETY: sesión válida; tras invalidarla no hay callbacks.
                    unsafe { session.invalidate() };
                }
                // SAFETY: no hay sesión que referencie `output`.
                drop(unsafe { Box::from_raw(output.as_ptr()) });
                Err(status)
            }
        }
    }

    /// Cambia una propiedad (`kVTCompressionPropertyKey_*`). Devuelve el estado.
    pub fn set(&self, key: &CFString, value: &CFType) -> i32 {
        // SAFETY: sesión, clave y valor válidos; VideoToolbox valida el tipo del valor.
        unsafe { VTSessionSetProperty(&self.session, key, Some(value)) }
    }

    /// Lee una propiedad.
    pub fn get(&self, key: &CFString) -> Option<CFRetained<CFType>> {
        let mut value: *const CFType = std::ptr::null();
        // SAFETY: la salida es un puntero a CFTypeRef local.
        let status = unsafe { VTSessionCopyProperty(&self.session, key, None, (&raw mut value).cast()) };
        let value = NonNull::new(value.cast_mut())?;
        // SAFETY: Copy devuelve el valor con +1.
        let value = unsafe { CFRetained::from_raw(value) };
        (status == 0).then_some(value)
    }

    pub fn prepare(&self) -> i32 {
        // SAFETY: sesión válida.
        unsafe { self.session.prepare_to_encode_frames() }
    }

    /// Envía un frame. Su resultado llega al callback.
    pub fn encode(&self, frame: &CVPixelBuffer, pts: CMTime, duration: CMTime, options: Option<&CFDictionary>) -> i32 {
        let mut flags = VTEncodeInfoFlags(0);
        // SAFETY: frame y opciones válidos; sin `sourceFrameRefcon` (nulo) y
        // con salida de flags local.
        unsafe { self.session.encode_frame(frame, pts, duration, options, std::ptr::null_mut(), &mut flags) }
    }

    /// Codifica un frame que no llega al callback y espera a que termine: el
    /// primer envío puede inicializar el Media Engine incluso después de
    /// `prepare`. `pts` debe preceder a cualquier PTS real.
    pub fn warm_up(&self, frame: &CVPixelBuffer, pts: CMTime, duration: CMTime) -> i32 {
        // SAFETY: frame válido; el marcador es la dirección de un estático y
        // sólo se compara (nunca se lee ni se escribe a través de él).
        let status = unsafe { self.session.encode_frame(frame, pts, duration, None, warmup_marker(), std::ptr::null_mut()) };
        if status != 0 {
            return status;
        }
        self.complete(pts)
    }

    /// Espera a los frames con PTS hasta `until` (inválido: todos).
    pub fn complete(&self, until: CMTime) -> i32 {
        // SAFETY: sesión válida.
        unsafe { self.session.complete_frames(until) }
    }

    /// Invalida la sesión inmediatamente sin esperar a frames pendientes (como
    /// cuando el codificador por hardware se cuelga o pierde la sesión).
    pub fn invalidate(&self) {
        self.invalidated.store(true, Ordering::Release);
        // SAFETY: sesión válida; invalidarla otra vez al soltarla no tiene efecto.
        unsafe { self.session.invalidate() }
    }
}

/// Cierre de una sesión: drena (si está sana), invalida y libera el callback.
struct Teardown {
    session: CFRetained<VTCompressionSession>,
    output: NonNull<Arc<Output>>,
    invalidated: bool,
}

// SAFETY: ver `CompressionSession` (mismo contenido).
unsafe impl Send for Teardown {}

impl Teardown {
    fn run(self) {
        // SAFETY: sesión válida; si ya está invalidada se evita `complete_frames`,
        // que bloquearía indefinidamente si VTEncoderXPCService quedó colgado.
        unsafe {
            if !self.invalidated {
                let all = CMTime { value: 0, timescale: 0, flags: CMTimeFlags(0), epoch: 0 };
                self.session.complete_frames(all);
            }
            self.session.invalidate();
        }
        // SAFETY: tras `invalidate` ya no hay callbacks nuevos que lean `output`
        // y se libera una sola vez (los que estaban en curso tienen su propio `Arc`).
        drop(unsafe { Box::from_raw(self.output.as_ptr()) });
    }
}

impl Drop for CompressionSession {
    fn drop(&mut self) {
        let teardown = Teardown {
            session: self.session.clone(),
            output: self.output,
            invalidated: self.invalidated.load(Ordering::Acquire),
        };
        // Soltada desde un callback de VideoToolbox, drenar aquí esperaría a ese
        // mismo callback: se cierra en otro hilo cuando termine.
        crate::outside_callback(&IN_CALLBACK, "midulive-vt-teardown", move || teardown.run());
    }
}
