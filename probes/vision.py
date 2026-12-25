#!/usr/bin/python3
"""Use only synthetic frames. No portal, network or display capture."""
from pathlib import Path
import runpy

reader = runpy.run_path(str(Path(__file__).resolve().parents[1] / "crates/wispd/src/vision.py"))
reader["Gst"].init(None)
for color, pixel in [("red", b"\xff\0\0"), ("blue", b"\0\0\xff")]:
    image = reader["frame"](f"videotestsrc num-buffers=1 pattern={color} ! video/x-raw,width=1280,height=720 ! identity")
    assert image.get_width() == 960 and image.get_height() == 540
    assert image.get_pixels()[:3] == pixel
    crop = image.new_subpixbuf(11, 15, 42, 80).copy()
    ok, png = crop.save_to_bufferv("png", [], [])
    assert ok and png.startswith(b"\x89PNG")
    assert int.from_bytes(png[16:20], "big") == 42
    assert int.from_bytes(png[20:24], "big") == 80
print("PASS  GStreamer synthetic frame, colors, resizing and PNG crop")
