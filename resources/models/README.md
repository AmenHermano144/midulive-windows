# Modelos de segmentación

Los usa `crates/platform/src/ml.rs` (quitar el fondo de la cámara) con el Windows ML que trae Windows. Van embebidos en
el ejecutable con `include_bytes!`.

| Fichero | Uso | Entrada | Salida |
| --- | --- | --- | --- |
| `selfie_segmentation_landscape.onnx` | calidad «rápida» (en directo) | `pixel_values` `[1, 3, 144, 256]` | `alphas` `[1, 1, 144, 256]` |
| `selfie_segmentation.onnx` | más calidad | `pixel_values` `[1, 3, 256, 256]` | `alphas` `[1, 1, 256, 256]` |

- Entrada: RGB en NCHW, valores 0..1 (sin normalizar), la imagen entera estirada al tamaño del modelo.
- Salida: probabilidad de persona 0..1 (ya pasa por una sigmoide).
- float32, ONNX opset 11, IR 6, unos 450 KB cada uno.

## Origen

Modelo original: **MediaPipe Selfie Segmentation**, de Google, con licencia Apache-2.0
(<https://github.com/google-ai-edge/mediapipe>, `selfie_segmentation.tflite` y `selfie_segmentation_landscape.tflite`).

Exports a ONNX de partida (Apache-2.0), fichero `onnx/model.onnx` de cada repo:

- <https://huggingface.co/onnx-community/mediapipe_selfie_segmentation/resolve/main/onnx/model.onnx>
  (SHA-256 `3241ac4ad8aa35bdaf33946776db29f7c283a413aa0b0dacb9483594b4531aad`)
- <https://huggingface.co/onnx-community/mediapipe_selfie_segmentation_landscape/resolve/main/onnx/model.onnx>
  (SHA-256 `7a0adcfdb1715d3b0ff0f61486d8a181c33f4a208343a5abfccbc6540e872d24`)

## Conversión

Esos exports son opset 14 / IR 10 con batch dinámico, más nuevos de lo que entiende el Windows ML de Windows 10.
`convert.py` (herramienta de desarrollo, no se distribuye) los reescribe sin cambiar los pesos:

- batch fijo a 1;
- `HardSwish` (opset 14) como `x * HardSigmoid(x)` con `alpha = 1/6`, `beta = 0.5`;
- los `Shape → Slice → Concat` que calculaban el tamaño de cada `Resize` pasan a escalas constantes `[1, 1, 2, 2]`
  (bilineal, `half_pixel`, igual que antes);
- opset 11, IR 6.

Comprueba con onnxruntime que la salida coincide con la del original (diferencia máxima ~2e-7):

```
pip install onnx onnxruntime numpy
python convert.py model.onnx selfie_segmentation.onnx
python convert.py model_landscape.onnx selfie_segmentation_landscape.onnx
```
