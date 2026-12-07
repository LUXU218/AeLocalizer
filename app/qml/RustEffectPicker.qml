import QtCore
import QtQuick
import QtQuick.Window

Item {
    id: controller
    visible: false
    readonly property var backend: appBackend
    readonly property url settingsPath: pickerSettingsUrl
    readonly property string hotkey: config.hotkey
    readonly property bool selectedOnly: config.selectedOnly
    readonly property bool favoritesOnly: config.favoritesOnly
    readonly property bool englishFirst: config.englishFirst
    readonly property string themeMode: config.themeMode
    readonly property string accentKey: config.accentKey
    property bool hotkeyConflict: false
    property bool layerEffects: false
    property bool busy: false
    property bool canApply: false
    property bool error: false
    property bool opening: false
    property string status: ""
    property string query: ""
    property var results: []
    property point anchor
    property rect area
    property var pickerWindow: null
    signal opened(bool configure)

    Settings {
        id: config
        location: controller.settingsPath
        property string hotkey: "Ctrl+Alt+Space"
        property bool selectedOnly: false
        property bool favoritesOnly: false
        property bool englishFirst: false
        property string themeMode: "dark"
        property string accentKey: "indigo"
        property var favorites: []
        property var recent: []
    }

    Component {
        id: pickerComponent
        EffectSearch {
            picker: controller
            backend: controller.backend
            workArea: controller.area
            availableHeight: workArea.height
        }
    }

    Timer {
        interval: 125
        repeat: true
        running: controller.busy
        onTriggered: controller.refresh()
    }

    function command(name, fields) {
        const payload = Object.assign({ command: name }, fields || {})
        const reply = JSON.parse(backend.dispatch(JSON.stringify(payload)))
        if (reply.ok)
            return reply.data
        status = reply.error || "快速找效果操作失败"
        error = true
        return null
    }

    function refresh() {
        const reply = command("picker-view", {
            query: controller.query, selected: selectedOnly, favorites_only: favoritesOnly,
            layer: layerEffects, favorites: Array.from(config.favorites), recent: Array.from(config.recent)
        })
        if (!reply) {
            busy = false
            return
        }
        if (reply.applied) {
            config.recent = [reply.applied].concat(Array.from(config.recent)
                .filter(id => id !== reply.applied)).slice(0, 20)
            config.sync()
            dismiss()
            return
        }
        const finished = busy && !reply.busy
        busy = reply.busy
        canApply = reply.canApply
        error = reply.error
        status = reply.status
        if (JSON.stringify(results) !== JSON.stringify(reply.results))
            results = reply.results
        if (opening && !busy) {
            opening = false
            showWindow(false)
        } else if (finished && pickerWindow.visible) {
            pickerWindow.requestActivate()
        }
    }

    function showWindow(configure) {
        pickerWindow.x = Math.max(area.x, Math.min(anchor.x, area.x + area.width - pickerWindow.width))
        pickerWindow.y = Math.max(area.y, Math.min(anchor.y + 14, area.y + area.height - pickerWindow.height))
        pickerWindow.show()
        pickerWindow.raise()
        pickerWindow.requestActivate()
        opened(configure)
    }

    function open(configure, position, screenArea) {
        if (!pickerWindow)
            pickerWindow = pickerComponent.createObject(controller)
        if (!pickerWindow)
            return
        dismiss()
        anchor = position
        area = screenArea
        if (configure) {
            showWindow(true)
        } else if (command("picker-open")) {
            opening = true
            refresh()
        }
    }

    function dismiss() {
        opening = false
        busy = false
        canApply = false
        query = ""
        status = ""
        error = false
        layerEffects = false
        results = []
        pickerWindow.hide()
        command("picker-dismiss")
    }

    function search(value) {
        query = value
        if (pickerWindow && !pickerWindow.settingsOnly)
            refresh()
    }

    function apply(id) {
        if (pickerWindow.active && canApply && command("picker-add", { id }))
            refresh()
    }
    function removeEffect(row) {
        if (pickerWindow.active && canApply && results[row]
            && command("picker-remove", { index: results[row].instance }))
            refresh()
    }
    function toggleFavorite(id) {
        const list = Array.from(config.favorites)
        config.favorites = list.includes(id) ? list.filter(key => key !== id) : list.concat([id])
        refresh()
    }
    function setSelectedOnly(value) { config.selectedOnly = value; refresh() }
    function setFavoritesOnly(value) { config.favoritesOnly = value; refresh() }
    function setLayerEffects(value) { layerEffects = value; refresh() }
    function setEnglishFirst(value) { config.englishFirst = value }
    function setThemeMode(value) { config.themeMode = value }
    function setAccentKey(value) { config.accentKey = value }

    function recordHotkey(key, modifiers) {
        let parts = []
        if (modifiers & Qt.ControlModifier) parts.push("Ctrl")
        if (modifiers & Qt.AltModifier) parts.push("Alt")
        if (modifiers & Qt.ShiftModifier) parts.push("Shift")
        if (modifiers & Qt.MetaModifier) parts.push("Win")
        if (!parts.length) return "请同时按下 Ctrl、Alt、Shift 或 Win"
        if (key === Qt.Key_Space) parts.push("Space")
        else if (key >= Qt.Key_F1 && key <= Qt.Key_F12) parts.push("F" + (key - Qt.Key_F1 + 1))
        else if ((key >= Qt.Key_A && key <= Qt.Key_Z) || (key >= Qt.Key_0 && key <= Qt.Key_9))
            parts.push(String.fromCharCode(key))
        else return "请选择字母、数字、空格或 F1–F12"
        config.hotkey = parts.join("+")
        config.sync()
        return ""
    }
}
