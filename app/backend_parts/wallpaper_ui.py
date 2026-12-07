"""本地工作台背景和画面设置。"""
from __future__ import annotations

import os
import shutil
import tempfile

from PySide6.QtCore import Property, QUrl, Signal, Slot


def _data_root() -> str:
    """取当前工作台的数据目录。"""
    import app.backend as _bm

    return _bm.DATA_ROOT


class WallpaperUiMixin:
    videoBgChanged = Signal()
    _VIDEO_EXTS = (".mp4", ".webm", ".mkv", ".avi", ".mov")

    def _initWallpaper(self) -> None:
        self._bgVideo = ""
        self._bgBlur = 24
        self._bgBrightness = 94
        self._bgSaturation = 92
        self._bgContrast = 100
        self._bgFit = "cover"
        self._glassBlur = 0

    @Property(str, notify=videoBgChanged)
    def backgroundKind(self):
        if self.hasVideoBg:
            return "video"
        if self._bgImage and os.path.isfile(self._bgImage):
            return "image"
        return "none"

    def _saveBackground(self):
        self._saveUiSettings()
        self.videoBgChanged.emit()
        self.bgChanged.emit()

    def _setMediaBackground(self, path, kind):
        image = ""
        if kind != "video":
            # Alternate managed slots so QML reloads same-format replacements. Stage the copy
            # first so a locked file or full disk leaves the active background untouched.
            try:
                folder = os.path.join(_data_root(), "ui_bg")
                os.makedirs(folder, exist_ok=True)
                ext = os.path.splitext(path)[1].lower() or ".png"
                image = os.path.join(folder, "bg" + ext)
                if os.path.normcase(image) == os.path.normcase(self._bgImage):
                    image = os.path.join(folder, "bg-alt" + ext)
                with tempfile.NamedTemporaryFile(dir=folder, delete=False) as staged:
                    tmp = staged.name
                try:
                    shutil.copyfile(path, tmp)
                    os.replace(tmp, image)
                finally:
                    if os.path.exists(tmp):
                        os.unlink(tmp)
            except OSError as exc:
                self.toast.emit("error", "背景图保存失败：%s" % exc)
                return False
        self._bgVideo = path if kind == "video" else ""
        self._bgImage = image
        self._saveBackground()
        return True

    @Slot(str)
    def setBgVideo(self, source: str):
        path = str(source or "").strip()
        if path.lower().startswith("file:"):
            path = QUrl(path).toLocalFile()
        if not path:
            return
        path = os.path.abspath(path)
        if os.path.splitext(path)[1].lower() not in self._VIDEO_EXTS:
            self.toast.emit("error", "不支持的视频格式")
            return
        if not os.path.isfile(path):
            self.toast.emit("error", "文件不存在：%s" % path)
            return
        self._setMediaBackground(path, "video")

    @Slot(result=str)
    def clearWallpaperBackground(self):
        self._bgImage = ""
        self._bgVideo = ""
        self._saveBackground()
        return "已清除壁纸"

    @Property(int, notify=videoBgChanged)
    def bgBlur(self):
        return self._bgBlur

    @Slot(int)
    def setBgBlur(self, v: int):
        v = max(0, min(60, int(v)))
        if v == self._bgBlur:
            return
        self._bgBlur = v
        self._saveUiSettings()
        self.videoBgChanged.emit()

    @Property(int, notify=videoBgChanged)
    def bgBrightness(self):
        return self._bgBrightness

    @Slot(int)
    def setBgBrightness(self, v: int):
        v = max(50, min(160, int(v)))
        if v == self._bgBrightness:
            return
        self._bgBrightness = v
        self._saveUiSettings()
        self.videoBgChanged.emit()

    @Property(int, notify=videoBgChanged)
    def bgSaturation(self):
        return self._bgSaturation

    @Slot(int)
    def setBgSaturation(self, v: int):
        v = max(0, min(200, int(v)))
        if v == self._bgSaturation:
            return
        self._bgSaturation = v
        self._saveUiSettings()
        self.videoBgChanged.emit()

    @Property(int, notify=videoBgChanged)
    def bgContrast(self):
        return self._bgContrast

    @Slot(int)
    def setBgContrast(self, v: int):
        v = max(50, min(160, int(v)))
        if v == self._bgContrast:
            return
        self._bgContrast = v
        self._saveUiSettings()
        self.videoBgChanged.emit()

    @Property(str, notify=videoBgChanged)
    def bgFit(self):
        return self._bgFit
    @Slot(str)
    def setBgFit(self, v: str):
        v = str(v or "").strip()
        if v not in ("cover", "contain") or v == self._bgFit:
            return
        self._bgFit = v
        self._saveUiSettings()
        self.videoBgChanged.emit()

    # ---- 面板磨砂 ----

    @Property(int, notify=videoBgChanged)
    def glassBlur(self):
        """面板（卡片/侧栏/标题栏）自己的背景磨砂档位，0 = 关。"""
        return self._glassBlur

    @Slot(int)
    def setGlassBlur(self, v: int):
        v = max(0, min(60, int(v)))
        if v == self._glassBlur:
            return
        self._glassBlur = v
        self._saveUiSettings()
        self.videoBgChanged.emit()

    BG_PRESETS = {
        # 清晰：壁纸原样，只在整窗压一层很薄的纱
        "clear":   {"blur": 0,  "brightness": 100, "saturation": 100, "contrast": 100,
                    "scrim": 0.12, "plate": 0.80},
        # 柔和：轻度磨砂 + 轻微降饱和，壁纸还在但不抢注意力
        "soft":    {"blur": 12, "brightness": 94,  "saturation": 92,  "contrast": 100,
                    "scrim": 0.20, "plate": 0.85},
        # 磨砂：明显磨砂，壁纸退成色块背景，长时间盯着不累
        "frosted": {"blur": 34, "brightness": 88,  "saturation": 88,  "contrast": 98,
                    "scrim": 0.26, "plate": 0.88},
        # 阅读优先：以读字为第一目标，壁纸只留氛围
        "reading": {"blur": 24, "brightness": 80,  "saturation": 72,  "contrast": 96,
                    "scrim": 0.46, "plate": 0.95},
    }

    @Slot(str)
    def applyBgPreset(self, name: str):
        """套用一档画面预设（同时调磨砂/亮度/饱和/对比/纱罩/底板）。"""
        p = self.BG_PRESETS.get(str(name or "").strip())
        if not p:
            return
        self._bgBlur = p["blur"]
        self._bgBrightness = p["brightness"]
        self._bgSaturation = p["saturation"]
        self._bgContrast = p["contrast"]
        self._bgDim = p["scrim"]
        self._plate = p["plate"]
        self._saveUiSettings()
        self.videoBgChanged.emit()
        self.appearanceChanged.emit()
        self.bgChanged.emit()

    @Property(str, notify=videoBgChanged)
    def currentBgPreset(self):
        for name, p in self.BG_PRESETS.items():
            if (self._bgBlur == p["blur"]
                    and self._bgBrightness == p["brightness"]
                    and self._bgSaturation == p["saturation"]
                    and self._bgContrast == p["contrast"]):
                return name
        return ""

    # ---------------------------------------------------------- 属性

    @Property(str, notify=videoBgChanged)
    def bgVideo(self):
        """视频背景的 file:/// URL；无则空串。"""
        if not self._bgVideo:
            return ""
        if not os.path.isfile(self._bgVideo):
            return ""
        return QUrl.fromLocalFile(self._bgVideo).toString()

    @Property(bool, notify=videoBgChanged)
    def hasVideoBg(self):
        return bool(self._bgVideo) and os.path.isfile(self._bgVideo)
