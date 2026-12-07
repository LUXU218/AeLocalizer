# -*- coding: utf-8 -*-
"""Guard lock compatibility and real cross-process tests.

The tests that need a built guard-host use ``AELOC_GUARD_HOST_EXE``.
Pure Python process tests run whenever Windows is available.
"""
import ctypes
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

from runtime import managed_guard

EXE = os.environ.get("AELOC_GUARD_HOST_EXE", "")
WINDOWS = os.name == "nt"
PROJECT_ROOT = Path(__file__).resolve().parents[1]
HELPER = Path(__file__).with_name("guard_lock_holder.py")
KERNEL = ctypes.WinDLL("kernel32", use_last_error=True)
KERNEL.CloseHandle.argtypes = [ctypes.c_void_p]
KERNEL.CloseHandle.restype = ctypes.c_int


def _close(handle):
    if not handle:
        return
    if hasattr(handle, "close"):
        handle.close()
        return
    KERNEL.CloseHandle(ctypes.c_void_p(handle))


def _close_process(proc):
    for stream in (proc.stdout, proc.stderr):
        if stream is not None:
            stream.close()


def _wait_guard_ready(root, timeout=30):
    log = Path(root, "guard_runtime", "out", "managed_guard.log")
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            if "managed control ready" in log.read_text(encoding="utf-8", errors="replace"):
                return
        except OSError:
            pass
        time.sleep(0.1)
    raise AssertionError("guard did not become ready: " + str(root))


def _stop_guard(root, proc, timeout=30):
    control = Path(root, "guard_runtime", "control")
    control.mkdir(parents=True, exist_ok=True)
    path = control / "request.json"
    payload = json.dumps({
        "protocol": "aeloc-managed-guard/1",
        "gen": 1,
        "request_id": "f1-stop",
        "mode": "stop",
    })
    temporary = path.with_suffix(".tmp.write")
    temporary.write_text(payload, encoding="utf-8")
    os.replace(temporary, path)
    proc.wait(timeout=timeout)


def _helper_env():
    env = os.environ.copy()
    env["PYTHONPATH"] = os.pathsep.join(filter(None, (
        str(PROJECT_ROOT), env.get("PYTHONPATH", ""))))
    return env


