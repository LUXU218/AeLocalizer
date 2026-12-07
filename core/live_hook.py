# -*- coding: utf-8 -*-
"""Localize native Effect Controls titles and restore this session's writes."""

import json
import os
import re
import struct
import threading

from .livenames import Registry
from .proc import Process, main_window

try:
    from build_profile import BuildMismatch, effect_title_owner_profile
except ImportError:
    from runtime.build_profile import BuildMismatch, effect_title_owner_profile


class TitleHostNotReady(RuntimeError):
    """The loaded modules or effect registry are still unavailable."""


JS_LOOKUP = r"""
function trimName(text) {
    return String(text).replace(/^\s+|\s+$/g, '');
}

function lookupBase(name) {
    if (Object.prototype.hasOwnProperty.call(MAP, name)) return MAP[name];
    var lower = name.toLowerCase();
    return Object.prototype.hasOwnProperty.call(LOW, lower) ? LOW[lower] : null;
}

function translationCandidates(caption) {
    var name = trimName(caption);
    var candidates = [];
    if (Object.prototype.hasOwnProperty.call(REAL, name)) {
        var exact = lookupBase(name);
        if (exact) candidates.push({name: name, translation: exact});
    }
    // A full registered title can also be the caption of another effect's second instance.
    var suffix = /^(.*\S)\s+(\d{1,4})$/.exec(name);
    if (suffix && Object.prototype.hasOwnProperty.call(REAL, suffix[1])) {
        var base = lookupBase(suffix[1]);
        if (base) candidates.push({name: suffix[1], translation: base + ' ' + suffix[2]});
    }
    return candidates;
}
"""


JS_GETNAME_HOOK = r"""
{
    onEnter: function (args) {
        if (IN_SET_NAME || this.threadId !== UI_THREAD) return;
        try {
            var pane = args[0];
            if (!pane || pane.isNull() || !pane.readPointer().equals(TITLE_TABLE)) return;
            this.pane = pane;
            this.output = args[1];
        } catch (e) { recordError(e); }
    },
    onLeave: function () {
        if (IN_SET_NAME || !this.pane || !this.output) return;
        try {
            if (this.output.isNull() || !this.pane.readPointer().equals(TITLE_TABLE)) return;
            // GetName constructs a caller-owned wstring. Its value is usable
            // only onLeave. Leave the output untouched for other native readers.
            var original = readTitleString(this.output);
            if (original === null) return;
            var pane = this.pane;
            var key = pane.toString();
            SEEN_PANES[key] = true;
            if (PAUSED) {
                var record = PANEMAP[key];
                if (record) restorePaneOnUI(key, record);
                return;
            }

            st.nameCalls++;
            var registry = REAL;
            var candidates = translationCandidates(original);
            if (!candidates.length) return;
            var effect = readTitleOwner(pane);
            if (!effect || PAUSED || (EFFECT_SCOPE && !EFFECT_SCOPE.has(effect))) return;
            if (!Object.prototype.hasOwnProperty.call(TITLE_NAMES, effect)) return;
            var registeredName = TITLE_NAMES[effect];
            if (registry !== REAL) candidates = translationCandidates(original);
            var candidate = candidates.find(function (item) { return item.name === registeredName; });
            if (!candidate || candidate.translation === original || candidate.translation.length > 512) return;
            var translation = candidate.translation;
            var topic = paneTopic(pane);
            if (topic.isNull() || readTopicCaption(topic) !== original) return;

            // Record the exact caption before calling a native function. The
            // restore RPC can run while SetName has released the JS lock.
            PANEMAP[key] = {pane: pane, topic: topic, topicTable: captureTopicTable(topic),
                            original: original, translation: translation};
            setPaneName(pane, translation);
            st.namePatched++;
            if (st.nameSample.length < 40) st.nameSample.push(original + ' -> ' + translation);
            requestRedraw();
        } catch (e) { recordError(e); }
    }
}
"""


