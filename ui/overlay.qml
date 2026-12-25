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
    readonly property bool busy: controlling || recording || ["thinking", "transcribing"].includes(state.phase)
    readonly property bool thinking: ["thinking", "observing"].includes(state.phase)
    readonly property string activity: {
        if (recording) return "Listening"
        if (thinking) return "Thinking"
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
                } else if (event.phase === "idle" || event.phase === "listening") {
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

    PanelWindow {
        id: cursor
        visible: root.busy || (root.finished && dismiss.running)
        WlrLayershell.namespace: "wisp-cursor"
        WlrLayershell.layer: WlrLayer.Overlay
        WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
        anchors { top: true; bottom: true; right: true; left: true }
        exclusiveZone: -1
        mask: Region { item: stopHitbox; shape: RegionShape.Ellipse }
        color: "transparent"

        readonly property real restU: 920
        readonly property real restV: 905
        readonly property bool reduced: Quickshell.env("WISP_REDUCED_MOTION") === "1"
        readonly property bool alive: !reduced && !glide.running && (root.recording || root.state.phase === "thinking")
        readonly property color accent: root.recording ? "#2dd4bf" : root.state.phase === "error" ? "#fb7185"
            : root.thinking ? "#a78bfa" : "#5eead4"
        readonly property color light: root.recording ? "#67e8f9" : root.state.phase === "error" ? "#fecaca"
            : root.thinking ? "#38bdf8" : "#fde68a"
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
        function rest() {
            glide.stop()
            tap.stop()
            pointer.scale = 1
            points = [[restU, restV]]
            travel = 1
            drag = 0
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
            trail.samples = []
            glide.start()
        }
        SequentialAnimation {
            id: glide
            NumberAnimation { target: cursor; property: "travel"; to: 1; duration: 180; easing.type: Easing.OutCubic }
            ScriptAction {
                script: if (cursor.press) {
                    ripple.x = cursor.tipX - ripple.radius
                    ripple.y = cursor.tipY - ripple.radius
                    tap.restart()
                }
            }
            PauseAnimation { duration: cursor.points.length === 2 ? 65 : 0 }
            NumberAnimation { target: cursor; property: "drag"; to: 1; duration: cursor.points.length === 2 ? 320 : 0 }
        }
        ParallelAnimation {
            id: tap
            NumberAnimation { target: ripple; property: "scale"; from: 0.15; to: 1; duration: 400; easing.type: Easing.OutCubic }
            NumberAnimation { target: ripple; property: "opacity"; from: 1; to: 0; duration: 400 }
            SequentialAnimation {
                NumberAnimation { target: pointer; property: "scale"; to: 0.82; duration: 70 }
                NumberAnimation { target: pointer; property: "scale"; to: 1; duration: 210; easing.type: Easing.OutBack }
            }
        }
        property real phase: 0
        NumberAnimation on phase {
            running: cursor.visible && cursor.alive
            loops: Animation.Infinite
            from: 0; to: 2 * Math.PI; duration: 3400
        }
        Rectangle {
            anchors.fill: parent
            color: "transparent"
            visible: root.controlling
            border.width: 1
            border.color: "#555eead4"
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
                    c.strokeStyle = cursor.light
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
                c.strokeStyle = "#5eead4"
                c.stroke()
            }
        }
        Rectangle {
            id: ripple
            visible: tap.running
            width: 50; height: width; radius: width / 2
            color: "transparent"
            border.width: 2
            border.color: "#fde68a"
        }
        Item {
            id: pointer
            x: cursor.tipX
            y: cursor.tipY + (cursor.alive ? 2 * Math.sin(cursor.phase) : 0)
            rotation: cursor.arc * Math.max(-22, Math.min(22, (cursor.points[0][0]-cursor.startU)/10))
            Canvas {
                x: -8; y: -8; width: 48; height: 52
                transform: Scale { origin.x: 8; origin.y: 8; xScale: 1 + cursor.level * 0.12; yScale: xScale }
                readonly property color rim: cursor.accent
                readonly property color core: cursor.light
                onRimChanged: requestPaint()
                onCoreChanged: requestPaint()
                onPaint: {
                    const c = getContext("2d")
                    c.reset()
                    c.translate(8,8)
                    // The fine leading point is the hotspot. The body curls away from it.
                    const flame = c.createRadialGradient(11,13,1,12,14,18)
                    flame.addColorStop(0, "#ffffff")
                    flame.addColorStop(0.55, rim)
                    flame.addColorStop(1, core)
                    c.beginPath()
                    c.moveTo(0,0)
                    c.bezierCurveTo(10,6,24,3,25,19)
                    c.quadraticCurveTo(22,15,19,15)
                    c.bezierCurveTo(25,21,22,29,30,32)
                    c.bezierCurveTo(16,32,5,24,4,15)
                    c.quadraticCurveTo(3,6,0,0)
                    c.closePath()
                    c.shadowColor = rim
                    c.shadowBlur = 7
                    c.fillStyle = flame
                    c.fill()
                    c.shadowBlur = 0
                    c.lineWidth = 1
                    c.strokeStyle = "#660b0f19"
                    c.stroke()
                }
            }
        }
        component Glass: Rectangle {
            color: "#e80d111a"
            border.color: Qt.alpha(cursor.accent, 0.34)
        }
        Glass {
            id: pill
            visible: !root.finished || !root.state.reply
            height: 46; radius: height / 2
            width: Math.min(cursor.width - 12, label.implicitWidth + (root.busy ? 72 : 32) + (root.recording ? 37 : 0))
            x: Math.round(Math.max(6, Math.min(cursor.width - width - 6, cursor.tipX - width/2)))
            y: Math.round(Math.max(8, Math.min(cursor.height - height - 8,
                cursor.tipY >= height + 44 ? cursor.tipY - height - 32 : cursor.tipY + 50)))
            Row {
                anchors.verticalCenter: parent.verticalCenter
                x: 16; spacing: 10
                Text {
                    id: label
                    text: root.activity
                    color: "#f1f5f9"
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
                            color: index % 2 ? cursor.light : cursor.accent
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
            color: mouse.containsMouse ? "#fb7185" : "#22ffffff"
            border.color: "#44ffffff"
            Text {
                anchors.centerIn: parent
                text: "Stop"
                font.pixelSize: 12
                font.weight: Font.DemiBold
                color: mouse.containsMouse ? "#0b0f19" : "#f1f5f9"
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
                    color: "#a8b6cc"; font.pixelSize: 13
                }
                Text {
                    id: reply
                    width: parent.width
                    text: root.state.reply || ""
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    maximumLineCount: 5
                    elide: Text.ElideRight
                    color: "#f1f5f9"; font.pixelSize: 14
                }
            }
        }
    }
}
