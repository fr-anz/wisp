"""Nested-Niri-only desktop regression with a disposable GTK client and loopback provider."""
import base64
import json
import os
import subprocess
import signal
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import gi

home = Path(os.environ["HOME"])
assert home == Path(os.environ["XDG_RUNTIME_DIR"]) and str(home).startswith("/tmp/")
assert Path(os.environ["NIRI_SOCKET"]).parent == home
assert os.environ["AT_SPI_BUS_ADDRESS"] == os.environ["DBUS_SESSION_BUS_ADDRESS"]
assert list(json.loads(subprocess.check_output(["niri", "msg", "-j", "outputs"]))) == ["winit"]
bin_dir = Path(__file__).resolve().parents[1] / "target/debug"
if len(sys.argv) > 1:
    gi.require_version("Gtk", "3.0")
    from gi.repository import GLib, GLibUnix, Gtk, Gdk
    GLib.set_prgname("org.wisp.Second" if sys.argv[1]=="second" else "org.wisp.Custom")
    Gtk.Settings.get_default().set_property("gtk-cursor-blink", False)
    Gtk.Settings.get_default().set_property("gtk-entry-select-on-focus", False)
    window = Gtk.Window(title="Second window" if sys.argv[1]=="second" else "Wisp input fixture")
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    window.add(box)
    label = Gtk.Label(label="Waiting for input")
    entry = Gtk.Entry()
    entry.set_placeholder_text("Type here")
    area = Gtk.EventBox()
    area.add(label)
    box.pack_start(entry, False, True, 0)
    box.pack_start(area, True, True, 0)
    area.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK |
                    Gdk.EventMask.SCROLL_MASK | Gdk.EventMask.POINTER_MOTION_MASK | Gdk.EventMask.ENTER_NOTIFY_MASK)
    def event(widget, e):
        if e.type in [Gdk.EventType.BUTTON_PRESS, Gdk.EventType.BUTTON_RELEASE, Gdk.EventType.DOUBLE_BUTTON_PRESS, Gdk.EventType.SCROLL]:
            if e.type == Gdk.EventType.BUTTON_PRESS:
                print("BUTTON", e.button.button, flush=True)
            text = f"{e.type.value_nick} {int(e.x)} {int(e.y)}"
            print(text, flush=True)
            label.set_text(text)
            return True
        return False
    area.connect("event",event)
    area.connect("enter-notify-event", lambda w,e: print("enter", int(e.x), int(e.y), flush=True))
    area.connect("motion-notify-event", lambda w,e: print("drag",int(e.x),int(e.y),flush=True) if e.state & Gdk.ModifierType.BUTTON1_MASK else print("motion",int(e.x),int(e.y),flush=True))
    entry.connect("changed", lambda e: print("TEXT",e.get_text(),flush=True))
    def key(_, e):
        if e.keyval == Gdk.KEY_F2:
            dialog = Gtk.Window(title="Temporary dialog", transient_for=window)
            dialog.add(Gtk.Label(label="Escape to close"))
            dialog.connect("key-press-event", lambda w, k: w.destroy() if k.keyval == Gdk.KEY_Escape else None)
            dialog.show_all()
            return True
        if e.state & Gdk.ModifierType.CONTROL_MASK:
            label.set_text("Shortcut " + Gdk.keyval_name(e.keyval))
            print(label.get_text(), flush=True)
        return False
    entry.connect("key-press-event",key)
    def change_screen():
        if label.get_text() == "Stale":
            label.set_text("Stable")
        else:
            label.set_markup('<span size="100000" background="red">Stale</span>')
        return True
    GLibUnix.signal_add(GLib.PRIORITY_DEFAULT,signal.SIGUSR1,change_screen)
    GLibUnix.signal_add(GLib.PRIORITY_DEFAULT,signal.SIGUSR2,lambda: entry.set_visibility(False))
    button = Gtk.Button(label="Continue")
    button.set_size_request(-1, 70)
    box.pack_end(button, False, True, 0)

    def clicked(widget):
        print("CLICKED", widget.get_label(), flush=True)
        label.set_text("Clicked " + widget.get_label())
        entry.grab_focus()
    button.connect("clicked", clicked)
    GLibUnix.signal_add(GLib.PRIORITY_DEFAULT, signal.SIGHUP, lambda: button.set_label("Delete"))
    window.show_all()
    entry.grab_focus()
    Gtk.main()
    sys.exit()

