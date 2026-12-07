# -*- coding: utf-8 -*-
"""Independent process helper for guard lock tests.

Usage: py -3 tests/guard_lock_holder.py <kind> <mode> <data_root> [seconds]

kind: new | old-python | old-rust
mode: hold | acquire
"""
import ctypes
import hashlib
import os
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from runtime import managed_guard

PREFIX = "Global\\AeLocalizerManagedGuard-"


def _name(path):
    return PREFIX + hashlib.sha256(path.encode("utf-8")).hexdigest()[:24]


def _old_python_name(data_root):
    path = os.path.abspath(data_root).replace("/", "\\")
    return _name(path)


def _old_rust_name(data_root):
    raw = os.fspath(data_root).replace("/", "\\")
    path = os.path.abspath(raw).replace("/", "\\")
    if raw.endswith("\\") and not path.endswith("\\"):
        path += "\\"
    return _name(path)


def _acquire_name(name):
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_wchar_p]
    kernel.CreateMutexW.restype = ctypes.c_void_p
    kernel.CloseHandle.argtypes = [ctypes.c_void_p]
    kernel.CloseHandle.restype = ctypes.c_int
    handle = kernel.CreateMutexW(None, 0, name)
    if not handle:
        return None
    if ctypes.get_last_error() == 183:  # ERROR_ALREADY_EXISTS
        kernel.CloseHandle(handle)
        return None
    return handle


def _close(handle):
    if handle is None:
        return
    if hasattr(handle, "close"):
        handle.close()
        return
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CloseHandle.argtypes = [ctypes.c_void_p]
    kernel.CloseHandle.restype = ctypes.c_int
    kernel.CloseHandle(ctypes.c_void_p(handle))


def main(argv):
    if len(argv) < 4:
        print("usage: guard_lock_holder.py <kind> <mode> <data_root> [seconds]",
              flush=True)
        return 64
    kind, mode, data_root = argv[1], argv[2], argv[3]
    seconds = float(argv[4]) if len(argv) > 4 else 60.0
    if kind == "new":
        handle = managed_guard._mutex(data_root)
    elif kind == "old-python":
        handle = _acquire_name(_old_python_name(data_root))
    elif kind == "old-rust":
        handle = _acquire_name(_old_rust_name(data_root))
    else:
        print("unknown kind", flush=True)
        return 64
    if mode not in ("hold", "acquire"):
        print("unknown mode", flush=True)
        return 64
    if not handle:
        print("BUSY", flush=True)
        return 2
    print("LOCKED", flush=True)
    if mode == "hold":
        time.sleep(seconds)
        return 0
    _close(handle)
    print("FREE", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
