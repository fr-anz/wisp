"""One GNOME RemoteDesktop + ScreenCast portal session for wispd.

stdin: JSON lines. The first is {"op":"start","token":...}; input waits for Start.
stdout: frames of <u32 LE json length><u32 LE payload length><json><payload>.
Times are CLOCK_MONOTONIC nanoseconds for the newest moment the pixels are known current.
"""
import json
import os
import queue
import struct
import sys
import threading
import time
import uuid

out = sys.stdout.buffer
out_lock = threading.Lock()
stopping = threading.Event()


def send(message, payload=b""):
    data = json.dumps(message).encode()
    try:
        with out_lock:
            out.write(struct.pack("<II", len(data), len(payload)) + data)
            if payload:
                out.write(payload)
            out.flush()
    except (BrokenPipeError, ValueError, OSError):
        stopping.set()


try:
    import gi
    gi.require_version("Gst", "1.0")
    gi.require_version("GstVideo", "1.0")
    from gi.repository import Gio, GLib, Gst, GstVideo
    Gst.init(None)
    if not Gst.ElementFactory.find("pipewiresrc"):
        raise ImportError("GStreamer pipewiresrc")
except (ImportError, ValueError) as error:
    send({"failed": {"code": "missing", "detail": str(error)[:200]}})
    sys.exit(0)

V = GLib.Variant
NAME = "org.freedesktop.portal.Desktop"
PATH = "/org/freedesktop/portal/desktop"
RD = "org.freedesktop.portal.RemoteDesktop"
SC = "org.freedesktop.portal.ScreenCast"
# Damage reaches us within one compositor frame plus delivery. A frame is
# stamped a little before arrival, and a quiet stream is only vouched for
# up to QUIET in the past, so no stamp is newer than what the pixels show.
ARRIVAL = 20_000_000
QUIET = 50_000_000
CONSENT = 90
# GNOME's dialog can be approved with input left off, so it is opened this many times.
TRIES = 3

bus = Gio.bus_get_sync(Gio.BusType.SESSION)
commands = queue.Queue()
loops = []


class Failed(Exception):
    pass


def wake():
    for loop in loops:
        loop.quit()
    return False


def read_stdin():
    try:
        for line in sys.stdin.buffer:
            commands.put(json.loads(line))
            GLib.idle_add(pump)
    except ValueError:
        pass
    stopping.set()
    commands.put({"op": "end"})
    GLib.idle_add(wake)


def request(interface, method, signature, args, options, wait, pending=None):
    """`pending` is a delay in ms and what to call if there is no answer by then."""
    token = "wisp" + uuid.uuid4().hex
    sender = bus.get_unique_name()[1:].replace(".", "_")
    path = f"{PATH}/request/{sender}/{token}"
    options["handle_token"] = V("s", token)
    result = []
    loop = GLib.MainLoop()

    def response(*args):
        result.append(args[5].unpack())
        loop.quit()
    subscription = bus.signal_subscribe(NAME, "org.freedesktop.portal.Request", "Response",
                                        path, None, 0, response)
    fired = []

    def expire():
        fired.append(True)
        loop.quit()
        return False
    timer = GLib.timeout_add_seconds(wait, expire)
    waiting = []

    def still_waiting():
        waiting.clear()
        pending[1]()
        return False
    if pending:
        waiting.append(GLib.timeout_add(pending[0], still_waiting))
    loops.append(loop)
    try:
        bus.call_sync(NAME, PATH, interface, method, V(signature, (*args, options)),
                      None, 0, 10000, None)
        if not stopping.is_set():
            loop.run()
    finally:
        loops.remove(loop)
        bus.signal_unsubscribe(subscription)
        if not fired:
            GLib.source_remove(timer)
        for source in waiting:
            GLib.source_remove(source)
    if stopping.is_set():
        raise Failed("stopped")
    if not result:
        raise Failed("timeout")
    code, values = result[0]
    if code == 1:
        raise Failed("denied")
    if code:
        raise Failed("error")
    return values


