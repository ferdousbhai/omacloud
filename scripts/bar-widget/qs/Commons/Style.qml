pragma Singleton
import QtQuick

QtObject {
  function space(px) { return Math.round(Number(px) || 0) }
  function duration(ms) { return Number(ms) || 0 }
  readonly property var easeOut: [0.23, 1.0, 0.32, 1.0, 1.0, 1.0]
  readonly property var font: ({
    family: "sans-serif",
    caption: 10,
    bodySmall: 11,
    body: 12,
    subtitle: 13,
    iconLarge: 18
  })
}
