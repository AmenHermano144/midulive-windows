//! Composición en la GPU con Direct3D 11.
//!
//! Cada capa es un quad; el mismo shader escribe en cada plano del destino:
//! - salida de programa: NV12 rango vídeo BT.709 (dos pases: Y y CbCr) → codificador
//! - preview: BGRA (un pase) → se lee a memoria para la interfaz
//!
//! Es el shader de Metal de la versión de macOS traducido a HLSL: Lanczos-2
//! en reducciones, recortes de UV sin sangrado, máscaras redondeadas con
//! borde, sombras, máscara de persona y fundido vertical del chat.

use crate::d3d::{Context, Gpu, gpu};
use crate::frame::{BGRA, ColorMatrix, GRAY8, NV12_FULL, NV12_VIDEO, PixelBuffer, WeakPixelBuffer};
use std::collections::HashMap;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
};
use windows_core::PCSTR;

const LAYER_HLSL: &str = r#"
cbuffer Uniforms : register(b0) {
    float4 rect;   // esquinas en clip space: x0, y0 (arriba-izq), x1, y1 (abajo-der)
    float4 color;  // color sólido (modo 0)
    float4 decode; // y_offset, y_scale, c_scale, opacidad
    float4 region; // parte visible de la textura (recorte): u0, v0, u1, v1
    int4 modes;    // origen (0 color, 1 BGRA, 2 NV12), color origen (bit0 = BT.709),
                   // plano destino (0 = RGBA, 1 = Y, 2 = CbCr), flags destino (bit0 = 709, bit1 = rango vídeo)
    float4 shape;  // forma en px de destino: ancho, alto, radio de las esquinas, grosor del borde
    float4 quad;   // quad en px de destino: ancho, alto; sombra: desenfoque (px), opacidad
    float4 border; // color del borde (rgb)
    int4 fx;       // x: forma (1) o fundido vertical (2), y: máscara de persona (textura 2), z: capa de sombra; w: hay recorte de UV
    int4 turns;    // x: cuartos de vuelta en sentido horario con que se muestra la textura (vídeos de móvil)
};

Texture2D<float4> tex0 : register(t0);
Texture2D<float4> tex1 : register(t1);
Texture2D<float4> person : register(t2);
SamplerState smp : register(s0);

struct VertexOut {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    float2 local : TEXCOORD1; // 0..1 dentro del quad
};

VertexOut layer_vertex(uint vid : SV_VertexID) {
    const float2 unit[6] = {
        float2(0, 0), float2(1, 0), float2(0, 1),
        float2(1, 0), float2(1, 1), float2(0, 1),
    };
    float2 p = unit[vid];
    VertexOut o;
    o.position = float4(lerp(rect.x, rect.z, p.x), lerp(rect.y, rect.w, p.y), 0.0, 1.0);
    // El punto del quad sale de la textura girada: se deshace el giro.
    float2 t = p;
    if (turns.x == 1) t = float2(p.y, 1.0 - p.x);
    else if (turns.x == 2) t = float2(1.0 - p.x, 1.0 - p.y);
    else if (turns.x == 3) t = float2(1.0 - p.y, p.x);
    o.uv = lerp(region.xy, region.zw, t);
    o.local = p;
    return o;
}

float2 texture_size(Texture2D<float4> t) {
    uint w, h;
    t.GetDimensions(w, h);
    return float2(w, h);
}

// Mantiene la muestra dentro del recorte: el filtrado lineal no debe mezclar
// el texel vecino que queda fuera (aparecería como una línea en el borde).
float2 inside(float2 uv, float2 size) {
    if (fx.w == 0) return uv;
    float2 half_texel = 0.5 / size;
    float2 mid = (region.xy + region.zw) * 0.5;
    float2 lo = min(region.xy + half_texel, mid);
    float2 hi = max(region.zw - half_texel, mid);
    return clamp(uv, lo, hi);
}

// Lanczos-2 separable de 4×4 taps en espacio de píxel de destino para
// reducciones > 1,25×. Lo que se reduce más de 2,5× llega ya reducido por
// `box_fragment`.
float4 sample_filtered(Texture2D<float4> t, float2 uv) {
    float2 size = texture_size(t);
    float2 dst_step = (region.zw - region.xy) / max(quad.xy, float2(1.0, 1.0));
    float2 scale = dst_step * size;
    if (max(scale.x, scale.y) <= 1.25) {
        return t.SampleLevel(smp, inside(uv, size), 0);
    }
    const float off[4] = { -1.25, -0.4167, 0.4167, 1.25 };
    const float w[4]   = { -0.0704, 0.5704, 0.5704, -0.0704 };
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    [unroll] for (int j = 0; j < 4; j++) {
        float4 row = float4(0.0, 0.0, 0.0, 0.0);
        [unroll] for (int i = 0; i < 4; i++) {
            float2 p = inside(uv + float2(off[i], off[j]) * dst_step, size);
            row += t.SampleLevel(smp, p, 0) * w[i];
        }
        sum += row * w[j];
    }
    return sum;
}

