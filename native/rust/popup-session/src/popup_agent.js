// Popup typed-definition bridge, appended to the verified production agent.
//
// This extension installs no hooks and keeps no state between calls. Every
// call revalidates the live owner (GUID, parent, vtable, stream pointer and
// page rights) and the exact bytes before writing, then reads the result back.
// Addresses arrive as hex strings so 64-bit values never pass through a JS
// number.
(function () {
  var PROTOCOL = 1;
  var MAX_CAPACITY = 65536;
  var POPUP_FIELD_OFFSET = 0x70;

  function bytesToHex(buffer) {
    var bytes = new Uint8Array(buffer);
    var text = '';
    for (var i = 0; i < bytes.length; i++) {
      text += (bytes[i] < 16 ? '0' : '') + bytes[i].toString(16);
    }
    return text;
  }

  function hexToBytes(hex) {
    if (typeof hex !== 'string' || (hex.length % 2) !== 0) {
      throw new Error('invalid-hex');
    }
    var out = new Uint8Array(hex.length / 2);
    for (var i = 0; i < out.length; i++) {
      var byte = parseInt(hex.substr(i * 2, 2), 16);
      if (isNaN(byte)) {
        throw new Error('invalid-hex');
      }
      out[i] = byte;
    }
    return out;
  }

  function pointer(value, name) {
    if (typeof value !== 'string') {
      throw new Error('invalid-' + name);
    }
    var parsed = ptr(value);
    if (parsed.isNull()) {
      throw new Error('null-' + name);
    }
    return parsed;
  }

  var virtualQuery = null;
  var mbi = null;
  try {
    var kernel32 = Process.getModuleByName('kernel32.dll');
    var address = null;
    try {
      address = kernel32.getExportByName('VirtualQuery');
    } catch (inner) {
      address = Module.getExportByName('kernel32.dll', 'VirtualQuery');
    }
    virtualQuery = new NativeFunction(address, 'uint64', [
      'pointer',
      'pointer',
      'size_t'
    ]);
    mbi = Memory.alloc(48);
  } catch (error) {
    virtualQuery = null;
  }

  // Exact equivalent of the verified writer's MEM_PRIVATE|
  // PAGE_READWRITE check, without Frida's expensive range enumeration.
  function checkWritable(pointerValue, capacity) {
    if (virtualQuery !== null) {
      var written = Number(virtualQuery(pointerValue, mbi, 48));
      if (written < 40) {
        throw new Error('stream-not-writable');
      }
      var base = mbi.readPointer();
      var size = mbi.add(24).readU64().toNumber();
      var state = mbi.add(32).readU32();
      var protect = mbi.add(36).readU32();
      var type = mbi.add(40).readU32();
      if (state !== 0x1000 || protect !== 0x04 || type !== 0x20000) {
        throw new Error('stream-not-writable');
      }
      if (pointerValue.add(capacity).compare(base.add(size)) > 0) {
        throw new Error('capacity-outside-range');
      }
      return;
    }
    var range = Process.findRangeByAddress(pointerValue);
    if (range === null || range.protection !== 'rw-') {
      throw new Error('stream-not-writable');
    }
    if (pointerValue.add(capacity).compare(range.base.add(range.size)) > 0) {
      throw new Error('capacity-outside-range');
    }
  }

  function readExact(address, length) {
    var buffer = address.readByteArray(length);
    if (buffer === null) {
      throw new Error('read-failed');
    }
    return bytesToHex(buffer);
  }

  function readBytes(address, length) {
    var buffer = address.readByteArray(length);
    if (buffer === null) {
      throw new Error('read-failed');
    }
    return new Uint8Array(buffer);
  }

  function littleHex(bytes) {
    var text = '';
    for (var i = bytes.length - 1; i >= 0; i--) {
      text += (bytes[i] < 16 ? '0' : '') + bytes[i].toString(16);
    }
    return text;
  }

  function addressHex(value) {
    var text = String(value || '0x0').toLowerCase();
    if (text.indexOf('0x') === 0) {
      text = text.slice(2);
    }
    while (text.length < 16) {
      text = '0' + text;
    }
    return text;
  }

  function validate(args) {
    var address = pointer(args.address, 'address');
    var pointerValue = pointer(args.pointer, 'pointer');
    var parent = ptr(args.parent || '0x0');
    var vt = pointer(args.vt, 'vtable');
    var offset = Number(args.offset);
    if (offset < 0x40 || offset > 0x200) {
      throw new Error('invalid-offset');
    }
    var guid = String(args.guid || '').toLowerCase();
    if (!/^[0-9a-f]{32}$/.test(guid)) {
      throw new Error('invalid-guid');
    }
    // One header read plus one field read replace four independent memory
    // accesses per record, which dominates Frida JS round-trip cost.
    var head = readBytes(address, 40);
    if (bytesToHex(head.slice(8, 24).buffer) !== guid) {
      throw new Error('guid-changed');
    }
    if (littleHex(head.slice(0, 8)) !== addressHex(vt)) {
      throw new Error('vtable-changed');
    }
    if (littleHex(head.slice(32, 40)) !== addressHex(parent)) {
      throw new Error('parent-changed');
    }
    var stream = readBytes(address.add(offset), 8);
    if (littleHex(stream) !== addressHex(pointerValue)) {
      throw new Error('stream-changed');
    }
    var capacity = Number(args.capacity);
    if (!(capacity > 0 && capacity <= MAX_CAPACITY)) {
      throw new Error('invalid-capacity');
    }
    checkWritable(pointerValue, capacity);
    return { address: address, pointer: pointerValue, capacity: capacity };
  }

  function failure(error) {
    var text = String(error);
    if (error && error.stack) {
      var line = String(error.stack).split('\n')[1];
      if (line) {
        text += ' @' + line.replace(/^\s+/, '').slice(0, 120);
      }
    }
    return { ok: false, error: text };
  }

  function read(args) {
    try {
      var live = validate(args);
      return { ok: true, bytes: readExact(live.pointer, live.capacity) };
    } catch (error) {
      return failure(error);
    }
  }

  function write(args) {
    try {
      var live = validate(args);
      var target = args.target === undefined || args.target === null
        ? null
        : hexToBytes(String(args.target));
      if (target === null) {
        throw new Error('missing-target');
      }
      if (target.length + 1 > live.capacity) {
        throw new Error('capacity-exceeded');
      }
      for (var i = 0; i < target.length; i++) {
        if (target[i] === 0) {
          throw new Error('embedded-nul');
        }
      }
      if (args.expected !== undefined && args.expected !== null) {
        var expected = hexToBytes(String(args.expected));
        if (expected.length + 1 > live.capacity) {
          throw new Error('capacity-exceeded');
        }
        var current = hexToBytes(readExact(live.pointer, expected.length + 1));
        for (var j = 0; j < expected.length; j++) {
          if (current[j] !== expected[j]) {
            throw new Error('expected-bytes');
          }
        }
        if (current[expected.length] !== 0) {
          throw new Error('expected-nul');
        }
      }
      var payload = new Uint8Array(target.length + 1);
      payload.set(target, 0);
      payload[target.length] = 0;
      live.pointer.writeByteArray(payload);
      var readback = readExact(live.pointer, payload.length);
      var wanted = bytesToHex(payload.buffer);
      if (readback !== wanted) {
        throw new Error('readback-mismatch');
      }
      return { ok: true, bytes: String(args.target) };
    } catch (error) {
      return failure(error);
    }
  }

  function owner(address, guid, parent, pointer, offset, vt, capacity) {
    return {
      address: address,
      guid: guid,
      parent: parent,
      pointer: pointer,
      offset: offset,
      vt: vt,
      capacity: capacity
    };
  }

  function readMany(items) {
    var started = Date.now();
    try {
      if (!Array.isArray(items)) {
        throw new Error('invalid-items');
      }
      var results = [];
      for (var i = 0; i < items.length; i++) {
        var item = items[i];
        if (!Array.isArray(item) || item.length !== 7) {
          throw new Error('invalid-item');
        }
        results.push(read(owner(item[0], item[1], item[2], item[3], item[4], item[5], item[6])));
      }
      return { ok: true, results: results, ms: Date.now() - started };
    } catch (error) {
      return failure(error);
    }
  }

  var api = {
    aelocPopupPing: function () {
      return {
        ok: true,
        protocol: PROTOCOL,
        fieldOffset: POPUP_FIELD_OFFSET,
        virtualQuery: virtualQuery !== null
      };
    },
    aelocPopupRead: function (address, guid, parent, pointer, offset, vt, capacity) {
      return read(owner(address, guid, parent, pointer, offset, vt, capacity));
    },
    aelocPopupReadMany: readMany,
    aelocPopupWrite: function (address, guid, parent, pointer, offset, vt, capacity, expected, target) {
      var args = owner(address, guid, parent, pointer, offset, vt, capacity);
      args.expected = expected;
      args.target = target;
      return write(args);
    }
  };
  var merged = {};
  var existing = rpc.exports;
  if (existing && typeof existing === 'object') {
    for (var key in existing) {
      if (Object.prototype.hasOwnProperty.call(existing, key)) {
        merged[key] = existing[key];
      }
    }
  }
  for (var name in api) {
    if (Object.prototype.hasOwnProperty.call(api, name)) {
      merged[name] = api[name];
    }
  }
  rpc.exports = merged;
})();
