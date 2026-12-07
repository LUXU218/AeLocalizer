import QtQuick

QtObject {
    id: controller

    required property var backend
    property var state: ({})
    readonly property string backgroundKind: state.kind || "none"
    readonly property string bgImage: mediaUrl(state.image)
    readonly property string bgVideo: mediaUrl(state.video)
    readonly property int bgBlur: state.blur ?? 24
    readonly property int bgBrightness: state.brightness ?? 94
    readonly property int bgSaturation: state.saturation ?? 92
    readonly property int bgContrast: state.contrast ?? 100
    readonly property real bgDim: state.dim ?? 0.22
    readonly property int glassBlur: state.glassBlur ?? 0
    readonly property string bgFit: state.fit || "cover"
    readonly property string currentBgPreset: state.preset || ""
    readonly property real plate: backend ? backend.plate : 0.85

    readonly property bool busy: backend && backend.busy

    signal feedback(string level, string message)
    function mediaUrl(path) {
        return backend && path ? backend.localFileUrl(path).toString() : ""
    }

    function run(command) {
        if (!backend) return null
        var result = backend.workspaceCommand(JSON.stringify(command))
        if (!result.ok) {
            feedback("error", result.error)
            return null
        }
        return result.data
    }

    function applyState(next) { if (next) state = next }

    function refresh() { applyState(run({command: "wallpaper-state"})) }
    Component.onCompleted: refresh()

    function setBgImage(url) {
        applyState(run({command: "wallpaper-local", path: backend.localFilePath(url)}))
    }
    function setBgVideo(url) { setBgImage(url) }
    function clearWallpaperBackground() { applyState(run({command: "wallpaper-clear"})) }
    function adjust(name, value) {
        applyState(run({command: "wallpaper-adjust", name: name, value: value}))
    }
    function setBgFit(value) { adjust("fit", value) }
    function setBgBlur(value) { adjust("blur", value) }
    function setBgBrightness(value) { adjust("brightness", value) }
    function setBgSaturation(value) { adjust("saturation", value) }
    function setBgDim(value) { adjust("dim", value) }
    function setGlassBlur(value) { adjust("glassBlur", value) }
    function setPlate(value) { backend.setPlate(value) }
    function applyBgPreset(name) {
        var next = run({command: "wallpaper-preset", name: name})
        if (next) {
            backend.reloadAppearance()
            applyState(next)
        }
    }
}
