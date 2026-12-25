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
                if ((root.finished || root.state.phase === "idle") && !["idle","done","error"].includes(event.phase))
                    cursor.rest()
                root.state = event
                if (root.finished) dismiss.restart()
                if (event.phase === "acting" && event.points.length) cursor.showAction(event)
                else cursor.clearAction()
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

        // Keep positions normalized even while the layer is unmapped.
        property real u: 500
        property real v: 760
        readonly property real tipX: u * width / 1000
        readonly property real tipY: v * height / 1000
        property real lean: 0
        property real breath: 0
        property real level: root.recording ? root.state.level || 0 : 0
        Behavior on level { NumberAnimation { duration: 85 } }
        property var points: []
        function clearAction() {
            glide.stop()
            tap.stop()
            pointer.scale = 1
            lean = 0
            points = []
        }
        function rest() {
            clearAction()
            u = 500
            v = 760
        }
        function showAction(event) {
            clearAction()
            points = event.points
            lean = Math.max(-14, Math.min(14, (points[0][0] - u) / 12))
            glide.start()
        }
        SequentialAnimation {
            id: glide
            ParallelAnimation {
                NumberAnimation { target: cursor; property: "u"; to: cursor.points[0]?.[0] ?? 500; duration: 200; easing.type: Easing.OutCubic }
                NumberAnimation { target: cursor; property: "v"; to: cursor.points[0]?.[1] ?? 760; duration: 200; easing.type: Easing.OutCubic }
                NumberAnimation { target: cursor; property: "lean"; to: 0; duration: 200 }
            }
            ScriptAction { script: if (root.state.action !== "Move") tap.restart() }
            ParallelAnimation {
                NumberAnimation { target: cursor; property: "u"; to: cursor.points[1]?.[0] ?? cursor.points[0]?.[0] ?? 500; duration: cursor.points.length === 2 ? 320 : 0 }
                NumberAnimation { target: cursor; property: "v"; to: cursor.points[1]?.[1] ?? cursor.points[0]?.[1] ?? 760; duration: cursor.points.length === 2 ? 320 : 0 }
            }
        }
        SequentialAnimation {
            id: tap
            ParallelAnimation {
                NumberAnimation { target: ripple; property: "scale"; from: 0.15; to: 1; duration: 470; easing.type: Easing.OutCubic }
                NumberAnimation { target: ripple; property: "opacity"; from: 1; to: 0; duration: 470 }
                SequentialAnimation {
                    NumberAnimation { target: pointer; property: "scale"; to: 0.82; duration: 70 }
                    NumberAnimation { target: pointer; property: "scale"; to: 1; duration: 210; easing.type: Easing.OutBack }
                }
            }
        }
        SequentialAnimation on breath {
            running: cursor.visible
            loops: Animation.Infinite
            NumberAnimation { to: 1; duration: 1550; easing.type: Easing.InOutSine }
            NumberAnimation { to: 0; duration: 1550; easing.type: Easing.InOutSine }
        }
        Repeater {
            model: 5
            Rectangle {
                required property int index
                anchors.fill: parent
                color: "transparent"
                visible: root.controlling
                border.width: 2 + index * 3
                border.color: "#38bdf8"
                opacity: (0.10 + cursor.breath * 0.016) / (index + 1)
            }
        }
        Canvas {
            id: path
            anchors.fill: parent
            visible: cursor.points.length === 2
            onVisibleChanged: if (visible) requestPaint()
            onPaint: {
                if (!visible) return
                const ctx = getContext("2d")
                ctx.reset()
                const a = cursor.points[0], b = cursor.points[1]
                const dx = (b[0] - a[0]) * width / 1000, dy = (b[1] - a[1]) * height / 1000
                ctx.translate(b[0] * width / 1000, b[1] * height / 1000)
                ctx.rotate(Math.atan2(dy, dx))
                ctx.lineCap = "round"
                ctx.lineJoin = "round"
                ctx.beginPath()
                ctx.moveTo(-Math.hypot(dx, dy), 0)
                ctx.lineTo(0, 0)
                ctx.lineTo(-11, -7)
                ctx.moveTo(0, 0)
                ctx.lineTo(-11, 7)
                ctx.lineWidth = 9
                ctx.strokeStyle = "#527dd3fc"
                ctx.stroke()
                ctx.lineWidth = 3
                ctx.strokeStyle = "#38bdf8"
                ctx.stroke()
            }
        }
        Rectangle {
            id: ripple
            visible: tap.running
            width: 76; height: width; radius: width / 2
            x: (cursor.points[0]?.[0] ?? 0) * cursor.width / 1000 - radius
            y: (cursor.points[0]?.[1] ?? 0) * cursor.height / 1000 - radius
            color: "transparent"
            border.width: 2
            border.color: "#38bdf8"
        }
        Item {
            id: pointer
            x: cursor.tipX
            y: cursor.tipY
            rotation: cursor.lean
            Canvas {
                x: -40; y: -38; width: 100; height: 100
                // Keep the sampled observing phase stable for desktop change detection.
                readonly property bool sampling: root.state.phase === "observing"
                scale: 1 + (sampling ? 0.005 : 0.045) * cursor.breath + cursor.level * 0.24
                rotation: sampling ? cursor.breath * 1.5 : 0
                RotationAnimation on rotation {
                    running: cursor.visible && root.state.phase === "thinking"
                    loops: Animation.Infinite
                    from: 0; to: 360; duration: 27000
                }
                onPaint: {
                    const c = getContext("2d")
                    const glow = c.createRadialGradient(50,50,16,50,50,50)
                    glow.addColorStop(0,"#907dd3fc")
                    glow.addColorStop(1,"#0038bdf8")
                    c.fillStyle = glow
                    c.fillRect(0,0,100,100)
                    const cloud = c.createRadialGradient(45,41,3,50,50,36)
                    cloud.addColorStop(0,"#f0f4fcff")
                    cloud.addColorStop(0.65,"#ddbceaff")
                    cloud.addColorStop(1,"#aa38bdf8")
                    c.fillStyle = cloud
                    c.beginPath()
                    for (const [x,y,r] of [[49,37,19],[65,43,15],[66,58,14],[52,64,18],[34,58,15],[34,42,14]]) {
                        c.moveTo(x+r,y)
                        c.arc(x,y,r,0,2*Math.PI)
                    }
                    c.fill()
                }
            }
            Canvas {
                x: -4; y: -4; width: 35; height: 38
                onPaint: {
                    const c = getContext("2d")
                    c.translate(4,4)
                    c.beginPath()
                    c.moveTo(0,2)
                    c.quadraticCurveTo(-0.6,-1,2,0)
                    c.lineTo(24,12)
                    c.quadraticCurveTo(27,14,24,15)
                    c.lineTo(15,17)
                    c.lineTo(10,26)
                    c.quadraticCurveTo(8,29,7,25)
                    c.closePath()
                    c.lineJoin = "round"
                    c.lineWidth = 3
                    c.strokeStyle = "#f4f9ff"
                    c.stroke()
                    c.fillStyle = "#0c2d48"
                    c.fill()
                }
            }
        }
        component Frost: Rectangle {
            color: "#f7f4f9ff"
            border.color: "#c2e4fa"
            Rectangle {
                z: -1
                anchors.fill: parent
                anchors.margins: -1
                anchors.topMargin: 2
                anchors.bottomMargin: -4
                radius: parent.radius
                color: "#240c2d48"
            }
        }
        Frost {
            id: pill
            height: 38; radius: height / 2
            width: Math.min(cursor.width - 12, root.recording ? 164 : label.implicitWidth + (root.busy ? 60 : 32))
            x: Math.round(Math.max(6, Math.min(cursor.width - width - 6, cursor.tipX - width/2)))
            y: Math.round(cursor.tipY + 54 + height < cursor.height - 8 ? cursor.tipY + 54 : Math.max(6, cursor.tipY - height - 36))
            Row {
                anchors.verticalCenter: parent.verticalCenter
                x: 16; spacing: 10
                Text {
                    id: label
                    text: root.activity
                    color: "#20394f"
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
                            color: "#149ddd"
                        }
                    }
                }
            }
        }
        Rectangle {
            id: stopHitbox
            width: root.busy ? 28 : 0
            height: width; radius: width / 2
            visible: width > 0
            x: pill.x + pill.width - width - 5
            y: pill.y + 5
            color: mouse.pressed ? "#38546b" : "#111318"
            Rectangle {
                anchors.centerIn: parent
                width: 10; height: 10; radius: 2
                color: "white"
            }
            MouseArea {
                id: mouse
                anchors.fill: parent
                cursorShape: Qt.PointingHandCursor
                onClicked: stop.running = true
            }
        }
        Frost {
            id: toast
            visible: root.finished && !!root.state.reply && dismiss.running
            width: Math.min(cursor.width - 16, 340, Math.max(150, reply.implicitWidth + 32, heard.implicitWidth + 32))
            height: message.height + 24
            radius: 17
            x: Math.max(8, Math.min(cursor.width - width - 8, pill.x + (pill.width-width)/2))
            y: pill.y + pill.height + height + 18 < cursor.height ? pill.y + pill.height + 9
                : Math.max(8, Math.min(pill.y - 9, cursor.tipY - 36) - height)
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
                    color: "#537086"; font.pixelSize: 13
                }
                Text {
                    id: reply
                    width: parent.width
                    text: root.state.reply || ""
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    maximumLineCount: 5
                    elide: Text.ElideRight
                    color: "#20394f"; font.pixelSize: 14
                }
            }
        }
    }
}