class Session:
    def __init__(self):
        self.handle = None
        self.node = None
        self.size = (1, 1)
        self.held = set()
        self.typed = False
        self.error = None
        self.pipeline = None
        self.latest = None
        self.arrived = 0
        self.stamped = 0
        self.cond = threading.Condition()

    def ask(self, token, again):
        self.handle = request(RD, "CreateSession", "(a{sv})", (),
                              {"session_handle_token": V("s", "wisp" + uuid.uuid4().hex)}, 10)["session_handle"]
        self.watch = bus.signal_subscribe(NAME, "org.freedesktop.portal.Session", "Closed", self.handle,
                                          None, 0, lambda *_: self.closed())
        options = {"types": V("u", 3), "persist_mode": V("u", 2)}
        if token:
            options["restore_token"] = V("s", token)
        request(RD, "SelectDevices", "(oa{sv})", (self.handle,), options, 10)
        request(SC, "SelectSources", "(oa{sv})", (self.handle,),
                {"types": V("u", 1), "multiple": V("b", False), "cursor_mode": V("u", 1)}, 10)
        # A saved permission answers at once, without a dialog.
        return request(RD, "Start", "(osa{sv})", (self.handle, ""), {}, CONSENT,
                       (1000 if token else 0, lambda: send({"asking": again})))

    def start(self, token):
        for attempt in range(TRIES):
            started = self.ask(token, attempt > 0)
            devices = started.get("devices", 0)
            if devices & 3 == 3 and started.get("streams"):
                break
            # Closing this session on purpose must not look like the user's stop button.
            bus.signal_unsubscribe(self.watch)
            self.close()
            self.handle = None
            token = ""
        else:
            raise Failed("devices")
        self.node, props = started["streams"][0]
        self.size = props.get("size", (0, 0))
        fds = bus.call_with_unix_fd_list_sync(NAME, PATH, SC, "OpenPipeWireRemote",
                                              V("(oa{sv})", (self.handle, {})), None, 0, 10000,
                                              None, None)[1]
        send({"started": {"devices": devices, "token": started.get("restore_token", ""),
                          "width": self.size[0], "height": self.size[1]}})
        self.capture(fds.get(0))

    def capture(self, fd):
        self.pipeline = Gst.parse_launch(
            f"pipewiresrc fd={fd} path={self.node} do-timestamp=true ! videoconvert ! "
            "video/x-raw,format=BGRx ! appsink name=sink max-buffers=1 drop=true sync=false emit-signals=true")
        self.pipeline.get_by_name("sink").connect("new-sample", self.sample)
        self.pipeline.set_state(Gst.State.PLAYING)
        threading.Thread(target=self.forward, daemon=True).start()

    def sample(self, sink):
        arrived = time.monotonic_ns()
        sample = sink.emit("pull-sample")
        with self.cond:
            self.latest = (sample, arrived)
            self.arrived = arrived
            self.cond.notify()
        return Gst.FlowReturn.OK

    def forward(self):
        # At most one frame per QUIET, and a keepalive whenever the stream is quiet.
        while not stopping.is_set():
            with self.cond:
                self.cond.wait_for(lambda: self.latest or stopping.is_set(), QUIET / 1e9)
                latest, self.latest = self.latest, None
                now = time.monotonic_ns()
                if latest is None and self.stamped and now - self.arrived >= QUIET:
                    self.stamped = max(self.stamped, now - QUIET)
                    send({"keep": self.stamped})
            if latest is not None:
                self.frame(*latest)
                time.sleep(QUIET / 2e9)

    def frame(self, sample, arrived):
        info = GstVideo.VideoInfo.new_from_caps(sample.get_caps())
        width, height, stride = info.width, info.height, info.stride[0]
        buffer = sample.get_buffer()
        ok, mapped = buffer.map(Gst.MapFlags.READ)
        if not ok:
            return
        try:
            data = mapped.data
            if stride == width * 4:
                pixels = bytes(data[:width * height * 4])
            else:
                pixels = b"".join(bytes(data[row * stride:row * stride + width * 4])
                                  for row in range(height))
        finally:
            buffer.unmap(mapped)
        with self.cond:
            self.stamped = max(self.stamped, arrived - ARRIVAL)
            send({"frame": {"width": width, "height": height, "time": self.stamped}}, pixels)

    def notify(self, method, signature, *args):
        try:
            bus.call_sync(NAME, PATH, RD, method, V("(oa{sv}" + signature + ")", (self.handle, {}, *args)),
                          None, 0, 2000, None)
        except GLib.Error as error:
            self.error = error.message[:200]

    def key(self, keysym, down):
        self.notify("NotifyKeyboardKeysym", "iu", keysym, int(down))

    def warm_up(self):
        # Mutter creates its virtual keyboard on a session's first key and loses the
        # keys typed until clients have its keymap. Spend a lone Shift on that.
        if not self.typed:
            self.typed = True
            self.key(0xffe1, True)
            self.key(0xffe1, False)
            time.sleep(0.2)

    def run(self, command):
        op = command["op"]
        if op in ("keys", "text"):
            self.warm_up()
        if op == "motion":
            x, y = ((2 * command[axis] + 1) * size / 2000 for axis, size in zip("xy", self.size))
            self.notify("NotifyPointerMotionAbsolute", "udd", self.node, x, y)
        elif op == "button":
            (self.held.add if command["down"] else self.held.discard)(command["code"])
            self.notify("NotifyPointerButton", "iu", command["code"], int(command["down"]))
        elif op == "release":
            self.release()
        elif op == "scroll":
            self.notify("NotifyPointerAxisDiscrete", "ui", 0, command["steps"])
        elif op == "keys":
            for keysym in command["keys"]:
                self.key(keysym, True)
            for keysym in reversed(command["keys"]):
                self.key(keysym, False)
        elif op == "text":
            # Mutter can drop the first keys right after a focus change.
            time.sleep(0.05)
            for keysym in command["keys"]:
                if stopping.is_set():
                    break
                self.key(keysym, True)
                self.key(keysym, False)
        elif op == "sync":
            send({"done": {"id": command["id"], "error": self.error}})
            self.error = None

    def release(self):
        for code in sorted(self.held):
            self.notify("NotifyPointerButton", "iu", code, 0)
        self.held.clear()

    def closed(self):
        send({"closed": None})
        stopping.set()
        wake()

    def close(self):
        if self.handle:
            try:
                bus.call_sync(NAME, self.handle, "org.freedesktop.portal.Session", "Close",
                              None, None, 0, 1000, None)
            except GLib.Error:
                pass


