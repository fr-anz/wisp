#!/usr/bin/python3
"""Exercise the GTK preview, Niri frames and AT-SPI clicks with local OCR only."""
import io
import json
import os
from pathlib import Path
import subprocess
import time

root = Path(__file__).resolve().parents[1]
helper = {"__name__": "fixture"}
for file in ("vision.py", "visual.py"):
    path = root / "crates/wispd/src" / file
    exec(compile(path.read_text(), str(path), "exec"), helper)

focused = helper["focused"]
quiz = subprocess.Popen(["/usr/bin/python3", root / "probes/quiz.py"], stdout=subprocess.PIPE,
                        env=dict(os.environ, NO_AT_BRIDGE="0", GTK_MODULES="gail:atk-bridge"))


def fixture_only():
    target = focused()
    if target[1:3] != (quiz.pid, "Wisp planet quiz") or quiz.poll() is not None:
        raise RuntimeError("Test window lost focus")
    return target


def accept_fixture():
    for dialog in helper["Gtk"].Window.list_toplevels():
        if dialog.get_title() == "Wisp · Visual task":
            dialog.response(helper["Gtk"].ResponseType.OK)
            return False
    return True


class Reader:
    def __init__(self):
        self.frames = 0

    def readline(self):
        data = buffer.getvalue()
        if not data:
            return json.dumps(dict(provider="Offline OCR test", goal="Planet quiz",
                                   buttons=["Jupiter", "Saturn"], window=fixture_only()[0]))
        size, png = data.split(b"\n", 1)
        assert len(png) == int(size)
        buffer.seek(0)
        buffer.truncate()
        text = subprocess.check_output(["tesseract", "stdin", "stdout", "--psm", "6"],
                                       input=png, timeout=5).decode().lower()
        self.frames += 1
        if "largest" in text:
            return '{"click":"Jupiter"}'
        if "rings" in text:
            return '{"click":"Saturn"}'
        assert "complete" in text and "2/2" in text, text
        return "{}"


try:
    time.sleep(1)
    helper["focused"] = fixture_only
    helper["GLib"].timeout_add(1400, accept_fixture)
    reader = Reader()
    buffer = io.BytesIO()
    helper["run_visual"](reader, buffer)
finally:
    quiz.terminate()
    log, _ = quiz.communicate(timeout=4)
assert reader.frames == 3 and b"Quiz complete" in log
print("PASS  three OCR observations, two button activations, 2/2")
