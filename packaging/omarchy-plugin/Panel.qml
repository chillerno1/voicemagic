import QtQuick
import QtQuick.Controls
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// VoiceMagic Omarchy top-bar widget.
//
// - Left-click: toggle floating VoiceMagic bar (auto-launches services if quit).
// - Middle-click: start / send push-to-talk.
// - Right-click: open native Omarchy control menu (Show/Hide, Talk, Mode, Stop, Quit).
Panel {
  id: root
  moduleName: "local.voicemagic"
  ipcTarget: "local.voicemagic"
  manageIpc: false

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground
  readonly property color accent: Commons.Color.accent
  readonly property color urgent: bar ? bar.urgent : Commons.Color.urgent
  readonly property color dim: Qt.darker(foreground, 1.55)
  readonly property color surface: Commons.Color.popups.background
  readonly property color borderHairline: Qt.rgba(foreground.r, foreground.g, foreground.b, 0.16)
  readonly property color hoverFill: Style.selectedFillFor(foreground, Commons.Color.accent)
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family

  readonly property string statusScript: decodeURIComponent(String(Qt.resolvedUrl("bin/status_stream.py")).replace(/^file:\/\//, ""))
  readonly property string ctlScript: decodeURIComponent(String(Qt.resolvedUrl("bin/vm_ctl.py")).replace(/^file:\/\//, ""))

  property bool connected: false
  property string vmState: "offline"
  property string vmMode: "drive"
  property bool barVisible: false
  property bool autopilot: false
  property string detail: ""

  readonly property bool isBusy: connected && (vmState === "listening" || vmState === "transcribing" || vmState === "thinking" || vmState === "acting")
  readonly property bool isStoppable: connected && (isBusy || vmState === "confirming" || vmState === "paused")

  readonly property string statusLabel: {
    if (!connected) return "STOPPED"
    if (vmState === "idle") return "READY"
    if (vmState === "listening") return "LISTENING"
    if (vmState === "transcribing") return "TRANSCRIBING"
    if (vmState === "thinking") return "THINKING"
    if (vmState === "acting") return "ACTING"
    if (vmState === "confirming") return "CONFIRM"
    if (vmState === "paused") return "PAUSED"
    if (vmState === "error") return "ERROR"
    return vmState.toUpperCase()
  }

  readonly property string modeLabel: {
    if (vmMode === "guide") return "POINT"
    if (vmMode === "dry-run") return "PREVIEW"
    return "ACT"
  }

  readonly property string barGlyph: {
    if (!connected) return "󰍭"
    return "󰍬"
  }

  readonly property string barTooltip: {
    if (root.opened) return ""
    if (!connected) return "VoiceMagic · Stopped\nLeft-click to launch · Right-click for menu"
    var autoTag = autopilot ? " · AUTO" : ""
    var extra = detail !== "" ? (" — " + detail) : ""
    return "VoiceMagic · " + statusLabel + " (" + modeLabel + autoTag + ")" + extra + "\nLeft-click toggle · Middle-click talk · Right-click menu"
  }

  function applyStatusLine(line) {
    var trimmed = String(line || "").trim()
    if (trimmed === "") return
    try {
      var parsed = JSON.parse(trimmed)
      connected = !!parsed.connected
      vmState = String(parsed.state || (connected ? "idle" : "offline"))
      vmMode = String(parsed.mode || "drive")
      barVisible = !!parsed.bar_visible
      autopilot = !!parsed.autopilot
      detail = String(parsed.detail || "")
    } catch (e) {
      // Ignore partial or malformed lines.
    }
  }

  function runCtl(args) {
    var cmd = ["python3", "-I", root.ctlScript].concat(args)
    Quickshell.execDetached(cmd)
  }

  Process {
    id: statusStream
    command: ["python3", "-u", "-I", root.statusScript]
    running: true
    stdout: SplitParser {
      onRead: function(data) { root.applyStatusLine(data) }
    }
    onExited: reconnectTimer.restart()
  }

  Timer {
    id: reconnectTimer
    interval: 2000
    repeat: false
    onTriggered: statusStream.running = true
  }

  onOpenedChanged: {
    if (!opened) return
    Qt.callLater(function() { if (panel.loadedContent) panel.loadedContent.forceActiveFocus() })
  }

  ShellIpc {
    target: root.ipcTarget
    function open(): void { root.open() }
    function close(): void { root.close() }
    function show(): void { root.open() }
    function hide(): void { root.close() }
    function toggle(): void { root.toggle() }
    function toggleBar(): string { root.runCtl(["toggle"]); return "ok" }
    function quit(): string { root.runCtl(["quit"]); return "ok" }
  }

  // ------------------------------------------------------------- bar icon

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.barGlyph
    opacity: root.connected ? 1.0 : 0.55
    active: root.connected && (root.vmState === "listening" || root.vmState === "confirming" || root.vmState === "error")
    tooltipText: root.barTooltip
    onPressed: function(buttonCode) {
      if (buttonCode === Qt.RightButton) {
        root.toggle()
      } else if (buttonCode === Qt.MiddleButton) {
        if (root.opened) root.close()
        root.runCtl(["ptt-toggle"])
      } else {
        if (root.opened) root.close()
        root.runCtl(["toggle"])
      }
    }
  }

  // ------------------------------------------------------------- right-click panel

  component ActionRow: Rectangle {
    id: rowRoot
    property string glyph: ""
    property string label: ""
    property string hint: ""
    property bool danger: false
    property bool actionEnabled: true
    signal triggered()

    width: parent ? parent.width : Style.space(260)
    height: Style.space(32)
    radius: 0
    color: {
      if (!actionEnabled) return "transparent"
      if (rowMouse.containsMouse) {
        return danger
          ? Qt.rgba(root.urgent.r, root.urgent.g, root.urgent.b, 0.16)
          : root.hoverFill
      }
      return "transparent"
    }
    border.width: rowMouse.containsMouse && actionEnabled ? 1 : 0
    border.color: danger ? Qt.rgba(root.urgent.r, root.urgent.g, root.urgent.b, 0.55) : Qt.rgba(root.accent.r, root.accent.g, root.accent.b, 0.40)

    Row {
      anchors.fill: parent
      anchors.leftMargin: Style.space(8)
      anchors.rightMargin: Style.space(8)
      spacing: Style.space(8)

      Text {
        anchors.verticalCenter: parent.verticalCenter
        width: Style.space(16)
        horizontalAlignment: Text.AlignHCenter
        textFormat: Text.PlainText
        text: rowRoot.glyph
        color: !rowRoot.actionEnabled ? root.dim : (rowRoot.danger ? root.urgent : root.accent)
        font.family: root.fontFamily
        font.pixelSize: Style.font.body
      }

      Text {
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - Style.space(24) - hintText.implicitWidth - Style.space(8)
        elide: Text.ElideRight
        textFormat: Text.PlainText
        text: rowRoot.label
        color: !rowRoot.actionEnabled ? root.dim : (rowRoot.danger ? root.urgent : root.foreground)
        font.family: root.fontFamily
        font.pixelSize: Style.font.bodySmall
        font.weight: rowRoot.danger ? Font.DemiBold : Font.Medium
      }

      Text {
        id: hintText
        anchors.verticalCenter: parent.verticalCenter
        textFormat: Text.PlainText
        text: rowRoot.hint
        color: root.dim
        font.family: root.fontFamily
        font.pixelSize: Style.font.caption
      }
    }

    MouseArea {
      id: rowMouse
      anchors.fill: parent
      hoverEnabled: true
      enabled: rowRoot.actionEnabled
      cursorShape: rowRoot.actionEnabled ? Qt.PointingHandCursor : Qt.ArrowCursor
      onClicked: rowRoot.triggered()
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: panel.loadedContent
    contentWidth: panel.fittedContentWidth(Style.space(292))
    contentHeight: panel.fittedContentHeight(panel.loadedContentHeight, Style.space(420))

    content: PanelKeyCatcher {
      id: keyCatcher
      implicitHeight: column.implicitHeight
      anchors.fill: parent

      onCloseRequested: root.close()
      onTabRequested: function(direction) { root.switchPanel(direction) }
      onTextKey: function(t) {
        if (t === "1") { root.runCtl(["mode", "drive"]); root.close() }
        else if (t === "2") { root.runCtl(["mode", "guide"]); root.close() }
        else if (t === "3") { root.runCtl(["mode", "dry-run"]); root.close() }
        else if (t === "t" || t === "T" || t === " ") { root.runCtl(["toggle"]); root.close() }
        else if (t === "q" || t === "Q") { if (root.connected) { root.runCtl(["quit"]); root.close() } }
      }

      Column {
        id: column
        width: parent.width
        spacing: Style.space(10)

        PanelHero {
          id: hero
          width: parent.width
          title: "VoiceMagic"
          meta: root.connected
            ? (root.statusLabel + " · " + root.modeLabel + (root.autopilot ? " · AUTO" : "") + (root.barVisible ? " · BAR SHOWN" : " · IN TOP BAR"))
            : "STOPPED · LEFT-CLICK ICON TO LAUNCH"
          foreground: root.foreground
          fontFamily: root.fontFamily

          iconComponent: Component {
            Text {
              textFormat: Text.PlainText
              text: root.barGlyph
              color: !root.connected ? root.dim : (root.vmState === "error" ? root.urgent : root.accent)
              font.family: root.fontFamily
              font.pixelSize: Style.font.display
            }
          }
        }

        // Sharp 0px Omarchy segmented mode bar: [ ACT | POINT | PREVIEW ]
        Rectangle {
          width: parent.width
          height: Style.space(28)
          radius: 0
          color: "transparent"
          border.width: 1
          border.color: root.borderHairline
          opacity: root.connected ? 1.0 : 0.45

          Row {
            anchors.fill: parent
            spacing: 0

            Repeater {
              model: [
                { key: "drive", label: "ACT" },
                { key: "guide", label: "POINT" },
                { key: "dry-run", label: "PREVIEW" }
              ]
              delegate: Rectangle {
                required property var modelData
                required property int index
                readonly property bool isSelected: root.connected && root.vmMode === modelData.key

                width: parent.width / 3
                height: parent.height
                radius: 0
                color: isSelected
                  ? root.accent
                  : (segMouse.containsMouse && root.connected ? root.hoverFill : "transparent")

                // Left hairline divider between segments
                Rectangle {
                  visible: index > 0
                  anchors.left: parent.left
                  anchors.top: parent.top
                  anchors.bottom: parent.bottom
                  width: 1
                  color: root.borderHairline
                }

                Text {
                  anchors.centerIn: parent
                  textFormat: Text.PlainText
                  text: modelData.label
                  color: isSelected ? root.surface : root.foreground
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.caption
                  font.weight: isSelected ? Font.Bold : Font.Medium
                  font.letterSpacing: 0.7
                }

                MouseArea {
                  id: segMouse
                  anchors.fill: parent
                  hoverEnabled: true
                  enabled: root.connected
                  cursorShape: root.connected ? Qt.PointingHandCursor : Qt.ArrowCursor
                  onClicked: root.runCtl(["mode", modelData.key])
                }
              }
            }
          }
        }

        Column {
          width: parent.width
          spacing: Style.space(2)

          ActionRow {
            glyph: !root.connected ? "󰐊" : (root.barVisible ? "󰈉" : "󰈈")
            label: !root.connected ? "Launch VoiceMagic" : (root.barVisible ? "Hide Command Bar" : "Show Command Bar")
            hint: "Super+Alt+V"
            onTriggered: {
              root.runCtl([root.connected ? (root.barVisible ? "hide" : "show") : "show"])
              root.close()
            }
          }

          ActionRow {
            glyph: root.autopilot ? "󰚩" : "󱚟"
            label: root.autopilot ? "Autopilot: ON" : "Autopilot: OFF"
            hint: "hands-free"
            onTriggered: {
              root.runCtl(["autopilot-toggle"])
              root.close()
            }
          }

          ActionRow {
            glyph: root.vmState === "listening" ? "󰓛" : "󰍬"
            label: root.vmState === "listening" ? "Send Recording" : "Talk (Voice Input)"
            hint: "Super+Shift+V"
            onTriggered: {
              root.runCtl(["ptt-toggle"])
              root.close()
            }
          }

          ActionRow {
            glyph: "󰒓"
            label: "Settings…"
            hint: "providers"
            onTriggered: {
              root.runCtl(["settings"])
              root.close()
            }
          }

          ActionRow {
            visible: root.isStoppable
            glyph: "󰅖"
            label: "Stop Active Turn"
            hint: "Super+Alt+Esc"
            onTriggered: {
              root.runCtl(["stop"])
              root.close()
            }
          }
        }

        Rectangle {
          width: parent.width
          height: 1
          color: root.borderHairline
        }

        ActionRow {
          visible: root.connected
          glyph: "󰐥"
          label: "Quit VoiceMagic"
          hint: "stops daemon"
          danger: true
          onTriggered: {
            root.runCtl(["quit"])
            root.close()
          }
        }

        ActionRow {
          visible: !root.connected
          glyph: "󰐊"
          label: "Start VoiceMagic Services"
          hint: "daemon + ui"
          onTriggered: {
            root.runCtl(["start"])
            root.close()
          }
        }
      }
    }
  }
}