session = Session()
ready = False


def pump():
    while ready and not stopping.is_set():
        try:
            session.run(commands.get_nowait())
        except queue.Empty:
            break
    return False


def main():
    global ready
    threading.Thread(target=read_stdin, daemon=True).start()
    first = commands.get()
    if first["op"] == "end":
        return
    try:
        if first["op"] != "start":
            raise Failed("protocol")
        session.start(first.get("token", ""))
    except Failed as error:
        if str(error) != "stopped":
            send({"failed": {"code": str(error)}})
        session.close()
        return
    except GLib.Error as error:
        send({"failed": {"code": "error", "detail": error.message[:200]}})
        session.close()
        return
    ready = True
    pump()
    loop = GLib.MainLoop()
    loops.append(loop)
    if not stopping.is_set():
        loop.run()
    # Stop, end of input or the user's stop button: never leave a button held.
    pump_rest()
    session.release()
    if session.pipeline:
        session.pipeline.set_state(Gst.State.NULL)
    session.close()


def pump_rest():
    # Once stopped, only releases still run. Queued presses, moves and text are dropped.
    while True:
        try:
            command = commands.get_nowait()
        except queue.Empty:
            return
        if command["op"] in ("button", "release") and not command.get("down"):
            session.run(command)


main()
sys.stdout.flush()
os._exit(0)
