"""Local-only review. All provider and application data is rendered as plain text."""
import json
import sys
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("GdkPixbuf", "2.0")
from gi.repository import Gtk, GdkPixbuf

args = json.loads(sys.stdin.buffer.readline())
dialog = Gtk.Dialog(title="Wisp · Desktop control")
dialog.add_button("Stop", Gtk.ResponseType.CANCEL)
dialog.add_button(args["accept"], Gtk.ResponseType.OK)
dialog.set_default_response(Gtk.ResponseType.CANCEL)
box = dialog.get_content_area()
box.set_spacing(8)
box.set_border_width(10)
box.add(Gtk.Label(label=args["heading"], wrap=True, max_width_chars=80))
png = sys.stdin.buffer.read()
if png:
    loader = GdkPixbuf.PixbufLoader.new_with_type("png")
    loader.write(png)
    loader.close()
    image = loader.get_pixbuf()
    w, h = image.get_width(), image.get_height()
    scale = min(1, 840/w, 430/h)
    w, h = int(w*scale), int(h*scale)
    image = image.scale_simple(w, h, GdkPixbuf.InterpType.BILINEAR)
    view = Gtk.Image.new_from_pixbuf(image)

    def mark(widget, cr):
        for x, y in args["points"]:
            cr.arc((widget.get_allocated_width()-w)/2+x*w/1000,
                   (widget.get_allocated_height()-h)/2+y*h/1000, 10, 0, 6.284)
            cr.set_line_width(5)
            cr.set_source_rgb(1, 1, 1)
            cr.stroke_preserve()
            cr.set_line_width(3)
            cr.set_source_rgb(.85, .06, .15)
            cr.stroke()

    if args["points"]:
        view.connect_after("draw", mark)
    box.add(view)
details = Gtk.TextView(editable=False, cursor_visible=False, wrap_mode=Gtk.WrapMode.WORD_CHAR)
details.get_buffer().set_text(args["details"])
pane = Gtk.ScrolledWindow()
pane.set_size_request(420, 100)
pane.add(details)
box.add(pane)
dialog.show_all()
if dialog.run() != Gtk.ResponseType.OK:
    sys.exit(10)
