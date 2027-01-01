pragma Singleton
import QtQml

// The words and the icon of each command on a folder (the ids in a row's `menu`, which folder_menu.rs
// gives): the menu in the sidebar and the command palette show them.
QtObject {
    readonly property var words: ({
        create: { label: qsTr("New folder inside…"), icon: "folder-plus" },
        rename: { label: qsTr("Rename"), icon: "pencil" },
        move: { label: qsTr("Move folder…"), icon: "move" },
        hide: { label: qsTr("Hide folder"), icon: "eye-off" },
        show: { label: qsTr("Show folder"), icon: "eye" }
    })
    function of(row) { return (row?.menu ?? []).map(command => Object.assign({ command }, words[command.id])) }
}
