// env: QSG_USE_SIMPLE_ANIMATION_DRIVER=1
import QtQuick
import QtTest
import Hyperbox
import Hyperbox.Ui
import "../../../ui/tests/support"

// Run by crates/app/tests/qml.rs. A mark on three checked threads: all rows change, one toast says
// what happened, and one Z gives all three their mark back and leaves the other marks alone. The
// open thread is one of them and stays unread. One thread has no toast.
Item {
    id: test
    width: 1280
    height: 800
    readonly property bool busy: driver.busy
    readonly property var shell: workspace.shell
    readonly property var threads: shell.threads
    readonly property var view: shell.listPane.listView
    // The open thread and two others, read and without a star.
    property var three: []
    // Unread at the start.
    property real fresh: -1

    function check(ok, what) { if (!ok) console.error("FAIL: " + what) }
    function find(item, match) {
        if (!item || !item.visible) return null
        if (match(item)) return item
        for (const child of item.children) {
            const found = find(child, match)
            if (found) return found
        }
        return null
    }
    function row(thread) { return find(view, c => c.model?.threadId === thread && c.subject !== undefined) }
    function listed() { return Array.from({ length: threads.threadCount }, (_, i) => threads.threadId(i)) }
    function are(mark, on) { return three.every(t => row(t)?.[mark] === on) }
    function choose(ids) { for (const t of ids) threads.toggleChecked(threads.rowOf(t)) }
    function choosing(n) { return shell.actionBar.opened && threads.checkedCount === n }
    function press(icon) {
        const button = find(shell.actionBar.contentItem, c => c.clicked !== undefined && c.icon?.name === icon)
        check(button !== null, "the bar has " + icon)
        if (button) events.mouseClick(button, button.width / 2, button.height / 2, Qt.LeftButton, Qt.NoModifier, -1)
    }
    function said(text) { return shell.toast.visible && shell.toast.message === text }
    function pressZ() {
        check(shell.toast.action === "Undo" && shell.toast.kbd !== "", "the toast offers Undo with its key: " + shell.toast.message)
        view.forceActiveFocus()
        events.keyClick(Qt.Key_Z, Qt.NoModifier, -1)
    }

    TestEvent { id: events }
    QtObject { id: fakeWindow; signal closing(var event); function close() {} }
    RailedShell {
        id: workspace
        anchors.fill: parent
        Component.onCompleted: shell.compose.window = fakeWindow
    }

    StepDriver {
        id: driver
        timeout: 4000
        steps: [
            { what: "the Unified Inbox with an open thread", until: () => test.threads.threadCount === 16 && shell.currentThread >= 0 && shell.thread !== null && test.row(shell.currentThread) !== null, then: () => {
                test.fresh = test.listed().find(t => test.row(t)?.unread)
                const plain = test.listed().filter(t => t !== shell.currentThread && test.row(t)?.unread === false && !test.row(t).starred)
                test.three = [shell.currentThread].concat(plain.slice(0, 2))
                test.check(test.are("unread", false) && test.are("starred", false), "three plain threads")
                test.choose(test.three)
            } },
            { what: "three threads are checked", until: () => test.choosing(3), then: () => test.press("mark-unread") },
            { what: "all three are unread", until: () => test.said("Marked 3 threads as unread") && test.are("unread", true), then: () => {
                test.check(test.choosing(3), "they stay checked")
                test.press("star")
            } },
            { what: "all three have a star", until: () => test.said("Starred 3 threads") && test.are("starred", true), then: () => test.pressZ() },
            { what: "Z takes the stars back, and no other mark", until: () => test.are("starred", false), then: () => {
                test.check(test.are("unread", true), "they are still unread, the open one too")
                test.press("mark-read")
            } },
            { what: "all three are read", until: () => test.said("Marked 3 threads as read") && test.are("unread", false), then: () => test.pressZ() },
            { what: "Z makes them unread again", until: () => test.are("unread", true), then: () => test.press("star") },
            { what: "the stars again", until: () => test.said("Starred 3 threads") && test.are("starred", true), then: () => test.press("star-fill") },
            { what: "all three lose the star", until: () => test.said("Unstarred 3 threads") && test.are("starred", false), then: () => test.pressZ() },
            { what: "Z gives the stars back", until: () => test.are("starred", true), then: () => {
                shell.toast.dismiss()
                test.threads.clearChecked()
            } },

            // One thread: its row says it.
            { what: "nothing is checked", until: () => test.threads.checkedCount === 0 && !shell.toast.visible, then: () => test.choose([test.three[1]]) },
            { what: "one thread is checked", until: () => test.choosing(1), then: () => test.press("star-fill") },
            { what: "it has no star", until: () => test.row(test.three[1])?.starred === false, then: () => {
                test.check(!shell.toast.visible, "one thread has no toast, got " + shell.toast.message)
                test.threads.clearChecked()
                test.threads.setDisplay("none", "unread")
            } },

            // Show only Unread: the threads leave the list, and come back with Undo.
            { what: "only the unread threads", until: () => test.threads.threadCount === 4 && test.are("unread", true), then: () => test.choose(test.three) },
            { what: "three of them are checked", until: () => test.choosing(3), then: () => test.press("mark-read") },
            { what: "they leave the list and the selection", until: () => test.said("Marked 3 threads as read") && test.threads.threadCount === 1 && test.threads.checkedCount === 0, then: () => {
                test.check(test.threads.threadId(0) === test.fresh, "the other unread thread stays")
                test.pressZ()
            } },
            { what: "Z brings them back", until: () => test.threads.threadCount === 4 && test.are("unread", true) },
        ]
    }
}
