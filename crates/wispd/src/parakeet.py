"""Local CPU transcription worker. Reserve stdout for newline-delimited JSON."""
import json
import sys
from pathlib import Path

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
if (Path(sys.argv[1]) / "silero_vad.onnx").is_file():
    vad = onnx_asr.load_vad(
        "silero", path=sys.argv[1], providers=["CPUExecutionProvider"], sess_options=options
    )
    model = model.with_vad(
        vad, threshold=0.55, min_speech_duration_ms=250, min_silence_duration_ms=300
    )
print('{"ready":true}', flush=True)
for line in sys.stdin:
    try:
        text = model.recognize(json.loads(line)["wav"])
        if not isinstance(text, str):
            text = " ".join(segment.text.strip() for segment in text if segment.text.strip())
        reply = {"ok": True, "text": text}
    except Exception as error:
        reply = {"ok": False, "error": str(error)}
    print(json.dumps(reply), flush=True)
