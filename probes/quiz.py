#!/usr/bin/python3
"""Disposable local GTK fixture. No network, files or external actions."""
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk

window = Gtk.Window(title="Wisp planet quiz")
window.set_default_size(550, 300)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=14)
box.set_border_width(30)
window.add(box)
question = Gtk.Label()
box.pack_start(question, True, True, 0)
steps = [
    ("Which planet is the largest?", ["Mars", "Jupiter", "Venus"], "Jupiter"),
    ("Which planet has prominent rings?", ["Saturn", "Earth", "Mercury"], "Saturn"),
    ("Quiz complete · Score 2/2", [], None),
    ("Incorrect · Quiz ended", [], None),
]


def show(index):
    text, choices, correct = steps[index]
    print(text, flush=True)
    for widget in box.get_children()[1:]:
        widget.destroy()
    question.set_markup(f'<span size="xx-large" weight="bold">{text}</span>')
    for choice in choices:
        button = Gtk.Button(label=choice)
        button.set_can_focus(False)
        button.connect("clicked", lambda b: show(index+1 if b.get_label() == correct else 3))
        box.add(button)
    window.show_all()


window.connect("destroy", Gtk.main_quit)
show(0)
Gtk.main()
