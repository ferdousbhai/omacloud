pragma ComponentBehavior: Bound
// Omacloud in the bar: a cloud that says how sync stands, and a click opens a
// live glass-box popover showing transfer progress, storage usage, alerts,
// recent arrivals, and quick controls (Sync Now, Pause/Resume, Open).
// The daemon writes to `omacloud/bar.json` in XDG_RUNTIME_DIR whenever state or
// progress changes, and every 30s; this watches that file with no polling timer.
import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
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

  // { state, text, at, sticky?, progress?, paced_until?, requests?, conflicts?, noisy?, storage?, synced_at?, recent? }
  property var said: ({})
  property bool fresh: false
  property bool popupOpen: false
  readonly property string state_: fresh && said.state ? String(said.state) : "stopped"
  // Whether the `omacloud` command is here: asked as the widget starts, and at
  // a click while it wasn't. A line from the daemon is proof enough.
  property bool installed: true
  // A fixed address, the browser's one argument: nothing of a line, a setting
  // or the environment goes in it.
  readonly property string installPage: "https://github.com/ferdousbhai/omacloud#install"
  // Set by a click that waits on the question above to know what to open.
  property bool clicked: false

  readonly property var progressInfo: fresh && said.progress && typeof said.progress === "object" ? said.progress : null
  readonly property var storageInfo: fresh && said.storage && typeof said.storage === "object" && Number(said.storage.quota) > 0 ? said.storage : null
  readonly property int requestCount: fresh && Number(said.requests) > 0 ? Math.min(999, Math.floor(Number(said.requests))) : 0
  readonly property int conflictCount: fresh && Number(said.conflicts) > 0 ? Math.min(999, Math.floor(Number(said.conflicts))) : 0
  readonly property int noisyCount: fresh && Number(said.noisy) > 0 ? Math.min(999, Math.floor(Number(said.noisy))) : 0
  readonly property bool hasAlerts: requestCount > 0 || conflictCount > 0 || noisyCount > 0
  readonly property bool isManualPaused: state_ === "paused" && String(said.text || "") === "paused"
  readonly property bool isStickyStopped: root.fresh && root.said.sticky === true
  readonly property var recentFiles: {
    if (!fresh || !Array.isArray(said.recent)) return []
    const out = []
    const cap = Math.min(said.recent.length, 4)
    for (let i = 0; i < cap; i++) {
      const item = said.recent[i]
      if (!item || typeof item !== "object") continue
      const p = String(item.path || "").slice(0, 200)
      const from = String(item.from || "").slice(0, 80)
      const dir = String(item.folder || "").slice(0, 512)
      if (p.length > 0) out.push({ path: p, from: from, folder: dir })
    }
    return out
  }

  function close() {
    popupOpen = false
  }

  function read(text) {
    try {
      const parsed = JSON.parse(text)
      root.said = (parsed && typeof parsed === "object" && !Array.isArray(parsed)) ? parsed : {}
    } catch (e) {
      root.said = {}
    }
    if (root.said.sticky === true) {
      root.fresh = true
      root.installed = true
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
        if (!root.installed) root.open()
        else root.popupOpen = !root.popupOpen
      }
    }
  }

  // Omacloud, or where it isn't installed, its install page.
  function open() {
    root.popupOpen = false
    if (!root.installed) Quickshell.execDetached(["xdg-open", root.installPage])
    else if (root.bar) root.bar.run("omacloud open")
  }

  function openPage(page) {
    root.popupOpen = false
    if (!root.installed) {
      Quickshell.execDetached(["xdg-open", root.installPage])
      return
    }
    var allowed = page === "overview" || page === "devices" || page === "settings" || page === "secrets"
    if (root.bar) root.bar.run(allowed ? ("omacloud open " + page) : "omacloud open")
  }

  function openLocalFolder(dirPath) {
    var clean = String(dirPath || "")
    if (clean.length === 0 || clean.charAt(0) !== "/" || /[\x00\r\n]/.test(clean)) return
    root.popupOpen = false
    Quickshell.execDetached(["xdg-open", clean])
  }

  function runSyncNow() {
    if (!root.installed || root.isStickyStopped) return
    Quickshell.execDetached(["omacloud", "sync"])
  }

  function togglePause() {
    if (!root.installed || root.isStickyStopped) return
    if (root.state_ === "stopped") {
      Quickshell.execDetached(["systemctl", "--user", "start", "omacloud"])
    } else if (root.isManualPaused) {
      Quickshell.execDetached(["omacloud", "sync", "resume"])
    } else {
      Quickshell.execDetached(["omacloud", "sync", "pause"])
    }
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

  // The bar's tooltip and Omarchy-owned Button labels may read text as markup:
  // neutralize angle brackets and control characters on any dynamic string.
  function plain(text) {
    return String(text).replace(/[\x00-\x1f\x7f]/g, " ").replace(/</g, "\u2039").replace(/>/g, "\u203a")
  }

  function statusGlyph(st) {
    return st === "synced" ? "󰅠"
      : st === "syncing" ? "󰘿"
      : st === "paused" ? "󰅟"
      : st === "attention" ? "󰧠"
      : "󰅤"
  }

  function statusLine() {
    if (!root.installed) return strings.t("missing")
    if (root.fresh && typeof root.said.text === "string" && root.said.text.length > 0) {
      const msg = root.said.text.slice(0, 200)
      return strings.t("daemon." + msg, msg)
    }
    return strings.t("daemon.not running")
  }

  function formatBytes(bytes) {
    var b = Number(bytes)
    if (!isFinite(b) || b < 0) b = 0
    var units = ["B", "KB", "MB", "GB", "TB"]
    var u = 0
    while (b >= 1000 && u < units.length - 1) {
      b /= 1000
      u++
    }
    var decimals = (u > 0 && Math.round(b * 10) % 10 !== 0) ? 1 : 0
    return Commons.I18n.formatNumber(b, decimals) + " " + units[u]
  }

  function detailLine() {
    if (!root.fresh) return ""
    // Re-evaluate relative timestamps whenever the popup opens.
    var now = Math.floor((root.popupOpen ? Date.now() : Date.now()) / 1000)
    if (!root.isStickyStopped) {
      const paced = Number(root.said.paced_until) || 0
      if (paced > now && root.state_ !== "syncing") {
        const mins = Math.max(1, Math.ceil((paced - now) / 60))
        return strings.t("popup.paced").arg(Commons.I18n.formatNumber(mins, 0))
      }
    }
    var synced = Number(root.said.synced_at) || 0
    if (synced <= 0) return ""
    var age = Math.max(0, now - synced)
    if (age < 60) return strings.t("popup.synced.just_now")
    if (age < 3600) return strings.t("popup.synced.minutes").arg(Commons.I18n.formatNumber(Math.floor(age / 60), 0))
    if (age < 86400) return strings.t("popup.synced.hours").arg(Commons.I18n.formatNumber(Math.floor(age / 3600), 0))
    return strings.t("popup.synced.days").arg(Commons.I18n.formatNumber(Math.floor(age / 86400), 0))
  }

  function progressTitle(p) {
    if (!p) return ""
    var phase = String(p.phase || "")
    var f = p.file ? String(p.file).slice(0, 160) : ""
    if (phase === "scanning") return strings.t("popup.phase.scanning")
    if (phase === "pushing") return f ? strings.t("popup.phase.pushing").arg(f) : strings.t("popup.phase.pushing_generic")
    if (phase === "pulling") return f ? strings.t("popup.phase.pulling").arg(f) : strings.t("popup.phase.pulling_generic")
    return strings.t("daemon.syncing")
  }

  function progressRatio(p) {
    if (!p) return 0
    var bt = Number(p.bytes_total) || 0
    var bd = Number(p.bytes_done) || 0
    if (bt > 0) return Math.max(0, Math.min(1, bd / bt))
    var ft = Number(p.files_total) || 0
    var fd = Number(p.files_done) || 0
    if (ft > 0) return Math.max(0, Math.min(1, fd / ft))
    return 0
  }

  function progressMeta(p) {
    if (!p) return ""
    var parts = []
    var ft = Number(p.files_total) || 0
    var fd = Number(p.files_done) || 0
    if (ft > 0) {
      parts.push(strings.t("popup.progress.files")
        .arg(Commons.I18n.formatNumber(fd, 0))
        .arg(Commons.I18n.formatNumber(ft, 0)))
    }
    var bt = Number(p.bytes_total) || 0
    var bd = Number(p.bytes_done) || 0
    if (bt > 0) {
      parts.push(strings.t("popup.progress.bytes").arg(root.formatBytes(bd)).arg(root.formatBytes(bt)))
    }
    var speed = Number(p.speed_bps) || 0
    if (speed > 0) {
      parts.push(strings.t("popup.progress.speed").arg(root.formatBytes(speed)))
    }
    return parts.join(" · ")
  }

  function storageRatio() {
    if (!root.storageInfo) return 0
    var q = Number(root.storageInfo.quota) || 0
    var u = Number(root.storageInfo.used) || 0
    return q > 0 ? Math.max(0, Math.min(1, u / q)) : 0
  }

  function storageBarColor() {
    var r = root.storageRatio()
    if (r >= 0.95) return Commons.Color.urgent
    if (r >= 0.80) return Commons.Color.warning
    return Commons.Color.accent
  }

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.statusGlyph(root.state_)
    active: root.state_ === "attention" || root.popupOpen
    dimmed: root.state_ === "stopped" || root.state_ === "paused"
    // its margins are the shell's own (Style), as every bar widget's
    tooltipText: !root.installed ? strings.t("missing")
      : strings.t("tooltip").arg(root.plain(root.statusLine()))
    // Left-click toggles the live popover (or opens install page when not installed);
    // right-click or middle-click opens the full Omacloud window directly.
    onPressed: function(mouseButton) {
      if (mouseButton === Qt.RightButton || mouseButton === Qt.MiddleButton) {
        if (root.installed) root.open()
        return
      }
      if (mouseButton !== Qt.LeftButton) return
      if (root.installed) {
        root.popupOpen = !root.popupOpen
      } else {
        root.clicked = true
        look.running = true
      }
    }
  }

  PopupCard {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    contentWidth: popup.fittedContentWidth(Style.space(320))
    contentHeight: popup.fittedContentHeight(column.implicitHeight)

    Column {
      id: column
      width: parent.width
      spacing: Style.space(8)

      // Status header
      Row {
        width: parent.width
        spacing: Style.space(10)

        Text {
          textFormat: Text.PlainText
          text: root.statusGlyph(root.state_)
          color: root.state_ === "attention" ? Commons.Color.warning
            : root.state_ === "stopped" ? Commons.Color.muted
            : Commons.Color.accent
          font.family: Style.font.family
          font.pixelSize: Style.font.iconLarge
          anchors.verticalCenter: parent.verticalCenter
        }

        Column {
          width: Math.max(0, parent.width - Style.space(30))
          spacing: Style.space(2)
          anchors.verticalCenter: parent.verticalCenter

          Text {
            width: parent.width
            textFormat: Text.PlainText
            elide: Text.ElideRight
            text: root.statusLine()
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.subtitle
            font.bold: true
          }

          Text {
            width: parent.width
            visible: text.length > 0
            textFormat: Text.PlainText
            elide: Text.ElideRight
            text: root.detailLine()
            color: Commons.Color.muted
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
        }
      }

      // Live transfer progress (when syncing with progress details)
      Column {
        width: parent.width
        spacing: Style.space(4)
        visible: root.state_ === "syncing" && root.progressInfo !== null

        Text {
          width: parent.width
          textFormat: Text.PlainText
          elide: Text.ElideMiddle
          text: root.progressTitle(root.progressInfo)
          color: Commons.Color.popups.text
          font.family: Style.font.family
          font.pixelSize: Style.font.bodySmall
        }

        Rectangle {
          width: parent.width
          height: Style.space(4)
          radius: Style.space(2)
          color: Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.14)
          clip: true

          Rectangle {
            height: parent.height
            radius: parent.radius
            width: Math.max(Style.space(8), Math.round(parent.width * root.progressRatio(root.progressInfo)))
            color: Commons.Color.accent

            Behavior on width {
              NumberAnimation {
                duration: Style.duration(180)
                easing.type: Easing.Bezier
                easing.bezierCurve: Style.easeOut
              }
            }
          }
        }

        Text {
          width: parent.width
          visible: text.length > 0
          textFormat: Text.PlainText
          elide: Text.ElideRight
          text: root.progressMeta(root.progressInfo)
          color: Commons.Color.muted
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
        }
      }

      // Actionable attention callouts
      PanelSeparator {
        visible: root.hasAlerts
        foreground: Commons.Color.popups.text
      }

      Column {
        width: parent.width
        spacing: Style.space(4)
        visible: root.hasAlerts

        Button {
          width: parent.width
          visible: root.requestCount > 0
          leftAlign: true
          iconText: "󰌘"
          text: root.plain(strings.t("popup.alert.requests").arg(Commons.I18n.formatNumber(root.requestCount, 0)))
          foreground: Commons.Color.warning
          onClicked: root.openPage("devices")
        }

        Button {
          width: parent.width
          visible: root.conflictCount > 0
          leftAlign: true
          iconText: "󰀦"
          text: root.plain(strings.tn("popup.alert.conflicts", root.conflictCount).arg(Commons.I18n.formatNumber(root.conflictCount, 0)))
          foreground: Commons.Color.warning
          onClicked: root.openPage("settings")
        }

        Button {
          width: parent.width
          visible: root.noisyCount > 0
          leftAlign: true
          iconText: "󱐋"
          text: root.plain(strings.tn("popup.alert.noisy", root.noisyCount).arg(Commons.I18n.formatNumber(root.noisyCount, 0)))
          foreground: Commons.Color.popups.text
          onClicked: root.openPage("overview")
        }
      }

      // Hosted storage bar
      PanelSeparator {
        visible: root.storageInfo !== null
        foreground: Commons.Color.popups.text
      }

      Column {
        width: parent.width
        spacing: Style.space(4)
        visible: root.storageInfo !== null

        Item {
          width: parent.width
          height: storageLabel.implicitHeight

          Text {
            id: storageLabel
            anchors.left: parent.left
            textFormat: Text.PlainText
            text: strings.t("popup.storage.title")
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }

          Text {
            anchors.right: parent.right
            textFormat: Text.PlainText
            text: root.storageInfo
              ? strings.t("popup.storage.used").arg(root.formatBytes(root.storageInfo.used)).arg(root.formatBytes(root.storageInfo.quota))
              : ""
            color: Commons.Color.muted
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
        }

        Rectangle {
          width: parent.width
          height: Style.space(4)
          radius: Style.space(2)
          color: Qt.rgba(Commons.Color.popups.text.r, Commons.Color.popups.text.g, Commons.Color.popups.text.b, 0.14)
          clip: true

          Rectangle {
            height: parent.height
            radius: parent.radius
            width: Math.round(parent.width * root.storageRatio())
            color: root.storageBarColor()

            Behavior on width {
              NumberAnimation {
                duration: Style.duration(180)
                easing.type: Easing.Bezier
                easing.bezierCurve: Style.easeOut
              }
            }
          }
        }
      }

      // Recently arrived files from other computers
      PanelSeparator {
        visible: root.recentFiles.length > 0
        foreground: Commons.Color.popups.text
      }

      Column {
        width: parent.width
        spacing: Style.space(2)
        visible: root.recentFiles.length > 0

        Text {
          width: parent.width
          textFormat: Text.PlainText
          text: strings.t("popup.recent.title")
          color: Commons.Color.muted
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
          font.bold: true
        }

        Repeater {
          model: root.recentFiles

          Button {
            required property var modelData
            width: column.width
            leftAlign: true
            fontSize: Style.font.bodySmall
            text: root.plain(modelData.path + (modelData.from ? ("  ·  " + strings.t("popup.recent.from").arg(modelData.from)) : ""))
            foreground: Commons.Color.popups.text
            onClicked: root.openLocalFolder(modelData.folder)
          }
        }
      }

      // Quick actions
      PanelSeparator {
        foreground: Commons.Color.popups.text
      }

      Row {
        width: parent.width
        spacing: Style.space(6)

        Button {
          visible: !root.isStickyStopped
          width: Math.floor((parent.width - Style.space(12)) / 3)
          bordered: true
          fontSize: Style.font.bodySmall
          text: root.plain(strings.t("popup.action.sync"))
          foreground: Commons.Color.popups.text
          onClicked: root.runSyncNow()
        }

        Button {
          visible: !root.isStickyStopped
          width: Math.floor((parent.width - Style.space(12)) / 3)
          bordered: true
          fontSize: Style.font.bodySmall
          text: root.plain(
            root.state_ === "stopped" ? strings.t("popup.action.start")
            : root.isManualPaused ? strings.t("popup.action.resume")
            : strings.t("popup.action.pause")
          )
          foreground: Commons.Color.popups.text
          onClicked: root.togglePause()
        }

        Button {
          width: root.isStickyStopped
            ? parent.width
            : Math.max(0, parent.width - 2 * Math.floor((parent.width - Style.space(12)) / 3) - Style.space(12))
          bordered: true
          fontSize: Style.font.bodySmall
          text: root.plain(strings.t("popup.action.open"))
          foreground: Commons.Color.popups.text
          onClicked: root.open()
        }
      }
    }
  }
}
