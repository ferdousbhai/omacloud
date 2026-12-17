// Stand-in for Omarchy's Button for scripts/bar-widget.sh.
import QtQuick

Item {
  property string text: ""
  property string iconText: ""
  property bool leftAlign: false
  property bool bordered: false
  property real fontSize: 12
  property color foreground: "#cacccc"
  signal clicked()
  implicitWidth: 80
  implicitHeight: 24
}
