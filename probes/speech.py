#!/usr/bin/env python3
"""CPU-only, fresh process per clip. No microphone, account or network."""
import json
import re
import statistics
import subprocess
import tempfile
import time
import wave
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1] / "target/m0"
WHISPER = ROOT / "whisper"
BINARY = WHISPER / "build/bin/whisper-cli"
MODELS = WHISPER / "models"


def measure(model, clip, vad):
    args = [BINARY, "-m", MODELS / f"ggml-{model}.bin", "-f", clip, "-nt",
            "-ng", "-t", "4"]
    if vad:
        args += ["--vad", "-vm", MODELS / "ggml-silero-v6.2.0.bin"]
    start = time.monotonic()
    peak = 0
    with tempfile.TemporaryFile(mode="w+") as log:
        with subprocess.Popen(args, stdout=subprocess.PIPE, stderr=log, text=True) as proc:
            while proc.poll() is None:
                if time.monotonic() - start > 30:
                    proc.kill()
                    raise TimeoutError(clip)
                try:
                    status = Path(f"/proc/{proc.pid}/status").read_text()
                except (FileNotFoundError, ProcessLookupError):
                    break
                match = re.search(r"VmHWM:\s+(\d+)", status)
                if match:
                    peak = max(peak, int(match[1]))
                time.sleep(.005)
            text, _ = proc.communicate()
        elapsed = round(1000 * (time.monotonic() - start))
        log.seek(0)
        diagnostics = log.read()
    if proc.returncode:
        raise RuntimeError(diagnostics)
    load = re.search(r"load time =\s+([\d.]+) ms", diagnostics)
    return dict(model=model, heard=" ".join(re.findall("[a-z]+", text.lower())),
                wall_ms=elapsed, load_ms=float(load[1]) if load else None,
                peak_mib=round(peak / 1024, 1))


def main():
    import argparse
    parser = argparse.ArgumentParser()
    parser.add_argument("--no-vad", action="store_true", help="Test full clips as in push-to-talk mode")
    vad = not parser.parse_args().no_vad
    rows = []
    with zipfile.ZipFile(ROOT / "commands.zip") as archive, tempfile.TemporaryDirectory() as tmp:
        for word in ("down", "left", "no", "stop"):
            names = sorted(n for n in archive.namelist()
                           if n.startswith(f"mini_speech_commands/{word}/") and n.endswith(".wav"))
            if len(names) < 5:
                raise ValueError(word)
            for name in names[:5]:
                clip = Path(tmp) / "input.wav"
                clip.write_bytes(archive.read(name))
                with wave.open(str(clip)) as wav:
                    assert wav.getframerate() == 16000 and wav.getnchannels() == 1
                for model in ("tiny.en", "base.en"):
                    row = measure(model, clip, vad)
                    row.update(vad=vad, expected=word, file=name, correct=row["heard"] == word)
                    rows.append(row)
                    print(json.dumps(row), flush=True)
    output = ROOT / ("results.json" if vad else "no-vad.json")
    output.write_text(json.dumps(rows, indent=2))
    for model in ("tiny.en", "base.en"):
        group = [r for r in rows if r["model"] == model]
        print(model, sum(r["correct"] for r in group), "/", len(group),
              "median wall ms", statistics.median(r["wall_ms"] for r in group),
              "median load ms", statistics.median(r["load_ms"] for r in group if r["load_ms"] is not None),
              "max sampled MiB", max(r["peak_mib"] for r in group))


if __name__ == "__main__":
    main()
