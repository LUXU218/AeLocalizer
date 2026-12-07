"""AE foreground shortcut and independently loaded effect picker."""
import ctypes
from ctypes import POINTER, byref, create_unicode_buffer, wintypes
from dataclasses import dataclass, replace
from math import ceil
from pathlib import Path
import re
import threading
from types import SimpleNamespace

from PySide6.QtCore import (
    QAbstractNativeEventFilter, QObject, QPoint, QRect, Property, QSettings, QTimer, QUrl, Qt, Signal, Slot,
)
from PySide6.QtGui import QCursor, QKeySequence
from PySide6.QtQml import QQmlApplicationEngine

from core import paramnative, proc
from core.effect_search import EffectSearchIndex, find_effects, index_catalog, inventory_metadata
from core.auto_translation import host_key, parameter_terms


DEFAULT_HOTKEY = "Ctrl+Alt+Space"
DEFAULT_THEME_MODE = "dark"
DEFAULT_ACCENT_KEY = "blue"
_THEME_MODES = ("dark", "light")
_ACCENT_KEYS = ("blue", "violet", "teal", "amber", "rose", "slate")
_MODIFIERS = {"Alt": 1, "Ctrl": 2, "Shift": 4, "Meta": 8}
_QT_MODIFIERS = (Qt.AltModifier | Qt.ControlModifier | Qt.ShiftModifier | Qt.MetaModifier).value
_KEYS = {
    "Space": 0x20, "Tab": 0x09, "Return": 0x0D, "Enter": 0x0D, "Backspace": 0x08,
    "Ins": 0x2D, "Del": 0x2E, "Home": 0x24, "End": 0x23, "Pgup": 0x21, "Pgdown": 0x22,
    "Left": 0x25, "Up": 0x26, "Right": 0x27, "Down": 0x28,
    **{f"F{i}": 0x6F + i for i in range(1, 25)},
}


def parse_hotkey(text):
    parts = [part.strip() for part in text.split("+")]
    modifiers = [part.title() for part in parts[:-1]]
    key = parts[-1].title()
    if len(key) == 1:
        key = key.upper()
    if not set(modifiers) <= _MODIFIERS.keys() or len(set(modifiers)) != len(modifiers):
        raise ValueError("无法识别这个快捷键组合，请再按一次")
    vk = ord(key) if re.fullmatch("[A-Z0-9]", key) else _KEYS.get(key)
    if vk is None:
        raise ValueError("这个键暂不能用作快捷键，请试试字母、数字、空格或功能键")
    return sum(_MODIFIERS[modifier] for modifier in modifiers), vk


def popup_position(anchor, width, minimum_height, work_area):
    """Place the search bar below the pointer and reserve a usable minimum height."""
    gap = 10
    left = work_area.x()
    right = left + work_area.width()
    last_left = max(left, right - width)
    after = anchor.x() + gap
    before = anchor.x() - width - gap
    if after <= last_left:
        x = max(left, after)
    elif before >= left:
        x = min(before, last_left)
    else:
        x = last_left if anchor.x() - left > right - anchor.x() else left

    top = work_area.y()
    last_top = max(top, top + work_area.height() - ceil(minimum_height))
    return QPoint(x, min(max(top, anchor.y() + gap), last_top))


class ForegroundHotkey(QAbstractNativeEventFilter):
    MESSAGE = 0x0312
    ID = 0x32A1

    def __init__(self, controller):
        super().__init__()
        self.controller = controller
        self.user = ctypes.WinDLL("user32", use_last_error=True)
        self.user.GetForegroundWindow.restype = wintypes.HWND
        self.user.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, wintypes.INT]
        self.user.GetWindowThreadProcessId.argtypes = [wintypes.HWND, POINTER(wintypes.DWORD)]
        self.user.RegisterHotKey.argtypes = [wintypes.HWND, wintypes.INT, wintypes.UINT, wintypes.UINT]
        self.user.UnregisterHotKey.argtypes = [wintypes.HWND, wintypes.INT]
        self.user.SetForegroundWindow.argtypes = [wintypes.HWND]
        self.registered = False
        self.last_target = None

    def target(self, hwnd=None):
        if hwnd is None:
            hwnd = self.user.GetForegroundWindow()
        if not hwnd:
            return None
        name = create_unicode_buffer(256)
        self.user.GetClassNameW(hwnd, name, len(name))
        if not name.value.startswith("AE_CApplication_"):
            return None
        pid = wintypes.DWORD()
        self.user.GetWindowThreadProcessId(hwnd, byref(pid))
        return (pid.value, hwnd) if pid.value else None

    def sync(self):
        target = self.target()
        if target == self.last_target:
            return
        self.unregister()
        self.last_target = target
        if target:
            mods, key = parse_hotkey(self.controller.hotkey)
            self.registered = bool(self.user.RegisterHotKey(None, self.ID, mods | 0x4000, key))
            self.controller.set_hotkey_conflict(not self.registered)

    def unregister(self):
        if self.registered:
            self.user.UnregisterHotKey(None, self.ID)
            self.registered = False

    def change(self, text):
        mods, key = parse_hotkey(text)
        self.unregister()
        if not self.user.RegisterHotKey(None, self.ID, mods | 0x4000, key):
            self.last_target = None
            self.sync()
            raise ValueError("这个快捷键已被 Windows 或其他应用占用")
        self.user.UnregisterHotKey(None, self.ID)
        self.last_target = None

    def nativeEventFilter(self, event_type, message):
        if event_type in (b"windows_dispatcher_MSG", b"windows_generic_MSG"):
            event = wintypes.MSG.from_address(int(message))
            if event.message == self.MESSAGE and event.wParam == self.ID:
                target = self.target()
                if target is not None:
                    self.controller.show(*target)
                return True, 0
        return False, 0


