import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import "../ui"

// Try any avatar pose, face, direction and color: qml probes/avatar.qml
ApplicationWindow {
    visible: true
    width: 620; height: 520
    title: "Wisp avatar"
    RowLayout {
        anchors { fill: parent; margins: 16 }
        spacing: 16
        ColumnLayout {
            Layout.fillWidth: false
            Layout.preferredWidth: 220
            Layout.maximumWidth: 220
            Label { text: "Pose" }
            ComboBox { id: pose; Layout.fillWidth: true; model: Object.keys(avatar.poses); currentIndex: 6 }
            Label { text: "Emotion" }
            ComboBox { id: face; Layout.fillWidth: true; model: ["from pose", ...Object.keys(avatar.faces)] }
            Label { text: "Direction" }
            ComboBox { id: direction; Layout.fillWidth: true; model: ["rest", "N", "NE", "E", "SE", "S", "SW", "W", "NW"] }
            Label { text: "Color" }
            TextField { id: color; Layout.fillWidth: true; text: "#6ce5b5" }
            Label { text: "Microphone" }
            Slider { id: level; Layout.fillWidth: true }
            CheckBox { id: pointing; text: "Pointing" }
            CheckBox { id: still; text: "Still" }
            CheckBox { id: reduced; text: "Reduced motion" }
            CheckBox { id: marks; text: "Show click point" }
            Button { text: "Press"; onClicked: tap.restart() }
            Item { Layout.fillHeight: true }
        }
        Rectangle {
            Layout.fillWidth: true; Layout.fillHeight: true
            gradient: Gradient {
                GradientStop { position: 0.5; color: "#f3faf7" }
                GradientStop { position: 0.501; color: "#08150f" }
            }
            component Preview: WispAvatar {
                anchors.horizontalCenter: parent.horizontalCenter
                pose: pose.currentText; direction: direction.currentIndex ? direction.currentText : ""
                emotion: face.currentIndex ? face.currentText : ""
                pointing: pointing.checked; still: still.checked; reducedMotion: reduced.checked
                level: level.value; color: /^#[0-9a-f]{6}$/i.test(color.text) ? color.text : "#6ce5b5"
                strike: avatar.strike
                Rectangle { visible: marks.checked; x: parent.tip.x - 1; y: parent.tip.y - 1; width: 2; height: 2; color: "red" }
            }
            Preview { id: avatar; y: 20; width: 200; height: 200; strike: 0 }
            Preview { y: parent.height / 2 + 60; width: 104; height: 104 }
        }
    }
    SequentialAnimation {
        id: tap
        NumberAnimation { target: avatar; property: "strike"; to: 1; duration: 70 }
        NumberAnimation { target: avatar; property: "strike"; to: 0; duration: 210 }
    }
}
