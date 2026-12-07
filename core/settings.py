"""Persist workbench and background preferences as UTF-8 JSON in the data root."""
from __future__ import annotations

import json
import os
import tempfile
from typing import Any, Dict

from .native_backend import selected

FILE_NAME = "settings.json"
_REMOVED_WALLPAPER_SETTINGS = (
    "bg_we_id", "bg_scene_we_id", "bg_scene_dir", "we_tune",
    "we_scene_fail", "we_scene_props", "we_props_pending",
)


def _remove_old_wallpaper(obj):
    live_scene = any(isinstance(obj.get(key), str) and obj[key].strip()
                     for key in ("bg_scene_we_id", "bg_scene_dir"))
    if live_scene:
        obj.pop("bg_image", None)
    if live_scene or (isinstance(obj.get("bg_we_id"), str) and obj["bg_we_id"].strip()):
        obj.pop("bg_video", None)
    for key in _REMOVED_WALLPAPER_SETTINGS:
        obj.pop(key, None)
    return obj


def settings_path(data_root: str) -> str:
    return os.path.join(data_root, FILE_NAME)


def _decode_snapshot(raw):
    try:
        obj = json.loads(raw.decode("utf-8")) if raw is not None else {}
    except ValueError:
        return {}
    return _remove_old_wallpaper(obj) if isinstance(obj, dict) else {}


def _encoded(obj):
    return json.dumps(obj, ensure_ascii=False, indent=2).encode("utf-8")


def load(data_root: str) -> Dict[str, Any]:
    """读设置。任何异常都返回空字典（回退默认行为）。"""
    p = settings_path(data_root)
    try:
        native = selected()
        if native is not None:
            return _decode_snapshot(native.settings_snapshot(data_root))
        with open(p, "r", encoding="utf-8") as f:
            obj = json.load(f)
        return _remove_old_wallpaper(obj) if isinstance(obj, dict) else {}
    except (OSError, ValueError):
        return {}


def save(data_root: str, obj: Dict[str, Any]) -> bool:
    """原子写设置。失败返回 False（不影响主流程）。"""
    p = settings_path(data_root)
    obj = _remove_old_wallpaper(obj.copy())
    try:
        native = selected()
        if native is not None:
            return native.settings_replace(data_root, _encoded(obj))
        os.makedirs(data_root, exist_ok=True)
        fd, tmp = tempfile.mkstemp(dir=data_root, suffix=".tmp")
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                json.dump(obj, f, ensure_ascii=False, indent=2)
            os.replace(tmp, p)
        except Exception:
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
        return True
    except Exception:
        return False


def get(data_root: str, key: str, default: Any = None) -> Any:
    return load(data_root).get(key, default)


def put(data_root: str, key: str, value: Any) -> bool:
    native = selected()
    if native is not None:
        try:
            while True:
                snapshot = native.settings_snapshot(data_root)
                obj = _decode_snapshot(snapshot)
                if obj.get(key) == value:
                    return True
                obj[key] = value
                if native.settings_replace(data_root, _encoded(obj), True, snapshot):
                    return True
        except (OSError, ValueError, TypeError, RecursionError):
            return False
    obj = load(data_root)
    if obj.get(key) == value:
        return True
    obj[key] = value
    return save(data_root, obj)
