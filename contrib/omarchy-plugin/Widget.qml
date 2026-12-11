// Omacloud in the bar: a cloud that says how sync stands, as iCloud's does in
// a menu bar. The daemon writes how it stands to a small file in the
// session's runtime directory whenever that changes, and every half minute,
// and this watches the file, so nothing here talks to the storage, and
// nothing here polls: each line arrives as the file's change. A line gone
// old means the daemon is gone. The widget is installed apart from the
// package: where there is no `omacloud` command it says so, and a click opens
// the install page in the browser; nothing is installed from here.
import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons as Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "ferdousbhai.omacloud"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  // The daemon says the same again every 30 seconds; a line this old, in
  // seconds, was left by one that was killed.
  readonly property int oldAfter: 120
  readonly property string runtimeDir: Quickshell.env("XDG_RUNTIME_DIR")
  readonly property string folder: runtimeDir ? runtimeDir + "/omacloud" : ""

  // { state, text, at, sticky? } as `omacloud watch` last wrote it
  property var said: ({})
  property bool fresh: false
  readonly property string state_: fresh && said.state ? said.state : "stopped"
  // Whether the `omacloud` command is here: asked as the widget starts, and at
  // a click while it wasn't. A line from the daemon is proof enough.
  property bool installed: true
  // A fixed address, the browser's one argument: nothing of a line, a setting
  // or the environment goes in it.
  readonly property string installPage: "https://github.com/ferdousbhai/omacloud#install"
  // Set by a click that waits on the question above to know what to open.
  property bool clicked: false

  function read(text) {
    try {
      const parsed = JSON.parse(text)
      root.said = (parsed && typeof parsed === "object" && !Array.isArray(parsed)) ? parsed : {}
    } catch (e) {
      root.said = {}
    }
    if (root.said.sticky === true) {
      root.fresh = true
      old.stop()
      return
    }
    var at = (typeof root.said.at === "number" && isFinite(root.said.at)) ? root.said.at : null
    var left = at !== null ? at + root.oldAfter - Date.now() / 1000 : 0
    root.fresh = left > 0
    if (root.fresh) root.installed = true
    // Nothing tells of a daemon that was killed, so the line's own age has
    // to: one timer, set for the moment this line goes old, which a living
    // daemon's next line sets again long before it runs out. A daemon that
    // said it stopped has no more to say, and nothing waits for it.
    if (root.fresh && root.said.state !== "stopped") {
      old.interval = Math.max(1000, Math.min(Math.ceil(left * 1000), root.oldAfter * 1000))
      old.restart()
    } else {
      old.stop()
    }
  }

  // The watch tells of the file changing and, through its folder, of the
  // file arriving or being replaced, but only in a folder that is there as
  // the watch is set. The daemon makes the folder with its first line,
  // which at login may be after the bar starts: so the folder is made here
  // first, and reading the file again sets the watch anew. The same run asks
  // whether `omacloud` is installed.
  Process {
    id: look
    running: true
    command: ["sh", "-c", '[ -z "$1" ] || mkdir -p -m 700 "$1"; command -v omacloud >/dev/null', "sh", root.folder]
    onExited: function(exitCode) {
      root.installed = exitCode === 0 || root.fresh
      file.reload()
      if (root.clicked) {
        root.clicked = false
        root.open()
      }
    }
  }
  // Omacloud, or where it isn't installed, its install page.
  function open() {
    if (!root.installed) Quickshell.execDetached(["xdg-open", root.installPage])
    else if (root.bar) root.bar.run("omacloud open")
  }
  FileView {
    id: file
    path: root.folder ? root.folder + "/bar.json" : ""
    watchChanges: true
    printErrors: false
    onLoaded: root.read(file.text())
    onLoadFailed: root.read("")
    onFileChanged: reload()
  }
  // Runs out only when no line came in time. It reads the file once more
  // before believing that: should the watch itself have been lost (the
  // daemon replaces the file with each line, and a watch on the new one
  // can be refused), a living daemon's line is found and waited on again.
  Timer {
    id: old
    onTriggered: file.reload()
  }

  // The widget's words, in the language picked in Omarchy and followed as it
  // changes (i18n/en.json and its translations). The daemon writes its line
  // in English, from a set of its own: each is a key here, and one this
  // doesn't know is shown as the daemon wrote it.
  Commons.Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  // The bar's tooltip may read its text as markup, and the line is the
  // daemon's: angle brackets are shown as look-alikes, never as a tag.
  function plain(text) {
    return String(text).replace(/</g, "\u2039").replace(/>/g, "\u203a")
  }

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    // cloud with a tick, with arrows, paused, with a warning, and crossed out
    text: root.state_ === "synced" ? "󰅠"
      : root.state_ === "syncing" ? "󰘿"
      : root.state_ === "paused" ? "󰅟"
      : root.state_ === "attention" ? "󰧠"
      : "󰅤"
    active: root.state_ === "attention"
    dimmed: root.state_ === "stopped" || root.state_ === "paused"
    // its margins are the shell's own (Style), as every bar widget's
    tooltipText: !root.installed ? strings.t("missing")
      : strings.t("tooltip").arg(root.plain(root.fresh && root.said.text
        ? strings.t("daemon." + root.said.text, root.said.text)
        : strings.t("daemon.not running")))
    // Where it wasn't installed, it may be by now: asked again first.
    onPressed: function(mouseButton) {
      if (mouseButton !== Qt.LeftButton) return
      if (root.installed) {
        root.open()
      } else {
        root.clicked = true
        look.running = true
      }
    }
  }
}