def _run_picker_bridge(process, hwnd, operations, **options):
    return paramnative.run_native(process, operations, timeout=10, editor_hwnd=hwnd, **options)


@dataclass(frozen=True)
class Session:
    pid: int
    hwnd: int
    identity: dict
    profile: object
    project_token: str
    selection: dict
    instances: tuple = ()


def read_session(pid, hwnd, root):
    with proc.Process(pid) as process:
        if proc.main_window(pid) != hwnd:
            raise RuntimeError("AE 编辑窗口已变化，请重新打开快速找效果")
        profile = SimpleNamespace(version=proc.file_version(process.image))
        result = _run_picker_bridge(process, hwnd, [], action="effectSearch", profile=profile, data_root=root)
        if result.get("error"):
            raise RuntimeError(result["error"])
        if not result.get("projectToken") or not isinstance(result.get("selectionSnapshot"), dict):
            raise RuntimeError("AE 没有返回可核对的工程和图层")
        return (Session(pid, hwnd, paramnative.target(process), profile, result["projectToken"],
                        result["selectionSnapshot"], tuple(result.get("instances", []))), result.get("effects", []))


@dataclass(frozen=True)
class AddedEffect:
    match: str
    epoch: int | None = None
    host: tuple | None = None
    request_id: str = ""
    terms: tuple = ()


def _check_session_host(process, session):
    if not paramnative.same_identity(paramnative.target(process), session.identity):
        raise RuntimeError("AE 已重启，请重新打开快速找效果")
    if proc.main_window(session.pid) != session.hwnd:
        raise RuntimeError("AE 编辑窗口已变化，请重新打开快速找效果")


def apply_effect(session, match, root, epoch=None):
    with proc.Process(session.pid) as process:
        _check_session_host(process, session)
        try:
            capture_options = {"collect_added_parameters": True} if epoch is not None else {}
            result = _run_picker_bridge(process, session.hwnd, [match], action="applyEffect",
                                        profile=session.profile, data_root=root,
                                        project_token=session.project_token,
                                        selection_snapshot=session.selection, **capture_options)
        except TimeoutError as exc:
            raise RuntimeError("AE 添加效果的回执超时，请先查看 AE 中的效果控件再重试") from exc
        if result.get("rollbackFailed"):
            raise RuntimeError("部分图层的效果未能撤回，请在 AE 中检查或撤销本次添加")
        if result.get("error"):
            raise RuntimeError(result["error"])
        expected = len(session.selection["layers"])
        if not expected or result.get("changed") != expected:
            raise RuntimeError("AE 没有确认全部图层已添加效果，请查看效果控件")
        rows = result.get("parameters")
        if epoch is not None and isinstance(rows, list):
            host = host_key({"pid": process.pid, "creation_time": process.creation_time, "image": process.image})
            terms = tuple(parameter_terms(rows, expected_effect=match))
            return AddedEffect(match, epoch, host, result.get("requestId", ""), terms)
        return match


def remove_effect(session, selected, root):
    operation = {
        "layerIndex": selected["layerIndex"],
        "effectIndex": selected["effectIndex"],
        "stack": [{"matchName": row["matchName"], "name": row["name"]} for row in session.instances
                  if row["layerIndex"] == selected["layerIndex"]],
    }
    with proc.Process(session.pid) as process:
        _check_session_host(process, session)
        try:
            result = _run_picker_bridge(process, session.hwnd, [operation], action="removeEffect",
                                        profile=session.profile, data_root=root, project_token=session.project_token,
                                        selection_snapshot=session.selection)
        except TimeoutError as exc:
            raise RuntimeError("删除回执超时，请先在 AE 效果控件中确认结果") from exc
    if result.get("error"):
        raise RuntimeError(result["error"])
    if result.get("changed") != 1 or not isinstance(result.get("instances"), list):
        raise RuntimeError("AE 没有确认删除结果，请查看效果控件")
    return replace(session, instances=tuple(result["instances"]))


