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
    readonly property bool acting: state.phase === "acting"
    readonly property color accent: recording ? "#78faff" : acting ? "#76ffd8"
                                    : state.phase === "error" ? "#ff9aaa" : "#b7a1ff"
    property bool showReply: false
    Timer {
        id: dismiss
        interval: 5500
        onTriggered: root.showReply = false
    }
    readonly property string activity: {
        switch (state.phase) {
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

        property real prevX: -1
        property real prevY: -1
        property real tx: 0
        property real ty: 0
        property real endX: 0
        property real endY: 0
        property bool dragging: false
        property string action: ""
        property real glide: 1
        property real travel: 0
        property real wave: 0

        function clearAction() {
            sweep.stop()
            trail.opacity = 0
            prevX = -1
        }
        function showAction(event) {
            sweep.stop()
            if (prevX >= 0) {
                prevX = endX
                prevY = endY
            }
            const first = event.points[0]
            const last = event.points[event.points.length - 1]
            tx = first[0] * width / 1000
            ty = first[1] * height / 1000
            endX = last[0] * width / 1000
            endY = last[1] * height / 1000
            if (prevX < 0) {
                prevX = tx
                prevY = ty
            }
            action = event.action
            dragging = event.points.length === 2
            travel = 0
            wave = 0
            trail.opacity = 1
            sweep.start()
        }

        // Keep the idle variation below the screen-change detector's pixel threshold.
        Item {
            anchors.fill: parent
            opacity: root.acting ? 1 : 0.76
            Behavior on opacity { NumberAnimation { duration: 100 } }
            Item {
                anchors.fill: parent
                SequentialAnimation on opacity {
                    running: root.controlling
                    loops: Animation.Infinite
                    NumberAnimation { from: 0.84; to: 0.96; duration: 1650; easing.type: Easing.InOutSine }
                    NumberAnimation { to: 0.84; duration: 1650; easing.type: Easing.InOutSine }
                }
                Repeater {
                    model: 9
                    Rectangle {
                        required property int index
                        anchors.fill: parent
                        anchors.margins: index * 2
                        radius: Math.max(0, 16 - index * 2)
                        color: "transparent"
                        border.width: 2
                        border.color: Qt.rgba(0.35 + index * 0.055, 0.96 - index * 0.065, 1, 1)
                        opacity: index === 0 ? 0.55 : 0.26 * Math.exp(-0.42 * (index - 1))
                    }
                }
            }
        }
        ParallelAnimation {
            id: sweep
            SequentialAnimation {
                NumberAnimation { target: cursor; property: "glide"; from: 0; to: 1; duration: 180; easing.type: Easing.OutCubic }
                NumberAnimation { target: cursor; property: "travel"; to: 1; duration: 290; easing.type: Easing.InOutCubic }
            }
            SequentialAnimation {
                PauseAnimation { duration: 150 }
                NumberAnimation { target: cursor; property: "wave"; to: 1.25; duration: 620 }
            }
            SequentialAnimation {
                PauseAnimation { duration: 500 }
                NumberAnimation { target: trail; property: "opacity"; to: 0; duration: 300; easing.type: Easing.InOutSine }
            }
        }
        Item {
            id: trail
            anchors.fill: parent
            opacity: 0
            readonly property real dx: cursor.endX - cursor.tx
            readonly property real dy: cursor.endY - cursor.ty
            readonly property real headX: cursor.prevX + (cursor.tx - cursor.prevX) * cursor.glide + dx * cursor.travel
            readonly property real headY: cursor.prevY + (cursor.ty - cursor.prevY) * cursor.glide + dy * cursor.travel

            Item {
                visible: cursor.dragging
                x: cursor.tx
                y: cursor.ty
                width: Math.sqrt(trail.dx * trail.dx + trail.dy * trail.dy)
                rotation: Math.atan2(trail.dy, trail.dx) * 180 / Math.PI
                transformOrigin: Item.Left
                Repeater {
                    model: 3
                    Rectangle {
                        required property int index
                        width: parent.width
                        height: 12 - index * 5
                        y: -height / 2
                        radius: height / 2
                        color: index === 2 ? "#b9ffff" : "#927aff"
                        opacity: [0.18, 0.42, 1][index]
                    }
                }
                Repeater {
                    model: 2
                    Rectangle {
                        required property int index
                        x: parent.width - width
                        y: -height / 2
                        width: 14
                        height: 3
                        radius: 2
                        color: "#b9ffff"
                        transformOrigin: Item.Right
                        rotation: index ? 34 : -34
                    }
                }
            }
            Repeater {
                model: 9
                Rectangle {
                    required property int index
                    readonly property real lag: (index + 1) / 10
                    readonly property real tail: lag * cursor.glide * (1 - cursor.glide)
                    x: trail.headX - (cursor.tx - cursor.prevX) * tail - width / 2
                    y: trail.headY - (cursor.ty - cursor.prevY) * tail - height / 2
                    width: 15 - index
                    height: width
                    radius: width / 2
                    color: index < 4 ? "#71faff" : "#ab91ff"
                    opacity: (1 - lag) * (1 - cursor.glide)
                }
            }
            Repeater {
                model: 2
                Rectangle {
                    required property int index
                    readonly property real progress: cursor.wave - index * 0.25
                    x: cursor.tx - width / 2
                    y: cursor.ty - height / 2
                    width: 24
                    height: width
                    radius: width / 2
                    color: "transparent"
                    border.color: index ? "#c1a8ff" : "#94ffff"
                    border.width: 2 / scale
                    scale: 1 + 2.5 * Math.max(0, progress)
                    opacity: progress > 0 ? Math.max(0, 1 - progress) : 0
                }
            }
            Item {
                x: trail.headX
                y: trail.headY
                Repeater {
                    model: 5
                    Rectangle {
                        required property int index
                        anchors.centerIn: parent
                        width: [46, 34, 23, 15, 8][index]
                        height: width
                        radius: width / 2
                        color: ["#259472ff", "#48756bff", "#803ce9ff", "#61f5ff", "#ffffff"][index]
                        border.color: index === 2 ? "#b6ffff" : "transparent"
                    }
                }
            }
            Rectangle {
                x: Math.max(6, Math.min(trail.width - width - 6, trail.headX + 20))
                y: trail.headY < 55 ? trail.headY + 21 : trail.headY - 49
                width: badge.implicitWidth + 24
                height: 29
                radius: 14
                gradient: Gradient {
                    GradientStop { position: 0; color: "#ed353455" }
                    GradientStop { position: 1; color: "#e5131222" }
                }
                border.color: "#b29cdfff"
                Text {
                    id: badge
                    anchors.centerIn: parent
                    text: cursor.action
                    color: "#e4ffff"
                    font.pixelSize: 13
                    font.weight: Font.DemiBold
                }
            }
        }
    }

    PanelWindow {
        visible: root.recording || root.controlling || root.state.phase === "transcribing"
                 || root.state.phase === "thinking" || root.showReply || toast.opacity > 0
        WlrLayershell.namespace: "wisp-mic"
        WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
        WlrLayershell.layer: WlrLayer.Overlay
        anchors.bottom: true
        margins.bottom: 20
        implicitWidth: 600
        implicitHeight: 210
        exclusiveZone: -1
        color: "transparent"
        mask: Region {}

        Rectangle {
            id: toast
            anchors.bottom: pill.top
            anchors.bottomMargin: root.showReply ? 12 : -2
            Behavior on anchors.bottomMargin { NumberAnimation { duration: 250; easing.type: Easing.OutCubic } }
            anchors.horizontalCenter: parent.horizontalCenter
            width: Math.min(540, Math.max(160, answer.implicitWidth + 40))
            height: answer.implicitHeight + 32
            radius: 18
            color: "#f2131222"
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
                horizontalAlignment: Text.AlignHCenter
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
            width: root.recording ? 260 : root.controlling ? (root.state.heard ? 570 : 355)
                   : root.state.heard ? 485 : 215
            Behavior on width { NumberAnimation { duration: 220; easing.type: Easing.OutCubic } }
            height: 50
            radius: 25
            color: "#eb131222"
            border.color: root.recording || root.acting ? "#9e81faff" : "#adab99ff"

            Item {
                x: 27
                anchors.verticalCenter: parent.verticalCenter
                SequentialAnimation on scale {
                    running: root.controlling || root.recording || root.state.phase === "thinking"
                    loops: Animation.Infinite
                    NumberAnimation { from: 0.88; to: 1.12; duration: root.acting ? 270 : 900; easing.type: Easing.InOutSine }
                    NumberAnimation { to: 0.88; duration: root.acting ? 270 : 900; easing.type: Easing.InOutSine }
                }
                Repeater {
                    model: 4
                    Rectangle {
                        required property int index
                        anchors.centerIn: parent
                        width: 32 - index * 8
                        height: width
                        radius: width / 2
                        color: index === 3 && (root.controlling || root.recording) ? "#adffff" : root.accent
                        opacity: [0.09, 0.2, 0.65, 1][index]
                    }
                }
            }
            Row {
                visible: root.recording
                x: 51
                anchors.verticalCenter: parent.verticalCenter
                spacing: 3
                Repeater {
                    model: 12
                    Rectangle {
                        required property int index
                        anchors.verticalCenter: parent.verticalCenter
                        width: 3
                        radius: 2
                        color: Qt.rgba(0.42 + index * 0.02, 1 - index * 0.02, 1, 1)
                        height: 4 + (root.state.level || 0) * (18 + 10 * Math.sin(index * 1.2 + root.state.seq * 0.65))
                        Behavior on height { NumberAnimation { duration: 95; easing.type: Easing.OutSine } }
                    }
                }
            }
            Text {
                anchors.verticalCenter: parent.verticalCenter
                x: root.recording ? 137 : 49
                width: Math.max(0, parent.width - x - (stopBadge.visible ? 120 : 18))
                elide: Text.ElideRight
                textFormat: Text.PlainText
                text: {
                    if (root.recording) return "Listening…"
                    if (root.state.phase === "transcribing") return "Transcribing…"
                    const heard = root.state.heard ? "  ·  “" + root.state.heard + "”" : ""
                    if (root.controlling) return "Step " + root.state.step + " · " + root.activity + heard
                    if (root.finished) return (root.state.phase === "error" ? "Wisp · Error" : "Wisp · Done") + heard
                    return root.activity + heard
                }
                font.pixelSize: 15
                renderType: Text.CurveRendering
                font.features: ({ "tnum": 1 })
                font.weight: Font.DemiBold
                color: "#f8f8ff"
            }
            Rectangle {
                id: stopBadge
                visible: root.controlling && !root.recording
                anchors.verticalCenter: parent.verticalCenter
                anchors.right: parent.right
                anchors.rightMargin: 14
                width: 88
                height: 24
                radius: 12
                color: "#16b8cbff"
                Text {
                    anchors.centerIn: parent
                    text: "wisp stop"
                    color: "#b9c1d8"
                    font.pixelSize: 12
                }
            }
        }
    }
}
