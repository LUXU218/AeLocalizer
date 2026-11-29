"""Run the injected script against a model of live native panes and stream copies."""

import json
import shutil
import subprocess
import unittest

from core.live_hook import build_js_source


NODE = shutil.which("node")
TITLE_LAYOUT = {
    "table": 20,
    "path_slot": 4,
    "path_rva": 30,
    "path_bytes": "48",
    "caption": {"topic_offset": 8, "string_offset": 32, "getter_bytes": "48",
                "setter_bytes": "48", "reference_rva": 31, "reference_bytes": "48"},
    "helpers": {
        key: {"name": key, "bytes": "48"}
        for key in ("length", "component", "match", "name", "dtor")
    },
}

JS_HOST = r"""
const assert = require('node:assert/strict');
const memory = new Map(), panes = new Map(), handlers = new Map(), messages = [];
const nativeWrites = [], wakeups = [];
const windowId = 0x201, uiThreadId = 9;
let address = 0x400, uiThread = false, beforePath, pathReads = 0, pathDestroys = 0;

class Pointer {
    constructor(base) { this.base = base; }
    add(offset) { return new Pointer(this.base + offset); }
    toString() { return this.base.toString(16); }
    isNull() { return this.base === 0; }
    equals(other) { return this.base === other.base; }
    readPointer() { return new Pointer(memory.get(this.base) || 0); }
    writePointer(value) { memory.set(this.base, value.base); }
    readU8() { return 0x48; }
    readU32() { return memory.get(this.base) || 0; }
    readU64() { return {toNumber: () => memory.get(this.base) || 0}; }
    writeU64(value) { memory.set(this.base, value); }
    readUtf8String() { return memory.get(this.base); }
    readUtf16String(size) { return memory.get(this.base).slice(0, size); }
    writeUtf16String(value) { memory.set(this.base, value); }
}

function ptr(address) { return new Pointer(Number(address)); }
const NULL = ptr(0);

const Memory = {alloc(size) {
    const pointer = new Pointer(address);
    address += 0x100 + size;
    return pointer;
}};
const afterFxExports = {
    '?GetName@CTopicPane': 0x100,
    '?SetName@CTopicPane': 0x101,
    '??1CTopicPane': 0x102,
};
const tdbExports = {length: 0x110, component: 0x111, match: 0x112, name: 0x113, dtor: 0x114};
const user32Exports = {GetWindowThreadProcessId: 0x120, PostMessageW: 0x121, DispatchMessageW: 0x122};
function moduleWith(exports) {
    return {base: new Pointer(0), findExportByName(name) {
        const key = Object.keys(exports).find(prefix => name.startsWith(prefix));
        return key ? new Pointer(exports[key]) : null;
    }};
}
const modules = {
    'AfterFXLib.dll': moduleWith(afterFxExports),
    'TDB.dll': moduleWith(tdbExports),
    'user32.dll': moduleWith(user32Exports),
};
const Process = {pointerSize: 8, findModuleByName(name) { return modules[name]; }};
const Interceptor = {attach(fn, handler) { handlers.set(fn.base, handler); }};
const rpc = {};
function send(message) { messages.push(message); }

function NativeFunction(fn) {
    const api = {
        30: (pane, storage) => {
            pathReads++;
            if (beforePath) beforePath();
            memory.set(storage.base, panes.get(pane.base).path);
            return storage;
        },
        0x101: (pane, name) => {
            assert.ok(uiThread, 'only the AE UI callback writes pane titles');
            const title = readTitleString(name);
            nativeWrites.push([pane.base, title]);
            manualName(pane, title);
        },
        0x110: storage => memory.get(storage.base).length,
        0x111: (storage, index) => memory.get(storage.base)[index],
        0x112: component => component,
        0x113: match => {
            const result = Memory.alloc(match.length + 1);
            memory.set(result.base, match);
            return result;
        },
        0x114: () => { pathDestroys++; },
        0x120: hwnd => hwnd.base === windowId ? uiThreadId : 0,
        0x121: (hwnd, message) => { wakeups.push([hwnd.base, message]); return 1; },
    };
    assert.ok(api[fn.base], 'unexpected native function ' + fn.base);
    return api[fn.base];
}
memory.set(24, 30);

function makePane(stream, path, pane = Memory.alloc(32), table = 20) {
    memory.set(pane.base, table);
    pane.add(8).writePointer(Memory.alloc(64));
    panes.set(pane.base, {path: path});
    manualName(pane, stream.caption);
    return pane;
}

function topicString(pane) { return pane.add(8).readPointer().add(32); }
function writeString(output, value) {
    const capacity = Math.max(7, value.length);
    const data = capacity < 8 ? output : Memory.alloc((capacity + 1) * 2);
    data.writeUtf16String(value);
    if (capacity >= 8) output.writePointer(data);
    output.add(0x10).writeU64(value.length);
    output.add(0x18).writeU64(capacity);
}
function nativeCaption(pane) { return readTitleString(topicString(pane)); }
function manualName(pane, caption) { writeString(topicString(pane), caption); }

function getName(pane, afterEnter, threadId = uiThreadId) {
    const handler = handlers.get(afterFxExports['?GetName@CTopicPane']);
    const output = Memory.alloc(64);
    const call = {threadId};
    uiThread = threadId === uiThreadId;
    try {
        handler.onEnter.call(call, [pane, output]);
        if (afterEnter) afterEnter();
        // Native GetName initializes its caller-owned return value after onEnter.
        writeString(output, nativeCaption(pane));
        handler.onLeave.call(call);
        return readTitleString(output);
    } finally {
        uiThread = false;
    }
}

function dispatch(hwnd, message, threadId = uiThreadId) {
    const data = Memory.alloc(48);
    data.writePointer(ptr(hwnd));
    memory.set(data.base + Process.pointerSize, message);
    uiThread = threadId === uiThreadId;
    try {
        handlers.get(user32Exports.DispatchMessageW).onEnter.call({threadId}, [data]);
    } finally {
        uiThread = false;
    }
}

function destroyPane(pane) {
    handlers.get(afterFxExports['??1CTopicPane']).onEnter([pane]);
    panes.delete(pane.base);
}

function effectPath(match) { return ['layer', 'ADBE Effect Parade', match]; }
"""


