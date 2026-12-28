#!/usr/bin/env python3
"""Check every avatar pose, face and direction, then write a labeled contact sheet.

Needs PyQt6 with Qt Quick, NumPy and a GPU or llvmpipe. Usage: probes/avatar.py [SHEET.png]
"""
import math
import sys
from pathlib import Path

import numpy as np
from PyQt6.QtCore import QEventLoop, QMetaObject, QTimer, QUrl, Q_ARG
from PyQt6.QtGui import QColor, QGuiApplication, QImage, QPainter
from PyQt6.QtQuick import QQuickView

SIZE = 104
DIRECTIONS = ["", "N", "NE", "E", "SE", "S", "SW", "W", "NW"]
POINTING = {"fly", "press", "rightPress", "drag", "scroll"}

app = QGuiApplication(sys.argv)
view = QQuickView()
view.setColor(QColor(0, 0, 0, 0))
view.setSource(QUrl.fromLocalFile(str(Path(__file__).parents[1] / "ui/WispAvatar.qml")))
avatar = view.rootObject()
assert avatar, [e.toString() for e in view.errors()]
avatar.setProperty("active", False)
view.setResizeMode(QQuickView.ResizeMode.SizeRootObjectToView)


def resize(size):
    view.resize(size, size)
    view.show()
    loop = QEventLoop()
    QTimer.singleShot(300, loop.quit)
    loop.exec()


def props(**values):
    for name, value in values.items():
        assert avatar.setProperty(name, value), name


def advance(seconds):
    for _ in range(round(seconds * 60)):
        QMetaObject.invokeMethod(avatar, "step", Q_ARG("QVariant", 1 / 60))


def grab():
    image = view.grabWindow().convertToFormat(QImage.Format.Format_RGBA8888)
    bits = image.constBits()
    bits.setsize(image.sizeInBytes())
    return image, np.frombuffer(bits, np.uint8).reshape(image.height(), image.width(), 4).copy()


def variant(name):
    return avatar.property(name).toVariant()


resize(SIZE)
poses, faces = list(variant("poses")), list(variant("faces"))
cells, clipped, held = [], [], []
for pose in poses:
    for direction in DIRECTIONS if pose in POINTING else [""]:
        props(pose=pose, direction=direction, pointing=pose in POINTING, level=1.0 if pose == "listening" else 0.0)
        for moment in range(8):
            advance(0.09)
            props(strike=1.0 if moment % 3 == 1 else 0.0)
            image, pixels = grab()
            alpha = pixels[..., 3]
            if max(alpha[0].max(), alpha[-1].max(), alpha[:, 0].max(), alpha[:, -1].max()) > 8:
                clipped.append((pose, direction, moment, [int(e.max()) for e in (alpha[0], alpha[-1], alpha[:, 0], alpha[:, -1])]))
        props(strike=0.0)
        cells.append((f"{pose} {direction}", image))
        # Whatever came before, holding still must give the same pixels.
        props(pointing=False, still=True)
        held.append(grab()[1])
        props(still=False)
for face in faces:
    props(pose="done", direction="", emotion=face, pointing=False)
    advance(2)
    cells.append((face, grab()[0]))
props(emotion="")
assert not clipped, f"Clipped at the item edge: {clipped}"
assert all((frame == held[0]).all() for frame in held), "The still pose varies"
print(f"PASS  {len(poses)} poses, {len(faces)} faces and 8 directions, no clipping, one still pose")

ratio, worst = view.devicePixelRatio(), 0
for scale in (1, 1.25, 1.5, 2):
    resize(round(SIZE * scale / ratio))
    for pose in ("press", "rightPress", "drag"):
        for direction in DIRECTIONS:
            props(pose=pose, direction=direction, pointing=True)
            advance(0.4)
            for strike in (0.0, 0.5, 1.0):
                props(strike=strike)
                advance(1 / 60)
                pixels = grab()[1]
                n = len(pixels)
                corner = pixels[: n * 3 // 10, : n * 3 // 10, 3] > 127
                y, x = np.nonzero(corner)
                # The finger points up and left. Compare the middle of its leading edge with the click point.
                lead = x + y == (x + y).min()
                dx, dy = x[lead].mean() + 0.5 - n * 0.18, y[lead].mean() + 0.5 - n * 0.195
                worst = max(worst, math.hypot(dx, dy) * SIZE / n)
            props(strike=0.0)
assert worst <= 1, f"The tip is {worst:.2f} logical pixels off"
print(f"PASS  tip within {worst:.2f} logical pixels at 100, 125, 150 and 200%")

if len(sys.argv) > 1:
    columns, w, h = 9, 116, 124
    sheet = QImage(columns * w, math.ceil(len(cells) / columns) * h, QImage.Format.Format_RGB32)
    sheet.fill(QColor("#08150f"))
    painter = QPainter(sheet)
    painter.setPen(QColor("#abc3b7"))
    for i, (name, image) in enumerate(cells):
        x, y = i % columns * w, i // columns * h
        painter.drawImage(x + 6, y + 2, image)
        painter.drawText(x + 4, y + 116, name)
    painter.end()
    assert sheet.save(sys.argv[1])
