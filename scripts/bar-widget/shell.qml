// The shell scripts/bar-widget.sh runs the widget in: it says how the widget stands, and what its tooltip reads,
// each time either changes. With OMACLOUD_TEST_CLICK=1 it clicks the widget once the widget finds no `omacloud`, as
// a person would after reading the tooltip.
import QtQuick
import Quickshell

ShellRoot {
  Widget {
    id: widget
    readonly property string shown: state_ + " | " + children[0].tooltipText
    onShownChanged: console.log("standing: " + shown)
    Component.onCompleted: console.log("standing: " + shown)
    onInstalledChanged: {
      if (!installed && Quickshell.env("OMACLOUD_TEST_CLICK") === "1") Qt.callLater(function() { widget.children[0].pressed(Qt.LeftButton) })
    }
  }
}