JS_TEMPLATE = r"""
var MAP = JSON.parse(MAP_JSON);
var scope = EFFECT_SCOPE_JSON;
var EFFECT_SCOPE = scope === null ? null : new Set(scope);
var REAL = JSON.parse(REAL_JSON);
var TITLE_NAMES = JSON.parse(TITLE_NAMES_JSON);
var TITLE_OWNER = TITLE_OWNER_JSON;
var MAIN_WINDOW = ptr(WINDOW_HANDLE_JSON);
var LOW = Object.create(null);
Object.keys(MAP).forEach(function (name) {
    var key = trimName(name).toLowerCase();
    // The name editor resolves normalized aliases only when the source key is unique.
    if (key) LOW[key] = Object.prototype.hasOwnProperty.call(LOW, key) ? null : MAP[name];
});
LOOKUP_JS

var PAUSED = true;
var IN_SET_NAME = false;
var PANEMAP = Object.create(null);
var SEEN_PANES = Object.create(null);
var RESTORED_TITLES = [];
var st = {nameCalls: 0, namePatched: 0, nameErrors: 0, nameSample: [],
          nameErr: [], pauseSetName: 0};
var TITLE_TABLE = null, TITLE_MODULE = null;
var readTitleOwner = null, fSetName = null;
var UI_THREAD = 0, RESTORE_WINDOW = NULL, windowThread = null, postMessage = null;
var RESTORE_TOKEN = NULL, windowEnabled = null;
var guiThreadInfo = null, guiState = NULL;
var wakePosted = 0, wakeRead = 0, restoreBlock = '';
var lastRedraw = 0;

function recordError(error) {
    st.nameErrors++;
    if (st.nameErr.length < 8) st.nameErr.push(String(error).slice(0, 160));
}

function requestRedraw() {
    var now = Date.now();
    if (now - lastRedraw < 100) return;
    lastRedraw = now;
    send({k: 'patched'});
}

// MSVC std::wstring, with inline storage for at most seven UTF-16 code units.
function readTitleString(pointer) {
    var size = pointer.add(0x10).readU64().toNumber();
    var capacity = pointer.add(0x18).readU64().toNumber();
    if (size < 0 || size > 512 || size > capacity || capacity > 4096) return null;
    var data = capacity < 8 ? pointer : pointer.readPointer();
    return size ? data.readUtf16String(size) : '';
}

function makeTitleString(text) {
    var capacity = Math.max(7, text.length);
    var buffer = Memory.alloc(0x20 + (capacity + 1) * 2);
    var data = capacity < 8 ? buffer : buffer.add(0x20);
    data.writeUtf16String(text);
    if (capacity >= 8) buffer.writePointer(data);
    buffer.add(0x10).writeU64(text.length);
    buffer.add(0x18).writeU64(capacity);
    return buffer;
}

function setPaneName(pane, text) {
    IN_SET_NAME = true;
    try { fSetName(pane, makeTitleString(text)); }
    finally { IN_SET_NAME = false; }
}

function paneTopic(pane) {
    return pane.add(TITLE_OWNER.caption.topic_offset).readPointer();
}

function readTopicCaption(topic) {
    return readTitleString(topic.add(TITLE_OWNER.caption.string_offset));
}

function captureTopicTable(topic) {
    var table = topic.readPointer();
    var module = Process.findModuleByAddress(table);
    var range = Process.findRangeByAddress(table);
    return module && module.base.equals(TITLE_MODULE.base) && range && range.protection === 'r--'
        ? table : null;
}

function ownsCaption(record) {
    try {
        if (!record.pane.readPointer().equals(TITLE_TABLE) || !paneTopic(record.pane).equals(record.topic))
            return false;
    } catch (e) {
        return false;
    }
    // Deleting an effect can retire the topic before AE frees its pane.
    // The pane can still point at storage that AE has reused for another object.
    return !record.topicTable || record.topic.readPointer().equals(record.topicTable);
}

function restorePaneOnUI(key, record) {
    if (!ownsCaption(record)) {
        delete PANEMAP[key];
        return;
    }
    var current = readTopicCaption(record.topic);
    if (current === null) {
        restoreBlock = 'caption-unreadable';
        return;
    }
    if (current === record.translation) {
        setPaneName(record.pane, record.original);
        if (PANEMAP[key] !== record) return;
        if (ownsCaption(record)) {
            // Verify the cache directly. Hidden panes may never call GetName
            // again, including after SetName has already restored the string.
            if (readTopicCaption(record.topic) !== record.original) {
                restoreBlock = 'setter-unconfirmed';
                return;
            }
            st.pauseSetName++;
            if (RESTORED_TITLES.length < 24) RESTORED_TITLES.push(record.original);
        }
        requestRedraw();
    }
    delete PANEMAP[key];
}

function checkedExport(module, name) {
    var address = module.findExportByName(name);
    if (!address) throw Error('effect title export unavailable: ' + name);
    return address;
}

function checkBytes(address, expected) {
    for (var i = 0; i < expected.length; i += 2) {
        if (address.add(i / 2).readU8() !== parseInt(expected.slice(i, i + 2), 16))
            throw Error('effect title ABI changed');
    }
}

function installRestorePump() {
    // AE can take WM_NULL out of the queue without dispatching it. Restore
    // on removal of our private wake, on the verified window thread.
    var user32 = Process.findModuleByName('user32.dll');
    windowThread = new NativeFunction(checkedExport(user32, 'GetWindowThreadProcessId'), 'uint', ['pointer', 'pointer']);
    windowEnabled = new NativeFunction(checkedExport(user32, 'IsWindowEnabled'), 'int', ['pointer']);
    guiThreadInfo = new NativeFunction(checkedExport(user32, 'GetGUIThreadInfo'), 'int', ['uint', 'pointer']);
    var guiSize = 24 + 6 * Process.pointerSize;
    guiState = Memory.alloc(guiSize);
    guiState.writeU32(guiSize);
    postMessage = new NativeFunction(checkedExport(user32, 'PostMessageW'), 'int', ['pointer', 'uint', 'pointer', 'pointer']);
    UI_THREAD = windowThread(MAIN_WINDOW, NULL);
    if (!UI_THREAD) throw Error('effect title UI thread unavailable');
    RESTORE_TOKEN = Memory.alloc(1);
    ['GetMessageW', 'GetMessageA', 'PeekMessageW', 'PeekMessageA'].forEach(function (name) {
        var peek = name.indexOf('Peek') === 0;
        Interceptor.attach(checkedExport(user32, name), {
            onEnter: function (args) {
                if (this.threadId === UI_THREAD && (!peek || (args[4].toUInt32() & 1))) {
                    this.titleMessage = args[0];
                }
            },
            onLeave: function (result) {
                if (this.titleMessage && result.toInt32() > 0) handleRestoreWake(this.titleMessage);
            }
        });
    });
}

function handleRestoreWake(message) {
    if (!PAUSED || IN_SET_NAME || RESTORE_WINDOW.isNull()
            || message.add(Process.pointerSize).readU32() !== 0
            || !message.readPointer().equals(RESTORE_WINDOW)
            || !message.add(2 * Process.pointerSize).readPointer().equals(RESTORE_TOKEN)
            || !windowEnabled(RESTORE_WINDOW)) return;
    RESTORE_WINDOW = NULL;
    wakeRead++;
    restoreBlock = '';
    for (var key of Object.keys(PANEMAP)) {
        if (!PAUSED) break;
        var record = PANEMAP[key];
        if (!record) continue;
        try { restorePaneOnUI(key, record); }
        catch (e) { recordError(e); }
    }
}

function titleOwnerReader(lib, tdb, profile) {
    var table = lib.base.add(profile.table);
    var path = table.add(profile.path_slot).readPointer();
    if (!path.equals(lib.base.add(profile.path_rva))) throw Error('effect title stream path changed');
    checkBytes(path, profile.path_bytes);
    var readPath = new NativeFunction(path, 'pointer', ['pointer', 'pointer']);
    var reader = {};
    Object.keys(profile.helpers).forEach(function (key) {
        var helper = profile.helpers[key];
        var address = checkedExport(tdb, helper.name);
        checkBytes(address, helper.bytes);
        var result = key === 'dtor' ? 'void' : key === 'length' ? 'uint' : 'pointer';
        reader[key] = new NativeFunction(address, result, key === 'component' ? ['pointer', 'uint'] : ['pointer']);
    });
    TITLE_TABLE = table;
    return function (pane) {
        var storage = Memory.alloc(32);
        if (!readPath(pane, storage).equals(storage)) return '';
        try {
            var count = reader.length(storage);
            if (count < 2 || count > 64) return '';
            function nameAt(index) {
                var value = reader.name(reader.match(reader.component(storage, index)));
                return value.isNull() ? '' : value.readUtf8String();
            }
            // The path must end at an effect instance in the Effect Parade.
            var parent = nameAt(count - 2), effect = nameAt(count - 1);
            if (!st.scopedTitlePath) st.scopedTitlePath = [count, parent, effect];
            return parent === 'ADBE Effect Parade' ? effect : '';
        } finally { reader.dtor(storage); }
    };
}

function installTitleHook() {
    var lib = Process.findModuleByName('AfterFXLib.dll');
    var tdb = Process.findModuleByName('TDB.dll');
    if (!lib || !tdb || !TITLE_OWNER) {
        send({k: 'err', code: 'title-host-not-ready', msg: 'effect title modules are not ready'});
        return;
    }
    try {
        readTitleOwner = titleOwnerReader(lib, tdb, TITLE_OWNER);
        TITLE_MODULE = lib;
        var getName = checkedExport(lib, '?GetName@CTopicPane@@UEAA?AV?$basic_string@_WU?$char_traits@_W@std@@'
            + 'U?$STLAllocator@_W@allocator@dvacore@@@std@@XZ');
        var setName = checkedExport(lib, '?SetName@CTopicPane@@UEAAXAEBV?$basic_string@_WU?$char_traits@_W@std@@'
            + 'U?$STLAllocator@_W@allocator@dvacore@@@std@@@Z');
        var destructor = checkedExport(lib, '??1CTopicPane@@UEAA@XZ');
        var caption = TITLE_OWNER.caption;
        checkBytes(getName, caption.getter_bytes);
        checkBytes(setName, caption.setter_bytes);
        checkBytes(lib.base.add(caption.reference_rva), caption.reference_bytes);
        fSetName = new NativeFunction(setName, 'void', ['pointer', 'pointer']);
        installRestorePump();
        Interceptor.attach(destructor, {onEnter: function (args) {
            var key = args[0].toString();
            delete PANEMAP[key];
            delete SEEN_PANES[key];
        }});
        Interceptor.attach(getName, GETNAME_HOOK_JS);
    } catch (e) {
        send({k: 'err', code: 'title-layout-unsupported', msg: String(e)});
        return;
    }
    send({k: 'ready'});
}

rpc.exports = {
    stats: function () {
        return Object.assign({}, st, {panes: Object.keys(SEEN_PANES).length});
    },
    setreal: function (real, titles) {
        if (!real || !Object.keys(real).length || (titles && !Object.keys(titles).length)) return false;
        REAL = real;
        if (titles) TITLE_NAMES = titles;
        return true;
    },
    setpaused: function (paused) {
        PAUSED = !!paused;
        return Object.keys(SEEN_PANES).length;
    },
    restoreTitles: function (window) {
        PAUSED = true;
        var pending = Object.keys(PANEMAP).length;
        var hwnd = ptr(window || '0x0');
        if (hwnd.isNull() || windowThread(hwnd, NULL) !== UI_THREAD) hwnd = MAIN_WINDOW;
        if (pending && windowThread(hwnd, NULL) === UI_THREAD) {
            // A script picker can run its own loop and filter by its active HWND.
            var active = guiThreadInfo(UI_THREAD, guiState) ? guiState.add(8).readPointer() : NULL;
            RESTORE_WINDOW = !active.isNull() && windowThread(active, NULL) === UI_THREAD
                && windowEnabled(active) ? active : hwnd;
            if (windowEnabled(RESTORE_WINDOW) && postMessage(RESTORE_WINDOW, 0, RESTORE_TOKEN, NULL)) {
                wakePosted++;
            } else RESTORE_WINDOW = NULL;
        }
        return {restored: 0, restored_panes: st.pauseSetName, sample: RESTORED_TITLES,
                pending: pending, panes: Object.keys(SEEN_PANES).length,
                wake: {posted: wakePosted, read: wakeRead, restoreBlock: restoreBlock}};
    },
    invalidate: function () {
        // The runtime owner queues the Win32 redraw from outside the AE UI thread.
        return Object.keys(SEEN_PANES).length;
    }
};
installTitleHook();
"""