def wisp(*args):
    return subprocess.check_output([bin_dir/"wisp", *args], text=True)


def wait_listening():
    for _ in range(50):
        if "Wisp listening" in wisp("status"):
            return
        time.sleep(.04)
    raise AssertionError("Capture never started")


def passive_mic():
    assert json.loads(subprocess.check_output(["niri","msg","-j","focused-window"]))["id"] == target["id"]
    layers = json.loads(subprocess.check_output(["niri","msg","-j","layers"]))
    assert any(l["namespace"]=="wisp-cursor" and l["keyboard_interactivity"]=="None" for l in layers)


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        content = body["messages"][1]["content"]
        metadata = json.loads(content[0]["text"])
        history = metadata["history"]
        assert [h["step"] for h in history] == steps[:len(calls)]
        png = base64.b64decode(content[1]["image_url"]["url"].split(",")[1])
        assert png.startswith(b"\x89PNG")
        i = len(calls)
        calls.append(metadata)
        layers = json.loads(subprocess.check_output(["niri", "msg", "-j", "layers"]))
        assert [l["keyboard_interactivity"] for l in layers if l["namespace"] == "wisp-cursor"] == ["None"]
        assert not any(l["namespace"] == "wisp-mic" for l in layers)
        assert not metadata["windows"] or any(w["focused"] for w in metadata["windows"])
        if phase == "redirect" and not i:
            redirect.append(subprocess.Popen([bin_dir/"wisp","talk"],stdout=subprocess.PIPE,text=True))
            # Keep this response open until the new request really cancels it.
            wait_listening()
            return
        if phase == "stop":
            wisp("stop")
            return
        if phase == "mid-password":
            fixture.send_signal(signal.SIGUSR2)
            time.sleep(.4)
        if phase == "changing" and not i:
            fixture.send_signal(signal.SIGUSR1)
            time.sleep(.3)
        reply = dict(kind="action", text=steps[i]) if i < len(steps) else dict(kind="answer", text="done")
        print("Proposal", reply)
        msg = {"role": "assistant", "content": json.dumps(reply)}
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps({"choices": [{"message": msg, "finish_reason": "stop"}]}).encode())


def run(name, actions, result="done"):
    global phase, steps, calls
    phase, steps, calls = name, actions, []
    print("Testing", name)
    client = subprocess.run([bin_dir/"wisp", "Test", "desktop"], text=True,
                            capture_output=True, timeout=12 + 8*len(steps))
    output = client.stdout + client.stderr
    print(output)
    assert result in output and (client.returncode == 0) == (result == "done")
    if result == "done":
        assert len(calls) == len(steps)+1
    return calls


