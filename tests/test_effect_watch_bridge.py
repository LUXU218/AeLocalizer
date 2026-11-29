import json
from pathlib import Path
import shutil
import subprocess
import unittest


NODE = shutil.which("node")
BRIDGE = Path(__file__).resolve().parents[1] / "jsx" / "parameter_bridge.jsx"

HARNESS = r"""
const assert = require("node:assert/strict");
const host = {pid: 431, creationTime: "0000000000002026", image: "AfterFX.exe"};
const $ = {global: {}};
const files = new Map(), tasks = new Map(), cancelled = [];
let now = 100000, taskId = 0, failWatchWrites = false;
class Date extends globalThis.Date {
    constructor(...args) { super(...(args.length ? args : [now])); }
}
class File {
    constructor(path) { this.path = path; this.parent = {fsName: "C:/isolated"}; }
    get exists() { return files.has(this.path); }
    get modified() { return new Date(files.get(this.path).modified); }
    open(mode) { assert.equal(mode, "w"); return true; }
    close() {}
    write(text) {
        files.set(this.path, {text, modified: now});
        return true;
    }
    remove() {
        if (files.get(this.path).locked) throw Error("文件正被读取");
        return files.delete(this.path);
    }
}
class ExternalObject {
    identity() { return JSON.stringify(host); }
    watchReport(encoded, token, text) {
        const lease = encoded.match(/.{4}/g).map(x => String.fromCharCode(parseInt(x, 16))).join("");
        const out = lease.replace("lease-" + token, "watch-" + token);
        assert.ok(files.has(lease));
        if (failWatchWrites) return 0;
        files.set(out, {text, modified: now});
        return 1;
    }
}
class CompItem {
    constructor(id, layers) { this.id = id; this.layers = layers; }
    get numLayers() { return this.layers.length; }
    layer(i) { return this.layers[i - 1]; }
}
function isValid(object) { return !!object && !object.invalid; }
const PropertyType = {PROPERTY: 1};
function effect(matchName, name) {
    return {
        matchName, name: matchName, label: name, failRead: false,
        get numProperties() {
            if (this.failRead) throw Error("暂时读不到参数");
            return 1;
        },
        property(index) {
            return {matchName: matchName + "-0001", name: this.label, propertyType: PropertyType.PROPERTY};
        }
    };
}
function layer(effects, id) {
    return {
        effects, failRead: false,
        get id() {
            if (id === undefined) throw Error("AE 2021 没有 Layer.id");
            return id;
        },
        property(matchName) {
            assert.equal(matchName, "ADBE Effect Parade");
            if (this.failRead) throw Error("暂时读不到效果栈");
            return {numProperties: this.effects.length, property: index => this.effects[index - 1]};
        }
    };
}
function project(activeItem) {
    return {file: {fsName: "C:/isolated/same-project.aep"}, activeItem, renderQueue: {rendering: false}};
}
const app = {
    version: "26.3x87", project: project(null),
    scheduleTask(command, interval, repeat) {
        assert.equal(interval, 750);
        assert.equal(repeat, true);
        tasks.set(++taskId, command);
        return taskId;
    },
    cancelTask(id) { cancelled.push(id); tasks.delete(id); }
};
function install(token, effects, expectedError, watchFolder = "C:/isolated/", includeExisting = false, expectedBuild = app.version, aliases = []) {
    const lease = watchFolder + "lease-" + token;
    const output = watchFolder + "watch-" + token;
    const wire = {
        targetHost: host, hostVersion: expectedBuild, hostVersionAliases: aliases,
        action: "watchEffects", operations: [],
        requestId: "watch-start-" + token, expires: now + 1_000,
        permit: "C:/isolated/relay-permit", output: "C:/isolated/relay-result",
        watch: {token, lease, output, effects, includeExisting}
    };
    files.set(lease, {modified: now});
    files.set(wire.permit, {modified: now});
    eval(bridge);
    const reply = JSON.parse(files.get(wire.output).text);
    if (expectedError) assert.match(reply.error, expectedError);
    else assert.equal(reply.error, undefined);
    assert.equal(reply.changed, 0);
    assert.deepEqual(reply.hostIdentity, host);
    files.delete(wire.permit);
    return {token, lease, output, task: taskId};
}
function result(watch) {
    const row = JSON.parse(files.get(watch.output).text);
    assert.equal(row.token, watch.token);
    return row;
}
function tick(watch, renew = true) {
    now += 750;
    if (renew) files.set(watch.lease, {modified: now});
    eval(tasks.get(watch.task));
    return files.has(watch.output) ? result(watch) : null;
}
function names(row) { return Array.from(row.parameters, parameter => parameter.name).sort(); }
"""


