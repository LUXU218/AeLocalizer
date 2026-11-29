"""Native title restore uses each pane's recorded caption when translations collide."""

import unittest

from tests.test_live_hook_lookup import NODE, run_injected


@unittest.skipUnless(NODE, "Node.js is needed to run the injected script")
class EffectReverseCollisionTest(unittest.TestCase):
    def test_shared_translation_restores_each_original_and_keeps_unowned_title(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const shine = makePane({caption: 'Shine'}, effectPath('shine'));
const glow = makePane({caption: ' Glow'}, effectPath('glow'));
const manual = makePane({caption: '发光'}, effectPath('glow'));
[shine, glow, manual].forEach(pane => getName(pane));
assert.deepEqual(nativeWrites, [[shine.base, '发光'], [glow.base, '发光']]);

// OFF can arrive between a native GetName's entry and its return.
assert.equal(getName(shine, () => rpc.exports.restoreTitles().pending), '发光');
assert.equal(nativeCaption(shine), 'Shine');
assert.equal(nativeCaption(glow), '发光');
assert.equal(rpc.exports.restoreTitles().pending, 1);
assert.equal(getName(shine), 'Shine');
assert.equal(getName(glow), '发光');
assert.equal(getName(glow), ' Glow');
assert.equal(getName(manual), '发光');
const off = rpc.exports.restoreTitles();
assert.equal(off.pending, 0);
assert.deepEqual(off.sample, ['Shine', ' Glow']);
assert.deepEqual(nativeWrites, [[shine.base, '发光'], [glow.base, '发光'],
                               [shine.base, 'Shine'], [glow.base, ' Glow']]);
""", {"Shine": "发光", "Glow": "发光"}, {"shine": "Shine", "glow": "Glow"})

    def test_destruction_discards_record_before_an_address_can_be_recycled(self):
        run_injected(self, r"""
rpc.exports.setpaused(false);
const old = makePane({caption: 'Glow'}, effectPath('glow'));
getName(old);
assert.equal(rpc.exports.restoreTitles().pending, 1);
destroyPane(old);
const reused = makePane({caption: '发光'}, effectPath('glow'), old);
assert.equal(getName(reused), '发光');
assert.equal(rpc.exports.restoreTitles().pending, 0);
assert.deepEqual(nativeWrites, [[old.base, '发光']]);
""", {"Glow": "发光"}, {"glow": "Glow"})
