// Stand-in for Omarchy's PopupCard for scripts/bar-widget.sh.
import QtQuick

Item {
  id: root
  property Item anchorItem: null
  property QtObject bar: null
  property var owner: null
  property bool open: false
  property int contentWidth: 320
  property int contentHeight: 200
  default property alias contentItem: holder.children

  function fittedContentWidth(w) { return Number(w) || 320 }
  function fittedContentHeight(h) { return (Number(h) || 0) + 24 }
  function close() { open = false }

  visible: open
  width: contentWidth
  height: contentHeight
  Item { id: holder; anchors.fill: parent }
}