@unittest.skipUnless(NODE, "Node.js unavailable for JSX bridge fixture")
class EffectWatchBridgeTests(unittest.TestCase):
    def run_bridge(self, actions):
        bridge = BRIDGE.read_text(encoding="utf-8").replace("@@REQUEST@@", "wire")
        source = "const bridge = " + json.dumps(bridge) + ";\n" + HARNESS + actions
        run = subprocess.run([NODE, "-"], input=source, capture_output=True, encoding="utf-8")
        self.assertEqual(run.returncode, 0, run.stderr)

    def test_opt_in_includes_existing_effects_only_in_the_open_composition(self):
        self.run_bridge(r"""
const watched = layer([effect("Existing", "Existing label"), effect("Excluded", "Ignored label")]);
const open = new CompItem(20, [watched]);
app.project = project(open);
const watch = install("0".repeat(32), ["Existing", "New"], undefined, "C:/isolated/", true);
assert.deepEqual(names(result(watch)), ["Existing label"]);
watched.effects.push(effect("New", "New label"));
assert.deepEqual(names(tick(watch)), ["Existing label", "New label"]);
app.project.activeItem = new CompItem(21, [layer([effect("Existing", "Other composition label")])]);
assert.deepEqual(names(tick(watch)), ["Other composition label"]);
""")

    def test_build_check_accepts_equivalent_format_but_not_a_different_patch_or_build(self):
        self.run_bridge(r"""
app.project = project(new CompItem(7, [layer([])]));
app.version = "18.0.0x1";
install("f".repeat(32), [], /预期 18.0.1x1，脚本返回 18.0.0x1/,
        "C:/isolated/", true, "18.0.1x1", ["18.0.1.1"]);
app.version = "18.0.1x2";
install("f".repeat(32), [], /AE 构建不匹配/,
        "C:/isolated/", true, "18.0.1x1", ["18.0.1.1"]);
assert.equal(tasks.size, 0);
app.version = "18.0.1x1";
const guest = install("1".repeat(32), [], undefined,
        "C:/isolated/", true, "18.0.1x1", ["18.0.1.1"]);
assert.equal(result(guest).state, "watching");
app.version = "18.2.0x37";
const hostWatch = install("2".repeat(32), [], undefined,
        "C:/isolated/", true, "18.2x37", ["18.2.0x37", "18.2.0.37"]);
assert.equal(result(hostWatch).state, "watching");
""")

    def test_legacy_watch_reports_added_effect_even_without_native_parameter_labels(self):
        self.run_bridge(r"""
app.version = "18.2.0x37";
const oldLayer = layer([effect("Already loaded", "Not an addition")]);
app.project = project(new CompItem(7, [oldLayer]));
const watch = install("b".repeat(32), ["Already loaded", "BCC3Film Damage"]);
assert.deepEqual(result(watch).observedEffects, []);
const added = effect("BCC3Film Damage", "");
oldLayer.effects.push(added);
const observed = tick(watch);
assert.deepEqual(observed.observedEffects, ["BCC3Film Damage"]);
assert.deepEqual(observed.parameters, []);
oldLayer.effects.pop();
assert.deepEqual(tick(watch).observedEffects, []);
""")

    def test_failed_scheduled_write_preserves_the_last_report_and_recovers(self):
        self.run_bridge(r"""
app.version = "18.2.0x37";
const target = layer([]);
app.project = project(new CompItem(7, [target]));
const watch = install("c".repeat(32), ["BCC3Film Damage"]);
target.effects.push(effect("BCC3Film Damage", "启用颜色"));
failWatchWrites = true;
assert.equal(tick(watch).sequence, 1);
assert.deepEqual(result(watch).observedEffects, []);
failWatchWrites = false;
const report = tick(watch);
assert.equal(report.sequence, 2);
assert.deepEqual(report.observedEffects, ["BCC3Film Damage"]);
assert.deepEqual(names(report), ["启用颜色"]);
""")

    def test_zero_byte_initial_report_is_not_a_successful_watch_registration(self):
        self.run_bridge(r"""
app.version = "18.2.0x37";
app.project = project(new CompItem(7, [layer([])]));
failWatchWrites = true;
install("d".repeat(32), ["BCC3Film Damage"], /无法写入自动监听结果/);
assert.equal(tasks.size, 0);
assert.equal($.global.AeLocalizerEffectWatch, null);
""")

    def test_empty_layer_new_layer_and_duplicate_effect_are_observed_in_selection(self):
        self.run_bridge(r"""
const empty = layer([]);
const populated = layer([effect("BCC Glow", "Already present"), effect("S_Blur", "Other preset")]);
const comp = new CompItem(7, [empty, populated]);
app.project = project(comp);
const watch = install("1".repeat(32), ["BCC Glow", "S_Blur"]);
assert.equal(result(watch).state, "watching");
assert.equal(result(watch).sequence, 1);
assert.deepEqual(names(result(watch)), []);

populated.effects.reverse();
populated.effects[0].name = "My custom effect name";
assert.deepEqual(names(tick(watch)), []);
empty.effects.push(effect("Unselected", "Must not send"), effect("BCC Glow", "First on empty layer"));
let observed = tick(watch);
assert.deepEqual(names(observed), ["First on empty layer"]);
assert.deepEqual(JSON.parse(observed.parameters[0].id), ["BCC Glow", "BCC Glow-0001"]);

comp.layers.unshift(layer([effect("S_Blur", "New layer effect")]));
populated.effects.push(effect("BCC Glow", "Second instance"));
observed = tick(watch);
assert.deepEqual(names(observed), ["First on empty layer", "New layer effect", "Second instance"]);
populated.effects.pop();
assert.deepEqual(names(tick(watch)), ["First on empty layer", "New layer effect"]);
""")

    def test_opening_projects_and_switching_compositions_only_build_baselines(self):
        self.run_bridge(r"""
const first = new CompItem(9, [layer([], 22)]);
app.project = project(first);
const watch = install("2".repeat(32), ["BCC Glow"]);
const reopened = new CompItem(9, [layer([effect("BCC Glow", "Loaded from same path")], 22)]);
first.invalid = true;
app.project = project(reopened);
assert.deepEqual(names(tick(watch)), []);
reopened.layers[0].effects.push(effect("BCC Glow", "Added after reopen"));
assert.deepEqual(names(tick(watch)), ["Added after reopen"]);

const other = new CompItem(10, [layer([effect("BCC Glow", "Other composition")], 23)]);
app.project.activeItem = other;
other.layers[0].failRead = true;
assert.equal(tick(watch).state, "waiting");
app.project.activeItem = reopened;
assert.deepEqual(names(tick(watch)), []);

app.project.activeItem = null;
assert.equal(tick(watch).state, "waiting");
app.project.activeItem = reopened;
assert.deepEqual(names(tick(watch)), []);
""")

    def test_failed_reads_keep_observing_without_charging_a_partial_first_snapshot(self):
        self.run_bridge(r"""
const fx = effect("BCC Glow", "Already loaded");
const target = layer([fx], 5);
const comp = new CompItem(3, [target]);
app.project = project(comp);
target.failRead = true;
const watch = install("3".repeat(32), ["BCC Glow"]);
assert.equal(result(watch).state, "waiting");
target.failRead = false;
assert.deepEqual(names(tick(watch)), []);

const added = effect("BCC Glow", "Discovered parameter");
added.failRead = true;
target.effects.push(added);
assert.deepEqual(names(tick(watch)), []);
added.failRead = false;
assert.deepEqual(names(tick(watch)), ["Discovered parameter"]);
added.label = "Later visible parameter";
assert.deepEqual(names(tick(watch)), ["Later visible parameter"]);
""")

    def test_replacement_and_expiry_stop_the_old_scheduled_task(self):
        self.run_bridge(r"""
app.project = project(new CompItem(3, [layer([])]));
const old = install("4".repeat(32), ["BCC Glow"]);
const oldCall = tasks.get(old.task);
const replacement = install("5".repeat(32), ["BCC Glow"]);
assert.deepEqual(cancelled, [old.task]);
assert.equal(files.has(old.output), false);
eval(oldCall);
assert.equal(result(replacement).sequence, 1);
assert.equal(tick(replacement).sequence, 2);

now += 12_001;
assert.equal(tick(replacement, false), null);
assert.deepEqual(cancelled, [old.task, replacement.task]);
assert.equal($.global.AeLocalizerEffectWatch, null);

const disabled = install("6".repeat(32), ["BCC Glow"]);
files.delete(disabled.lease);
files.get(disabled.output).locked = true;
assert.equal(tick(disabled, false).sequence, 1);
assert.equal(cancelled.at(-1), disabled.task);
assert.equal($.global.AeLocalizerEffectWatch, null);
""")

    def test_does_not_recreate_report_if_lease_is_removed_during_read(self):
        self.run_bridge(r"""
const target = layer([]);
app.project = project(new CompItem(5, [target]));
const watch = install("7".repeat(32), ["BCC Glow"]);
const added = effect("BCC Glow", "Stopped during read");
Object.defineProperty(added, "numProperties", {
    get() { files.delete(watch.lease); return 1; }
});
target.effects.push(added);
assert.equal(tick(watch), null);
assert.equal(cancelled.at(-1), watch.task);
assert.equal($.global.AeLocalizerEffectWatch, null);
""")

    def test_invalid_schedule_receipt_clears_bootstrap_output(self):
        self.run_bridge(r"""
app.project = project(new CompItem(5, [layer([])]));
app.scheduleTask = () => undefined;
const watch = install("8".repeat(32), ["BCC Glow"], /AE 未确认新增效果观察任务/);
assert.equal(files.has(watch.output), false);
assert.equal($.global.AeLocalizerEffectWatch, null);
""")

    def test_watch_paths_accept_windows_drives_and_network_shares(self):
        self.run_bridge(r"""
app.project = project(new CompItem(5, [layer([])]));
const local = install("d".repeat(32), ["BCC Glow"], null, "C:\\isolated\\");
assert.equal(result(local).state, "watching");
const share = install("e".repeat(32), ["BCC Glow"], null, "//test-host/data/");
assert.equal(result(share).state, "watching");
install("f".repeat(32), ["BCC Glow"], /新增效果观察请求无效或已过期/, "relative/");
assert.equal(tick(share).state, "watching");
""")

    def test_large_effect_does_not_starve_later_candidates_and_readbacks_are_retained(self):
        self.run_bridge(r"""
const target = layer([], 20);
app.project = project(new CompItem(5, [target]));
const watch = install("9".repeat(32), ["BCC Glow", "S_Blur"]);
const large = effect("BCC Glow", "Many parameters");
const small = effect("S_Blur", "Small effect");
let slow = true;
Object.defineProperty(large, "numProperties", {
    get() { if (slow) now += 80; return 1; }
});
target.effects.push(large, small);
assert.deepEqual(names(tick(watch)), []);
assert.deepEqual(names(tick(watch)), ["Small effect"]);
slow = false;
small.failRead = true;
assert.deepEqual(names(tick(watch)), ["Many parameters", "Small effect"]);
target.effects.pop();
assert.deepEqual(names(tick(watch)), ["Many parameters"]);
""")

    def test_large_stack_resumes_without_publishing_an_incomplete_baseline(self):
        self.run_bridge(r"""
const loaded = effect("Ignored", "Already loaded but unselected");
const target = layer(Array(6000).fill(loaded), 20);
app.project = project(new CompItem(5, [target]));
app.project.revision = 1;
const watch = install("a".repeat(32), ["BCC Glow"]);

assert.equal(result(watch).state, "reading");
target.effects.unshift(effect("BCC Glow", "Pre-existing when first readable"));
app.project.revision++;
assert.equal(tick(watch).state, "reading");
let report = tick(watch);
assert.equal(report.state, "watching");
assert.deepEqual(names(report), []);

target.effects.push(effect("BCC Glow", "Confirmed addition"));
app.project.revision++;
assert.equal(tick(watch).state, "reading");
assert.deepEqual(names(tick(watch)), ["Confirmed addition"]);
""")

    def test_layer_reference_matching_resumes_after_reorder_on_older_ae(self):
        self.run_bridge(r"""
const layers = Array.from({length: 120}, () => layer([effect("BCC Glow", "Original layer")]));
app.project = project(new CompItem(5, layers));
app.project.revision = 1;
const watch = install("b".repeat(32), ["BCC Glow"]);
assert.equal(result(watch).state, "watching");

layers.reverse();
layers[0].effects.push(effect("BCC Glow", "Real addition after reorder"));
app.project.revision++;
assert.equal(tick(watch).state, "reading");
assert.deepEqual(names(tick(watch)), ["Real addition after reorder"]);
""")

    def test_completed_structure_can_read_parameters_in_the_next_tick(self):
        self.run_bridge(r"""
const target = layer(Array(5998).fill(effect("Ignored", "Unselected")), 20);
app.project = project(new CompItem(5, [target]));
app.project.revision = 1;
const watch = install("c".repeat(32), ["BCC Glow"]);
assert.equal(result(watch).state, "watching");

target.effects.push(effect("BCC Glow", "Confirmed addition"));
app.project.revision++;
assert.deepEqual(names(tick(watch)), []);
assert.deepEqual(names(tick(watch)), ["Confirmed addition"]);
""")
