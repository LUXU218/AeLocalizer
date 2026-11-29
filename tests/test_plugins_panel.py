import os
from pathlib import Path
import unittest

from PySide6.QtCore import QObject, QPointF, Property, QUrl, Qt, Slot
from PySide6.QtGui import QGuiApplication
from PySide6.QtQml import QQmlComponent, QQmlEngine
from PySide6.QtQuick import QQuickItem, QQuickWindow
from PySide6.QtTest import QTest

from app.groupmodel import GroupListModel


class PluginPanelBackend(QObject):
    selectedCount = Property(int, lambda self: 1, constant=True)
    selectedFiles = Property(int, lambda self: 2, constant=True)
    dictCount = Property(int, lambda self: 10, constant=True)
    groupModel = Property(QObject, lambda self: self.model, constant=True)

    def __init__(self):
        super().__init__()
        self.actions = []
        self.model = GroupListModel(self)
        self.model.setGroups([
            {"id": str(i), "label": "Continuum (478 个效果)", "vendor": "Boris FX",
             "files": 2, "selected": i == 0}
            for i in range(24)
        ])

    @Slot(str)
    def toggleGroup(self, group_id):
        self.actions.append(("toggle", group_id))

    @Slot()
    def selectAll(self):
        self.actions.append(("third-party",))

    @Slot()
    def selectNone(self):
        self.actions.append(("clear",))


class PluginPanelLayoutTest(unittest.TestCase):
    def test_search_and_bulk_actions_fit_the_sidebar_at_narrow_widths(self):
        os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
        app = QGuiApplication.instance() or QGuiApplication([])
        engine = QQmlEngine()
        qml = Path(__file__).resolve().parents[1] / "app/qml"
        engine.addImportPath(str(qml))
        component = QQmlComponent(engine, QUrl.fromLocalFile(str(qml / "components/PluginsPanel.qml")))
        backend = PluginPanelBackend()
        panel = component.createWithInitialProperties({"backend": backend})
        self.assertIsNotNone(panel, component.errorString())
        window = QQuickWindow()
        window.resize(350, 480)
        panel.setParentItem(window.contentItem())
        panel.setHeight(460)
        window.show()
        self.addCleanup(window.hide)

        def click(control, x=None):
            point = QPointF(control.width() / 2 if x is None else x, control.height() / 2)
            QTest.mouseClick(window, Qt.LeftButton, Qt.NoModifier, control.mapToScene(point).toPoint())

        search = panel.findChild(QQuickItem, "pluginSearch")
        bulk = panel.findChild(QQuickItem, "pluginBulkActions")
        groups = panel.findChild(QQuickItem, "pluginChecklist")
        scrollbar = next(item for item in groups.childItems() if item.property("orientation") == Qt.Vertical)
        for width in (218, 144):
            with self.subTest(width=width):
                panel.setWidth(width)
                QTest.qWait(30)
                self.assertLessEqual(search.x() + search.width(), width + 1)
                self.assertLessEqual(bulk.x() + bulk.width(), width + 1)
                buttons = [item for item in bulk.childItems() if item.property("text")]
                self.assertEqual([button.property("text") for button in buttons], ["全选第三方", "清空"])
                self.assertTrue(all(button.x() + button.width() <= bulk.width() + 1 for button in buttons))
                self.assertGreaterEqual(groups.y() + 1, bulk.y() + bulk.height())
                self.assertEqual(len({button.y() for button in buttons}), 1)
                row = next(item for item in groups.property("contentItem").childItems() if item.property("text"))
                self.assertIsNone(row.findChild(QQuickItem, "pluginSuiteAction"))
                self.assertEqual(row.property("rightPadding"), row.property("leftPadding") + scrollbar.width())

        click(buttons[0])
        click(row, row.width() - row.property("rightPadding") - 1)
        click(buttons[1])
        self.assertEqual(backend.actions, [("third-party",), ("toggle", "0"), ("clear",)])