def build_js_source(mapping: dict, real_names=(), ui_title_ret=None, *,
                    effect_scope=None, title_owner=None, title_names=None, window_handle=0) -> str:
    """Construct the script from the verified layout and current registry."""
    def json_for_parse(value):
        # JSON.parse preserves registry keys such as __proto__ as ordinary data.
        return json.dumps(json.dumps(value, ensure_ascii=False), ensure_ascii=False)

    real = {str(name): 1 for name in (real_names or ()) if name}
    values = {
        "MAP_JSON": json_for_parse(mapping),
        "EFFECT_SCOPE_JSON": json.dumps(None if effect_scope is None else sorted(effect_scope)),
        "TITLE_OWNER_JSON": json.dumps(title_owner),
        "WINDOW_HANDLE_JSON": json.dumps(hex(window_handle)),
        "TITLE_NAMES_JSON": json_for_parse(title_names or {}),
        "REAL_JSON": json_for_parse(real),
        "GETNAME_HOOK_JS": JS_GETNAME_HOOK,
        "LOOKUP_JS": JS_LOOKUP,
    }
    return re.sub(r"\b(?:%s)\b" % "|".join(values),
                  lambda token: values[token[0]], JS_TEMPLATE)


def _registry_title_names(process):
    catalog = Registry(process, data_root=os.environ.get("AELOC_DATA_ROOT"))
    names, real = {}, set()
    for effect in catalog.records():
        match, title = effect["matchName"], effect["displayName"].strip()
        if not title:
            continue
        real.add(title)
        if match:
            names[match] = title if names.get(match, title) == title else None
    return real, {match: title for match, title in names.items() if title}


