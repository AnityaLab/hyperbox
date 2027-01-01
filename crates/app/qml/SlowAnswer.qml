import QtQuick

// The wait for a server's answer: a spinner shows after 400 ms, so a quick answer shows none, and
// after 3 s the person reads that the server is slow.
QtObject {
    id: root

    property bool waiting: false
    readonly property bool spins: waiting && late.past
    readonly property bool slow: waiting && long.past

    onWaitingChanged: {
        for (const timer of [late, long]) {
            timer.past = false
            timer.running = waiting
        }
    }

    property list<Timer> timers: [
        Timer { id: late; property bool past: false; interval: 400; onTriggered: past = true },
        Timer { id: long; property bool past: false; interval: 3000; onTriggered: past = true }
    ]
}
