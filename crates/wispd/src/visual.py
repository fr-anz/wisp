"""Appended to vision.py for pinned Niri window tasks."""
import subprocess
import time

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi as A


class Stop(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise Stop(reason)


def focused():
    data = subprocess.check_output(["niri", "msg", "-j", "focused-window"], timeout=2)
    w = json.loads(data)
    require(w and w.get("pid") and w.get("title"), "Focus a named application window")
    return (w["id"], w["pid"], w["title"], w["app_id"], w["layout"]["window_size"],
            w["focus_timestamp"])


def snapshot(target):
    # Niri exposes its window IDs through the Mutter ScreenCast interface.
    # Open a new stream per observation so an idle window cannot return a queued frame.
    name = "org.gnome.Mutter.ScreenCast"
    connection = Gio.bus_get_sync(Gio.BusType.SESSION)

    def invoke(obj, suffix, method, params=None):
        return connection.call_sync(name, obj, name+suffix, method, params, None,
                                    Gio.DBusCallFlags.NONE, 5000, None).unpack()

    require(focused() == target, "Focus or window changed")
    session, = invoke("/org/gnome/Mutter/ScreenCast", "", "CreateSession",
                      variant("(a{sv})", ({},)))
    try:
        stream, = invoke(session, ".Session", "RecordWindow",
                         variant("(a{sv})", ({"window-id": variant("t", target[0])},)))
        loop = GLib.MainLoop()
        nodes = []

        def ready(_bus, _sender, _path, _iface, _signal, data):
            nodes.append(data.unpack()[0])
            loop.quit()

        sub = connection.signal_subscribe(name, name+".Stream", "PipeWireStreamAdded",
                                          stream, None, Gio.DBusSignalFlags.NONE, ready)
        timer = GLib.timeout_add_seconds(5, loop.quit)
        try:
            invoke(session, ".Session", "Start")
            loop.run()
            require(nodes, "No window stream")
            image = frame(f"pipewiresrc path={int(nodes[0])}")
        finally:
            connection.signal_unsubscribe(sub)
            if nodes:
                GLib.source_remove(timer)
    finally:
        invoke(session, ".Session", "Stop")
    require(focused() == target, "Window changed during capture")
    return image


def button(target, label):
    apps = [a for a in A.get_desktop(0) if a and a.get_process_id() == target[1]]
    require(len(apps) == 1, "Enable AT-SPI in the target application")
    apps[0].clear_cache()
    frames = [n for n in apps[0] if n and n.get_role() == A.Role.FRAME
              and n.get_state_set().contains(A.StateType.ACTIVE)]
    require(len(frames) == 1 and frames[0].get_name() == target[2],
            "Cannot identify the active accessible window")
    if label is None:
        return
    matches = []
    stack = [frames[0]]
    budget = 2000
    while stack:
        n = stack.pop()
        n.clear_cache()
        states = n.get_state_set()
        if n.get_role() == A.Role.PUSH_BUTTON:
            if n.get_name() == label and all(states.contains(s) for s in
                    (A.StateType.SHOWING, A.StateType.VISIBLE, A.StateType.ENABLED, A.StateType.SENSITIVE)):
                matches.append(n)
            continue
        budget -= n.get_child_count()
        require(budget >= 0, "Too many controls")
        stack.extend(child for child in n if child)
    require(len(matches) == 1, "Expected one visible enabled button with the exact approved name")
    node = matches[0]
    require(node.get_n_actions() == 1 and node.get_action_name(0) == "click",
            "Unsupported button action")
    return node


def approve(target, args, image):
    dialog = Gtk.Dialog(title="Wisp · Visual task")
    dialog.add_button("Cancel", Gtk.ResponseType.CANCEL)
    dialog.add_button("Share window and run", Gtk.ResponseType.OK)
    box = dialog.get_content_area()
    box.set_border_width(12)
    box.set_spacing(6)
    for text in [args["provider"], f'Goal · {args["goal"]}',
                 f'Window · {json.dumps(target[2])} ({target[3]}, PID {target[1]})',
                 "Up to 5 full-window images, including changed content. Keep this window focused.",
                 "Up to 4 clicks. Approve only safe controls. Stop with wisp stop.",
                 "Allowed buttons · " + json.dumps(args["buttons"], ensure_ascii=False)]:
        box.add(Gtk.Label(label=text, wrap=True, max_width_chars=86))
    box.add(Gtk.Image.new_from_pixbuf(image))
    dialog.show_all()
    accepted = dialog.run() == Gtk.ResponseType.OK
    dialog.destroy()
    while Gtk.events_pending():
        Gtk.main_iteration()
    require(accepted, "Cancelled before sharing")


def encode(image):
    ok, png = image.save_to_bufferv("png", [], [])
    require(ok, "Cannot encode window")
    return png


def run_visual(source, sink):
    Gst.init(None)
    A.set_timeout(400, 800)
    args = json.loads(source.readline())
    require(Gst.ElementFactory.find("pipewiresrc"), "Install gst-plugin-pipewire")
    target = focused()
    require(target[0] == args["window"], "Focus changed while loading model")
    button(target, None)
    preview = snapshot(target)
    approve(target, args, preview)
    # Niri publishes the new focus timestamp later than the focused ID.
    # Wait for the preview-to-target transition before pinning the timestamp.
    deadline = time.monotonic() + 4
    time.sleep(.35)
    while True:
        current = focused()
        require(current[:-1] == target[:-1], "Target changed after approval")
        if current[-1] != target[-1]:
            target = current
            break
        require(time.monotonic() < deadline, "Could not verify return from preview")
        time.sleep(.1)
    previous = set()
    allowed = set(args["buttons"])
    for step in range(5):
        png = encode(snapshot(target))
        if step == 0:
            require(png == encode(preview), "Window changed since preview")
        require(png not in previous, "No visual progress")
        previous.add(png)
        sink.write(str(len(png)).encode() + b"\n" + png)
        sink.flush()
        command = json.loads(source.readline())
        require(encode(snapshot(target)) == png, "Window changed during inference")
        if command == {}:
            print("verified", flush=True)
            return
        label = command["click"]
        require(step < 4 and label in allowed, "Button outside approved scope")
        allowed.remove(label)
        node = button(target, label)
        require(focused() == target, "Focus changed before click")
        require(node.do_action(0), "Click failed")
        time.sleep(.55)


if __name__ == "__main__":
    try:
        run_visual(sys.stdin, sys.stdout.buffer)
    except Stop as error:
        print("stop", error, flush=True)
