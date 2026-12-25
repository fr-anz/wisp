#!/usr/bin/python3
"""Negotiate window-only capture and close before Start. No frames are requested."""
import uuid
from gi.repository import Gio, GLib

bus = Gio.bus_get_sync(Gio.BusType.SESSION)
service = "org.freedesktop.portal.Desktop"
path = "/org/freedesktop/portal/desktop"
interface = "org.freedesktop.portal.ScreenCast"
variant = GLib.Variant


def call(obj, iface, method, args=None):
    return bus.call_sync(service, obj, iface, method, args, None,
                         Gio.DBusCallFlags.NONE, 5000, None).unpack()


def request(method, options, session=None):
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
    timer = GLib.timeout_add_seconds(8, loop.quit)
    try:
        args = (variant("(oa{sv})", (session, options)) if session else
                variant("(a{sv})", (options,)))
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


sources, = call(path, "org.freedesktop.DBus.Properties", "Get",
                variant("(ss)", (interface, "AvailableSourceTypes")))
if not sources & 2:
    raise SystemExit("Window capture unavailable")
handle = request("CreateSession", {
    "session_handle_token": variant("s", "wisp" + uuid.uuid4().hex)
})["session_handle"]
try:
    request("SelectSources", {"types": variant("u", 2), "multiple": variant("b", False)}, handle)
finally:
    call(handle, "org.freedesktop.portal.Session", "Close")
print("PASS  portal accepted window-only configuration, closed before Start")