def run_injected(case, scenario, mapping, names, *, scope=None, real=None, layout=TITLE_LAYOUT,
                 host_setup=""):
    source = build_js_source(mapping, real if real is not None else names.values(),
                             effect_scope=scope, title_owner=layout, title_names=names,
                             window_handle=0x201)
    result = subprocess.run([NODE, "-"], input=JS_HOST + host_setup + "\n" + source + scenario,
                            encoding="utf-8", capture_output=True, timeout=10)
    case.assertEqual(result.returncode, 0, result.stderr)
    return result.stdout


@unittest.skipUnless(NODE, "Node.js is needed to run the injected script")
class NativeTitleOwnershipTest(unittest.TestCase):
    def test_broad_mode_tracks_titles_on_fresh_and_rebuilt_panes(self):
        run_injected(self, r"""
assert.deepEqual(messages, [{k: 'ready'}]);
// No translation may be initiated from a stream cache, a generic getter or a draw argument.
assert.deepEqual([...handlers.keys()].sort(), [0x100, 0x102, 0x122]);
const stream = {caption: ' S_Arithmetic 2'};
const initial = makePane(stream, effectPath('arithmetic'));
assert.equal(getName(initial), ' S_Arithmetic 2');
assert.equal(nativeWrites.length, 0, 'the hook starts paused');

rpc.exports.setpaused(false);
assert.equal(getName(initial), ' S_Arithmetic 2');
assert.equal(nativeCaption(initial), 'S_算术 2');
assert.equal(getName(initial), 'S_算术 2');

const opened = makePane(stream, effectPath('arithmetic'));
assert.equal(nativeCaption(opened), ' S_Arithmetic 2');
getName(opened);
destroyPane(initial);
const rebuilt = makePane(stream, effectPath('arithmetic'), initial);
assert.equal(nativeCaption(rebuilt), ' S_Arithmetic 2');
getName(rebuilt);
assert.equal(stream.caption, ' S_Arithmetic 2');

const manual = makePane(stream, effectPath('arithmetic'));
getName(manual);
manualName(manual, 'QA 手动标题');
const preexisting = makePane({caption: 'S_算术 2'}, effectPath('arithmetic'));
assert.equal(getName(preexisting), 'S_算术 2');

const count = nativeWrites.length;
assert.equal(rpc.exports.restoreTitles().pending, 3);
assert.equal(nativeWrites.length, count, 'restore RPC never calls SetName');
assert.equal(getName(opened), 'S_算术 2');
assert.equal(nativeCaption(opened), ' S_Arithmetic 2');
assert.equal(rpc.exports.restoreTitles().pending, 2, 'the cache itself already confirms the restored title');
assert.equal(getName(opened), ' S_Arithmetic 2');
assert.equal(getName(rebuilt), 'S_算术 2');
assert.equal(getName(rebuilt), ' S_Arithmetic 2');
assert.equal(getName(manual), 'QA 手动标题');
assert.equal(getName(preexisting), 'S_算术 2');
const final = rpc.exports.restoreTitles();
assert.equal(final.pending, 0);
assert.equal(final.restored_panes, 2);
assert.deepEqual(final.sample, [' S_Arithmetic 2', ' S_Arithmetic 2']);
assert.equal(pathReads, pathDestroys);
""", {"S_Arithmetic": "S_算术"}, {"arithmetic": "S_Arithmetic"})

    def test_stop_drains_hidden_titles_on_the_window_thread_without_getname(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const stream = {caption: 'CC Light Burst 2.5'};
const makeEffect = () => makePane(stream, effectPath('light'));
const hidden = makeEffect(), manual = makeEffect(), destroyed = makeEffect();
const rebound = makeEffect(), outsideUI = makeEffect();
getName(outsideUI, undefined, 99);
assert.equal(nativeCaption(outsideUI), stream.caption);
[hidden, manual, destroyed, rebound].forEach(pane => getName(pane));
assert.equal(nativeCaption(hidden), '光爆');
manualName(manual, '我的光爆');
destroyPane(destroyed);
makePane({caption: '光爆'}, effectPath('light'), rebound);

const before = nativeWrites.length;
assert.equal(rpc.exports.restoreTitles('0x201').pending, 3);
assert.deepEqual(wakeups, [[windowId, 0]]);
assert.equal(nativeWrites.length, before, 'the RPC only schedules UI work');
dispatch(windowId, 0, 99);
dispatch(0x202, 0);
dispatch(windowId, 4);
assert.equal(nativeWrites.length, before);
dispatch(...wakeups.shift());

assert.equal(nativeCaption(hidden), stream.caption);
assert.equal(nativeCaption(manual), '我的光爆');
assert.equal(nativeCaption(rebound), '光爆');
assert.deepEqual(nativeWrites.slice(before), [[hidden.base, stream.caption]]);
assert.equal(rpc.exports.restoreTitles('0x201').pending, 0);
assert.equal(rpc.exports.stats().pauseSetName, 1);
""", {"CC Light Burst 2.5": "光爆"}, {"light": "CC Light Burst 2.5"})

    def test_selected_effect_uses_its_verified_path_and_restores_after_scope_changes(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const stream = {caption: 'CC Griddler'};
const selected = makePane(stream, effectPath('selected'));
const unselected = makePane(stream, effectPath('unselected'));
const wrongParent = makePane(stream, ['layer', 'other group', 'selected']);
const wrongVtable = makePane(stream, effectPath('selected'), Memory.alloc(32), 21);
[selected, unselected, wrongParent, wrongVtable].forEach(pane => getName(pane));
assert.deepEqual(nativeWrites, [[selected.base, 'CC 网格']]);

// Stop during an owner lookup. The paused hook must not start a new write.
const pending = makePane(stream, effectPath('selected'));
beforePath = () => rpc.exports.restoreTitles();
getName(pending);
beforePath = undefined;
assert.equal(nativeCaption(pending), 'CC Griddler');
EFFECT_SCOPE = new Set();
assert.equal(getName(selected), 'CC 网格');
assert.equal(getName(selected), 'CC Griddler');
assert.equal(rpc.exports.restoreTitles().pending, 0);
assert.equal(pathReads, pathDestroys);
""", {"CC Griddler": "CC 网格"}, {"selected": "CC Griddler", "unselected": "CC Griddler"},
                     scope=["selected"])

    def test_registry_refresh_updates_owner_names_for_already_attached_hook(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const startup = makePane({caption: 'Old'}, effectPath('startup'));
getName(startup);
const late = makePane({caption: 'Loaded Later'}, effectPath('late'));
getName(late);
assert.equal(nativeCaption(late), 'Loaded Later');
assert.equal(rpc.exports.setreal({'Old': 1, 'Loaded Later': 1},
                                {'startup': 'Old', 'late': 'Loaded Later'}), true);
assert.equal(rpc.exports.setreal({}, {}), false);
getName(late);
assert.equal(nativeCaption(late), '后加载');
rpc.exports.restoreTitles();
assert.equal(getName(startup), '开机');
assert.equal(getName(startup), 'Old');
assert.equal(getName(late), '后加载');
assert.equal(getName(late), 'Loaded Later');
assert.equal(rpc.exports.restoreTitles().pending, 0);
""", {"Old": "开机", "Loaded Later": "后加载"}, {"startup": "Old"}, scope=["startup", "late"])

    def test_ambiguous_legacy_aliases_do_not_cross_translate_effect_titles(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const ambiguous = makePane({caption: 'BCC+Infrared 2'}, effectPath('infrared'));
const exact = makePane({caption: 'BCC+Film Glow 2'}, effectPath('glow'));
const unique = makePane({caption: 'BCC+Light Wrap 2'}, effectPath('wrap'));
[ambiguous, exact, unique].forEach(pane => getName(pane));
assert.equal(nativeCaption(ambiguous), 'BCC+Infrared 2');
assert.equal(nativeCaption(exact), 'BCC+电影辉光 2');
assert.equal(nativeCaption(unique), 'BCC+光线包裹 2');
assert.equal(rpc.exports.restoreTitles().pending, 2);
[ambiguous, exact, unique].forEach(pane => getName(pane));
assert.equal(nativeCaption(ambiguous), 'BCC+Infrared 2');
assert.equal(nativeCaption(exact), 'BCC+Film Glow 2');
assert.equal(nativeCaption(unique), 'BCC+Light Wrap 2');
assert.equal(rpc.exports.restoreTitles().pending, 0);
""", {" BCC+Infrared": "BCC+红外", "bcc+infrared ": "BCC+夜视",
      "bcc+film glow": "BCC+胶片", "BCC+Film Glow": "BCC+电影辉光",
      " BCC+Light Wrap ": "BCC+光线包裹"},
                     {"infrared": "BCC+Infrared", "glow": "BCC+Film Glow", "wrap": "BCC+Light Wrap"})

    def test_numeric_titles_follow_the_verified_effect_owner(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const originalEffect = 'ADBE DepthScanner', sequelEffect = 'ADBE DepthScanner 2';
const oldDuplicate = makePane({caption: 'Depth Scanner 2'}, effectPath(originalEffect));
const sequel = makePane({caption: 'Depth Scanner 2'}, effectPath(sequelEffect));
const sequelDuplicate = makePane({caption: 'Depth Scanner 2 2'}, effectPath(sequelEffect));
const manual = makePane({caption: 'My Depth Scanner'}, effectPath(originalEffect));
const unverified = makePane({caption: 'Depth Scanner 2'}, effectPath('unknown'));
[oldDuplicate, sequel, sequelDuplicate, manual, unverified].forEach(pane => getName(pane));
assert.deepEqual(nativeWrites, [[oldDuplicate.base, '深度扫描 2'], [sequel.base, '深度扫描新版'],
                               [sequelDuplicate.base, '深度扫描新版 2']]);

manualName(sequelDuplicate, 'My updated title');
assert.equal(rpc.exports.restoreTitles('0x201').pending, 3);
dispatch(...wakeups.shift());
assert.equal(nativeCaption(oldDuplicate), 'Depth Scanner 2');
assert.equal(nativeCaption(sequel), 'Depth Scanner 2');
assert.equal(nativeCaption(sequelDuplicate), 'My updated title');
assert.equal(nativeCaption(manual), 'My Depth Scanner');
assert.equal(nativeCaption(unverified), 'Depth Scanner 2');
assert.equal(rpc.exports.restoreTitles('0x201').pending, 0);
""", {"Depth Scanner": "深度扫描", "Depth Scanner 2": "深度扫描新版"},
                     {"ADBE DepthScanner": "Depth Scanner", "ADBE DepthScanner 2": "Depth Scanner 2"})

    def test_numeric_registered_title_without_translation_does_not_shadow_old_duplicates(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const duplicate = makePane({caption: 'Depth Scanner 2'}, effectPath('ADBE DepthScanner'));
const sequel = makePane({caption: 'Depth Scanner 2'}, effectPath('ADBE DepthScanner 2'));
[duplicate, sequel].forEach(pane => getName(pane));
assert.deepEqual(nativeWrites, [[duplicate.base, '深度扫描 2']]);
assert.equal(nativeCaption(sequel), 'Depth Scanner 2');
""", {"Depth Scanner": "深度扫描"},
                     {"ADBE DepthScanner": "Depth Scanner", "ADBE DepthScanner 2": "Depth Scanner 2"})

    def test_live_layout_mismatch_and_absent_module_are_distinct_and_install_no_hook(self):
        cases = (
            ("", {**TITLE_LAYOUT, "path_bytes": "90"}, "title-layout-unsupported"),
            ("delete modules['TDB.dll'];", TITLE_LAYOUT, "title-host-not-ready"),
        )
        for setup, layout, expected in cases:
            with self.subTest(expected=expected):
                output = run_injected(
                    self, "\nprocess.stdout.write(JSON.stringify([messages[0].code, handlers.size]));",
                    {"Name": "名称"}, {"match": "Name"}, layout=layout, host_setup=setup)
                self.assertEqual(json.loads(output), [expected, 0])