with HTTPServer(("127.0.0.1",0),Handler) as server:
    threading.Thread(target=server.serve_forever,daemon=True).start()
    config = home/"config/wisp"
    config.mkdir(parents=True,mode=0o700)
    (config/"provider.toml").write_text(f'endpoint="http://127.0.0.1:{server.server_port}/chat/completions"\nmodel="fixture"\nvision=true\n')
    os.environ["XDG_DATA_HOME"]=str(home/"data")
    entries=home/"data/applications"
    entries.mkdir(parents=True)
    (entries/"org.wisp.Second.desktop").write_text(
        f'[Desktop Entry]\nName=WispSecond\nType=Application\nExec=/usr/bin/env NO_AT_BRIDGE=1 GTK_MODULES= /usr/bin/python3 "{Path(__file__).resolve()}" second\n')
    # Only the nested daemon sees these synthetic PipeWire and Whisper fixtures.
    for name, script in {
        "espeak-ng": """import sys
assert sys.argv[1:]==['--stdout','--stdin']
sys.stdout.buffer.write(sys.stdin.buffer.read())
""",
        "pw-play": """import os,sys
from pathlib import Path
Path(os.environ['HOME'],'spoken').write_bytes(sys.stdin.buffer.read())
""",
        "pw-record": """import sys,time,math,struct
tone=struct.pack("<320h", *(int(6000*math.sin(math.pi*n/8)) for n in range(320)))
for i in range(1000):
    sys.stdout.buffer.write(tone if i<20 else bytes(640))
    sys.stdout.flush()
    time.sleep(.02)
""",
        "whisper-cli": """import os,sys,time
from pathlib import Path
assert '-vm' in sys.argv and '--vad' in sys.argv and sys.argv[2].endswith('base.en.bin')
assert sys.stdin.buffer.read().startswith(b'RIFF')
time.sleep(.45)
print(Path(os.environ['HOME'],'utterance').read_text())
"""
    }.items():
        tool=home/name
        tool.write_text("#!/usr/bin/python3\n"+script)
        tool.chmod(0o700)
    models=home/"data/wisp/models"
    models.mkdir(parents=True)
    for model in ["ggml-base.en.bin","ggml-silero-v6.2.0.bin"]:
        (models/model).touch()
    (home/"utterance").write_text("Now check the first one.")
    for key in ["WISP_MODEL","WISP_VAD_MODEL"]:
        os.environ.pop(key,None)
    daemon = subprocess.Popen([bin_dir/"wispd"],env=dict(os.environ,PATH=f"{home}:{os.environ['PATH']}"))
    log = (home/"qs.log").open("w+")
    overlay = subprocess.Popen(["qs", "-p", bin_dir.parents[1]/"ui/overlay.qml"],
                               env=dict(os.environ, PATH=f"{bin_dir}:{os.environ['PATH']}",
                                        QT_QPA_PLATFORM="wayland"), stdout=log, stderr=subprocess.STDOUT)
    fixture = subprocess.Popen([sys.executable,__file__,"fixture"],stdout=subprocess.PIPE,text=True)
    try:
        time.sleep(.8)
        target = json.loads(subprocess.check_output(["niri","msg","-j","focused-window"]))
        assert target["pid"] == fixture.pid
        watcher = subprocess.Popen([bin_dir/"wisp", "watch-control"], stdout=subprocess.PIPE, text=True)
        assert watcher.stdout.readline().strip() == "off"
        state_log = (home/"states").open("w+")
        stream = subprocess.Popen([bin_dir/"wisp", "watch-control","--json"], stdout=state_log)
        # Nested 1280x800 output. A click through the label reaches GTK, while
        # only the circle at the right of the listening pill cancels capture.
        # Span the output so the corner pill has a GTK event target beneath it.
        subprocess.run(["niri", "msg", "action", "maximize-column"], check=True)
        assert "Listening" in wisp("ptt")
        time.sleep(1.8)
        passive_mic()
        assert "Wisp listening" in wisp("status")
        for x in (1150, 1241):
            subprocess.run(["xdotool", "mousemove", str(x), "669", "sleep", ".2", "click", "1"], check=True)
            time.sleep(.2)
            if x == 1150:
                assert "Wisp listening" in wisp("status")
                passive_mic()
        assert "Wisp idle" in wisp("status")
        assert '"phase":"transcribing"' not in (home/"states").read_text()
        assert json.loads(subprocess.check_output(["niri","msg","-j","focused-window"]))["id"] == target["id"]
        subprocess.run(["niri", "msg", "action", "maximize-column"], check=True)
        print("PASS  PTT held through silence, click-through label and Stop without focus change")
        actions = ["focus 999999", "key Escape", "wait", "type Wisp", "key Ctrl+a",
                   "key Ctrl+Shift+z", "move 200 400", "right 210 450", "middle 220 470",
                   "click 250 500", "double 270 500", "drag 270 500 350 620", "scroll 320 600 2",
                   "launch WispSecond", "type Second", f'focus {target["id"]}' ]
        observations = run("actions", actions)
        history = observations[-1]["history"]
        assert any(w["app"]=="org.wisp.Custom" for w in observations[0]["windows"])
        assert observations[-3]["accessibility"]["accessible"] is False
        print("Effects", [h["status"] for h in history])
        assert [h["status"] for h in history[:3]] == ["rejected", "no_effect", "waited"]
        watcher.terminate()
        assert watcher.communicate(timeout=3)[0].splitlines() == ["on", "off"]
        transient = run("dialog", ["key F2","key Escape"])
        assert len(transient[1]["windows"]) > len(transient[0]["windows"])
        spaces = run("workspace", ["workspace 2", "launch org.wisp.Second", "workspace 1"])
        assert not spaces[1]["windows"] and spaces[2]["windows"]
        assert run("changing", ["type Dynamic"])[-1]["history"][0]["status"]=="changed"
        run("stop", [], "Cancelled")
        fixture.send_signal(signal.SIGHUP)
        time.sleep(.5)
        sensitive = ["click 250 930"]
        run("immediate", sensitive)
        reuse = run("reuse", ["type Again"])
        assert reuse[-1]["history"][0]["status"] == "changed"
        assert reuse[0]["session_memory"][-1]["goal"]=="Test desktop"
        assert reuse[0]["session_memory"][-1]["actions"]==1
        wisp("reset")
        assert run("fresh", [])[0]["session_memory"]==[]
        wisp("speech","contextual")
        redirect=[]
        run("redirect", [], "Cancelled")
        time.sleep(.5)
        passive_mic()
        for _ in range(60):
            if '"phase":"transcribing"' in (home/"states").read_text():
                passive_mic()
                break
            time.sleep(.04)
        else:
            raise AssertionError("Missing transcription event")
        assert "Heard: Now check the first one" in redirect[0].communicate(timeout=15)[0]
        assert redirect[0].returncode==0 and calls[-1]["session_memory"][-1]["status"]=="redirected"
        assert calls[-1]["goal"]=="Now check the first one"
        assert json.loads(subprocess.check_output(["niri","msg","-j","focused-window"]))["id"]==target["id"]
        time.sleep(.6)
        passive_mic()
        assert (home/"spoken").read_text()=="done"
        (home/"utterance").write_text("Never mind.")
        with subprocess.Popen([bin_dir/"wisp","live"], stdout=subprocess.PIPE,text=True) as live:
            time.sleep(.5)
            assert "Finishing" in wisp("talk")
            assert "Cancelled" in live.communicate(timeout=5)[0] and live.returncode==0
        assert len(calls)==2
        (home/"utterance").write_text("Check again.")
        with subprocess.Popen([bin_dir/"wisp","live"], stdout=subprocess.PIPE,text=True) as live:
            wait_listening()
            time.sleep(.35)
            assert "Finishing" in wisp("release")
            assert live.stdout.readline().strip()=="Heard: Check again"
            assert "done" in live.stdout.readline()
            wait_listening()
            wisp("stop")
            assert live.wait(timeout=5)==0
        assert len(calls)==3
        assert len(run("mid-password", ["type rejected"], "sensitive fields")) == 1
        assert not run("password", [], "sensitive fields")
    finally:
        stream.terminate()
        stream.wait(timeout=3)
        state_log.seek(0)
        states = [json.loads(line) for line in state_log]
        print("Control updates", len(states))
        overlay.terminate()
        overlay.wait(timeout=5)
        log.seek(0)
        qml = log.read()
        print(qml)
        fixture.terminate()
        daemon.terminate()
        events=fixture.communicate(timeout=3)[0]
        print(events)
        daemon.wait(timeout=3)
    assert "ERROR" not in qml and "Error:" not in qml
    assert not any("WARN" in line and ("qml" in line.lower() or "overlay.qml" in line) for line in qml.splitlines())
    assert all(a["seq"] < b["seq"] for a,b in zip(states,states[1:]))
    assert any(s["phase"]=="listening" and 0<s["level"]<=1 for s in states)
    assert any(s["phase"]=="done" and s["heard"]=="Now check the first one" and s["reply"]=="done" for s in states)
    assert {"listening","transcribing","done","error","idle","observing","thinking","acting","waiting"} <= {s["phase"] for s in states}
    assert any(s["action"]=="Drag" and s["points"]==[[270,500],[350,620]] for s in states)
    assert any(s["action"]=="Right-click" and s["points"]==[[210,450]] for s in states)
    # After keyboard input the compositor can send enter instead of motion.
    # (200,400) on this output is (256,320) minus the GTK area's origin.
    assert any(event in events for event in ("enter 240 233", "motion 240 233"))
    assert "BUTTON 3" in events and "BUTTON 2" in events
    assert "rejected" not in events and events.count("CLICKED Delete") == 1
    assert "Dynamic" in events and "Again" in events
    assert all("mode" not in s for s in states)
    assert "TEXT Wisp" in events and "scroll" in events and "2button-press" in events
    assert "Shortcut z" in events and "Shortcut a" in events and "drag " in events
    assert events.count("button-release")==7
    print("PASS  immediate desktop control, changing screen, recovery, voice, memory, cancellation, password protection and overlay")
