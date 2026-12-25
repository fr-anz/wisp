"""Run only on the private accessibility bus created by desktop.sh."""
import os
import subprocess
import time
import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

if (not __debug__ or not os.environ.get("AT_SPI_BUS_ADDRESS")
        or os.environ["AT_SPI_BUS_ADDRESS"] != os.environ.get("DBUS_SESSION_BUS_ADDRESS")
        or not os.path.isfile(os.path.join(os.environ["XDG_RUNTIME_DIR"], "site.html"))):
    raise SystemExit("Use desktop.sh")


def walk(node, in_fixture=False):
    role = node.get_role()
    if role == Atspi.Role.DOCUMENT_WEB:
        in_fixture = node.get_name() == "Wisp fixture"
    if role == Atspi.Role.PASSWORD_TEXT:
        yield "blocked", None
        return
    if node.get_state_set().contains(Atspi.StateType.EDITABLE):
        yield ("page" if in_fixture else "outside"), node
    for child in node:
        if child:
            yield from walk(child, in_fixture)


zen = next(app for app in Atspi.get_desktop(0) if app.get_name() == "Zen")
fields = list(walk(zen))
assert any(kind == "blocked" for kind, _ in fields)
assert any(kind == "outside" for kind, _ in fields)
page = [node for kind, node in fields if kind == "page"]
assert sorted(node.get_name() for node in page) == ["Catalog search", "Other search"]
print("PASS  two ambiguous page fields, chrome excluded, password skipped")
target, = [node for node in page if node.get_name() == "Catalog search"]
other, = [node for node in page if node != target]
assert target.grab_focus()
time.sleep(.2)
assert target.get_state_set().contains(Atspi.StateType.FOCUSED)
# Zen can return success for set_text_contents without changing the field.
subprocess.run(["wtype", "pizza ovens"], check=True)
time.sleep(.3)
assert Atspi.Text.get_text(target, 0, -1) == "pizza ovens"
assert other.get_character_count() == 0
print("PASS  AT-SPI focus, virtual keyboard edit and AT-SPI readback")
