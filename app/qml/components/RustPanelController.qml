import QtQuick

QtObject {
    id: controller

    required property var backend
    property var state: ({})
    property var drafts: ({})
    property string requestError: ""
    readonly property var targets: state.targets || []
    readonly property int targetIndex: state.targetIndex ?? -1
    readonly property string targetPath: state.targetPath || ""
    readonly property string blockedReason: state.blockedReason || ""
    readonly property bool usesSignedCopy: state.usesSignedCopy === true
    readonly property bool hasCepSigner: state.hasCepSigner === true
    readonly property bool isScript: state.isScript === true
    readonly property bool canRead: state.canRead === true
    readonly property bool canRestore: state.canRestore === true
    readonly property bool busy: state.busy === true
    readonly property bool error: requestError !== "" || state.error === true
    readonly property string statusText: requestError || state.statusText || ""
    signal reviewReady(var details)

    property ListModel terms: ListModel {
        property int readyCount: 0
        property int selectedCount: 0
    }

    property Timer jobTimer: Timer {
        interval: 120
        repeat: true
        running: controller.busy
        onTriggered: controller.send("state")
    }

    function send(action, fields) {
        if (!backend) return false
        var request = Object.assign({command: "panel", action: action}, fields || {})
        var reply = backend.workspaceCommand(JSON.stringify(request))
        if (!reply.ok) {
            requestError = reply.error
            return false
        }
        requestError = ""
        state = reply.data
        if (state.rows !== undefined) {
            var draft = drafts[state.targetKey]
            terms.clear()
            for (var row of state.rows) {
                if (draft && Object.prototype.hasOwnProperty.call(draft, row.sourceText))
                    row.translation = draft[row.sourceText]
                terms.append(row)
            }
            recount()
        }
        if (state.translations !== undefined) {
            for (var i = 0; i < terms.count; ++i) {
                var source = terms.get(i).sourceText
                if (Object.prototype.hasOwnProperty.call(state.translations, source))
                    terms.setProperty(i, "translation", state.translations[source])
            }
            recount()
        }
        if (state.preview !== undefined)
            reviewReady(state.preview)
        return true
    }

    function recount() {
        var selected = 0
        var ready = 0
        for (var i = 0; i < terms.count; ++i) {
            var row = terms.get(i)
            if (row.selected) {
                ++selected
                if (row.translation.trim() !== "" && row.translation !== row.sourceText)
                    ++ready
            }
        }
        terms.selectedCount = selected
        terms.readyCount = ready
    }

    function words(selectedOnly) {
        var translations = Object.create(null)
        for (var i = 0; i < terms.count; ++i) {
            var row = terms.get(i)
            if (!selectedOnly || row.selected)
                translations[row.sourceText] = row.translation
        }
        return translations
    }

    function remember() {
        if (state.targetKey && terms.count > 0)
            drafts[state.targetKey] = words(false)
    }

    function scan() {
        if (!busy) {
            remember()
            send("scan")
        }
    }
    function select(index) {
        remember()
        send("select", {index: index})
    }
    function addLocation(url) {
        remember()
        send("scan", {path: backend.localFilePath(url)})
    }
    function extract() {
        remember()
        send("extract")
    }
    function translate() {
        var labels = []
        for (var i = 0; i < terms.count; ++i)
            if (terms.get(i).selected) labels.push(terms.get(i).sourceText)
        send("translate", {labels: labels})
    }
    function save() {
        remember()
        send("save", {words: words(false)})
    }
    function chooseCepSigner(url) {
        if (send("choose-signer", {path: backend.localFilePath(url)}))
            preview()
    }
    function preview(url) {
        var output = url ? backend.localFilePath(url) : null
        send("preview", {selected: words(true), words: words(false), output: output || null})
    }
    function commit() {
        remember()
        send("commit")
    }
    function cancelReview() { send("cancel-review") }
    function restore() {
        remember()
        send("restore")
    }
    function edit(index, text) {
        if (!busy && index >= 0 && index < terms.count) {
            terms.setProperty(index, "translation", text)
            recount()
        }
    }
    function choose(index, selected) {
        if (!busy && index >= 0 && index < terms.count) {
            terms.setProperty(index, "selected", selected)
            recount()
        }
    }
    function chooseAll(selected) {
        if (!busy) {
            for (var i = 0; i < terms.count; ++i)
                terms.setProperty(i, "selected", selected)
            recount()
        }
    }
}