float4 sample_bgra(float2 uv) {
    float4 sum = saturate(sample_filtered(tex0, uv));
    sum.rgb = min(sum.rgb, sum.aaa);
    return sum;
}

// Distancia con signo (en px) al rectángulo redondeado centrado: negativa dentro.
float rounded_box(float2 p, float2 half_size, float r) {
    r = clamp(r, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

// Máscara de la persona con contraste: lo que el modelo ve a medias desaparece
// y el borde se afila sin perder el antialias.
float matte(float2 uv) {
    return smoothstep(0.3, 0.7, person.SampleLevel(smp, uv, 0).r);
}

float4 to_target(float3 rgb, float alpha) {
    if (modes.z == 0) {
        return float4(rgb, alpha);
    }
    bool bt709 = (modes.w & 1) != 0;
    bool video_range = (modes.w & 2) != 0;
    float3 k = bt709 ? float3(0.2126, 0.7152, 0.0722) : float3(0.299, 0.587, 0.114);
    float luma = dot(k, rgb); // premultiplicada
    if (modes.z == 1) {
        float value = video_range ? (16.0 / 255.0) * alpha + luma * (219.0 / 255.0) : luma;
        return float4(value, 0.0, 0.0, alpha);
    }
    float cb = (rgb.b - luma) / (bt709 ? 1.8556 : 1.772);
    float cr = (rgb.r - luma) / (bt709 ? 1.5748 : 1.402);
    float scale = video_range ? 224.0 / 255.0 : 1.0;
    float center = video_range ? 128.0 / 255.0 : 0.5;
    return float4(center * alpha + cb * scale, center * alpha + cr * scale, 0.0, alpha);
}

float4 layer_fragment(VertexOut i) : SV_Target {
    float opacity = decode.w;

    // Sombra: negro con la forma (o la silueta de la persona) desenfocada.
    if (fx.z == 1) {
        float a;
        if (fx.y == 1) {
            float2 step = quad.z / max(quad.xy, float2(1.0, 1.0)) * (region.zw - region.xy);
            float sum = 0.0;
            [unroll] for (int y = -1; y <= 1; y++) {
                [unroll] for (int x = -1; x <= 1; x++) {
                    sum += matte(i.uv + float2(x, y) * step);
                }
            }
            a = sum / 9.0;
        } else {
            float2 p = (i.local - 0.5) * quad.xy;
            float d = rounded_box(p, shape.xy * 0.5, shape.z);
            float blur = max(quad.z, 0.5);
            a = 1.0 - smoothstep(-blur, blur, d);
        }
        a *= quad.w * opacity;
        return to_target(float3(0.0, 0.0, 0.0), a);
    }

    // Color premultiplicado de la capa.
    float3 rgb;
    float alpha;
    if (modes.x == 0) {
        rgb = color.rgb * opacity;
        alpha = opacity;
    } else if (modes.x == 1) {
        // El texto del chat se desvanece al cruzar el borde de su caja.
        if (fx.x == 2) {
            opacity *= smoothstep(0.0, 1.0, (i.local.y - shape.x) * shape.y);
        }
        float4 c = sample_bgra(i.uv); // ya premultiplicado
        rgb = c.rgb * opacity;
        alpha = c.a * opacity;
    } else {
        float y = (saturate(sample_filtered(tex0, i.uv).r) - decode.x) * decode.y;
        float c_center = (decode.x > 0.0) ? (128.0 / 255.0) : 0.5;
        // El croma (a media resolución) con el mismo filtro.
        float2 c = (saturate(sample_filtered(tex1, i.uv).rg) - c_center) * decode.z;
        float3 v;
        if ((modes.y & 1) != 0) {
            v = float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x);
        } else {
            v = float3(y + 1.402 * c.y, y - 0.3441 * c.x - 0.7141 * c.y, y + 1.772 * c.x);
        }
        rgb = saturate(v) * opacity;
        alpha = opacity;
    }

    // Quitar el fondo: la máscara deja sólo a la persona.
    if (fx.y == 1) {
        float m = matte(i.uv);
        rgb *= m;
        alpha *= m;
    }

    // Máscara redondeada o circular y borde (antialias de 1 px).
    if (fx.x == 1) {
        float2 p = (i.local - 0.5) * quad.xy;
        float d = rounded_box(p, shape.xy * 0.5, shape.z);
        float outer = saturate(0.5 - d);
        float bw = shape.w;
        if (bw > 0.0) {
            float inner = saturate(0.5 - (d + bw));
            float ring = outer - inner;
            rgb = rgb * inner + border.rgb * ring * opacity;
            alpha = alpha * inner + ring * opacity;
        } else {
            rgb *= outer;
            alpha *= outer;
        }
    }
    return to_target(rgb, alpha);
}
"#;

const BOX_HLSL: &str = r#"
cbuffer Params : register(b0) {
    float4 params; // n, ancho y alto de salida
};
Texture2D<float4> src : register(t0);
SamplerState smp : register(s0);

float4 box_vertex(uint vid : SV_VertexID) : SV_Position {
    float2 p = float2((vid << 1) & 2, vid & 2);
    return float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

// Cada texel de salida es la media de un bloque de n×n texels de origen (n
// potencia de 2), con muestras bilineales en la esquina de cada 2×2.
float4 box_fragment(float4 position : SV_Position) : SV_Target {
    float2 out_size = params.yz;
    float2 block = 1.0 / out_size;
    float2 origin = floor(position.xy) * block;
    int m = max(int(params.x) / 2, 1);
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    for (int j = 0; j < m; j++) {
        for (int i = 0; i < m; i++) {
            sum += src.SampleLevel(smp, origin + (float2(i, j) + 0.5) / float(m) * block, 0);
        }
    }
    return sum / float(m * m);
}
"#;

/// Parámetros de una capa: el `cbuffer` del shader (144 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Uniforms {
    pub rect: [f32; 4],
    pub color: [f32; 4],
    pub decode: [f32; 4],
    pub region: [f32; 4],
    pub modes: [i32; 4],
    pub shape: [f32; 4],
    pub quad: [f32; 4],
    pub border: [f32; 4],
    pub fx: [i32; 4],
    pub turns: [i32; 4],
}

impl Uniforms {
    /// Origen NV12 con su matriz y rango.
    pub fn set_nv12(&mut self, bt601: bool, video_range: bool) {
        self.modes[0] = 2;
        self.modes[1] = i32::from(!bt601);
        if video_range {
            self.decode[0] = 16.0 / 255.0;
            self.decode[1] = 255.0 / 219.0;
            self.decode[2] = 255.0 / 224.0;
        }
    }
}

/// Qué identifica el contenido de una textura de origen, para reutilizar su
/// copia reducida mientras no cambie.
#[derive(Clone)]
pub enum ReuseKey {
    /// Sello de publicación de un frame capturado.
    Frame(u64),
    /// Una imagen rasterizada (vale mientras viva).
    Image(WeakPixelBuffer),
}

impl ReuseKey {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Frame(a), Self::Frame(b)) => a == b,
            (Self::Image(a), Self::Image(b)) => a.ptr_eq(b),
            _ => false,
        }
    }

    fn reusable(&self) -> bool {
        match self {
            Self::Frame(_) => true,
            Self::Image(image) => !image.is_alive(),
        }
    }
}

