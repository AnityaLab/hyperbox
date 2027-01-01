pragma Singleton
import QtQml

// The words and the icon of each command on a folder (the ids in a row's `menu`, which folder_menu.rs
// gives): the menu in the sidebar and the command palette show them. `empty` is the one of Trash and
// Spam, after the others.
QtObject {
    readonly property var words: ({
        create: { label: qsTr("New folder inside…"), icon: "folder-plus" },
        rename: { label: qsTr("Rename"), icon: "pencil" },
        move: { label: qsTr("Move folder…"), icon: "move" },
        hide: { label: qsTr("Hide folder"), icon: "eye-off" },
        show: { label: qsTr("Show folder"), icon: "eye" },
        delete: { label: qsTr("Delete folder"), icon: "trash" }
    })
    // Why "Delete folder" does nothing in a folder of another person that is for reading only.
    readonly property string readOnlyText: qsTr("You can only read this folder.")
    function of(row) {
        const all = (row?.menu ?? []).map(command => Object.assign({ command }, words[command.id]))
        return row?.empties ? all.concat({ command: row.empties, label: qsTr("Empty %1…").arg(row.label), icon: "trash" }) : all
    }
}
