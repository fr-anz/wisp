import QtQuick
import Quickshell
import Quickshell.Wayland

PanelWindow {
    WlrLayershell.namespace: "wisp-m0"
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
    anchors.bottom: true
    margins.bottom: 20
    implicitWidth: 240
    implicitHeight: 64
    exclusiveZone: 0
    color: "transparent"
    mask: Region {}
    Rectangle {
        anchors.fill: parent
        radius: 32
        color: "#bd342857"
        Text { anchors.centerIn: parent; color: "white"; text: "Wisp · M0" }
    }
}
