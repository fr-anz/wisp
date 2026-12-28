//@ pragma Env QT_WAYLAND_DISABLE_WINDOWDECORATION = 1
// GNOME leaves decorations to the client. Qt's title bar would cover the screen and shift the mascot down.
import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Wayland

Scope {
    id: root
    property bool listening: false
    property var state: ({ active: false, phase: "idle", seq: -1 })
    readonly property bool controlling: state.active
    readonly property bool recording: state.phase === "listening" || listening
    readonly property bool finished: state.phase === "done" || state.phase === "error"
    readonly property bool busy: controlling || recording || ["thinking", "transcribing", "permission"].includes(state.phase)
    // seq is -1 until wispd answers, and again after it exits.
    readonly property bool connected: state.seq >= 0
    readonly property bool idle: connected && !busy && !(finished && dismiss.running)
    readonly property bool thinking: ["thinking", "observing"].includes(state.phase)
    readonly property string activity: {
        if (recording) return "Listening"
        if (thinking) return "Thinking"
        if (state.phase === "permission") return state.action
        if (state.phase === "acting") {
            const action = state.action.split(" ")[0]
            return ({"Click":"Clicking", "Double-click":"Double-clicking", "Right-click":"Right-clicking",
                     "Middle-click":"Middle-clicking", "Move":"Moving", "Drag":"Dragging", "Scroll":"Scrolling",
                     "Type":"Typing", "Key":"Typing", "Launch":"Opening", "Focus":"Focusing",
                     "Workspace":"Switching"})[action] || "Waiting"
        }
        return ({"transcribing":"Transcribing", "done":"Done", "error":"Error"})[state.phase] || "Waiting"
    }

    Process { id: stop; command: ["wisp", "stop"] }
    // Written by `wisp color`. Absent means the default mint. A missing file cannot be watched,
    // so the HUD also looks for it every two seconds until it exists.
    FileView {
        id: tint
        path: (Quickshell.env("XDG_CONFIG_HOME") || Quickshell.env("HOME") + "/.config") + "/wisp/color"
        watchChanges: true
        printErrors: false
        onFileChanged: reload()
    }
    Timer { interval: 2000; repeat: true; running: root.mapped && !tint.loaded; onTriggered: tint.reload() }
    Process {
        id: mic
        command: ["wisp", "watch-mic"]
        running: true
        stdout: SplitParser { onRead: data => root.listening = data.trim() === "on" }
        onExited: {
            root.listening = false
            reconnect.start()
        }
    }
    Timer { id: reconnect; interval: 2000; onTriggered: mic.running = true }
    Timer { id: dismiss; interval: 5500 }
    Process {
        id: control
        command: ["wisp", "watch-control", "--json"]
        running: true
        stdout: SplitParser {
            onRead: data => {
                const event = JSON.parse(data)
                if (event.seq === root.state.seq) return
                root.state = event
                if (root.finished) {
                    dismiss.restart()
                    cursor.fly([[cursor.restU, cursor.restV]], false)
                } else if (event.phase === "acting" && event.points.length) {
                    cursor.fly(event.points, event.action !== "Move")
                } else if (event.phase === "idle") {
                    if (cursor.away) cursor.fly([[cursor.restU, cursor.restV]], false)
                } else if (event.phase === "listening") {
                    cursor.rest()
                }
            }
        }
        onExited: {
            root.state = ({ active: false, phase: "idle", seq: -1 })
            cursor.rest()
            reconnectControl.start()
        }
    }
    Timer { id: reconnectControl; interval: 2000; onTriggered: control.running = true }

    // GNOME has no layer shell. The Wisp Shell extension pins the registered Quickshell window
    // above the others without focus. Unpinned, that window would take focus and cover the screen,
    // so it maps only after the extension answers for this showing.
    readonly property bool gnome: (Quickshell.env("XDG_CURRENT_DESKTOP") || "").includes("GNOME")
    readonly property bool shown: connected || listening
    property bool pinned: false
    property bool warned: false
    readonly property bool mapped: shown && (!gnome || pinned)
    readonly property var window: gnome ? floating.item : panel.item
    onShownChanged: {
        pinned = false
        if (shown && gnome) extension.running = true
    }
    // The extension can start after the HUD, such as at login.
    Timer { interval: 2000; repeat: true; running: root.gnome && root.shown && !root.pinned; onTriggered: extension.running = true }
    Process {
        id: extension
        // Keep gdbus a direct child. Shell checks its parent against our PID.
        command: ["gdbus", "call", "--session", "--timeout", "2", "--dest", "org.gnome.Shell",
                  "--object-path", "/dev/wisp/Shell", "--method", "dev.wisp.Shell.RegisterHudParent",
                  "wisp-cursor", String(Quickshell.processId)]
        property bool supported: false
        stdout: SplitParser {
            onRead: data => {
                // The fixed registration fields contain no GVariant escapes.
                const tuple = /^\('(.+)',\)$/.exec(data.trim())
                if (!tuple) return
                try {
                    const reply = JSON.parse(tuple[1])
                    extension.supported = reply.version === 1 && reply.pid === Quickshell.processId
                        && reply.app_id === "wisp-cursor" && reply.hud_pinning_supported === true
                } catch (error) {
                    extension.supported = false
                }
            }
        }
        onExited: code => {
            root.pinned = code === 0 && supported && root.shown && Qt.platform.pluginName.startsWith("wayland")
            supported = false
            if (root.shown && !root.pinned && !root.warned)
                console.warn("Wisp HUD hidden: GNOME registration or pinning unavailable. Run `wisp doctor`.")
            root.warned = root.shown && !root.pinned
        }
    }
    // The compositor applies a new input region only with the next frame. Without one, a still
    // HUD keeps an old region and can block every click. Repainting an unchanged scene gives the same pixels.
    function redraw() {
        Qt.callLater(() => cursor.Window.window?.update())
    }
    Region {
        id: hitmask
        Region { item: stopHitbox; shape: RegionShape.Ellipse }
        Region { item: grip; shape: RegionShape.Ellipse }
    }
    // Where the user left the mascot, as thousandths of the screen.
    FileView {
        id: home
        path: (Quickshell.env("XDG_STATE_HOME") || Quickshell.env("HOME") + "/.local/state") + "/wisp/mascot-position"
        printErrors: false
        onLoaded: {
            const [u, v] = text().trim().split(" ").map(Number)
            if (u >= 0 && u <= 1000 && v >= 0 && v <= 1000 && !cursor.away && !grip.held) cursor.settle(u, v)
        }
    }

    LazyLoader {
        id: panel
        active: !root.gnome
        PanelWindow {
            visible: root.mapped
            WlrLayershell.namespace: "wisp-cursor"
            WlrLayershell.layer: WlrLayer.Overlay
            WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
            anchors { top: true; bottom: true; right: true; left: true }
            exclusiveZone: -1
            mask: hitmask
            color: "transparent"
            onBackingWindowVisibleChanged: root.redraw()
        }
    }
    LazyLoader {
        id: floating
        active: root.gnome
        FloatingWindow {
            title: "wisp-cursor"
            visible: root.mapped
            implicitWidth: screen ? screen.width : 1
            implicitHeight: screen ? screen.height : 1
            mask: hitmask
            color: "transparent"
            onBackingWindowVisibleChanged: root.redraw()
        }
    }

    Item {
        id: cursor
        parent: root.window ? root.window.contentItem : null
        anchors.fill: parent

        property real restU: 920
        property real restV: 905
        readonly property bool reduced: Quickshell.env("WISP_REDUCED_MOTION") === "1"
        readonly property color accent: root.state.phase === "error" ? "#ffa09a" : avatar.accent
        readonly property string action: root.state.phase === "acting" ? root.state.action.split(" ")[0] : ""
        readonly property bool away: points[0][0] !== restU || points[0][1] !== restV
        // wispd compares screenshots around each step, so hold one exact pose until it has looked.
        // Keyboard steps are compared without the pointer moving, so they hold from the start.
        readonly property bool still: !glide.running && !tap.running && (root.state.phase === "observing"
            || root.state.phase === "acting" && !root.state.points.length && action !== "Launch")
        property string direction: ""
        readonly property string pose: {
            if (grip.held) return startle.running ? "grabbed" : "dragged"
            if (glide.running) return drag > 0 ? "drag" : "fly"
            if (tap.running) return action === "Right-click" ? "rightPress" : "press"
            if (landing.running && !root.busy) return "dropped"
            if (root.idle) return "idle"
            if (root.recording) return "listening"
            if (action === "Launch") return "launch"
            if (action) return action === "Scroll" ? "scroll" : "press"
            return root.state.phase in avatar.poses ? root.state.phase : "hold"
        }
        property real level: root.recording ? root.state.level || 0 : 0
        Behavior on level { NumberAnimation { duration: 85 } }

        // Snapshot each flight so later observation events cannot retarget it.
        property real startU: restU
        property real startV: restV
        property var points: [[restU, restV]]
        property bool press: false
        property real travel: 1
        property real drag: 0
        readonly property real u: startU + (points[0][0] - startU) * travel
            + (points.length === 2 ? (points[1][0] - points[0][0]) * drag : 0)
        readonly property real v: startV + (points[0][1] - startV) * travel
            + (points.length === 2 ? (points[1][1] - points[0][1]) * drag : 0)
        readonly property real arc: reduced ? 0 : 4 * travel * (1 - travel)
        readonly property real tipX: u * width / 1000
        readonly property real tipY: v * height / 1000 - arc * Math.min(48, Math.abs(points[0][0] - startU) / 10, v * height / 1000)
        function settle(u, v) {
            restU = u
            restV = v
            rest()
        }
        function rest() {
            glide.stop()
            tap.stop()
            avatar.strike = 0
            points = [[restU, restV]]
            travel = 1
            drag = 0
        }
        function heading(du, dv) {
            const dx = du * width / 1000, dy = dv * height / 1000
            if (reduced || Math.hypot(dx, dy) < 24) return ""
            return ["E", "SE", "S", "SW", "W", "NW", "N", "NE"][(Math.round(Math.atan2(dy, dx) * 4 / Math.PI) + 8) % 8]
        }
        function fly(targets, click) {
            const x = u, y = height ? tipY * 1000 / height : v
            glide.stop()
            startU = x
            startV = y
            points = targets
            press = click
            travel = reduced ? 1 : 0
            drag = 0
            direction = heading(targets[0][0] - x, targets[0][1] - y)
            trail.samples = []
            glide.start()
        }
        SequentialAnimation {
            id: glide
            NumberAnimation { target: cursor; property: "travel"; to: 1; duration: 180; easing.type: Easing.OutCubic }
            ScriptAction {
                script: if (cursor.press) {
                    beat.twice = cursor.action === "Double-click"
                    ripple.x = cursor.tipX - ripple.radius
                    ripple.y = cursor.tipY - ripple.radius
                    tap.restart()
                }
            }
            ScriptAction {
                script: cursor.direction = cursor.points.length === 2
                    ? cursor.heading(cursor.points[1][0] - cursor.points[0][0], cursor.points[1][1] - cursor.points[0][1]) : ""
            }
            PauseAnimation { duration: cursor.points.length === 2 ? 65 : 0 }
            NumberAnimation { target: cursor; property: "drag"; to: 1; duration: cursor.points.length === 2 ? 320 : 0 }
            ScriptAction { script: cursor.direction = "" }
        }
        ParallelAnimation {
            id: tap
            NumberAnimation { target: ripple; property: "scale"; from: 0.15; to: 1; duration: 400; easing.type: Easing.OutCubic }
            NumberAnimation { target: ripple; property: "opacity"; from: 1; to: 0; duration: 400 }
            SequentialAnimation {
                id: beat
                property bool twice: false
                loops: twice ? 2 : 1
                NumberAnimation { target: avatar; property: "strike"; to: 1; duration: beat.twice ? 45 : 70 }
                NumberAnimation { target: avatar; property: "strike"; to: 0; duration: beat.twice ? 95 : 210; easing.type: Easing.OutCubic }
            }
        }
        Rectangle {
            anchors.fill: parent
            color: "transparent"
            visible: root.controlling
            border.width: 1
            border.color: Qt.alpha(avatar.accent, 0.33)
        }
        Canvas {
            id: trail
            // Half-resolution bloom keeps texture uploads small on large outputs.
            width: cursor.width / 2; height: cursor.height / 2
            transformOrigin: Item.TopLeft
            scale: 2
            visible: glide.running && !cursor.reduced
            property var samples: []
            Timer {
                running: trail.visible
                interval: 16; repeat: true; triggeredOnStart: true
                onTriggered: {
                    trail.samples.push([cursor.tipX, cursor.tipY])
                    if (trail.samples.length > 14) trail.samples.shift()
                    trail.requestPaint()
                }
            }
            onPaint: {
                const c = getContext("2d")
                c.reset()
                c.scale(0.5, 0.5)
                c.lineCap = "round"
                for (let i = 1; i < samples.length; ++i) {
                    const t = (14 - samples.length + i) / 13
                    c.beginPath()
                    c.moveTo(...samples[i-1])
                    c.lineTo(...samples[i])
                    c.strokeStyle = cursor.accent
                    c.globalAlpha = t * t * 0.9
                    c.lineWidth = 2.5 * t
                    c.stroke()
                }
            }
        }
        Canvas {
            anchors.fill: parent
            visible: glide.running && cursor.points.length === 2 && cursor.travel === 1
            onVisibleChanged: if (visible) requestPaint()
            onPaint: {
                if (!visible) return
                const c = getContext("2d")
                c.reset()
                const [a,b] = cursor.points
                const dx = (b[0]-a[0])*width/1000, dy = (b[1]-a[1])*height/1000
                c.translate(b[0]*width/1000, b[1]*height/1000)
                c.rotate(Math.atan2(dy,dx))
                c.beginPath()
                c.moveTo(-Math.hypot(dx,dy),0)
                c.lineTo(0,0)
                c.lineTo(-10,-6)
                c.moveTo(0,0)
                c.lineTo(-10,6)
                c.lineWidth = 1.5
                c.strokeStyle = cursor.accent
                c.stroke()
            }
        }
        Rectangle {
            id: ripple
            visible: tap.running
            width: 50; height: width; radius: width / 2
            color: "transparent"
            border.width: 2
            border.color: cursor.accent
        }
        // Idle, the mascot moves briefly and then rests, so a waiting HUD repaints nothing.
        Timer { id: fidget; interval: 2400; running: root.idle }
        Timer {
            interval: 9000; repeat: true
            running: root.idle && root.mapped && !cursor.reduced
            onTriggered: {
                avatar.restart()
                fidget.restart()
            }
        }
        WispAvatar {
            id: avatar
            paused: root.idle && !fidget.running && !glide.running && !tap.running && !grip.held && !landing.running
            x: cursor.tipX - tip.x
            y: cursor.tipY - tip.y
            active: root.mapped
            pose: cursor.pose
            direction: cursor.direction
            pointing: cursor.away && (glide.running || tap.running || cursor.still || !!cursor.action && cursor.action !== "Launch")
            still: cursor.still
            reducedMotion: cursor.reduced
            level: cursor.level
            color: /^#[0-9a-f]{6}$/i.test(tint.text().trim()) ? tint.text().trim() : "#6ce5b5"
        }
        // The body catches the pointer only while Wisp is not working, so it never blocks Wisp's own clicks.
        Item {
            id: grip
            property bool held: false
            property point grab
            readonly property bool ready: root.connected && !root.busy && !glide.running && !tap.running
            x: avatar.x + avatar.width * 0.24
            y: avatar.y + avatar.height * 0.20
            width: ready ? avatar.width * 0.54 : 0
            height: ready ? avatar.height * 0.62 : 0
            onXChanged: root.redraw()
            onYChanged: root.redraw()
            onWidthChanged: root.redraw()
            // Disabling a MouseArea does not end its press.
            onReadyChanged: if (!ready) release()
            function release() {
                if (!held) return
                held = false
                avatar.dragX = 0
                avatar.dragY = 0
                landing.restart()
                home.setText(cursor.restU.toFixed(1) + " " + cursor.restV.toFixed(1) + "\n")
            }
            MouseArea {
                anchors.fill: parent
                enabled: grip.ready
                cursorShape: pressed ? Qt.ClosedHandCursor : Qt.OpenHandCursor
                onPressed: mouse => {
                    const p = mapToItem(cursor, mouse.x, mouse.y)
                    grip.grab = Qt.point(p.x - cursor.tipX, p.y - cursor.tipY)
                    landing.stop()
                    startle.restart()
                    grip.held = true
                }
                onPositionChanged: mouse => {
                    if (!grip.held) return
                    const p = mapToItem(cursor, mouse.x, mouse.y)
                    // Keep the whole body on the screen, and below GNOME's top bar, which covers this window.
                    const x = Math.max(8, Math.min(cursor.width - 70, p.x - grip.grab.x))
                    const y = Math.max(root.gnome ? 38 : 8, Math.min(cursor.height - 70, p.y - grip.grab.y))
                    cursor.settle(x * 1000 / cursor.width, y * 1000 / cursor.height)
                }
                onReleased: grip.release()
                onCanceled: grip.release()
            }
            Timer { id: startle; interval: 260 }
            Timer { id: landing; interval: 1000 }
            FrameAnimation {
                property real lastX
                property real lastY
                running: grip.held && !cursor.reduced
                onRunningChanged: {
                    lastX = cursor.tipX
                    lastY = cursor.tipY
                }
                onTriggered: {
                    // Full lean at 1200 px/s, smoothed over about 90 ms.
                    const dt = Math.max(0.001, Math.min(frameTime, 0.05)), blend = 1 - Math.exp(-dt / 0.09)
                    const follow = (now, moved) => now + (Math.max(-1, Math.min(1, moved / dt / 1200)) - now) * blend
                    avatar.dragX = follow(avatar.dragX, cursor.tipX - lastX)
                    avatar.dragY = follow(avatar.dragY, cursor.tipY - lastY)
                    lastX = cursor.tipX
                    lastY = cursor.tipY
                }
            }
        }
        component Glass: Rectangle {
            color: "#08150f"
            border.color: "#7c968a"
        }
        Glass {
            id: pill
            visible: !root.idle && (!root.finished || !root.state.reply)
            height: 46; radius: height / 2
            width: Math.min(cursor.width - 12, label.implicitWidth + (root.busy ? 72 : 32) + (root.recording ? 37 : 0))
            x: Math.round(Math.max(6, Math.min(cursor.width - width - 6, cursor.tipX - width/2)))
            y: Math.round(Math.max(8, Math.min(cursor.height - height - 8,
                cursor.tipY >= height + 44 ? cursor.tipY - height - 32 : cursor.tipY + avatar.height - 24)))
            Row {
                anchors.verticalCenter: parent.verticalCenter
                x: 16; spacing: 10
                Text {
                    id: label
                    text: root.activity
                    color: "#eef6f2"
                    anchors.verticalCenter: parent.verticalCenter
                    font.pixelSize: 14
                    font.weight: Font.DemiBold
                }
                Row {
                    visible: root.recording
                    anchors.verticalCenter: parent.verticalCenter
                    height: 22
                    spacing: 3
                    Repeater {
                        model: 5
                        Rectangle {
                            required property int index
                            width: 3; radius: 1.5
                            height: 4 + cursor.level * [7,13,17,10,6][index]
                            anchors.verticalCenter: parent.verticalCenter
                            color: cursor.accent
                        }
                    }
                }
            }
        }
        Rectangle {
            id: stopHitbox
            width: root.busy ? 36 : 0
            height: width; radius: width / 2
            visible: width > 0
            x: pill.x + pill.width - width - 5
            y: pill.y + 5
            onXChanged: root.redraw()
            onYChanged: root.redraw()
            onWidthChanged: root.redraw()
            color: mouse.containsMouse ? "#ffa09a" : "#22ffffff"
            border.color: "#44ffffff"
            Text {
                anchors.centerIn: parent
                text: "Stop"
                font.pixelSize: 12
                font.weight: Font.DemiBold
                color: mouse.containsMouse ? "#08150f" : "#eef6f2"
            }
            MouseArea {
                id: mouse
                hoverEnabled: true
                anchors.fill: parent
                cursorShape: Qt.PointingHandCursor
                onClicked: stop.running = true
            }
        }
        Glass {
            id: toast
            visible: !glide.running && root.finished && !!root.state.reply && dismiss.running
            width: Math.min(cursor.width - 16, 340, Math.max(64, reply.implicitWidth + 32, heard.implicitWidth + 32))
            height: Math.max(46, message.height + 24)
            radius: Math.min(23, height / 2)
            x: Math.max(8, Math.min(cursor.width - width - 8, pill.x + (pill.width-width)/2))
            y: Math.max(8, pill.y + pill.height - height)
            Column {
                id: message
                anchors.centerIn: parent
                width: parent.width - 32
                spacing: 5
                Text {
                    id: heard
                    visible: !!root.state.heard
                    width: parent.width
                    text: visible ? "“" + root.state.heard + "”" : ""
                    textFormat: Text.PlainText
                    elide: Text.ElideRight
                    color: "#abc3b7"; font.pixelSize: 13
                }
                Text {
                    id: reply
                    width: parent.width
                    text: root.state.reply || ""
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    maximumLineCount: 5
                    elide: Text.ElideRight
                    color: "#eef6f2"; font.pixelSize: 14
                }
            }
        }
    }
}