def _title_owner_for_host(pid, real_names, title_names):
    """Load the title layout for the modules actually mapped into this AE."""
    try:
        with Process(pid, False) as process:
            modules = {module["name"].casefold(): module["path"] for module in process.modules()}
            library = modules.get("afterfxlib.dll")
            tdb = modules.get("tdb.dll")
            if not library or not tdb:
                raise TitleHostNotReady("AE 效果标题模块尚未加载")
            if title_names is None:
                registry_real, title_names = _registry_title_names(process)
                real_names = set(real_names or ()) | registry_real
    except TitleHostNotReady:
        raise
    except (OSError, RuntimeError, ValueError) as exc:
        raise TitleHostNotReady(str(exc)) from exc
    if not title_names:
        raise TitleHostNotReady("AE 效果目录尚未就绪")
    real_names = set(real_names or ()) | set(title_names.values())
    try:
        layout = effect_title_owner_profile(library, tdb_path=tdb)
    except BuildMismatch as exc:
        if isinstance(exc.__cause__, OSError):
            raise TitleHostNotReady(str(exc)) from exc
        raise
    return layout, real_names, title_names


def _wake_title_queue(pid, window, session, finished):
    """Let an idle AE message wait return while its restored script unloads."""
    if os.name != "nt" or finished.wait(0.1):
        return
    import ctypes as C
    from ctypes import wintypes as W

    class GuiThreadInfo(C.Structure):
        _fields_ = [("size", W.DWORD), ("flags", W.DWORD), ("active", W.HWND),
                    ("focus", W.HWND), ("capture", W.HWND), ("menu_owner", W.HWND),
                    ("move_size", W.HWND), ("caret", W.HWND), ("rect", W.RECT)]

    user32 = C.WinDLL("user32", use_last_error=True)
    thread_of = user32.GetWindowThreadProcessId
    thread_of.argtypes, thread_of.restype = [W.HWND, C.POINTER(W.DWORD)], W.DWORD
    gui = user32.GetGUIThreadInfo
    gui.argtypes, gui.restype = [W.DWORD, C.POINTER(GuiThreadInfo)], W.BOOL
    post = user32.PostMessageW
    post.argtypes, post.restype = [W.HWND, W.UINT, W.WPARAM, W.LPARAM], W.BOOL
    owner = W.DWORD()
    ui_thread = thread_of(window, C.byref(owner))
    if not ui_thread or owner.value != pid:
        return
    info = GuiThreadInfo(size=C.sizeof(GuiThreadInfo))
    delay = 0.1
    while not finished.is_set() and not session.is_detached:
        if thread_of(window, C.byref(owner)) != ui_thread or owner.value != pid:
            return
        active = info.active if gui(ui_thread, C.byref(info)) else None
        target = window
        if active and thread_of(active, C.byref(owner)) == ui_thread and owner.value == pid:
            target = active
        if not post(target, 0, 0, 0):  # WM_NULL, no input or parameter change.
            return
        if finished.wait(delay):
            return
        delay = min(delay * 2, 1.0)


