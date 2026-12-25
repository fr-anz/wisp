import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Wayland

Scope {
    id: root
    property bool listening: false

    Process {
        id: mic
        command: ["wisp", "watch-mic"]
        running: true
        stdout: SplitParser {
            onRead: data => root.listening = data.trim() === "on"
        }
        onExited: {
            root.listening = false
            reconnect.start()
        }
    }
    Timer {
        id: reconnect
        interval: 2000
        onTriggered: mic.running = true
    }

    property var state: ({ active: false, phase: "idle", seq: -1 })
    readonly property bool controlling: state.active
    readonly property bool recording: state.phase === "listening" || listening
    readonly property bool finished: state.phase === "done" || state.phase === "error"
    property bool showReply: false
    Timer {
        id: dismiss
        interval: 4800
        onTriggered: root.showReply = false
    }
    readonly property string activity: {
        switch (state.phase) {
        case "confirming": return "Waiting for confirmation"
        case "thinking": return "Thinking…"
        case "observing": return "Observing…"
        default: return state.action || "Waiting…"
        }
    }

    Process {
        id: control
        command: ["wisp", "watch-control", "--json"]
        running: true
        stdout: SplitParser {
            onRead: data => {
                const event = JSON.parse(data)
                if (event.seq === root.state.seq) return
                root.state = event
                root.showReply = root.finished && !!event.reply
                if (root.showReply) dismiss.restart()
                if (event.phase === "acting" && event.points.length)
                    cursor.showAction(event)
                if (!event.active) cursor.clearAction()
            }
        }
        onExited: {
            root.showReply = false
            root.state = ({ active: false, phase: "idle", seq: -1 })
            cursor.clearAction()
            reconnectControl.start()
        }
    }
    Timer {
        id: reconnectControl
        interval: 2000
        onTriggered: control.running = true
    }

    PanelWindow {
        id: cursor
        visible: root.controlling
        WlrLayershell.namespace: "wisp-cursor"
        WlrLayershell.layer: WlrLayer.Overlay
        WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
        anchors { top: true; bottom: true; right: true; left: true }
        exclusiveZone: -1
        mask: Region {}
        color: "transparent"

        property var points: []
        property string action: ""
        function clearAction() {
            fade.stop()
            trail.opacity = 0
            points = []
        }
        function showAction(event) {
            points = event.points
            action = event.action
            trail.requestPaint()
            ripple.restart()
            fade.restart()
        }

        Repeater {
            model: 5
            Rectangle {
                required property int index
                anchors.fill: parent
                anchors.margins: index * 2
                color: "transparent"
                border.width: 2
                border.color: index === 0 ? "#87e8ff" : "#a28bff"
                opacity: index === 0 ? 0.85 : 0.38 / index
            }
        }
        Canvas {
            id: trail
            anchors.fill: parent
            opacity: 0
            readonly property real tx: cursor.points.length ? cursor.points[0][0] * width / 1000 : 0
            readonly property real ty: cursor.points.length ? cursor.points[0][1] * height / 1000 : 0
            onPaint: {
                const ctx = getContext("2d")
                ctx.clearRect(0, 0, width, height)
                if (!cursor.points.length) return
                ctx.shadowColor = "#8262ff"
                ctx.shadowBlur = 10
                ctx.lineWidth = 3
                ctx.strokeStyle = "#88faff"
                if (cursor.points.length === 2) {
                    ctx.beginPath()
                    ctx.moveTo(tx, ty)
                    ctx.lineTo(cursor.points[1][0] * width / 1000, cursor.points[1][1] * height / 1000)
                    ctx.stroke()
                }
                for (const p of cursor.points) {
                    ctx.beginPath()
                    ctx.arc(p[0] * width / 1000, p[1] * height / 1000, 13, 0, 2 * Math.PI)
                    ctx.stroke()
                }
            }
            Rectangle {
                id: pulse
                x: trail.tx - width / 2
                y: trail.ty - height / 2
                width: 30
                height: width
                radius: width / 2
                color: "transparent"
                border.width: 2
                border.color: "#dfcaff"
                ParallelAnimation {
                    id: ripple
                    NumberAnimation { target: pulse; property: "scale"; from: 1; to: 3; duration: 650; easing.type: Easing.OutCubic }
                    NumberAnimation { target: pulse; property: "opacity"; from: 1; to: 0; duration: 650 }
                }
            }
            Rectangle {
                x: Math.max(5, Math.min(trail.width - width - 5, trail.tx + 19))
                y: trail.ty < 52 ? trail.ty + 20 : trail.ty - 46
                width: badge.implicitWidth + 22
                height: 27
                radius: 14
                color: "#ed19182f"
                border.color: "#af9aff"
                Text {
                    id: badge
                    anchors.centerIn: parent
                    text: cursor.action
                    color: "#e4ffff"
                    font.pixelSize: 13
                    font.weight: Font.DemiBold
                }
            }
            SequentialAnimation {
                id: fade
                PropertyAction { target: trail; property: "opacity"; value: 1 }
                PauseAnimation { duration: cursor.points.length === 2 ? 550 : 350 }
                NumberAnimation { target: trail; property: "opacity"; to: 0; duration: 350 }
            }
        }
    }

    PanelWindow {
        visible: root.recording || root.controlling || root.state.phase === "transcribing"
                 || root.state.phase === "thinking" || toast.opacity > 0
        WlrLayershell.namespace: "wisp-mic"
        WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
        WlrLayershell.layer: WlrLayer.Overlay
        anchors.bottom: true
        margins.bottom: 20
        implicitWidth: 600
        implicitHeight: 180
        exclusiveZone: -1
        color: "transparent"
        mask: Region {}

        Rectangle {
            id: toast
            anchors.bottom: pill.top
            anchors.bottomMargin: 10
            anchors.horizontalCenter: parent.horizontalCenter
            width: 520
            height: answer.implicitHeight + 32
            radius: 18
            color: "#f219192c"
            border.color: root.state.phase === "error" ? "#fb939b" : "#7caccd"
            opacity: root.showReply ? 1 : 0
            Behavior on opacity { NumberAnimation { duration: 190 } }
            Text {
                id: answer
                anchors.centerIn: parent
                width: parent.width - 40
                textFormat: Text.PlainText
                text: root.state.reply || ""
                color: "#f3f7ff"
                font.pixelSize: 15
                wrapMode: Text.Wrap
                maximumLineCount: 4
                elide: Text.ElideRight
            }
        }
        Rectangle {
            id: pill
            anchors.bottom: parent.bottom
            anchors.bottomMargin: 6
            anchors.horizontalCenter: parent.horizontalCenter
            width: root.controlling ? 580 : root.recording ? 300 : root.state.heard ? 510 : 230
            height: 48
            radius: 24
            color: "#181527"
            border.color: root.recording ? "#85faff" : "#ad9af5"
            Repeater {
                model: root.recording ? 3 : 0
                Rectangle {
                    required property int index
                    anchors.fill: parent
                    anchors.margins: -2 * (index + 1)
                    radius: height / 2
                    color: "transparent"
                    border.width: 2
                    border.color: "#68f5ff"
                    opacity: 0.24 / (index + 1)
                }
            }
            Row {
                visible: root.recording
                x: 22
                height: 30
                anchors.verticalCenter: parent.verticalCenter
                spacing: 3
                Repeater {
                    model: 10
                    Rectangle {
                        required property int index
                        anchors.verticalCenter: parent.verticalCenter
                        width: 3
                        radius: 2
                        color: "#83f5ef"
                        height: 5 + (root.state.level || 0) * (16 + 9 * Math.sin(index * 1.8 + root.state.seq))
                        Behavior on height { NumberAnimation { duration: 85 } }
                    }
                }
            }
            Text {
                anchors.verticalCenter: parent.verticalCenter
                x: root.recording ? 94 : 22
                width: parent.width - x - (root.controlling ? 148 : 20)
                elide: Text.ElideRight
                textFormat: Text.PlainText
                text: {
                    if (root.recording) return "Listening… speak now"
                    if (root.state.phase === "transcribing") return "Transcribing…"
                    const heard = root.state.heard ? "  ·  “" + root.state.heard + "”" : ""
                    if (root.controlling) return "Wisp · " + root.state.mode + " · Step " + root.state.step + " · " + root.activity + heard
                    if (root.finished) return (root.state.phase === "error" ? "Wisp · Error" : "Wisp · Done") + heard
                    return root.activity + heard
                }
                font.pixelSize: 15
                // Keep glyph antialiasing stable between desktop verification frames.
                renderType: Text.CurveRendering
                font.features: ({ "tnum": 1 })
                font.weight: Font.DemiBold
                color: "#ffffff"
            }
            Text {
                visible: root.controlling
                anchors.verticalCenter: parent.verticalCenter
                anchors.right: parent.right
                anchors.rightMargin: 20
                text: "Stop: wisp stop"
                color: "#b2e8ff"
                font.pixelSize: 14
            }
        }
    }
}
