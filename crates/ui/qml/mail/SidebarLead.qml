import QtQuick
import Hyperbox.Ui

// The folders before the name in a row of the folder tree: "Clients › Acme ›", quiet. It gets
// short before the name does, down to `least`. While a branch around the row opens or closes, it
// goes from the folders `from` to the folders `to`, cut at its start, as `mix` goes from 0 to 1.
Item {
    id: root

    property var from: []
    property var to: []
    property real mix: 0

    // The longer of the two is on screen during the way, and its end is next to the name.
    readonly property bool longFrom: from.length >= to.length
    readonly property var parts: longFrom ? from : to
    readonly property var brief: longFrom ? to : from
    // 0: the long one; 1: the short one.
    readonly property real share: longFrom ? mix : 1 - mix
    readonly property real full: widthOf(parts)
    readonly property real wanted: full + (widthOf(brief) - full) * share
    // A way of fewer than four letters shows whole; a longer one keeps 44 px.
    readonly property real least: share > 0 || parts.join("").length < 4 ? wanted : 44

    implicitHeight: path.implicitHeight
    clip: share > 0
    opacity: brief.length ? 1 : 1 - share

    function widthOf(parts) {
        if (!parts.length) return 0
        return parts.reduce((sum, part) => sum + Math.ceil(metrics.advanceWidth(part)), 0) + parts.length * step
    }
    // A "›" with 5 px at each side, as FolderPath draws it.
    readonly property real step: Math.ceil(metrics.advanceWidth("›")) + 10

    FontMetrics {
        id: metrics
        font: sign.font
    }
    FolderPath {
        id: path
        anchors { right: sign.left; top: parent.top }
        width: Math.max(0, (root.share > 0 ? root.full : root.width) - sign.width)
        quietColor: Theme.fgSubtle
        color: Theme.fgSubtle
        parts: root.parts
    }
    Label {
        id: sign
        anchors { right: parent.right; top: parent.top }
        width: root.step
        horizontalAlignment: Text.AlignHCenter
        style: Theme.text.control
        color: Theme.fgSubtle
        text: "›"
    }
}