def _start_helper(kind, mode, root, seconds="60"):
    return subprocess.Popen(
        [sys.executable, str(HELPER), kind, mode, str(root), str(seconds)],
        cwd=str(PROJECT_ROOT),
        env=_helper_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def _wait_helper(proc, expected="LOCKED", timeout=20):
    deadline = time.time() + timeout
    while time.time() < deadline:
        line = proc.stdout.readline()
        if line:
            if expected in line:
                return line.strip()
        elif proc.poll() is not None:
            break
        else:
            time.sleep(0.05)
    raise AssertionError("helper did not report %s: %s" % (expected, proc.stderr.read()))


def _run_helper(kind, mode, root, timeout=20):
    result = subprocess.run(
        [sys.executable, str(HELPER), kind, mode, str(root), "1"],
        cwd=str(PROJECT_ROOT),
        env=_helper_env(),
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return result


class CrossProcessLockTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not (WINDOWS and EXE):
            raise unittest.SkipTest("set AELOC_GUARD_HOST_EXE on Windows")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="aeloc_f1_")
        self.root = Path(self.tmp.name, "guard")
        self.root.mkdir()
        self.dict_dir = Path(self.tmp.name, "engine_dict")
        self.dict_dir.mkdir()
        self.procs = []
        self.handle = None

    def tearDown(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
        _close(self.handle)
        self.tmp.cleanup()

    def _start(self, root):
        env = os.environ.copy()
        env.pop("AELOC_POPUP_BACKEND", None)
        proc = subprocess.Popen(
            [EXE, "--data-root", str(root), "--engine-dict", str(self.dict_dir)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.procs.append(proc)
        return proc

    def _hold_python(self, root):
        handle = managed_guard._mutex(str(root))
        self.assertIsNotNone(handle, "python could not take " + str(root))
        self.handle = handle
        return handle

    def _engine_sees_lock(self, data_root):
        env = os.environ.copy()
        env["AELOC_DATA_ROOT"] = str(data_root)
        output = subprocess.check_output(
            [
                sys.executable,
                "-c",
                "from core import engine; print(engine._profile_runtime_mutex_exists())",
            ],
            cwd=str(PROJECT_ROOT),
            env=env,
            text=True,
        )
        return output.strip() == "True"

    def _variants(self):
        root = str(self.root)
        return [
            root + "\\",
            root.replace("\\", "/"),
            root.upper(),
            root + "\\.",
            root + "\\..\\" + self.root.name,
        ]

    def test_python_lock_rejects_rust_variants(self):
        self._hold_python(self.root)
        for variant in self._variants():
            with self.subTest(variant=variant):
                proc = self._start(variant)
                self.assertEqual(proc.wait(timeout=15), 4)
        _close(self.handle)
        self.handle = None
        self._hold_python(str(self.root) + "\\")

    def test_rust_lock_rejects_python_variants(self):
        self._hold_python(self.root)
        _close(self.handle)
        self.handle = None

        proc = self._start(self.root)
        _wait_guard_ready(self.root)
        for variant in self._variants():
            with self.subTest(variant=variant):
                handle = managed_guard._mutex(variant)
                _close(handle)
                self.assertIsNone(handle)
        _stop_guard(self.root, proc)
        self.assertIsNotNone(proc.poll())
        self._hold_python(str(self.root) + "\\")

    def test_rust_rust_variants_reject_second_guard(self):
        first = self._start(self.root)
        _wait_guard_ready(self.root)
        try:
            second = self._start(str(self.root) + "\\")
            self.assertEqual(second.wait(timeout=15), 4)
        finally:
            _stop_guard(self.root, first)

    def test_engine_sees_rust_lock_via_variants(self):
        proc = self._start(self.root)
        _wait_guard_ready(self.root)
        try:
            for variant in [str(self.root), str(self.root) + "\\", str(self.root).upper()]:
                with self.subTest(variant=variant):
                    self.assertTrue(self._engine_sees_lock(variant))
        finally:
            _stop_guard(self.root, proc)
        self.assertFalse(self._engine_sees_lock(str(self.root)))

    def test_engine_sees_python_lock_via_variants(self):
        self._hold_python(self.root)
        for variant in [str(self.root), str(self.root) + "\\", str(self.root).upper()]:
            with self.subTest(variant=variant):
                self.assertTrue(self._engine_sees_lock(variant))
        _close(self.handle)
        self.handle = None
        self.assertFalse(self._engine_sees_lock(str(self.root)))

    def test_lock_released_after_guard_stop(self):
        proc = self._start(self.root)
        _wait_guard_ready(self.root)
        _stop_guard(self.root, proc)
        self.assertIsNotNone(proc.poll())
        self._hold_python(str(self.root) + "\\")

    def test_lock_released_after_guard_kill(self):
        proc = self._start(self.root)
        _wait_guard_ready(self.root)
        proc.kill()
        proc.wait(timeout=15)
        self._hold_python(str(self.root) + "\\")


class PythonProcessLockTest(unittest.TestCase):
    """P1: both lock owner and competing acquirer are independent processes."""

    @classmethod
    def setUpClass(cls):
        if not WINDOWS:
            raise unittest.SkipTest("Windows named mutex required")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="aeloc_f1_py_")
        self.root = Path(self.tmp.name, "guard")
        self.root.mkdir()
        self.procs = []

    def tearDown(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            _close_process(proc)
        self.tmp.cleanup()

    def _hold(self, kind, root, seconds="60"):
        proc = _start_helper(kind, "hold", root, seconds)
        self.procs.append(proc)
        _wait_helper(proc)
        return proc

    def _acquire(self, kind, root):
        return _run_helper(kind, "acquire", root)

    def test_two_independent_python_processes_are_exclusive(self):
        holder = self._hold("new", self.root)
        for variant in [
            str(self.root),
            str(self.root) + "\\",
            str(self.root).replace("\\", "/"),
            str(self.root).upper(),
            str(self.root) + "\\.",
            str(self.root) + "\\..\\" + self.root.name,
        ]:
            with self.subTest(variant=variant):
                result = self._acquire("new", variant)
                self.assertEqual(result.returncode, 2,
                                 result.stdout + result.stderr)
        holder.kill()
        holder.wait(timeout=10)
        self.assertEqual(self._acquire("new", self.root).returncode, 0)

    def test_normal_exit_releases_python_lock(self):
        holder = self._hold("new", self.root, "1")
        holder.wait(timeout=10)
        self.assertEqual(self._acquire("new", str(self.root) + "\\").returncode, 0)

    def test_kill_releases_python_lock(self):
        holder = self._hold("new", self.root)
        holder.kill()
        holder.wait(timeout=10)
        self.assertEqual(self._acquire("new", self.root).returncode, 0)

    def test_new_python_lock_rejects_legacy_holders(self):
        for kind, root in (
            ("old-python", self.root),
            ("old-python", str(self.root).upper()),
            ("old-rust", str(self.root) + "\\"),
            ("old-rust", str(self.root).replace("\\", "/")),
        ):
            with self.subTest(kind=kind, root=str(root)):
                holder = self._hold(kind, root)
                result = self._acquire("new", self.root)
                self.assertEqual(result.returncode, 2,
                                 result.stdout + result.stderr)
                holder.kill()
                holder.wait(timeout=10)

    def test_new_python_lock_blocks_legacy_acquire(self):
        holder = self._hold("new", self.root)
        for kind in ("old-python", "old-rust"):
            with self.subTest(kind=kind):
                result = self._acquire(kind, self.root)
                self.assertEqual(result.returncode, 2,
                                 result.stdout + result.stderr)
        holder.kill()
        holder.wait(timeout=10)

    def test_new_python_lock_after_legacy_normal_exit(self):
        holder = self._hold("old-python", self.root, "1")
        holder.wait(timeout=10)
        self.assertEqual(self._acquire("new", self.root).returncode, 0)

    def test_new_python_lock_after_legacy_kill(self):
        holder = self._hold("old-rust", str(self.root) + "\\")
        holder.kill()
        holder.wait(timeout=10)
        self.assertEqual(self._acquire("new", self.root).returncode, 0)

    def test_python_guard_process_refuses_legacy_lock_without_side_effects(self):
        holder = self._hold("old-python", self.root)
        env = os.environ.copy()
        env["AELOC_DATA_ROOT"] = str(self.root)
        env["AELOC_ENGINE_DICT"] = str(Path(self.tmp.name, "engine_dict"))
        env["PYTHONPATH"] = os.pathsep.join(filter(None, (
            str(PROJECT_ROOT), env.get("PYTHONPATH", ""))))
        result = subprocess.run(
            [sys.executable, str(PROJECT_ROOT / "runtime" / "managed_guard.py")],
            cwd=str(PROJECT_ROOT),
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )
        self.assertEqual(result.returncode, 4, result.stdout + result.stderr)
        self.assertFalse((self.root / "guard_runtime").exists())
        holder.kill()
        holder.wait(timeout=10)


class LegacyLockCompatibilityTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not (WINDOWS and EXE):
            raise unittest.SkipTest("set AELOC_GUARD_HOST_EXE on Windows")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="aeloc_f1_legacy_")
        self.root = Path(self.tmp.name, "guard")
        self.root.mkdir()
        self.dict_dir = Path(self.tmp.name, "engine_dict")
        self.dict_dir.mkdir()
        self.procs = []

    def tearDown(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            _close_process(proc)
        self.tmp.cleanup()

    def _start_old(self, kind, root, seconds="60"):
        proc = _start_helper(kind, "hold", root, seconds)
        self.procs.append(proc)
        _wait_helper(proc)
        return proc

    def _start_guard(self, root):
        env = os.environ.copy()
        env.pop("AELOC_POPUP_BACKEND", None)
        proc = subprocess.Popen(
            [EXE, "--data-root", str(root), "--engine-dict", str(self.dict_dir)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.procs.append(proc)
        return proc

    def _assert_guard_blocked(self, root):
        proc = self._start_guard(root)
        self.assertEqual(proc.wait(timeout=15), 4)

    def _start_ready_guard(self, root):
        proc = self._start_guard(root)
        _wait_guard_ready(root)
        return proc

    def _engine_sees_lock(self, data_root):
        env = os.environ.copy()
        env["AELOC_DATA_ROOT"] = str(data_root)
        output = subprocess.check_output(
            [
                sys.executable,
                "-c",
                "from core import engine; print(engine._profile_runtime_mutex_exists())",
            ],
            cwd=str(PROJECT_ROOT),
            env=env,
            text=True,
        )
        return output.strip() == "True"

    def test_upgrade_requires_legacy_guard_exit(self):
        old = self._start_old("old-python", self.root)
        self._assert_guard_blocked(self.root)
        self.assertFalse((self.root / "guard_runtime").exists())
        old.kill()
        old.wait(timeout=10)
        guard = self._start_ready_guard(self.root)
        _stop_guard(self.root, guard)
        self.assertIsNotNone(guard.poll())

    def test_legacy_rust_trailing_separator_blocks_guard(self):
        old = self._start_old("old-rust", str(self.root) + "\\")
        self._assert_guard_blocked(self.root)
        old.kill()
        old.wait(timeout=10)
        guard = self._start_ready_guard(self.root)
        _stop_guard(self.root, guard)

    def test_normal_exit_of_legacy_guard_allows_new_guard(self):
        old = self._start_old("old-python", self.root, "1")
        old.wait(timeout=10)
        guard = self._start_ready_guard(self.root)
        _stop_guard(self.root, guard)

    def test_kill_of_legacy_guard_allows_new_guard(self):
        old = self._start_old("old-rust", self.root)
        old.kill()
        old.wait(timeout=10)
        guard = self._start_ready_guard(self.root)
        _stop_guard(self.root, guard)

    def test_engine_detects_legacy_python_and_rust_locks(self):
        for kind, root in (
            ("old-python", self.root),
            ("old-rust", str(self.root) + "\\"),
        ):
            with self.subTest(kind=kind):
                old = self._start_old(kind, root)
                try:
                    self.assertTrue(self._engine_sees_lock(self.root))
                finally:
                    old.kill()
                    old.wait(timeout=10)
                self.assertFalse(self._engine_sees_lock(self.root))

    def test_new_guard_blocks_legacy_acquire(self):
        guard = self._start_ready_guard(self.root)
        try:
            for kind in ("old-python", "old-rust"):
                with self.subTest(kind=kind):
                    result = _run_helper(kind, "acquire", self.root)
                    self.assertEqual(result.returncode, 2,
                                     result.stdout + result.stderr)
        finally:
            _stop_guard(self.root, guard)


if __name__ == "__main__":
    unittest.main(verbosity=2)