class EffectSearchWindow(QObject):
    resultsChanged = Signal()
    nameOrderChanged = Signal()
    colorsChanged = Signal()
    stateChanged = Signal()
    hotkeyChanged = Signal()
    opened = Signal(bool)
    completed = Signal(str, object, str)

    def __init__(self, app, backend, qml_dir, root, parent):
        super().__init__(parent)
        self.app, self.backend, self.qml_dir, self.root = app, backend, Path(qml_dir), root
        self.config = QSettings(str(Path(root) / "quick-effects.ini"), QSettings.IniFormat)
        self._hotkey = self.config.value("hotkey", DEFAULT_HOTKEY, str)
        try:
            parse_hotkey(self._hotkey)
        except ValueError:
            self._hotkey = DEFAULT_HOTKEY
        self._selected_only = self.config.value("selectedOnly", False, bool)
        self._favorites_only = self.config.value("favoritesOnly", False, bool)
        self._layer_effects = False
        self._english_first = self.config.value("englishFirst", False, bool)
        theme = self.config.value("themeMode", DEFAULT_THEME_MODE, str)
        accent = self.config.value("accentKey", DEFAULT_ACCENT_KEY, str)
        self._theme_mode = theme if theme in _THEME_MODES else DEFAULT_THEME_MODE
        self._accent_key = accent if accent in _ACCENT_KEYS else DEFAULT_ACCENT_KEY
        self.favorites = self.config.value("favorites", [], list)
        self.recent = self.config.value("recent", [], list)
        self.engine = self.window = None
        self._anchor = None
        self._work_area = QRect()
        self._hotkey_conflict = False
        self.completed.connect(self._finished)
        self._session = None
        self._host = None
        self._effects = []
        self._results = []
        self._query = ""
        self._status = ""
        self._error = False
        self._busy = ""
        self.hotkeys = ForegroundHotkey(self)
        self.app.installNativeEventFilter(self.hotkeys)
        self.app.aboutToQuit.connect(self._stop_hotkey)
        self.timer = QTimer(self, interval=125)
        self.timer.timeout.connect(self._sync_foreground)
        self.timer.start()

    @Property(str, notify=hotkeyChanged)
    def hotkey(self):
        return self._hotkey

    @Property(bool, notify=hotkeyChanged)
    def hotkeyConflict(self):
        return self._hotkey_conflict

    def set_hotkey_conflict(self, conflict):
        if self._hotkey_conflict != conflict:
            self._hotkey_conflict = conflict
            self.hotkeyChanged.emit()

    @Property(bool, notify=resultsChanged)
    def selectedOnly(self):
        return self._selected_only

    @Property(bool, notify=resultsChanged)
    def favoritesOnly(self):
        return self._favorites_only

    @Property(bool, notify=resultsChanged)
    def layerEffects(self):
        return self._layer_effects

    @Property(bool, notify=nameOrderChanged)
    def englishFirst(self):
        return self._english_first

    @Property(str, notify=colorsChanged)
    def themeMode(self):
        return self._theme_mode

    @Property(str, notify=colorsChanged)
    def accentKey(self):
        return self._accent_key

    @Property("QVariantList", notify=resultsChanged)
    def results(self):
        return self._results

    @Property(str, notify=stateChanged)
    def status(self):
        return self._status

    @Property(bool, notify=stateChanged)
    def error(self):
        return self._error

    @Property(bool, notify=stateChanged)
    def busy(self):
        return bool(self._busy)

    @Property(bool, notify=stateChanged)
    def canApply(self):
        return self._session is not None and bool(self._session.selection["layers"]) and not self._busy

    @property
    def applying(self):
        return self._busy in ("apply", "remove")

    @Slot(int, int, result=str)
    def recordHotkey(self, key, modifiers):
        if key == Qt.Key_Backtab.value:
            key = Qt.Key_Tab.value
            modifiers |= Qt.ShiftModifier.value
        sequence = QKeySequence(key | (modifiers & _QT_MODIFIERS))
        return self.setHotkey(sequence.toString(QKeySequence.PortableText))

    def setHotkey(self, text):
        try:
            if text == self._hotkey and not self.hotkeyConflict:
                return ""
            self.hotkeys.change(text)
        except ValueError as exc:
            return str(exc)
        self.config.setValue("hotkey", text)
        self.config.sync()
        if self.config.status() != QSettings.NoError:
            return "无法保存快捷键"
        self._hotkey = text
        self._hotkey_conflict = False
        self.hotkeyChanged.emit()
        self.hotkeys.sync()
        return ""

    @Slot(bool)
    def setSelectedOnly(self, value):
        self._selected_only = value
        self.config.setValue("selectedOnly", value)
        self._refresh()

    @Slot(bool)
    def setFavoritesOnly(self, value):
        if self._favorites_only != value:
            self._favorites_only = value
            self.config.setValue("favoritesOnly", value)
            self._refresh()

    @Slot(bool)
    def setLayerEffects(self, value):
        if not self.busy and self._layer_effects != value:
            self._layer_effects = value
            self._refresh()
            if self._session:
                self._set_selection_status()

    @Slot(bool)
    def setEnglishFirst(self, value):
        if self._english_first != value:
            self._english_first = value
            self.config.setValue("englishFirst", value)
            self.nameOrderChanged.emit()

    @Slot(str)
    def setThemeMode(self, value):
        if value in _THEME_MODES and value != self._theme_mode:
            self._theme_mode = value
            self.config.setValue("themeMode", value)
            self.colorsChanged.emit()

    @Slot(str)
    def setAccentKey(self, value):
        if value in _ACCENT_KEYS and value != self._accent_key:
            self._accent_key = value
            self.config.setValue("accentKey", value)
            self.colorsChanged.emit()

    @Slot(str)
    def search(self, text):
        self._query = text
        self._refresh()

    @Slot(str)
    def toggleFavorite(self, match):
        if self._layer_effects or not any(row["match"] == match for row in self._results):
            return
        if match in self.favorites:
            self.favorites.remove(match)
        else:
            self.favorites.insert(0, match)
        self.config.setValue("favorites", self.favorites)
        self._refresh()

    def _refresh(self):
        if self._layer_effects:
            self._results = self._layer_results()
        else:
            favorites = set(self.favorites)
            picks = find_effects(self._effects, self._query, self._selected_only, self.favorites, self.recent,
                                 favorites_only=self._favorites_only)
            self._results = [{"match": effect.match, "en": effect.english, "zh": effect.chinese,
                              "detail": effect.detail, "group": section, "versionLabel": effect.version_label,
                              "favorite": effect.match in favorites} for effect, section in picks]
        self.resultsChanged.emit()

    def _layer_results(self):
        if self._session is None:
            return []
        query = self._query.strip().casefold()
        catalog = {effect.match: effect for effect in self._effects}
        rows = []
        for index, instance in enumerate(self._session.instances):
            name = instance["name"].strip()
            effect = catalog.get(instance["matchName"])
            names = (name, effect.english, effect.chinese) if effect else (name,)
            if not any(query in label.casefold() for label in names):
                continue
            secondary = next((label for label in names[1:] if label and label != name), "")
            version = effect.version_label if effect and effect.version_label not in name else ""
            rows.append({"instance": index, "zh": name, "en": secondary, "favorite": False,
                         "group": f'图层 {instance["layerIndex"]} · {instance["layerName"]}',
                         "detail": f'第 {instance["effectIndex"]} 个效果',
                         "versionLabel": version})
        return rows

    def _set_status(self, text, error=False):
        self._status = text
        self._error = error
        self.stateChanged.emit()

    def _set_selection_status(self):
        count = len(self._session.selection["layers"])
        self._set_status(f"已选中 {count} 个图层" if count else "请先在 AE 中选中图层，再重新打开快速找效果。")

    def _load_window(self):
        engine = QQmlApplicationEngine(self)
        engine.addImportPath(str(self.qml_dir))
        engine.setInitialProperties({"picker": self, "backend": self.backend})
        engine.load(QUrl.fromLocalFile(str(self.qml_dir / "EffectSearch.qml")))
        if not engine.rootObjects():
            engine.deleteLater()
            return False
        self.engine, self.window = engine, engine.rootObjects()[0]
        self.window.widthChanged.connect(self._place_window)
        self.window.minimumPopupHeightChanged.connect(self._place_window)
        return True

    def _place_window(self):
        if self._anchor is not None and self._work_area.isValid():
            minimum_height = self.window.property("minimumPopupHeight")
            position = popup_position(self._anchor, self.window.width(), minimum_height, self._work_area)
            self.window.setProperty("availableHeight", self._work_area.bottom() + 1 - position.y())
            self.window.setPosition(position)

    def show(self, pid=0, hwnd=0, *, settings=False):
        if self.busy:
            return
        anchor = QCursor.pos()
        if self.window is None and not self._load_window():
            self.backend.toast.emit("error", "无法打开快速找效果窗口")
            return
        self._anchor = anchor
        screen = self.app.screenAt(anchor) or self.app.primaryScreen()
        if screen:
            self._work_area = screen.availableGeometry().adjusted(6, 6, -6, -6)
            self.window.setScreen(screen)
            self.window.setProperty("workArea", self._work_area)
        self._session = None
        self._layer_effects = False
        self._host = (pid, hwnd) if pid else None
        self._query = ""
        self._effects = []
        self._refresh()
        if self._host:
            self._start("load", read_session, pid, hwnd, self.root)
            self._set_status("正在读取当前 AE 的效果和选中图层…")
        else:
            self._set_status("切到 AE 后按快捷键搜索效果。")
        self.opened.emit(settings)
        self._place_window()
        self.window.show()
        self.window.raise_()
        self.window.requestActivate()

    @Slot()
    def dismiss(self):
        if self.window and self.window.isVisible():
            owns_focus = self.hotkeys.user.GetForegroundWindow() == int(self.window.winId())
            self.window.hide()
            if owns_focus and self._host:
                self.hotkeys.user.SetForegroundWindow(self._host[1])

    def _sync_foreground(self):
        self.hotkeys.sync()
        if self.busy:
            self._check_relay_focus(restore=False)

    def _check_relay_focus(self, *, restore):
        if not self.window or not self.window.isVisible():
            return
        foreground = self.hotkeys.user.GetForegroundWindow()
        if foreground == int(self.window.winId()):
            return
        # The script relay can activate AE. Keep the picker for that editor only,
        # including while Qt is already inactive and cannot report another focus loss.
        if foreground and self._host and self.hotkeys.target(foreground) == self._host:
            if restore:
                self.window.requestActivate()
        else:
            self.window.hide()

    @Slot(str)
    def apply(self, match):
        if self._layer_effects or not self.canApply or not any(row["match"] == match for row in self._results):
            return
        if not self._foreground_for_edit():
            return
        self._start("apply", apply_effect, self._session, match, self.root, self.backend.auto_addition_epoch())
        self._set_status("正在向选中的图层添加效果…")

    @Slot(int)
    def removeEffect(self, row):
        if not self._layer_effects or not self.canApply or not 0 <= row < len(self._results):
            return
        if not self._foreground_for_edit():
            return
        selected = self._session.instances[self._results[row]["instance"]]
        self._start("remove", remove_effect, self._session, selected, self.root)
        self._set_status("正在删除选中的效果…")

    def _foreground_for_edit(self):
        current = self.hotkeys.user.GetForegroundWindow()
        if self.window.isVisible() and current in (int(self.window.winId()), self._session.hwnd):
            return True
        self._set_status("请返回 AE 并重新打开快速找效果", error=True)
        return False

    def _start(self, kind, operation, *args):
        self._busy = kind

        def work():
            try:
                result = operation(*args)
            except Exception as exc:
                self.completed.emit(kind, None, str(exc))
            else:
                self.completed.emit(kind, result, "")

        threading.Thread(target=work, daemon=True).start()

    @Slot(str, object, str)
    def _finished(self, kind, result, error):
        self._busy = ""
        if error:
            if kind == "remove":
                self._session = None
                self._refresh()
            self._set_status(error.removeprefix("Error: "), error=True)
        elif kind == "load":
            self._session, catalog = result
            inv = self.backend._inv
            host_install = Path(self._session.identity["image"]).parent
            if inv and Path(inv.ae_root) not in (host_install, host_install.parent):
                inv = None
            self._effects = EffectSearchIndex(
                index_catalog(catalog, inventory_metadata(inv), self.backend._live_mapping())
            )
            self._refresh()
            self._set_selection_status()
        elif kind == "remove":
            self._session = result
            self._refresh()
            self._set_status("已删除，可在 AE 中撤销")
        else:
            match = result.match if isinstance(result, AddedEffect) else result
            self.recent = [match] + [key for key in self.recent if key != match][:19]
            self.config.setValue("recent", self.recent)
            self._set_status("")
            self.dismiss()
            if isinstance(result, AddedEffect) and result.terms:
                self.backend.queue_auto_addition(result.epoch, result.host, result.request_id, result.terms)
            return
        self._check_relay_focus(restore=True)

    @Slot()
    def _stop_hotkey(self):
        self.timer.stop()
        self.hotkeys.unregister()
        self.app.removeNativeEventFilter(self.hotkeys)
