"""Capture one portal-selected window. Only a reviewed crop can leave this process."""
import gi
import json
import os
import mmap
import struct
import fcntl
import sys
gi.require_version("Gst", "1.0")
gi.require_version("GstApp", "1.0")
gi.require_version("GstVideo", "1.0")
gi.require_version("GstAllocators", "1.0")
gi.require_version("GdkPixbuf", "2.0")
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gst, GstAllocators, GstVideo, GstApp, GdkPixbuf, Gtk, Gdk
import uuid
from gi.repository import Gio, GLib

bus = None
service = "org.freedesktop.portal.Desktop"
path = "/org/freedesktop/portal/desktop"
interface = "org.freedesktop.portal.ScreenCast"
variant = GLib.Variant


def call(obj, iface, method, args=None):
    return bus.call_sync(service, obj, iface, method, args, None,
                         Gio.DBusCallFlags.NONE, 5000, None).unpack()


def request(method, options, session=None, start=False):
    token = "wisp" + uuid.uuid4().hex
    sender = bus.get_unique_name()[1:].replace(".", "_")
    expected = f"{path}/request/{sender}/{token}"
    options["handle_token"] = variant("s", token)
    loop = GLib.MainLoop()
    replies = []

    def response(_bus, _sender, _path, _iface, _name, data):
        replies.append(data.unpack())
        loop.quit()

    sub = bus.signal_subscribe(service, "org.freedesktop.portal.Request", "Response",
                               expected, None, Gio.DBusSignalFlags.NONE, response)
    timer = GLib.timeout_add_seconds(90, loop.quit)
    try:
        args = (variant("(oa{sv})", (session, options)) if session else
                variant("(a{sv})", (options,)))
        if start:
            args = variant("(osa{sv})", (session, "", options))
        if call(path, interface, method, args) != (expected,):
            raise RuntimeError("Unexpected portal request path")
        loop.run()
        if not replies or replies[0][0] != 0:
            raise RuntimeError(f"{method} failed or timed out")
        return replies[0][1]
    finally:
        bus.signal_unsubscribe(sub)
        if replies:
            GLib.source_remove(timer)


def frame(source):
    # Request linear DMA buffers explicitly. Never interpret tiled GPU memory as pixels.
    caps = 'video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=(string){XR24,AR24,XB24,AB24};video/x-raw,format=(string){BGRx,BGRA,RGBx,RGBA}'
    pipeline = Gst.parse_launch(source + " ! " + caps + " ! appsink name=frames max-buffers=1 drop=true sync=false")
    try:
        pipeline.set_state(Gst.State.PLAYING)
        sample = pipeline.get_by_name("frames").try_pull_sample(8 * Gst.SECOND)
        if not sample:
            raise RuntimeError("No frame")
        caps = sample.get_caps().get_structure(0)
        w, h = caps.get_value("width"), caps.get_value("height")
        fmt = caps.get_string("drm-format") or caps.get_string("format")
        if fmt not in ("XR24", "AR24", "XB24", "AB24", "BGRx", "BGRA", "RGBx", "RGBA"):
            raise RuntimeError("Unsupported pixel format")
        buf = sample.get_buffer()
        meta = GstVideo.buffer_get_video_meta(buf)
        stride, offset = (meta.stride[0], meta.offset[0]) if meta else (w*4, 0)
        end = offset + stride*(h-1) + w*4
        if not (0 < w <= 8192 and 0 < h <= 8192 and w*4 <= stride and
                0 <= offset < end <= 64000000 and buf.n_memory() == 1):
            raise RuntimeError(f"Unsupported layout {w} {h} {stride} {offset} {buf.get_size()} {buf.n_memory()}")
        memory = buf.peek_memory(0)
        if GstAllocators.is_dmabuf_memory(memory):
            # PipeWire can report a zero GstBuffer length for a DMA-backed frame.
            fd = GstAllocators.dmabuf_memory_get_fd(memory)
            with mmap.mmap(fd, end, flags=mmap.MAP_SHARED, prot=mmap.PROT_READ) as pixels:
                sync = 0x40086200  # Linux DMA_BUF_IOCTL_SYNC on x86-64
                fcntl.ioctl(fd, sync, struct.pack("Q", 1))  # START | READ
                try:
                    raw = pixels[offset:end]
                finally:
                    fcntl.ioctl(fd, sync, struct.pack("Q", 5))  # END | READ
        else:
            if end > buf.get_size():
                raise RuntimeError("Incomplete buffer")
            raw = buf.extract_dup(offset, end-offset)
        rgb = bytearray(w*h*3)
        reverse = fmt in ("XR24", "AR24", "BGRx", "BGRA")
        for y in range(h):
            line = raw[y*stride:y*stride+w*4]
            for i in range(3):
                rgb[y*w*3+i:(y+1)*w*3:3] = line[(2-i if reverse else i)::4]
        image = GdkPixbuf.Pixbuf.new_from_bytes(GLib.Bytes.new(bytes(rgb)), GdkPixbuf.Colorspace.RGB, False, 8, w, h, w*3)
        scale = min(1, 960/w, 580/h)
        return image.scale_simple(max(1, int(w*scale)), max(1, int(h*scale)), GdkPixbuf.InterpType.BILINEAR)
    finally:
        pipeline.set_state(Gst.State.NULL)


