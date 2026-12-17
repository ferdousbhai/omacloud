pragma Singleton
import QtQuick

QtObject {
  function formatNumber(value, decimals) {
    var n = Number(value) || 0
    return decimals !== undefined ? n.toFixed(decimals) : String(n)
  }
}