/// Una capa lista para dibujar: sus uniformes y sus imágenes (contenido y
/// máscara de la persona). El formato del contenido decide los planos.
pub struct DrawLayer {
    pub uniforms: Uniforms,
    pub frame: Option<PixelBuffer>,
    pub person: Option<PixelBuffer>,
    pub key: Option<ReuseKey>,
}

/// Formato de color del destino.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetFormat {
    pub matrix: ColorMatrix,
    pub video_range: bool,
}

/// Copia reducida de una textura que se dibuja muy reducida.
struct Reduction {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    rtv: ID3D11RenderTargetView,
    format: DXGI_FORMAT,
    size: (u32, u32),
    used: bool,
    source: Option<ReuseKey>,
    factor: u32,
}

const REDUCED_POOL_BYTES: usize = 24 * 1024 * 1024;
const REDUCED_POOL_MAX: usize = 6;

/// Los shaders y estados de la composición, y las copias reducidas que
/// comparten ambos lienzos.
pub struct Renderer {
    gpu: &'static Gpu,
    layer_vs: ID3D11VertexShader,
    layer_ps: ID3D11PixelShader,
    box_vs: ID3D11VertexShader,
    box_ps: ID3D11PixelShader,
    blend: ID3D11BlendState,
    opaque: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    uniforms: ID3D11Buffer,
    reduced: Vec<Reduction>,
}

// SAFETY: ver `Gpu`. Un `Renderer` se usa desde un hilo cada vez (`&mut self`).
unsafe impl Send for Renderer {}

