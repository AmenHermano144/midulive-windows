# Baja el export de onnx-community (opset 14, IR 10, batch dinámico) a opset 11 / IR 6
# con batch 1 y tamaños fijos, para el runtime de Windows ML que trae Windows.
import sys, numpy as np, onnx, onnxruntime as ort
from onnx import helper, numpy_helper, TensorProto

src, dst = sys.argv[1], sys.argv[2]
m = onnx.load(src)
g = m.graph
for v in list(g.input) + list(g.output):
    v.type.tensor_type.shape.dim[0].ClearField("dim_param")
    v.type.tensor_type.shape.dim[0].dim_value = 1

# Tamaños reales de las entradas de cada Resize, con ORT sobre el modelo original.
resize_inputs = [n.input[0] for n in g.node if n.op_type == "Resize"]
probe = onnx.load(src)
for name in resize_inputs:
    probe.graph.output.append(helper.make_tensor_value_info(name, TensorProto.FLOAT, None))
shape = [d.dim_value for d in g.input[0].type.tensor_type.shape.dim]
x = np.random.rand(*shape).astype(np.float32)
sess = ort.InferenceSession(probe.SerializeToString(), providers=["CPUExecutionProvider"])
outs = sess.run(None, {g.input[0].name: x})
ref = outs[0]
dims = dict(zip(resize_inputs, [o.shape for o in outs[1:]]))

# El segundo operando de cada Concat es el tamaño destino (alto, ancho) del Resize.
consts = {}
for n in g.node:
    if n.op_type == "Constant":
        consts[n.output[0]] = numpy_helper.to_array(n.attribute[0].t)
for t in g.initializer:
    consts[t.name] = numpy_helper.to_array(t)

nodes, extra_init = [], []
drop = set()
for n in g.node:
    if n.op_type in ("Shape", "Slice", "Concat"):
        drop.add(n.output[0])
for n in g.node:
    if n.op_type in ("Shape", "Slice", "Concat"):
        continue
    if n.op_type == "HardSwish":
        hs = n.output[0] + "_hsig"
        nodes.append(helper.make_node("HardSigmoid", [n.input[0]], [hs], alpha=1.0 / 6.0, beta=0.5, name=n.name + "_hsig"))
        nodes.append(helper.make_node("Mul", [n.input[0], hs], [n.output[0]], name=n.name + "_mul"))
        continue
    if n.op_type == "Resize":
        concat = next(c for c in g.node if c.output[0] == n.input[3])
        target = consts[concat.input[1]].astype(np.int64)
        inp = dims[n.input[0]]
        scales = np.array([1.0, 1.0, target[0] / inp[2], target[1] / inp[3]], dtype=np.float32)
        assert scales[2] == 2.0 and scales[3] == 2.0, (inp, target)
        roi = n.name + "_roi"
        sc = n.name + "_scales"
        extra_init += [numpy_helper.from_array(np.array([], dtype=np.float32), roi), numpy_helper.from_array(scales, sc)]
        nodes.append(helper.make_node("Resize", [n.input[0], roi, sc], [n.output[0]], name=n.name,
                                      mode="linear", coordinate_transformation_mode="half_pixel"))
        continue
    nodes.append(n)

# Constant nodes que ya nadie usa
used = {i for n in nodes for i in n.input} | {t.name for t in extra_init}
nodes = [n for n in nodes if not (n.op_type == "Constant" and n.output[0] not in used)]
del g.node[:]
g.node.extend(nodes)
g.initializer.extend(extra_init)
keep = [t for t in g.initializer if t.name in used]
del g.initializer[:]
g.initializer.extend(keep)
del g.value_info[:]
del m.opset_import[:]
m.opset_import.append(helper.make_opsetid("", 11))
m.ir_version = 6
m.producer_name = "midulive-convert"
m.producer_version = "1"
onnx.checker.check_model(m, full_check=True)
onnx.save(m, dst)

out = ort.InferenceSession(dst, providers=["CPUExecutionProvider"]).run(None, {g.input[0].name: x})[0]
print(dst, "max abs diff", float(np.abs(out - ref).max()))
