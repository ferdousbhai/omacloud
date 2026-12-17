pragma Singleton
import QtQuick

QtObject {
  property color foreground: "#cacccc"
  property color background: "#101315"
  property color accent: "#f0c674"
  property color warning: "#c4a35a"
  property color urgent: "#a55555"
  property color muted: "#707880"
  readonly property var popups: ({
    background: "#181b1e",
    text: "#cacccc",
    border: "#f0c674"
  })
}
