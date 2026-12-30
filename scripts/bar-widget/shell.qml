// The shell scripts/bar-widget.sh runs the widget in: it says how the widget stands, and what its tooltip reads,
// each time either changes. With OMACLOUD_TEST_CLICK=1 it clicks the widget once the widget finds no `omacloud`, as
// a person would after reading the tooltip.
import QtQuick
import Quickshell
import Quickshell.Io

ShellRoot {
  id: shellRoot

  function walk(item, fn) {
    if (!item) return
    fn(item)
    var kids = item.children || []
    for (var i = 0; i < kids.length; i++) walk(kids[i], fn)
  }

  function dumpPopup() {
    var popup = widget.children[1]
    var holder = popup && popup.children ? popup.children[0] : null
    var col = holder && holder.children ? holder.children[0] : null
    var header = col && col.children ? col.children[0] : null
    var headerCol = header && header.children ? header.children[1] : null
    var detailItem = headerCol && headerCol.children ? headerCol.children[1] : null
    var detail = detailItem ? String(detailItem.text || "") : ""
    var alerts = []
    var actions = []
    walk(popup, function(node) {
      if (!node.visible) return
      if (typeof node.iconText === "string" && node.iconText.length > 0 && typeof node.text === "string") {
        alerts.push(node.text)
      } else if (node.bordered === true && typeof node.text === "string") {
        actions.push(node.text)
      }
    })
    console.log("popup: open=" + widget.popupOpen + " sticky=" + widget.isStickyStopped
      + " | detail=" + detail
      + " | alerts=" + alerts.join("; ")
      + " | actions=" + actions.join(","))
  }

  Widget {
    id: widget
    readonly property string shown: state_ + " | " + children[0].tooltipText
    readonly property string details: (progressInfo ? (progressTitle(progressInfo) + " [" + progressMeta(progressInfo) + "]") : "")
      + " | req=" + requestCount + " conf=" + conflictCount + " noisy=" + noisyCount
      + " | rec=" + recentFiles.map(function(r) { return plain(r.path) }).join(",")
    onShownChanged: console.log("standing: " + shown)
    onDetailsChanged: console.log("details: " + details)
    onFreshChanged: popupControl.reload()
    onPopupOpenChanged: Qt.callLater(shellRoot.dumpPopup)
    onSaidChanged: if (popupOpen) Qt.callLater(shellRoot.dumpPopup)
    Component.onCompleted: console.log("standing: " + shown)
    onInstalledChanged: {
      if (!installed && Quickshell.env("OMACLOUD_TEST_CLICK") === "1") Qt.callLater(function() { widget.children[0].pressed(Qt.LeftButton) })
    }
  }

  FileView {
    id: popupControl
    path: widget.folder ? widget.folder + "/test-popup" : ""
    watchChanges: true
    printErrors: false
    onLoaded: {
      var cmd = String(text() || "").trim()
      if (cmd === "1") widget.popupOpen = true
      else if (cmd === "0") widget.popupOpen = false
      else if (cmd === "sticky-call") {
        widget.runSyncNow()
        widget.togglePause()
        console.log("sticky-call: done")
      }
    }
    onFileChanged: reload()
  }
}