def capture():
    global bus
    if not Gst.ElementFactory.find("pipewiresrc"):
        raise SystemExit(12)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    handle = request("CreateSession", {
        "session_handle_token": variant("s", "wisp" + uuid.uuid4().hex)
    })["session_handle"]
    try:
        request("SelectSources", {"types": variant("u", 2), "multiple": variant("b", False)}, handle)
        stream, = request("Start", {}, handle, start=True)["streams"]
        node, props = stream
        if props.get("source_type") != 2:
            raise RuntimeError("Expected one window")
        result, fds = bus.call_with_unix_fd_list_sync(
            service, path, interface, "OpenPipeWireRemote",
            variant("(oa{sv})", (handle, {})), None, Gio.DBusCallFlags.NONE, 5000, None)
        fd = fds.get(result.unpack()[0])
        try:
            return frame(f"pipewiresrc fd={fd} path={int(node)}")
        finally:
            os.close(fd)
    finally:
        call(handle, "org.freedesktop.portal.Session", "Close")


def review(image, provider, goal):
    dialog = Gtk.Dialog(title="Wisp · Review window", modal=True)
    dialog.set_resizable(False)
    dialog.add_button("Cancel", Gtk.ResponseType.CANCEL)
    send = dialog.add_button("Share crop once", Gtk.ResponseType.OK)
    send.set_sensitive(False)
    box = dialog.get_content_area()
    box.set_border_width(12)
    box.set_spacing(10)
    info = Gtk.Label(label=f"{provider}\n{goal}", wrap=True, max_width_chars=84)
    box.add(info)
    hint = Gtk.Label(label="Local only · Drag over the part to share. Exclude private information.")
    box.add(hint)
    area = Gtk.EventBox()
    area.set_halign(Gtk.Align.CENTER)
    view = Gtk.Image.new_from_pixbuf(image)
    area.add(view)
    box.add(area)
    start, selection = [], []

    def press(_, event):
        if not selection and event.button == 1:
            start[:] = [int(event.x), int(event.y)]

    def release(_, event):
        if selection or not start or event.button != 1:
            return
        x, y = start
        left, right = sorted([x, min(image.get_width(), max(0, int(event.x)))])
        top, bottom = sorted([y, min(image.get_height(), max(0, int(event.y)))])
        if right-left < 12 or bottom-top < 12:
            return
        cropped = image.new_subpixbuf(left, top, right-left, bottom-top).copy()
        selection.append(cropped)
        view.set_from_pixbuf(cropped)
        hint.set_text("Check the crop below. Only this image and your question will be sent.")
        send.set_sensitive(True)

    area.connect("button-press-event", press)
    area.connect("button-release-event", release)
    dialog.show_all()
    if dialog.run() != Gtk.ResponseType.OK or not selection:
        raise SystemExit(10)
    ok, png = selection[0].save_to_bufferv("png", [], [])
    if not ok:
        raise RuntimeError("PNG encoding failed")
    return png


if __name__ == "__main__" and len(sys.argv) == 1:
    Gst.init(None)
    args = json.load(sys.stdin)
    sys.stdout.buffer.write(review(capture(), args["provider"], args["goal"]))
