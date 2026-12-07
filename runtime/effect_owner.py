# -*- coding: utf-8 -*-
"""Effect DisplayHook owned by the managed runtime (single Frida host)."""
from __future__ import annotations

import threading


class EffectOwner:
    def __init__(self, data_root, project_root, redraw=None, log=None,
                 check_host=None, host_status=None):
        self.data_root = data_root
        self.project_root = project_root
        self.redraw = redraw
        self.log = log or (lambda m: None)
        self.check_host = check_host
        self.host_status = host_status
        self.hook = None
        self.host = None
        self.sig = None
        self.gen = 0
        self.desired = "off"
        self.attaching = False
        self.pending_hook = None
        self.pending_host = None
        self.lock = threading.RLock()
        self.closing = False
        self.restore_pass = False
        self.restore_ready = False
        self._stop_progress = None
        self.toggle_redraw_gen = None

    def _check_host(self, host):
        if not isinstance(host, dict):
            raise RuntimeError("host")
        pid = int(host.get("pid") or 0)
        ctime = int(host.get("ctime") or 0)
        image = str(host.get("image") or "")
        if not pid or not ctime or not image:
            raise RuntimeError("host")
        if self.check_host is None:
            raise RuntimeError("host-validator")
        try:
            actual = self.check_host(host)
        except Exception:
            actual = None
        if not actual:
            raise RuntimeError("host-unknown")
        if (int(actual.get("ctime") or 0) != ctime
                or str(actual.get("image") or "").lower() != image.lower()):
            raise RuntimeError("host-mismatch")
        return pid

    def _owned(self, host):
        if not self.host:
            raise RuntimeError("no-effect-owner")
        if (int(host.get("pid") or 0) != int(self.host.get("pid") or 0)
                or int(host.get("ctime") or 0) != int(self.host.get("ctime") or 0)
                or str(host.get("image") or "").lower()
                != str(self.host.get("image") or "").lower()):
            raise RuntimeError("host-owner-mismatch")
        self._check_host(host)

    def _ensure(self, req, gen):
        host = req.get("host") or {}
        pid = self._check_host(host)
        payload = req.get("payload") or {}
        scope = payload.get("effect_scope")
        if scope is not None and (not isinstance(scope, list) or any(
                not isinstance(name, str) or not name or "\x1f" in name for name in scope)):
            raise RuntimeError("invalid-effect-scope")
        sig = (pid, int(host.get("ctime") or 0), str(payload.get("sig") or ""),
               int(payload.get("table_len") or 0), None if scope is None else frozenset(scope))
        with self.lock:
            if gen != self.gen or self.desired != "on":
                raise RuntimeError("stale-effect-gen")
            if self.attaching:
                raise RuntimeError("effect-busy")
            if (self.hook is not None and self._same_host(self.host, host)
                    and self.sig == sig and self.hook.running()):
                return {"running": True, "paused": self.hook.paused(),
                        "pid": pid, "cached": True}
            if self.hook is not None and self.host and (
                    int(self.host.get("pid") or 0) != pid
                    or int(self.host.get("ctime") or 0) != int(host.get("ctime") or 0)
                    or str(self.host.get("image") or "").lower()
                    != str(host.get("image") or "").lower()):
                st = "unknown"
                if self.host_status:
                    try:
                        st = self.host_status(self.host)
                    except Exception:
                        st = "unknown"
                if st != "dead":
                    raise RuntimeError("host-busy:%s" % st)
            if self.hook is not None:
                if self._same_host(self.host, host):
                    progress = self.hook.restore_titles()
                    self._redraw(pid)
                    if progress is None or progress["pending"]:
                        raise RuntimeError("effect-restore-pending")
                self.stop()
            from core.live_hook import DisplayHook

            hook = DisplayHook()
            hook.on_patch = (lambda: self._redraw(pid))
            self.attaching = True
            self.pending_hook = hook
            self.pending_host = dict(host)
        try:
            ok = hook.ensure(
                pid, payload.get("table") or {},
                payload.get("real_names") or (),
                payload.get("ui_title_ret") or 0, effect_scope=scope,
                title_names=payload.get("title_names"), start_paused=True)
        except Exception:
            # Keep attaching=True across the cleanup barrier so a new ensure
            # cannot attach while the old script is still unloading.
            try:
                hook.stop()
            except Exception:
                pass
            with self.lock:
                self.attaching = False
                self.pending_hook = None
                self.pending_host = None
            raise
        with self.lock:
            stale = (gen != self.gen or self.desired != "on")
            if ok and (not stale or self.closing or self.desired == "restore"):
                self.attaching = False
                self.pending_hook = None
                self.pending_host = None
                self.hook = hook
                self.host = dict(host)
                self.sig = sig
                if self.closing:
                    raise RuntimeError("effect-stopping")
                if stale:
                    # Keep the attached script's title records for the pending OFF.
                    raise RuntimeError("stale-effect-gen")
                return {"running": True, "paused": hook.paused(),
                        "pid": pid, "cached": False,
                        "stats": dict(getattr(hook, "last_stats", {}) or {})}
        # stale/failed: retain attaching barrier until unload completes.
        try:
            hook.stop()
        except Exception:
            pass
        with self.lock:
            self.attaching = False
            self.pending_hook = None
            self.pending_host = None
        if not ok and not stale:
            return {"running": False, "host": dict(host),
                    "error": hook.last_error,
                    "error_code": getattr(hook, "last_error_code", "")}
        raise RuntimeError("stale-effect-gen")

    def _redraw(self, pid):
        if self.redraw:
            try:
                self.redraw(pid)
            except Exception:
                pass

    def _same_host(self, a, b):
        return bool(isinstance(a, dict) and isinstance(b, dict)
                    and int(a.get("pid") or 0) == int(b.get("pid") or 0)
                    and int(a.get("ctime") or 0) == int(b.get("ctime") or 0)
                    and str(a.get("image") or "").lower()
                    == str(b.get("image") or "").lower())

    def _restore(self, host, candidates, gen, *, detaching):
        active = self.host if self.hook is not None else self.pending_host
        target = active or host
        try:
            self._check_host(target)
            dead = False
        except RuntimeError:
            if not self.host_status or self.host_status(target) != "dead":
                raise
            dead = True
        if active and not any(self._same_host(active, candidate)
                              for candidate in candidates):
            if not dead or self.attaching or detaching:
                raise RuntimeError("host-owner-mismatch")
            self._check_host(host)
        if gen < self.gen:
            raise RuntimeError("stale-effect-gen")
        self.gen = gen
        self.desired = "restore"
        if self.attaching:
            return {"ok": False, "pending": "attaching"}
        if self.hook is not None and not dead:
            progress = self.hook.restore_titles(detaching=detaching)
            if progress is None:
                return {"ok": False, "error": self.hook.last_error}
            if self.toggle_redraw_gen != gen or progress["pending"]:
                self.toggle_redraw_gen = gen
                self._redraw(int(target["pid"]))
                return {"ok": False, "pending": "titles"}
        if not detaching and not self._same_host(target, host):
            # A single owner can acknowledge the current AE after the previous
            # owner's title writes have been drained or its process has exited.
            try:
                self._check_host(host)
            except RuntimeError:
                pass
            else:
                return {"ok": True, "host": dict(host), "restored_host": dict(target)}
        return {"ok": True, "host": dict(target)}

    def handle(self, req):
        op = str(req.get("op") or "")
        if op not in ("ensure", "pause", "restore", "resume", "stop", "ping", "stats",
                      "setreal", "invalidate"):
            raise RuntimeError("op")
        gen = int(req.get("gen") or 0)
        host = req.get("host") or {}
        if op == "ensure":
            # Validate the requested host and existing owner BEFORE committing
            # gen/desired. A rejected old-host request must not cancel a newer
            # accepted attach or mutate the owner generation.
            self._check_host(host)
            with self.lock:
                if self.closing:
                    raise RuntimeError("effect-stopping")
                if gen < self.gen:
                    raise RuntimeError("stale-effect-gen")
                if (self.hook is not None and self.host
                        and not self._same_host(self.host, host)):
                    st = self.host_status(self.host) if self.host_status else "unknown"
                    if st != "dead":
                        raise RuntimeError("host-busy:%s" % st)
                if self.attaching and not self._same_host(self.pending_host, host):
                    raise RuntimeError("effect-busy")
                if gen > self.gen:
                    self.gen = gen
                self.desired = "on"
            return self._ensure(req, gen)
        with self.lock:
            if self.closing and op not in ("ping", "stats"):
                raise RuntimeError("effect-stopping")
            if op == "ping":
                if self.hook is None:
                    return {"running": False, "pid": 0}
                self._owned(host)
                return {"running": bool(self.hook.running()),
                        "pid": int((self.host or {}).get("pid") or 0)}
            if op == "stats":
                # read-only: never mutates gen/desired
                if gen < self.gen:
                    raise RuntimeError("stale-effect-gen")
                if self.hook is None:
                    return {"ok": False, "paused": False, "pid": 0,
                            "panes": 0, "script_error": "no-effect-owner"}
                self._owned(host)
                st = {}
                try:
                    st.update(dict(self.hook.stats() or {}))
                except Exception as exc:
                    st["stats_error"] = str(exc)[:160]
                st.update({
                    "ok": bool(self.hook.running()),
                    "paused": bool(self.hook.paused()),
                    "pid": int((self.host or {}).get("pid") or 0),
                    "panes": int(self.hook.panes()),
                    "last_error": str(getattr(self.hook, "last_error", "")),
                    "script_error": str(getattr(self.hook, "last_error", "")),
                    "script_errors": int(getattr(self.hook,
                                                  "last_error_count", 0)),
                })
                return st
            if op in ("restore", "stop"):
                if not host:
                    raise RuntimeError("host")
                payload = req.get("payload") or {}
                candidates = (host, payload.get("previous_host"), payload.get("attempted_host"))
                restoring = self._restore(
                    host, candidates, gen, detaching=op == "stop")
                if op == "restore":
                    return restoring
                if not restoring["ok"]:
                    return {"stopped": False, **restoring}
                self.stop()
                self.desired = "off"
                return {"stopped": True}
            # Mutating ops: validate host/ownership/pending identity first,
            # then atomically commit generation/desired.
            if self.hook is not None and self.host:
                self._owned(host)
            elif self.attaching:
                if not self._same_host(self.pending_host, host):
                    raise RuntimeError("host-owner-mismatch")
                self._check_host(host)
            else:
                self._check_host(host)
            if gen < self.gen:
                raise RuntimeError("stale-effect-gen")
            if gen > self.gen:
                self.gen = gen
            if op == "pause":
                self.desired = "off"
                if self.hook is None and not self.attaching:
                    return {"ok": True, "no-owner": True}
                if self.attaching:
                    # Don't pretend OFF completed while an ensure is in flight;
                    # its post-attach gen check will stop/discard it.
                    return {"ok": False, "pending": "attaching"}
                return {"ok": bool(self.hook and self.hook.pause())}
            if op == "resume":
                ok = bool(self.hook and self.hook.resume())
                if ok:
                    self.desired = "on"
                    self.toggle_redraw_gen = None
                return {"ok": ok}
            if op == "setreal":
                payload = req.get("payload") or {}
                return {"ok": bool(self.hook and self.hook.set_real_names(
                    payload.get("names") or [], title_names=payload.get("title_names")))}
            if op == "invalidate":
                return {"count": int(self.hook.invalidate() if self.hook else 0)}
            raise RuntimeError("op")

    def prepare_stop(self):
        """Keep the effect hook attached until its display caches are restored."""
        with self.lock:
            self.closing = True
            self.desired = "off"
            if self.attaching:
                return False
            if self.hook is None or self.restore_ready:
                return True
            try:
                self._owned(self.host)
            except RuntimeError:
                return bool(self.host_status and self.host_status(self.host) == "dead")
            progress = self.hook.restore_titles()
            if progress is None:
                return False
            wake = progress.get("wake") or {}
            count = progress["pending"]
            reason = wake.get("restoreBlock", "")
            state = count, reason, bool(wake.get("read"))
            if count and wake and state != self._stop_progress:
                self._stop_progress = state
                self.log("effect title restore pending=%d reason=%s wake=%s/%s" % (
                    count, reason or "-", wake.get("read", 0), wake.get("posted", 0)))
            if not self.restore_pass or progress["pending"]:
                self.restore_pass = True
                self._redraw(int(self.host["pid"]))
                return False
            self.restore_ready = True
            self.log("effect titles restored: streams=%d panes=%d" % (
                progress.get("restored", 0), progress.get("restored_panes", 0)))
            if progress.get("sample"):
                self.log("restored original effect titles %s" % " | ".join(progress["sample"]))
            return True

    def stop(self):
        with self.lock:
            if self.hook is not None:
                self.sig = None
                self.hook.stop()
                self.hook = None
                self.host = None
