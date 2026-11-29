import QtQuick
import QtQuick.Controls.Basic as Basic
import QtQuick.Layouts
import QtQuick.Window
import AeLocalizer
import "components" as Controls

Window {
    id: root
    required property var picker
    required property var backend
    property rect workArea: Qt.rect(0, 0, 0, 0)
    property int availableHeight: 0
    property bool showingSettings: false
    property bool settingsOnly: false
    property bool recordingHotkey: false
    property bool receivedFocus: false
    property string hotkeyError: ""
    property string catalogQuery: ""
    property int selectedInstance: -1
    readonly property int inset: 9
    readonly property int resultHeight: Math.max(42, Theme.fontBody + Theme.fontSmall + 17)
    readonly property int sectionHeight: 20
    readonly property bool layerMode: picker.layerEffects
    readonly property color popupFill: Theme.dark ? "#181a1a" : Theme.bgElevated
    readonly property color secondaryNameInk: Theme.accentHover
    readonly property color groupInk: Theme.dark ? "#d1dcf2" : "#44516d"
    readonly property color detailInk: Theme.dark ? "#a3aab6" : "#5e626e"
    readonly property color favoriteInk: Theme.dark ? "#ffd42b" : "#915f00"
    readonly property real minimumSearchHeight: inset * 2 + query.implicitHeight + toolbar.implicitHeight
        + content.spacing * 3 + statusFont.height + sectionHeight + resultHeight
    readonly property real minimumPopupHeight: Math.max(minimumSearchHeight,
        showingSettings ? content.implicitHeight + inset * 2 : 0)
    readonly property int sectionCount: {
        var entries = picker.results
        var count = 0
        var previous = ""
        for (var i = 0; i < entries.length; ++i) {
            var section = entries[i].group
            if (section && section !== previous)
                ++count
            previous = section
        }
        return count
    }
    readonly property real resultLimit: availableHeight > 0
        ? Math.max(0, Math.min(312, availableHeight - inset * 2 - header.implicitHeight
                                  - toolbar.implicitHeight - content.spacing * 2
                                  - (statusLine.visible ? statusLine.implicitHeight + content.spacing : 0)))
        : 312

    width: workArea.width > 0 ? Math.min(464, workArea.width) : 464
    height: content.implicitHeight + inset * 2
    title: "快速找效果"
    color: "transparent"
    flags: Qt.Tool | Qt.FramelessWindowHint | Qt.WindowStaysOnTopHint

    FontMetrics { id: statusFont; font: statusLine.font }
    Timer { id: imeCommitGuard; interval: 100 }
    Binding { target: Theme; property: "themeMode"; value: root.picker.themeMode }
    Binding { target: Theme; property: "accentKey"; value: root.picker.accentKey }
    Binding { target: Theme; property: "uiFont"; value: root.backend.uiFont }
    Binding { target: Theme; property: "fontScale"; value: root.backend.fontScale }

    onClosing: picker.dismiss()
    onActiveChanged: {
        if (active)
            receivedFocus = true
        else if (visible && receivedFocus && !picker.busy)
            picker.dismiss()
    }

    Connections {
        target: root.picker
        function onOpened(configure) {
            root.receivedFocus = root.active
            root.settingsOnly = configure
            root.stopRecording()
            imeCommitGuard.stop()
            root.catalogQuery = ""
            query.clear()
            root.showingSettings = configure
            if (configure) gear.forceActiveFocus()
            else query.forceActiveFocus()
        }
        function onResultsChanged() {
            root.selectedInstance = -1
            if (results.currentIndex >= results.count || results.currentIndex < 0)
                results.currentIndex = results.count > 0 ? 0 : -1
        }
    }

    function moveSelection(delta) {
        if (!results.count) return
        var current = layerMode ? selectedInstance : results.currentIndex
        selectResult(Math.max(0, Math.min(results.count - 1, current + delta)))
        results.positionViewAtIndex(results.currentIndex, ListView.Contain)
    }

    function selectResult(index) {
        results.currentIndex = index
        if (layerMode) {
            selectedInstance = index
            results.forceActiveFocus()
        }
    }

    function stopRecording() {
        recordingHotkey = false
        hotkeyError = ""
        hotkeyButton.pendingKey = 0
    }

    function closeSettings() {
        stopRecording()
        if (settingsOnly) {
            picker.dismiss()
        } else {
            showingSettings = false
            query.forceActiveFocus()
        }
    }

    function applyCurrent() {
        var effect = picker.results[results.currentIndex]
        if (!showingSettings && !layerMode && effect && picker.canApply)
            picker.apply(effect.match)
    }

    function removeCurrent() {
        if (!showingSettings && layerMode && selectedInstance >= 0 && picker.canApply)
            picker.removeEffect(selectedInstance)
    }

    component IconButton: Controls.Button {
        id: iconButton
        property string hint
        implicitWidth: 32
        implicitHeight: 32
        horizontalPadding: 6
        quiet: true
        primary: checked
        Accessible.name: hint
        Basic.ToolTip {
            parent: iconButton
            visible: root.active && (iconButton.hovered || iconButton.visualFocus) && text !== ""
            delay: 500
            margins: 5
            padding: 7
            width: Math.min(implicitWidth, root.width - root.inset * 2)
            text: iconButton.hint
            contentItem: Text {
                text: iconButton.hint
                color: Theme.textPrimary
                font.family: Theme.fontFamily
                font.pixelSize: Theme.fontSmall
                wrapMode: Text.Wrap
            }
            background: Rectangle {
                color: Theme.bgElevated
                border.color: Theme.controlStroke
                radius: Theme.radiusControl
            }
        }
    }

    component FavoriteButton: IconButton {
        id: star
        property bool starred
        primary: false
        text: starred ? "★" : "☆"
        font.pixelSize: starred ? 18 : 16
        contentItem: Text {
            text: star.text
            font: star.font
            color: star.starred ? root.favoriteInk : Theme.textSecondary
            horizontalAlignment: Text.AlignHCenter
            verticalAlignment: Text.AlignVCenter
        }
    }

    Shortcut {
        sequence: "Escape"
        enabled: root.visible && !root.recordingHotkey && !query.inputMethodComposing && !imeCommitGuard.running
        onActivated: {
            if (root.showingSettings) root.closeSettings()
            else root.picker.dismiss()
        }
    }

    Rectangle {
        objectName: "quickEffectSurface"
        anchors.fill: parent
        color: root.popupFill
        border.color: Theme.controlStroke
        radius: Theme.radiusDialog
    }

    ColumnLayout {
        id: content
        anchors.top: parent.top
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.margins: root.inset
        spacing: 6

        RowLayout {
            id: header
            Layout.fillWidth: true
            spacing: 6

            Basic.TextField {
                id: query
                objectName: "quickEffectQuery"
                visible: !root.showingSettings
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                implicitHeight: 38
                leftPadding: 30
                rightPadding: clearQuery.visible ? 32 : 8
                selectByMouse: true
                font.family: Theme.fontFamily
                font.pixelSize: Math.max(14, Theme.fontBody)
                color: Theme.textPrimary
                placeholderTextColor: Theme.textSecondary
                placeholderText: root.layerMode ? "搜索图层中的效果" : "搜索效果、套装或拼音首字母"
                Accessible.name: root.layerMode ? "搜索图层中的效果" : "搜索效果"
                background: Rectangle {
                    radius: Theme.radiusCard
                    color: Theme.dark ? "#131515" : Theme.bgBase
                    border.color: query.activeFocus ? Theme.focusRing : Theme.controlStroke
                    border.width: query.activeFocus ? 2 : 1
                }

                Text {
                    anchors.left: parent.left
                    anchors.leftMargin: 10
                    anchors.verticalCenter: parent.verticalCenter
                    text: "\uE721"
                    color: Theme.textSecondary
                    font.family: Theme.iconFamily
                    font.pixelSize: 12
                    Accessible.ignored: true
                }

                IconButton {
                    id: clearQuery
                    anchors.right: parent.right
                    anchors.rightMargin: 3
                    anchors.verticalCenter: parent.verticalCenter
                    width: 26
                    height: 27
                    visible: query.text.length > 0
                    symbol: "\uE711"
                    hint: "清空搜索"
                    onClicked: {
                        query.clear()
                        query.forceActiveFocus()
                    }
                }

                onTextChanged: {
                    root.picker.search(text)
                    results.currentIndex = results.count > 0 ? 0 : -1
                }
                onInputMethodComposingChanged: {
                    if (!inputMethodComposing)
                        imeCommitGuard.restart()
                }
                Keys.priority: Keys.BeforeItem
                Keys.onPressed: function(event) {
                    if (query.inputMethodComposing)
                        return
                    if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
                        event.accepted = true
                        if (!event.isAutoRepeat && !imeCommitGuard.running)
                            root.applyCurrent()
                    } else if (event.key === Qt.Key_Down || event.key === Qt.Key_Up) {
                        event.accepted = true
                        root.moveSelection(event.key === Qt.Key_Down ? 1 : -1)
                    }
                }
                Keys.onReleased: function(event) {
                    if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter)
                        imeCommitGuard.stop()
                }
            }

            Text {
                visible: root.showingSettings
                Layout.fillWidth: true
                Layout.leftMargin: 3
                text: "快速找效果设置"
                font.family: Theme.fontFamily
                font.pixelSize: Theme.fontTitle
                font.weight: Font.DemiBold
                color: Theme.textPrimary
            }

        }

        ColumnLayout {
            objectName: "quickEffectSettings"
            Layout.fillWidth: true
            visible: root.showingSettings
            spacing: 6

            Rectangle {
                Layout.fillWidth: true
                implicitHeight: 1
                color: Theme.border
            }

            RowLayout {
                Layout.fillWidth: true
                Layout.leftMargin: 3
                spacing: 6

                Text {
                    Layout.fillWidth: true
                    text: "快捷键"
                    color: Theme.textPrimary
                    font.family: Theme.fontFamily
                    font.pixelSize: Theme.fontBody
                }

                Controls.Button {
                    id: hotkeyButton
                    objectName: "quickEffectHotkey"
                    property int pendingKey: 0
                    property int pendingModifiers: 0
                    text: root.recordingHotkey ? "按下快捷键…" : root.picker.hotkey
                    primary: root.recordingHotkey
                    Accessible.name: "修改快速找效果快捷键"
                    onClicked: {
                        if (root.recordingHotkey) root.stopRecording()
                        else {
                            root.recordingHotkey = true
                            forceActiveFocus(Qt.TabFocusReason)
                        }
                    }
                    onActiveFocusChanged: if (!activeFocus && root.recordingHotkey) root.stopRecording()
                    Keys.priority: Keys.BeforeItem
                    Keys.onShortcutOverride: function(event) {
                        if (root.recordingHotkey)
                            event.accepted = true
                    }
                    Keys.onPressed: function(event) {
                        if (!root.recordingHotkey) return
                        event.accepted = true
                        if (event.isAutoRepeat) return
                        if (event.key === Qt.Key_Escape) {
                            root.stopRecording()
                            return
                        }
                        if (pendingKey || event.key === Qt.Key_Control || event.key === Qt.Key_Alt
                                || event.key === Qt.Key_Shift || event.key === Qt.Key_Meta || event.key === Qt.Key_AltGr)
                            return
                        pendingKey = event.key
                        pendingModifiers = event.modifiers
                    }
                    Keys.onReleased: function(event) {
                        if (!root.recordingHotkey) return
                        event.accepted = true
                        if (!pendingKey || event.key !== pendingKey || event.isAutoRepeat) return
                        root.hotkeyError = root.picker.recordHotkey(pendingKey, pendingModifiers)
                        pendingKey = 0
                        if (!root.hotkeyError)
                            root.stopRecording()
                    }
                }
            }

            Text {
                Layout.fillWidth: true
                Layout.leftMargin: 3
                visible: text !== ""
                text: root.recordingHotkey ? (root.hotkeyError || "按下要用的键，松开即保存。Esc 取消。")
                                          : root.picker.hotkeyConflict ? "这个快捷键已被占用，请重新设置。" : ""
                color: root.hotkeyError || (!root.recordingHotkey && root.picker.hotkeyConflict)
                       ? Theme.danger : Theme.textSecondary
                wrapMode: Text.Wrap
                font.family: Theme.fontFamily
                font.pixelSize: Theme.fontSmall
            }

            GridLayout {
                Layout.fillWidth: true
                Layout.leftMargin: 3
                columns: 2
                columnSpacing: 12
                rowSpacing: 6

                Text {
                    text: "主题"
                    color: Theme.textPrimary
                    font.family: Theme.fontFamily
                    font.pixelSize: Theme.fontBody
                }
                Controls.Segmented {
                    objectName: "quickEffectTheme"
                    Accessible.name: "快速找效果主题"
                    current: root.picker.themeMode
                    options: [{ key: "dark", label: "深色" }, { key: "light", label: "浅色" }]
                    onPicked: key => root.picker.setThemeMode(key)
                }

                Text {
                    text: "强调色"
                    color: Theme.textPrimary
                    font.family: Theme.fontFamily
                    font.pixelSize: Theme.fontBody
                }
                Controls.Segmented {
                    objectName: "quickEffectAccent"
                    Accessible.name: "快速找效果强调色"
                    current: root.picker.accentKey
                    options: [
                        { key: "blue",   label: "群青" },
                        { key: "violet", label: "紫罗兰" },
                        { key: "teal",   label: "青碧" },
                        { key: "amber",  label: "琥珀" },
                        { key: "rose",   label: "玫瑰" },
                        { key: "slate",  label: "石板" }
                    ]
                    onPicked: key => root.picker.setAccentKey(key)
                }
            }

            Controls.Toggle {
                objectName: "quickEffectSelectedOnlyToggle"
                label: "只看已选插件"
                checked: root.picker.selectedOnly
                onToggled: nextState => root.picker.setSelectedOnly(nextState)
            }
        }

        ListView {
            id: results
            objectName: "quickEffectResults"
            Layout.fillWidth: true
            Layout.preferredHeight: Math.min(root.resultLimit, results.count * root.resultHeight
                                                + root.sectionCount * root.sectionHeight)
            visible: !root.showingSettings && count > 0 && root.resultLimit > 0
            clip: true
            model: root.picker.results
            onCountChanged: {
                if (currentIndex < 0 && count > 0)
                    currentIndex = 0
            }
            keyNavigationEnabled: false
            boundsBehavior: Flickable.StopAtBounds
            Basic.ScrollBar.vertical: Basic.ScrollBar { id: resultScroll }

            Keys.onPressed: function(event) {
                if (!root.layerMode || event.modifiers !== Qt.NoModifier)
                    return
                if (event.key === Qt.Key_Up || event.key === Qt.Key_Down) {
                    event.accepted = true
                    root.moveSelection(event.key === Qt.Key_Down ? 1 : -1)
                } else if (event.key === Qt.Key_Backspace) {
                    event.accepted = true
                    if (!event.isAutoRepeat)
                        root.removeCurrent()
                }
            }

            delegate: Item {
                id: row
                required property var modelData
                required property int index
                readonly property string groupTitle: (index === 0 || root.picker.results[index - 1]?.group !== modelData.group)
                                                     ? modelData.group : ""
                readonly property bool englishPrimary: !root.layerMode && root.picker.englishFirst
                readonly property string primaryTitle: englishPrimary ? modelData.en || modelData.zh
                                                                      : modelData.zh || modelData.en
                readonly property string secondaryTitle: modelData.zh && modelData.en
                                                         && modelData.zh !== modelData.en
                                                         ? (englishPrimary ? modelData.zh : modelData.en) : ""
                readonly property string versionLabel: modelData.versionLabel || ""
                readonly property bool selected: root.layerMode ? root.selectedInstance === index : ListView.isCurrentItem
                width: results.width - (results.contentHeight > results.height ? resultScroll.width : 0)
                height: root.resultHeight + (groupTitle ? root.sectionHeight : 0)

                Text {
                    visible: row.groupTitle !== ""
                    x: 7
                    width: parent.width - 14
                    height: root.sectionHeight
                    verticalAlignment: Text.AlignVCenter
                    text: row.groupTitle
                    color: root.groupInk
                    font.family: Theme.fontFamily
                    font.pixelSize: Theme.fontSmall + 1
                    font.weight: Font.DemiBold
                    elide: Text.ElideRight
                }

                Rectangle {
                    objectName: "quickEffectResultRow"
                    anchors.bottom: parent.bottom
                    width: parent.width
                    height: root.resultHeight - 2
                    radius: Theme.radiusControl
                    color: row.selected ? Theme.accentSoft
                                        : hovered.hovered ? Theme.bgHover : "transparent"
                    Accessible.role: Accessible.ListItem
                    Accessible.name: [row.primaryTitle, row.versionLabel, row.secondaryTitle,
                                      row.modelData.detail].filter(Boolean).join("，")
                    Accessible.selected: row.selected

                    HoverHandler { id: hovered }
                    TapHandler {
                        onTapped: {
                            root.selectResult(row.index)
                            if (!root.layerMode)
                                query.forceActiveFocus()
                        }
                        onDoubleTapped: root.applyCurrent()
                    }

                    Rectangle {
                        visible: row.selected
                        anchors.left: parent.left
                        anchors.verticalCenter: parent.verticalCenter
                        width: 2
                        height: 22
                        radius: 1
                        color: Theme.accent
                    }

                    RowLayout {
                        anchors.fill: parent
                        anchors.leftMargin: 9
                        anchors.rightMargin: 3
                        spacing: 5

                        ColumnLayout {
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            spacing: 2

                            RowLayout {
                                id: effectNames
                                Layout.fillWidth: true
                                spacing: 8

                                Text {
                                    objectName: "quickEffectResultTitle"
                                    Layout.fillWidth: !row.secondaryTitle && !row.versionLabel
                                    Layout.maximumWidth: row.secondaryTitle ? effectNames.width * 0.60
                                        : row.versionLabel ? Math.max(0, effectNames.width - versionText.implicitWidth - effectNames.spacing)
                                                           : Number.POSITIVE_INFINITY
                                    Layout.minimumWidth: 0
                                    text: row.primaryTitle
                                    color: Theme.textPrimary
                                    font.family: Theme.fontFamily
                                    font.pixelSize: Theme.fontBody + 1
                                    font.weight: Font.DemiBold
                                    elide: Text.ElideRight
                                }

                                Text {
                                    id: versionText
                                    objectName: "quickEffectResultVersion"
                                    visible: row.versionLabel !== ""
                                    Layout.minimumWidth: implicitWidth
                                    text: row.versionLabel
                                    color: root.groupInk
                                    font.family: Theme.fontFamily
                                    font.pixelSize: Theme.fontSmall
                                    font.weight: Font.DemiBold
                                }

                                Text {
                                    objectName: "quickEffectResultSubtitle"
                                    visible: row.secondaryTitle !== ""
                                    Layout.fillWidth: true
                                    Layout.minimumWidth: 0
                                    text: row.secondaryTitle
                                    color: root.secondaryNameInk
                                    font.family: Theme.fontFamily
                                    font.pixelSize: Theme.fontSmall
                                    font.weight: Font.Medium
                                    elide: Text.ElideRight
                                }
                            }

                            Text {
                                objectName: "quickEffectResultDetail"
                                Layout.fillWidth: true
                                Layout.minimumWidth: 0
                                text: row.modelData.detail
                                color: root.detailInk
                                font.family: Theme.fontFamily
                                font.pixelSize: Theme.fontSmall
                                elide: Text.ElideRight
                            }
                        }

                        FavoriteButton {
                            objectName: "quickEffectResultFavorite"
                            visible: !root.layerMode
                            starred: row.modelData.favorite
                            hint: (row.modelData.favorite ? "取消收藏 " : "收藏 ")
                                  + [row.primaryTitle, row.versionLabel].filter(Boolean).join(" ")
                            onClicked: {
                                root.picker.toggleFavorite(row.modelData.match)
                                query.forceActiveFocus()
                            }
                        }
                    }
                }
            }
        }

        Text {
            id: statusLine
            Layout.fillWidth: true
            Layout.leftMargin: 4
            Layout.minimumWidth: 0
            visible: !root.showingSettings && text !== ""
            text: root.picker.busy || root.picker.error ? root.picker.status
                  : !root.picker.canApply ? root.picker.status
                  : root.layerMode ? (results.count ? "" : query.text.trim()
                    ? "图层中没有匹配的效果" : "选中的图层没有效果")
                  : !results.count && root.picker.favoritesOnly
                    ? (query.text.trim() ? "收藏中没有匹配的效果" : "还没有收藏的效果")
                  : query.text.trim() && !results.count ? "没有找到匹配的效果" : ""
            color: root.picker.error ? Theme.danger : Theme.textSecondary
            font.family: Theme.fontFamily
            font.pixelSize: Theme.fontSmall
            wrapMode: Text.Wrap
        }

        RowLayout {
            id: toolbar
            Layout.fillWidth: true
            spacing: 3

            IconButton {
                objectName: "quickEffectOrderButton"
                implicitWidth: 56
                visible: !root.showingSettings && !root.layerMode
                text: root.picker.englishFirst ? "英 / 中" : "中 / 英"
                font.pixelSize: Theme.fontSmall
                hint: root.picker.englishFirst ? "切换为中文在前" : "切换为英文在前"
                onClicked: {
                    root.picker.setEnglishFirst(!root.picker.englishFirst)
                    query.forceActiveFocus()
                }
            }

            FavoriteButton {
                objectName: "quickEffectFavoritesFilter"
                visible: !root.showingSettings && !root.layerMode
                starred: root.picker.favoritesOnly
                hint: "只看收藏"
                checkable: true
                checked: root.picker.favoritesOnly
                onClicked: {
                    root.picker.setFavoritesOnly(checked)
                    query.forceActiveFocus()
                }
            }

            IconButton {
                objectName: "quickEffectSelectedFilter"
                visible: !root.showingSettings && !root.layerMode
                symbol: "\uE71C"
                hint: "只看已选插件"
                checkable: true
                checked: root.picker.selectedOnly
                onClicked: {
                    root.picker.setSelectedOnly(checked)
                    query.forceActiveFocus()
                }
            }

            IconButton {
                objectName: "quickEffectLayerEffects"
                visible: !root.showingSettings
                enabledButton: !root.picker.busy && (root.layerMode || root.picker.canApply)
                implicitWidth: 65
                text: "图层效果"
                font.pixelSize: Theme.fontSmall
                hint: root.layerMode ? "返回搜索效果" : "查看选中图层的效果"
                checkable: true
                checked: root.layerMode
                onClicked: {
                    if (checked) root.catalogQuery = query.text
                    root.picker.setLayerEffects(checked)
                    query.text = checked ? "" : root.catalogQuery
                    query.forceActiveFocus()
                }
            }

            IconButton {
                id: gear
                objectName: "quickEffectSettingsButton"
                symbol: root.showingSettings ? "\uE72B" : "\uE713"
                hint: root.showingSettings ? (root.settingsOnly ? "关闭设置" : "返回搜索") : "快速找效果设置"
                onClicked: {
                    if (root.showingSettings)
                        root.closeSettings()
                    else
                        root.showingSettings = true
                }
            }

            Text {
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                text: !root.showingSettings && root.picker.canApply && !root.picker.error ? root.picker.status : ""
                horizontalAlignment: Text.AlignRight
                elide: Text.ElideRight
                color: Theme.textSecondary
                font.family: Theme.fontFamily
                font.pixelSize: Theme.fontSmall
            }
            Controls.Button {
                objectName: "quickEffectApplyButton"
                visible: !root.showingSettings && results.count > 0 && root.picker.canApply
                text: root.layerMode ? "删除  ⌫" : "添加  ↵"
                quiet: true
                implicitHeight: 32
                horizontalPadding: 8
                enabledButton: root.layerMode ? root.selectedInstance >= 0 : results.currentIndex >= 0
                Accessible.name: root.layerMode ? "删除选中的效果" : "添加到选中图层"
                onClicked: {
                    if (root.layerMode) root.removeCurrent()
                    else root.applyCurrent()
                }
            }
        }
    }
}