fn compile(source: &str, entry: &str, target: &str) -> Option<ID3DBlob> {
    let entry = std::ffi::CString::new(entry).ok()?;
    let target = std::ffi::CString::new(target).ok()?;
    let mut code = None;
    let mut errors = None;
    // SAFETY: el código fuente y las cadenas viven toda la llamada; salidas locales.
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr().cast()),
            PCSTR(target.as_ptr().cast()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = result {
        let message = errors.map(|blob| {
            // SAFETY: el blob de errores es texto de `GetBufferSize` bytes.
            let bytes = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) };
            String::from_utf8_lossy(bytes).into_owned()
        });
        log::error!("D3D11: error compilando {entry:?}: {e} {}", message.unwrap_or_default());
        return None;
    }
    code
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: el blob vive mientras la referencia y contiene `GetBufferSize` bytes.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }
}

impl Renderer {
    pub fn new() -> Option<Self> {
        let gpu = gpu()?;
        let device = &gpu.device;
        let layer_vs = compile(LAYER_HLSL, "layer_vertex", "vs_5_0")?;
        let layer_ps = compile(LAYER_HLSL, "layer_fragment", "ps_5_0")?;
        let box_vs = compile(BOX_HLSL, "box_vertex", "vs_5_0")?;
        let box_ps = compile(BOX_HLSL, "box_fragment", "ps_5_0")?;
        let (mut lvs, mut lps, mut bvs, mut bps) = (None, None, None, None);
        let (mut blend, mut opaque, mut raster, mut sampler, mut uniforms) = (None, None, None, None, None);
        let premultiplied = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = premultiplied;
        let mut opaque_desc = D3D11_BLEND_DESC::default();
        opaque_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: false.into(),
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..premultiplied
        };
        let raster_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: false.into(),
            ..Default::default()
        };
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxLOD: f32::MAX,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            ..Default::default()
        };
        let buffer_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<Uniforms>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        // SAFETY: bytecode recién compilado y descripciones locales válidas; salidas locales.
        unsafe {
            device.CreateVertexShader(blob_bytes(&layer_vs), None, Some(&mut lvs)).ok()?;
            device.CreatePixelShader(blob_bytes(&layer_ps), None, Some(&mut lps)).ok()?;
            device.CreateVertexShader(blob_bytes(&box_vs), None, Some(&mut bvs)).ok()?;
            device.CreatePixelShader(blob_bytes(&box_ps), None, Some(&mut bps)).ok()?;
            device.CreateBlendState(&blend_desc, Some(&mut blend)).ok()?;
            device.CreateBlendState(&opaque_desc, Some(&mut opaque)).ok()?;
            device.CreateRasterizerState(&raster_desc, Some(&mut raster)).ok()?;
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler)).ok()?;
            device.CreateBuffer(&buffer_desc, None, Some(&mut uniforms)).ok()?;
        }
        Some(Self {
            gpu,
            layer_vs: lvs?,
            layer_ps: lps?,
            box_vs: bvs?,
            box_ps: bps?,
            blend: blend?,
            opaque: opaque?,
            raster: raster?,
            sampler: sampler?,
            uniforms: uniforms?,
            reduced: Vec::new(),
        })
    }

    /// Nombre de la GPU con la que compone.
    pub fn adapter_name(&self) -> &str {
        self.gpu.name()
    }

    pub fn adapter_luid(&self) -> u64 {
        self.gpu.luid()
    }

    /// Suelta las copias reducidas (al dejar de componer o tras un fallo).
    pub fn clear_reductions(&mut self) {
        self.reduced.clear();
    }

    /// Factor de cada copia reducida que se conserva.
    pub fn reductions(&self) -> Vec<u32> {
        self.reduced.iter().map(|r| r.factor).collect()
    }

    /// Envía al driver lo dibujado (no espera a que termine).
    pub fn flush(&self) {
        self.gpu.flush();
    }

    /// Dibuja `layers` sobre `target` (de una reserva de destinos de render),
    /// borrándolo antes con el color `background` (0xRRGGBB opaco).
    pub fn draw(&mut self, target: &PixelBuffer, format: TargetFormat, background: u32, layers: &mut [DrawLayer]) -> bool {
        let Some(surface) = target.surface() else { return false };
        // Las imágenes en memoria se suben antes de tomar el cerrojo del
        // dispositivo (ver el orden de cerrojos en `d3d`).
        for layer in layers.iter() {
            for frame in layer.frame.iter().chain(&layer.person) {
                let _ = frame.surface();
            }
        }
        let ctx = self.gpu.context();
        // SAFETY: estados y shaders propios; las vistas de los destinos y orígenes
        // son de superficies vivas durante toda la función (las retienen `target` y `layers`).
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.RSSetState(&self.raster);
        }
        let mut sources = Vec::with_capacity(layers.len());
        for layer in layers.iter() {
            sources.push(self.layer_sources(&ctx, layer));
        }
        self.trim_reductions();
        let nv12 = target.pixel_format() == NV12_VIDEO || target.pixel_format() == NV12_FULL;
        let flags = i32::from(format.matrix == ColorMatrix::Bt709) | (i32::from(format.video_range) << 1);
        let passes: &[(usize, i32)] = if nv12 { &[(0, 1), (1, 2)] } else { &[(0, 0)] };
        let clear = clear_color(background, format, nv12);
        // SAFETY: ver arriba.
        unsafe {
            ctx.VSSetShader(&self.layer_vs, None);
            ctx.PSSetShader(&self.layer_ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.uniforms.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.uniforms.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
        }
        for &(plane, mode) in passes {
            let Some(rtv) = surface.rtv[plane].as_ref() else { return false };
            let (w, h) = surface.plane_size(plane);
            let color = if plane == 0 { [clear[0], if nv12 { 0.0 } else { clear[1] }, if nv12 { 0.0 } else { clear[2] }, 1.0] } else { [clear[1], clear[2], 0.0, 1.0] };
            // SAFETY: ver arriba.
            unsafe {
                ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                ctx.ClearRenderTargetView(rtv, &color);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: w as f32,
                    Height: h as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
            }
            for (layer, views) in layers.iter().zip(&sources) {
                let Some(views) = views else { continue };
                let mut uniforms = layer.uniforms;
                uniforms.modes[2] = mode;
                uniforms.modes[3] = flags;
                if !self.write_uniforms(&ctx, &uniforms) {
                    return false;
                }
                // SAFETY: ver arriba.
                unsafe {
                    ctx.PSSetShaderResources(0, Some(views));
                    ctx.Draw(6, 0);
                }
            }
        }
        // SAFETY: desvincula destino y orígenes: la siguiente pasada puede leer este destino.
        unsafe {
            ctx.PSSetShaderResources(0, Some(&[None, None, None]));
            ctx.OMSetRenderTargets(None, None);
        }
        true
    }

    /// Vistas (t0, t1, t2) de una capa, ya sustituidas por copias reducidas
    /// donde haga falta. `None`: no se puede dibujar.
    fn layer_sources(&mut self, ctx: &Context<'_>, layer: &DrawLayer) -> Option<[Option<ID3D11ShaderResourceView>; 3]> {
        let mut views: [Option<ID3D11ShaderResourceView>; 3] = [None, None, None];
        if let Some(frame) = &layer.frame {
            let surface = frame.surface()?;
            let format = frame.pixel_format();
            let planes = if format == NV12_VIDEO || format == NV12_FULL { 2 } else { 1 };
            for plane in 0..planes {
                let srv = surface.srv[plane].clone()?;
                let size = surface.plane_size(plane);
                let dxgi = plane_format(format, plane);
                views[plane] = Some(self.reduce(ctx, &layer.uniforms, srv, size, dxgi, layer.key.as_ref()));
            }
            if planes == 1 {
                views[1] = views[0].clone();
            }
        }
        if let Some(mask) = &layer.person {
            views[2] = mask.surface().and_then(|s| s.srv[0].clone());
        }
        Some(views)
    }

    fn write_uniforms(&self, ctx: &Context<'_>, uniforms: &Uniforms) -> bool {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: búfer dinámico propio de `size_of::<Uniforms>()` bytes, mapeado
        // para escritura y desmapeado antes de dibujar.
        unsafe {
            if ctx.Map(&self.uniforms, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)).is_err() {
                return false;
            }
            std::ptr::copy_nonoverlapping(std::ptr::from_ref(uniforms).cast::<u8>(), mapped.pData.cast::<u8>(), size_of::<Uniforms>());
            ctx.Unmap(&self.uniforms, 0);
        }
        true
    }

    /// Las texturas que se reducen más de 2,5× se sustituyen por una copia
    /// reducida por bloques hasta que quede 2× o menos: el Lanczos de 4 taps
    /// sólo filtra bien hasta ahí y, sin ella, las líneas finas y el texto
    /// salen con moiré y parpadean al moverse.
    fn reduce(
        &mut self,
        ctx: &Context<'_>,
        uniforms: &Uniforms,
        srv: ID3D11ShaderResourceView,
        (tw, th): (u32, u32),
        format: DXGI_FORMAT,
        key: Option<&ReuseKey>,
    ) -> ID3D11ShaderResourceView {
        let [u0, v0, u1, v1] = uniforms.region;
        let sx = (u1 - u0).abs() * tw as f32 / uniforms.quad[0].max(1.0);
        let sy = (v1 - v0).abs() * th as f32 / uniforms.quad[1].max(1.0);
        let n = reduction_factor(sx.max(sy));
        if n == 1 {
            return srv;
        }
        if let Some(key) = key
            && let Some(hit) = self.reduced.iter_mut().find(|r| {
                r.factor == n && r.format == format && r.source.as_ref().is_some_and(|s| s.matches(key))
            })
        {
            hit.used = true;
            return hit.srv.clone();
        }
        let (w, h) = (tw.div_ceil(n), th.div_ceil(n));
        let free = self.reduced.iter().position(|r| {
            !r.used && r.source.as_ref().is_none_or(ReuseKey::reusable) && r.format == format && r.size == (w, h)
        });
        let ix = match free {
            Some(ix) => ix,
            None => {
                let Some(created) = self.reduction(format, w, h, n) else { return srv };
                self.reduced.push(created);
                self.reduced.len() - 1
            }
        };
        let entry = &mut self.reduced[ix];
        entry.used = true;
        entry.source = key.cloned();
        entry.factor = n;
        let params = [n as f32, w as f32, h as f32, 0.0];
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: estados propios; el búfer de uniformes tiene sitio para 4 floats;
        // origen y destino son texturas distintas y vivas.
        unsafe {
            if ctx.Map(&self.uniforms, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)).is_err() {
                return srv;
            }
            std::ptr::copy_nonoverlapping(params.as_ptr().cast::<u8>(), mapped.pData.cast::<u8>(), 16);
            ctx.Unmap(&self.uniforms, 0);
            ctx.OMSetRenderTargets(Some(&[Some(entry.rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
            ctx.OMSetBlendState(&self.opaque, None, 0xFFFF_FFFF);
            ctx.VSSetShader(&self.box_vs, None);
            ctx.PSSetShader(&self.box_ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.uniforms.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
        entry.srv.clone()
    }

    fn reduction(&self, format: DXGI_FORMAT, w: u32, h: u32, factor: u32) -> Option<Reduction> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let texture = crate::d3d::create_texture(&self.gpu.device, &desc, None)?;
        let (mut srv, mut rtv) = (None, None);
        // SAFETY: vistas por defecto de una textura propia con los dos usos.
        unsafe {
            self.gpu.device.CreateShaderResourceView(&texture, None, Some(&mut srv)).ok()?;
            self.gpu.device.CreateRenderTargetView(&texture, None, Some(&mut rtv)).ok()?;
        }
        Some(Reduction { texture, srv: srv?, rtv: rtv?, format, size: (w, h), used: false, source: None, factor })
    }

    /// Las capas aún conservan las texturas que necesita este dibujo: se
    /// sueltan las que sobran y se marcan todas como libres para el siguiente.
    fn trim_reductions(&mut self) {
        let bytes = |r: &Reduction| r.size.0 as usize * r.size.1 as usize * bytes_per_pixel(r.format);
        let mut total: usize = self.reduced.iter().map(bytes).sum();
        while self.reduced.len() > REDUCED_POOL_MAX || total > REDUCED_POOL_BYTES {
            let ix = self.reduced.iter().position(|r| !r.used).unwrap_or(0);
            total -= bytes(&self.reduced.remove(ix));
        }
        for entry in &mut self.reduced {
            entry.used = false;
        }
        let _ = self.reduced.iter().map(|r| &r.texture).count();
    }
}

fn bytes_per_pixel(format: DXGI_FORMAT) -> usize {
    match format {
        DXGI_FORMAT_R8_UNORM => 1,
        DXGI_FORMAT_R8G8_UNORM => 2,
        _ => 4,
    }
}

fn plane_format(fourcc: u32, plane: usize) -> DXGI_FORMAT {
    match (fourcc, plane) {
        (BGRA, _) => DXGI_FORMAT_B8G8R8A8_UNORM,
        (GRAY8, _) => DXGI_FORMAT_R8_UNORM,
        (_, 0) => DXGI_FORMAT_R8_UNORM,
        _ => DXGI_FORMAT_R8G8_UNORM,
    }
}

/// Factor de reducción previa (potencia de 2) que deja `scale` en 2× o menos.
pub fn reduction_factor(scale: f32) -> u32 {
    if scale <= 2.5 {
        return 1;
    }
    let levels = (scale / 2.0).log2().ceil().clamp(1.0, 6.0) as u32;
    1 << levels
}

/// El mismo color opaco que escribe `to_target`, para el borrado de cada plano:
/// [Y, Cb, Cr] en NV12 o [R, G, B] en BGRA.
pub fn clear_color(rgb: u32, format: TargetFormat, nv12: bool) -> [f32; 3] {
    let [r, g, b] = [(rgb >> 16) & 0xFF, (rgb >> 8) & 0xFF, rgb & 0xFF].map(|c| c as f32 / 255.0);
    if !nv12 {
        return [r, g, b];
    }
    let (y, cb, cr) = match format.matrix {
        ColorMatrix::Bt709 => {
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            (y, (b - y) / 1.8556, (r - y) / 1.5748)
        }
        ColorMatrix::Bt601 => {
            let y = 0.299 * r + 0.587 * g + 0.114 * b;
            (y, (b - y) / 1.772, (r - y) / 1.402)
        }
    };
    if format.video_range {
        [16.0 / 255.0 + y * (219.0 / 255.0), 128.0 / 255.0 + cb * (224.0 / 255.0), 128.0 / 255.0 + cr * (224.0 / 255.0)]
    } else {
        [y, 0.5 + cb, 0.5 + cr]
    }
}

/// Escalador para los codificadores: un frame NV12 al tamaño de su sesión.
struct Scaler {
    renderer: Renderer,
    pools: HashMap<(u32, u32), crate::frame::BufferPool>,
}

static SCALER: parking_lot::Mutex<Option<Scaler>> = parking_lot::Mutex::new(None);

/// `frame` (NV12 BT.709 rango vídeo) escalado en la GPU a `width`×`height`.
pub fn scale_nv12(frame: &PixelBuffer, width: u32, height: u32) -> Option<PixelBuffer> {
    if (frame.width() as u32, frame.height() as u32) == (width, height) {
        return Some(frame.clone());
    }
    transform_nv12(frame, width, height, 0)
}

/// `frame` (NV12) girado `quarter_turns` cuartos de vuelta en sentido horario
/// (lo que piden los vídeos grabados con el móvil en vertical), en la GPU.
/// Sale NV12 BT.709 de rango vídeo, con la matriz y el rango convertidos.
pub fn rotate_nv12(frame: &PixelBuffer, quarter_turns: u32) -> Option<PixelBuffer> {
    let turns = quarter_turns % 4;
    if turns == 0 {
        return Some(frame.clone());
    }
    let (w, h) = (frame.width() as u32, frame.height() as u32);
    let (w, h) = if turns % 2 == 1 { (h, w) } else { (w, h) };
    transform_nv12(frame, w & !1, h & !1, turns as i32)
}

fn transform_nv12(frame: &PixelBuffer, width: u32, height: u32, turns: i32) -> Option<PixelBuffer> {
    let mut guard = SCALER.lock();
    if guard.is_none() {
        *guard = Some(Scaler { renderer: Renderer::new()?, pools: HashMap::new() });
    }
    let scaler = guard.as_mut()?;
    if scaler.pools.len() > 6 {
        scaler.pools.clear();
    }
    let pool = match scaler.pools.entry((width, height)) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(crate::frame::BufferPool::render_targets(width, height, NV12_VIDEO, ColorMatrix::Bt709)?)
        }
    };
    let target = pool.next()?;
    let mut uniforms = Uniforms {
        rect: [-1.0, 1.0, 1.0, -1.0],
        decode: [0.0, 1.0, 1.0, 1.0],
        region: [0.0, 0.0, 1.0, 1.0],
        quad: [width as f32, height as f32, 0.0, 0.0],
        turns: [turns, 0, 0, 0],
        ..Uniforms::default()
    };
    uniforms.set_nv12(frame.is_bt601(), frame.pixel_format() == NV12_VIDEO);
    let mut layers = [DrawLayer { uniforms, frame: Some(frame.clone()), person: None, key: None }];
    let format = TargetFormat { matrix: ColorMatrix::Bt709, video_range: true };
    scaler.renderer.draw(&target, format, 0, &mut layers).then_some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::BufferPool;

    fn solid_layer(rgb: u32, rect: [f32; 4]) -> DrawLayer {
        let [r, g, b] = [(rgb >> 16) & 0xFF, (rgb >> 8) & 0xFF, rgb & 0xFF].map(|c| c as f32 / 255.0);
        DrawLayer {
            uniforms: Uniforms {
                rect,
                color: [r, g, b, 1.0],
                decode: [0.0, 1.0, 1.0, 1.0],
                region: [0.0, 0.0, 1.0, 1.0],
                quad: [64.0, 64.0, 0.0, 0.0],
                ..Uniforms::default()
            },
            frame: None,
            person: None,
            key: None,
        }
    }

    #[test]
    fn draws_colors_into_bgra_and_nv12_targets() {
        let Some(mut renderer) = Renderer::new() else { return };
        let bgra = BufferPool::render_targets(64, 64, BGRA, ColorMatrix::Bt601).unwrap().next().unwrap();
        let format = TargetFormat { matrix: ColorMatrix::Bt601, video_range: false };
        let mut layers = [solid_layer(0xFF0000, [-1.0, 1.0, 0.0, 0.0])];
        assert!(renderer.draw(&bgra, format, 0x0000FF, &mut layers));
        let lock = bgra.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        assert_eq!(&plane.row(0, 4)[..4], &[0, 0, 255, 255], "arriba a la izquierda, rojo");
        assert_eq!(&plane.row(63, 64 * 4)[63 * 4..], &[255, 0, 0, 255], "abajo a la derecha, el fondo azul");

        let nv12 = BufferPool::render_targets(64, 64, NV12_VIDEO, ColorMatrix::Bt709).unwrap().next().unwrap();
        let format = TargetFormat { matrix: ColorMatrix::Bt709, video_range: true };
        assert!(renderer.draw(&nv12, format, 0x000000, &mut []));
        let lock = nv12.lock_read().unwrap();
        assert_eq!(lock.plane(0).unwrap().data[0], 16, "negro en rango vídeo");
        assert_eq!(lock.plane(1).unwrap().data[0], 128);
        drop(lock);

        let scaled = scale_nv12(&nv12, 32, 18).unwrap();
        assert_eq!((scaled.width(), scaled.height()), (32, 18));
        let lock = scaled.lock_read().unwrap();
        assert!((15..=17).contains(&lock.plane(0).unwrap().data[0]));
    }

    #[test]
    fn samples_uploaded_frames() {
        let Some(mut renderer) = Renderer::new() else { return };
        let mut data = vec![0u8; 16 * 16 * 4];
        for px in data.chunks_exact_mut(4) {
            px.copy_from_slice(&[0, 255, 0, 255]);
        }
        let source = PixelBuffer::from_bgra(16, 16, data).unwrap();
        let target = BufferPool::render_targets(32, 32, BGRA, ColorMatrix::Bt601).unwrap().next().unwrap();
        let mut layer = solid_layer(0, [-1.0, 1.0, 1.0, -1.0]);
        layer.uniforms.modes[0] = 1;
        layer.uniforms.quad = [32.0, 32.0, 0.0, 0.0];
        layer.frame = Some(source);
        let format = TargetFormat { matrix: ColorMatrix::Bt601, video_range: false };
        assert!(renderer.draw(&target, format, 0, &mut [layer]));
        let lock = target.lock_read().unwrap();
        assert_eq!(&lock.plane(0).unwrap().row(16, 4)[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn rotates_frames_by_quarter_turns() {
        if Renderer::new().is_none() {
            return;
        }
        // Izquierda negra y derecha blanca, 32×16, en memoria (NV12 de rango vídeo).
        let (w, h) = (32usize, 16usize);
        let mut data = vec![128u8; w * h + w * h / 2];
        for y in 0..h {
            for x in 0..w {
                data[y * w + x] = if x < w / 2 { 16 } else { 235 };
            }
        }
        let frame = PixelBuffer::from_cpu(NV12_VIDEO, w as u32, h as u32, ColorMatrix::Bt709, data).unwrap();
        let luma = |frame: &PixelBuffer, x: usize, y: usize| {
            let lock = frame.lock_read().unwrap();
            let plane = lock.plane(0).unwrap();
            plane.data[y * plane.stride + x]
        };
        // Tres cuartos (270° en sentido horario): la derecha queda arriba.
        let turned = rotate_nv12(&frame, 3).unwrap();
        assert_eq!((turned.width(), turned.height()), (16, 32));
        assert!(luma(&turned, 8, 2) > 200 && luma(&turned, 8, 29) < 40);
        // Un cuarto: la derecha queda abajo.
        let turned = rotate_nv12(&frame, 1).unwrap();
        assert!(luma(&turned, 8, 2) < 40 && luma(&turned, 8, 29) > 200);
        // Media vuelta: la derecha queda a la izquierda.
        let turned = rotate_nv12(&frame, 2).unwrap();
        assert_eq!((turned.width(), turned.height()), (32, 16));
        assert!(luma(&turned, 2, 8) > 200 && luma(&turned, 29, 8) < 40);
    }

    #[test]
    fn reduction_factors() {
        assert_eq!(reduction_factor(1.0), 1);
        assert_eq!(reduction_factor(2.5), 1);
        assert_eq!(reduction_factor(3.0), 2);
        assert_eq!(reduction_factor(4.0), 2);
        assert_eq!(reduction_factor(9.0), 8);
    }
}