class DisplayHook:
    """常驻 frida 会话；AE 重启后自动重挂。线程安全、失败不抛。"""

    READY_TIMEOUT = 2.0

    def __init__(self):
        # Keep quick UI state reads independent from blocking Frida RPCs.
        self._op_lock = threading.Lock()
        self._state_lock = threading.Lock()
        self._session = None
        self._script = None
        self._pid = 0
        self._window = 0
        self._titles_restored = False
        self._paused = False
        self._panes = 0
        self._ready_event = threading.Event()
        self._script_ready = False
        self.last_error = ""
        self.last_error_code = ""
        self.last_error_count = 0
        self.last_stats = {}
        # The owner schedules redraws after a native title change.
        self.on_patch = None

    # ---------- 状态快照（绝不阻塞在 RPC 上） ----------
    def paused(self) -> bool:
        with self._state_lock:
            return self._paused

    def running(self) -> bool:
        with self._state_lock:
            # 只有 session 不算「挂着」：脚本可能已经 unload/失效。
            return (self._session is not None and self._script is not None
                    and self._pid > 0)

    def pid(self) -> int:
        with self._state_lock:
            return self._pid

    def panes(self) -> int:
        with self._state_lock:
            return int(self._panes or 0)

    # ---------- 生命周期 ----------
    def ensure(self, pid: int, mapping: dict, real_names=None,
               ui_title_ret=None, *, effect_scope=None, title_names=None,
               start_paused=False) -> bool:
        """Attach to a verified AE process with its current effect registry.

        Existing callers can still pass the old ui_title_ret position.
        """
        try:
            pid = int(pid)
        except Exception:
            return False
        if not pid or not mapping:
            return self.running()
        with self._op_lock:
            with self._state_lock:
                if (self._session is not None and self._script is not None
                        and self._pid == pid):
                    return True
            self._stop_locked()
            return self._start_locked(pid, mapping, real_names or (),
                                      effect_scope, title_names, start_paused)

    def stop(self) -> None:
        with self._op_lock:
            self._stop_locked()

    def restore_titles(self, *, detaching=True) -> dict | None:
        """Pause writes and restore the effect titles tracked by this script."""
        with self._op_lock:
            with self._state_lock:
                script = self._script
                pid = self._pid
            if script is None:
                return None
            try:
                hwnd = main_window(pid)
            except (OSError, RuntimeError):
                hwnd = 0
            try:
                result = dict(script.exports_sync.restore_titles(hex(hwnd)))
                pending = result["pending"]
                if type(pending) is not int or pending < 0:
                    raise ValueError("invalid pending title count")
            except Exception as exc:
                self.last_error = "效果名恢复失败: %s" % exc
                return None
            with self._state_lock:
                self._paused = True
                self._panes = int(result.get("panes") or 0)
                self._titles_restored = pending == 0
            return result

    def pause(self) -> bool:
        """Pause writes while keeping the script and its title records."""
        with self._op_lock:
            with self._state_lock:
                sc = self._script
                already = self._paused
            if sc is None:
                return True
            if already:
                return True
            try:
                panes = int(sc.exports_sync.setpaused(True) or 0)
            except Exception as exc:
                self.last_error = "pause 失败: %s" % exc
                return False
            with self._state_lock:
                self._panes = panes
                self._paused = True
            return True

    def resume(self) -> bool:
        """Resume writes only after the script acknowledges the request."""
        with self._op_lock:
            with self._state_lock:
                sc = self._script
            if sc is None:
                with self._state_lock:
                    self._paused = False
                return False
            try:
                sc.exports_sync.setpaused(False)
            except Exception as exc:
                self.last_error = "resume 失败: %s" % exc
                return False
            with self._state_lock:
                self._paused = False
                self._titles_restored = False
            return True

    def set_real_names(self, names, title_names=None) -> bool:
        """Refresh the registry snapshot on the active script."""
        with self._op_lock:
            with self._state_lock:
                sc = self._script
            if sc is None:
                return False
            try:
                real = {str(n): 1 for n in (names or ()) if n}
                args = (real,) if title_names is None else (real, title_names)
                return bool(sc.exports_sync.setreal(*args))
            except Exception as exc:
                self.last_error = "setreal: %s" % exc
                return False

    def invalidate(self) -> int:
        """Return the known pane count for the owner's redraw request."""
        with self._op_lock:
            with self._state_lock:
                sc = self._script
            if sc is None:
                return 0
            try:
                return int(sc.exports_sync.invalidate() or 0)
            except Exception as exc:
                self.last_error = "invalidate: %s" % exc
                return 0

    def stats(self) -> dict:
        with self._op_lock:
            with self._state_lock:
                sc = self._script
            if sc is None:
                return {}
            try:
                st = dict(sc.exports_sync.stats() or {})
            except Exception:
                with self._state_lock:
                    return self.last_stats
            st["script_error"] = self.last_error
            st["script_errors"] = self.last_error_count
            with self._state_lock:
                self._panes = int(st.get("panes", self._panes))
                self.last_stats = st
            return st

    def _stop_locked(self) -> None:
        with self._state_lock:
            sc, se = self._script, self._session
            window, pid = self._window, self._pid
            titles_restored = self._titles_restored
        if sc is not None and not sc.is_destroyed:
            if window and se is not None and titles_restored:
                # GetMessage may already be waiting when Frida removes its return
                # observer. Wake that same UI queue until synchronous unload returns.
                finished = threading.Event()
                waker = threading.Thread(target=_wake_title_queue, args=(pid, window, se, finished),
                                         name="AE title close wake", daemon=True)
                waker.start()
                try:
                    sc.unload()
                finally:
                    finished.set()
                    waker.join()
            else:
                sc.unload()
        if se is not None and not se.is_detached:
            se.detach()
        with self._state_lock:
            self._script = None
            self._session = None
            self._pid = 0
            self._window = 0
            self._titles_restored = False
            self._paused = False
            self._panes = 0

    def _start_locked(self, pid: int, mapping: dict, real_names,
                      effect_scope, title_names, start_paused) -> bool:
        self.last_error = self.last_error_code = ""
        try:
            import frida
        except Exception as exc:
            self.last_error = "frida 不可用: %s" % exc
            self.last_error_code = "effect-attach-failed"
            return False
        try:
            title_owner, real_names, title_names = _title_owner_for_host(pid, real_names, title_names)
        except TitleHostNotReady as exc:
            self.last_error = str(exc)
            self.last_error_code = "title-host-not-ready"
            return False
        except (BuildMismatch, struct.error) as exc:
            self.last_error = str(exc)
            self.last_error_code = "title-layout-unsupported"
            return False
        except (OSError, ValueError, ImportError) as exc:
            self.last_error = "效果标题布局检查失败: %s" % exc
            self.last_error_code = "effect-attach-failed"
            return False
        try:
            hwnd = main_window(pid)
        except (OSError, RuntimeError) as exc:
            self.last_error = str(exc)
            self.last_error_code = "title-host-not-ready"
            return False
        try:
            session = frida.attach(pid)
        except Exception as exc:
            self.last_error = "attach 失败: %s" % exc
            self.last_error_code = "effect-attach-failed"
            return False
        script = None
        try:
            src = build_js_source(mapping, real_names, effect_scope=effect_scope,
                                  title_owner=title_owner, title_names=title_names, window_handle=hwnd)
            self._ready_event.clear()
            self._script_ready = False
            script = session.create_script(src)
            script.on("message", self._on_message)
            script.load()
            self._ready_event.wait(self.READY_TIMEOUT)
            if self._script_ready and not start_paused:
                script.exports_sync.setpaused(False)
        except Exception as exc:
            self._script_ready = False
            self.last_error = "脚本加载失败: %s" % exc
            self.last_error_code = "effect-attach-failed"
        if not self._script_ready:
            if not self.last_error:
                self.last_error = "AE 原生效果标题挂钩尚未就绪"
            if not self.last_error_code:
                self.last_error_code = "title-host-not-ready"
            if script is not None:
                try:
                    script.unload()
                except Exception:
                    pass
            try:
                session.detach()
            except Exception:
                pass
            return False
        with self._state_lock:
            self._session = session
            self._script = script
            self._pid = pid
            self._window = hwnd
            self._paused = start_paused
        return True

    def _on_message(self, message, data) -> None:
        # Startup must acknowledge a valid layout before writes can be enabled.
        try:
            if message.get("type") == "error":
                desc = str(message.get("description") or message.get("stack") or "")
                self.last_error = ("script error: " + desc)[:400]
                self.last_error_count = int(getattr(self, "last_error_count", 0)) + 1
                self.last_error_code = "effect-attach-failed"
                self._ready_event.set()
                return
            if message.get("type") == "send":
                payload = message.get("payload") or {}
                if payload.get("k") == "ready":
                    self._script_ready = True
                    self.last_error = self.last_error_code = ""
                    self._ready_event.set()
                    return
                if payload.get("k") == "err":
                    self.last_error = str(payload.get("msg") or "script error")[:300]
                    self.last_error_code = str(payload.get("code") or "title-host-not-ready")
                    self._ready_event.set()
                    return
                if payload.get("k") == "patched" and self.on_patch:
                    try:
                        self.on_patch()
                    except Exception as exc:
                        self.last_error = "on_patch: %s" % exc
        except Exception as exc:
            self.last_error = "on_message: %s" % exc
