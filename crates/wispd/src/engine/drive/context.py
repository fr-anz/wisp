"""Bounded AT-SPI observation. Never read field values or document text."""
import json
import sys
import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi as A, GLib

A.set_timeout(300, 500)
roles = (A.Role.PUSH_BUTTON, A.Role.CHECK_BOX, A.Role.RADIO_BUTTON, A.Role.PAGE_TAB,
         A.Role.LINK, A.Role.MENU_ITEM, A.Role.TOGGLE_BUTTON, A.Role.PUSH_BUTTON_MENU,
         A.Role.ENTRY, A.Role.COMBO_BOX, A.Role.LIST_ITEM, A.Role.TREE_ITEM,
         A.Role.SPIN_BUTTON, A.Role.ICON)


def bounds(node, frame, layout, output):
    # Wayland clients often report (0, 0) for the screen origin of every frame.
    try:
        outer = frame.get_extents(A.CoordType.SCREEN)
        rect = node.get_extents(A.CoordType.WINDOW)
        if min(rect.width, rect.height, outer.width, outer.height) <= 0:
            return None
        if layout.get("tile_pos_in_workspace_view") and layout["window_size"] == [outer.width, outer.height]:
            x, y = [a+b for a, b in zip(layout["tile_pos_in_workspace_view"], layout["window_offset_in_tile"])]
        elif layout.get("buffer_size") == [outer.width, outer.height]:
            x, y = layout["buffer_pos"]
        elif outer.x or outer.y:
            x, y = outer.x - output["x"], outer.y - output["y"]
        else:
            return None
        x += rect.x
        y += rect.y
        if not (-rect.width < x < output["width"] and -rect.height < y < output["height"]):
            return None
        return [max(0, min(999, round(1000 * p / size))) for p, size in
                zip((x, y, x+rect.width, y+rect.height), (output["width"], output["height"])*2)]
    except (GLib.Error, AttributeError) as exc:
        raise Incomplete("AT-SPI window inspection failed") from exc


class Sensitive(Exception):
    pass


class Incomplete(Exception):
    pass


class Unavailable(Exception):
    pass


PROBE_ERRORS = (GLib.Error, AttributeError, TypeError, IndexError)


def inspect(window, frame, output, controls):
    editable = False
    budget = 2400
    start = len(controls)
    stack = [frame]
    while stack:
        node = stack.pop()
        role = node.get_role()
        states = node.get_state_set()
        if states.contains(A.StateType.SHOWING):
            if role == A.Role.PASSWORD_TEXT:
                raise Sensitive
            focused = window["is_focused"] and states.contains(A.StateType.FOCUSED)
            is_editable = states.contains(A.StateType.EDITABLE)
            if is_editable:
                editable |= focused
            if len(controls) - start < 256 and (role in roles or (
                    focused and not is_editable and role not in
                    (A.Role.FRAME, A.Role.TEXT, A.Role.DOCUMENT_WEB))):
                # Some toolkits mirror a field's contents in its accessible name.
                field = is_editable or role in (A.Role.ENTRY, A.Role.COMBO_BOX, A.Role.SPIN_BUTTON)
                name = node.get_role_name() if field else node.get_name()
                if name and len(name) <= 512:
                    controls.append(dict(role=node.get_role_name(), name=name, focused=focused,
                                         bounds=bounds(node, frame, window["layout"], output)))
        count = node.get_child_count()
        if count < 0:
            raise Incomplete("AT-SPI window inspection failed")
        budget -= count
        if budget < 0:
            raise Incomplete("AT-SPI traversal budget exceeded")
        children = list(node)
        if len(children) != count or any(child is None for child in children):
            raise Incomplete("AT-SPI window inspection failed")
        stack.extend(children)
    return editable


def observe(scene):
    # Refresh cached child lists and state flags between requests.
    try:
        desktop = A.get_desktop(0)
        if desktop is None:
            raise Unavailable("AT-SPI desktop unavailable")
        desktop.clear_cache()
    except PROBE_ERRORS as exc:
        raise Unavailable("AT-SPI desktop unavailable") from exc

    windows = scene["windows"]
    accessible = editable = False
    controls = []
    try:
        apps = {}
        if windows:
            for app in desktop:
                pid = app.get_process_id()
                if not pid or pid < 0:
                    raise Incomplete("AT-SPI window inspection failed")
                apps.setdefault(pid, []).append(app)
        for window in windows:
            for app in apps.get(window["pid"], []):
                for frame in app:
                    if (frame.get_role() in (A.Role.FRAME, A.Role.DIALOG, A.Role.ALERT)
                            and frame.get_name() == window["title"]):
                        accessible |= window["is_focused"]
                        editable |= inspect(window, frame, scene["output"], controls)
    except PROBE_ERRORS as exc:
        raise Incomplete("AT-SPI window inspection failed") from exc
    return dict(status="safe", controls=controls, editable=editable, accessible=accessible)


def reply_for(scene):
    try:
        return observe(scene)
    except Sensitive:
        return {"status": "sensitive", "sensitive": True}
    except Incomplete as exc:
        return {"status": "incomplete", "reason": str(exc)}
    except Unavailable as exc:
        return {"status": "unavailable", "reason": str(exc)}


if "--doctor" in sys.argv:
    sys.exit(0 if reply_for({"output": {}, "windows": []})["status"] == "safe" else 1)
elif "--loop" in sys.argv:
    for line in sys.stdin:
        try:
            reply = reply_for(json.loads(line))
        except Exception:
            reply = {"error": "AT-SPI observation failed"}
        print(json.dumps(reply), flush=True)
else:
    reply = reply_for(json.load(sys.stdin))
    print(json.dumps(reply))
    sys.exit({"safe": 0, "sensitive": 10}.get(reply["status"], 1))
