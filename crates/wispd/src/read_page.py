"""Isolated AT-SPI reader for one focused browser process. No input or network."""
import json
import sys
import time
import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi as A

R, S = A.Role, A.StateType
A.set_timeout(400, 800)
pid = int(sys.argv[1])
app, = [a for a in A.get_desktop(0) if a and a.get_process_id() == pid]
frame, = [n for n in app if n and n.get_role() == R.FRAME and n.get_state_set().contains(S.ACTIVE)]
budget = 2500


def walk(node, inside=False, depth=0):
    global budget
    budget -= 1
    if budget < 0 or depth > 55:
        raise ValueError("tree limit")
    role, states = node.get_role(), node.get_state_set()
    if role == R.PASSWORD_TEXT or states.contains(S.EDITABLE):
        return
    if role == R.DOCUMENT_WEB:
        if not inside and states.contains(S.FOCUSED) and states.contains(S.SHOWING):
            yield node
        return
    if inside and role in (R.HEADING, R.PARAGRAPH):
        if states.contains(S.VISIBLE) and (role == R.HEADING or states.contains(S.SHOWING)):
            yield node
        return
    for child in node:
        if child:
            yield from walk(child, inside, depth + 1)


doc, = list(walk(frame))
# Firefox can initially report invalid geometry while accessibility starts.
time.sleep(.12)
items = []
size = 0
for child in doc:
    if not child:
        continue
    for n in walk(child, True):
        heading = n.get_role() == R.HEADING
        rect = n.get_extents(A.CoordType.WINDOW)
        if rect.width <= 0 or rect.height <= 0:
            time.sleep(.02)
            rect = n.get_extents(A.CoordType.WINDOW)
            if rect.width <= 0 or rect.height <= 0:
                continue
        text = A.Text.get_text(n, 0, min(n.get_character_count(), 480))
        # Embedded objects include form controls. Never expand them.
        if '\ufffc' in text:
            continue
        text = ' '.join(text.split())
        if not text or size + len(text.encode()) > 3600 or len(items) >= 48:
            continue
        size += len(text.encode())
        items.append(dict(key=n.path, heading=heading, text=text, y=rect.y,
                          showing=n.get_state_set().contains(S.SHOWING)))
print(json.dumps(dict(document=doc.path, items=items), ensure_ascii=False))
