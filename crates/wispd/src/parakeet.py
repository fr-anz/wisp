"""Local CPU transcription worker. Reserve stdout for newline-delimited JSON."""
import json
import sys

import onnx_asr
import onnxruntime

options = onnxruntime.SessionOptions()
options.intra_op_num_threads = 4
options.inter_op_num_threads = 1
model = onnx_asr.load_model(
    "nemo-conformer-tdt",
    sys.argv[1],
    quantization="int8",
    providers=["CPUExecutionProvider"],
    sess_options=options,
)
print('{"ready":true}', flush=True)
for line in sys.stdin:
    try:
        text = model.recognize(json.loads(line)["wav"])
        reply = {"ok": True, "text": text}
    except Exception as error:
        reply = {"ok": False, "error": str(error)}
    print(json.dumps(reply), flush=True)
