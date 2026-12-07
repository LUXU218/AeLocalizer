# -*- mode: python ; coding: utf-8 -*-
"""PyInstaller 打包配置：AeLocalizer 单文件/目录模式。

用法：
  python tools/build_exe.py            # 目录模式（启动快）
  python tools/build_exe.py --onefile  # 单文件（分发方便但启动慢 2-3 秒）
"""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
import textwrap
from pathlib import Path

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
# ★ 允许用环境变量改输出目录，避免旧产物被占用时无法重建
DIST = os.environ.get("AELOC_DIST") or os.path.join(ROOT, "dist")
BUILD = os.environ.get("AELOC_BUILD") or os.path.join(ROOT, "build")

NAME = "AeLocalizer"

UNUSED_QML = (
    "Qt3D", "QtQuick3D", "QtQuick/Scene2D", "QtQuick/Scene3D",
    "QtQuick/Timeline", "QtQuick/VirtualKeyboard", "Qt/labs/lottieqt",
    "QtCharts", "QtDataVisualization", "QtGraphs", "QtLocation",
    "QtRemoteObjects", "QtScxml", "QtSensors", "QtTest", "QtTextToSpeech", "QtWebView",
    "QtWebEngine", "QtWebChannel",
)
UNUSED_QT_DLL_PREFIXES = (
    "Qt63D", "Qt6Quick3D", "Qt6Charts", "Qt6DataVisualization", "Qt6Graphs",
    "Qt6Location", "Qt6RemoteObjects", "Qt6Scxml", "Qt6Sensors",
    "Qt6Test", "Qt6TextToSpeech", "Qt6WebView", "Qt6WebEngine", "Qt6WebChannel",
    "Qt6QuickTimeline", "Qt6VirtualKeyboard", "Qt6Lottie",
)


def trim_qt(internal: Path) -> int:
    """Strip debug data and unneeded Qt modules from the directory release."""
    from pefile import DIRECTORY_ENTRY, PE

    qt = internal / "PySide6"
    unused_dirs = (
        *(qt / "qml" / name for name in UNUSED_QML),
        *(qt / "plugins" / name for name in ("designer", "sqldrivers", "generic", "qmltooling")),
        qt / "translations" / "qtwebengine_locales",
    )
    discard = {file for folder in unused_dirs for file in folder.rglob("*") if file.is_file()}
    discard.update((qt / "plugins" / "platforminputcontexts").glob("*virtualkeyboard*"))
    discard.update((qt / "resources").glob("*.debug.*"))
    discard.update((qt / "translations").glob("*.qm"))
    discard.update(internal.rglob("QtWebEngineProcess.exe"))
    discard.update((qt / "resources").glob("qtwebengine_*.pak"))
    browser_data = qt / "resources" / "icudtl.dat"
    if browser_data.is_file():
        discard.add(browser_data)

    candidates = {}
    for folder in (internal, qt):
        for file in folder.glob("Qt6*.dll"):
            if file.name.startswith(UNUSED_QT_DLL_PREFIXES):
                candidates.setdefault(file.name.lower(), []).append(file)
    candidate_files = {file for matches in candidates.values() for file in matches}
    pending = [file for file in internal.rglob("*")
               if file.suffix.lower() in (".dll", ".pyd", ".exe")
               and file not in discard and file not in candidate_files]
    imports = ("IMAGE_DIRECTORY_ENTRY_IMPORT", "IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT")
    while pending and candidates:
        binary = PE(str(pending.pop()), fast_load=True)
        try:
            binary.parse_data_directories(directories=[DIRECTORY_ENTRY[name] for name in imports])
            for entry in imports:
                for dependency in getattr(binary, entry.removeprefix("IMAGE_"), ()):
                    pending.extend(candidates.pop(dependency.dll.decode("ascii").lower(), ()))
        finally:
            binary.close()
    discard.update(file for matches in candidates.values() for file in matches)
    removed = sum(file.stat().st_size for file in discard)
    for file in discard:
        file.unlink()
    for folder in unused_dirs:
        if folder.is_dir():
            for child in sorted(folder.rglob("*"), key=lambda path: len(path.parts), reverse=True):
                if child.is_dir():
                    child.rmdir()
            folder.rmdir()
    return removed

#: 必须带上的资源
DATAS = [
    (os.path.join(ROOT, "app", "qml"), "app/qml"),
    (os.path.join(ROOT, "spec"), "spec"),
    (os.path.join(ROOT, "core"), "core"),
    # paramnative reads these ExtendScript templates from disk at runtime.
    (os.path.join(ROOT, "jsx"), "jsx"),
    (os.path.join(ROOT, "data"), "data"),
    # Guard loads these modules from disk. The neighbouring out/ contains live
    # reload requests and recovery state belonging to a running workbench.
    *((str(module), "runtime") for module in sorted((Path(ROOT) / "runtime").glob("*.py"))),
    # 守卫用的 frida 17.26.3（_frida.pyd 约 161MB）。打包版里由
    # `AeLocalizer.exe --run-guard` 自执行入口加载，走 PYTHONPATH 注入。
    (os.path.join(ROOT, ".runtime-deps"), ".runtime-deps"),
]

def _pyside_dir() -> str:
    """PySide6 安装目录；拿不到返回空串。"""
    try:
        import PySide6

        return os.path.dirname(PySide6.__file__)
    except Exception:
        return ""


def multimedia_datas() -> list:
    """QtMultimedia 的 QML 模块与解码插件（2026-11-16）。

    ★ 为什么必须手工带上：视频背景是 QML 里 `import QtMultimedia` 才用到的，
      Python 侧没有 import 语句。PyInstaller 的 PySide6 hook 不保证把
      qml/QtMultimedia 和 plugins/multimedia（含 FFmpeg 后端）一并收进去 ——
      漏了的话打包版能启动，但视频壁纸会静默不播放，很难查。
    """
    base = _pyside_dir()
    if not base:
        return []
    out = []
    qml_mod = os.path.join(base, "qml", "QtMultimedia")
    if os.path.isdir(qml_mod):
        out.append((qml_mod, "PySide6/qml/QtMultimedia"))
    plug = os.path.join(base, "plugins", "multimedia")
    if os.path.isdir(plug):
        out.append((plug, "PySide6/plugins/multimedia"))
    return out

#: 明确排除的大模块（PySide6 默认会拖进一堆用不到的）
EXCLUDES = [
    "PySide6.Qt3DCore", "PySide6.Qt3DRender", "PySide6.Qt3DAnimation",
    "PySide6.QtMultimediaWidgets",
    "PySide6.QtWebEngineCore", "PySide6.QtWebEngineQuick", "PySide6.QtWebEngineWidgets",
    "PySide6.QtWebChannel",
    "PySide6.QtCharts", "PySide6.QtDataVisualization",
    # QtWidgets 必须保留（PySide6 包的 __init__ 会导入它）
    "PySide6.QtBluetooth", "PySide6.QtNfc", "PySide6.QtPositioning",
    "PySide6.QtSerialPort", "PySide6.QtSerialBus",
    "PySide6.QtSql", "PySide6.QtTest", "PySide6.QtDesigner",
    # ★ 注意：不能排除 QtOpenGL —— PySide6.QtWidgets 的导入链会用到它，
    #   排除后 exe 启动直接 ImportError: libshiboken。
    "PySide6.QtPdf", "PySide6.QtPdfWidgets", "PySide6.QtSpatialAudio",
    "PySide6.QtTextToSpeech", "PySide6.QtWebSockets",
    "PySide6.QtRemoteObjects", "PySide6.QtScxml", "PySide6.QtSensors",
    "PySide6.QtStateMachine", "PySide6.QtUiTools", "PySide6.QtXml",
    "PySide6.QtNetworkAuth", "PySide6.QtHttpServer",
    # ★ 2026-11-19：**不要把 pip 的 frida 打进包**。
    #   PyInstaller 会顺着 live_hook.py 里的 `import frida` 把 site-packages 的
    #   16.6.6 收进去（69MB），而冻结导入器优先级高于 sys.path，结果 AE 注入用的是
    #   旧版而不是项目钉住的 17.26.3 —— 直接排掉，运行时统一走 .runtime-deps。
    "frida",
    "tkinter", "unittest", "pydoc", "doctest", "test", "distutils",
    "setuptools", "pip", "numpy", "pandas", "matplotlib", "PIL",
    "PyQt5", "PyQt6", "IPython", "jedi", "parso",
]


def build_startup_helper(directory: Path, compiler: str) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    output = directory / "AeLocalizerStartup.exe"
    source = Path(ROOT) / "native/startup.c"
    if Path(compiler).stem.lower() == "cl":
        subprocess.run([compiler, "/nologo", "/O1", "/MT", "/utf-8", "/DUNICODE", "/D_UNICODE",
                        f"/Fo{directory / 'startup.obj'}", f"/Fe{output}", str(source),
                        "/link", "/SUBSYSTEM:WINDOWS", "user32.lib", "shell32.lib"], check=True)
        return output
    subprocess.run([compiler, "-std=c11", "-Os", "-Wall", "-Wextra", "-municode", "-mwindows",
                    "-s", "-o", str(output), str(source),
                    "-luser32", "-lshell32"], check=True)
    return output


def build_host_identity_helper(directory: Path, compiler: str) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    output = directory / "ae_host_identity.dll"
    source = Path(ROOT) / "native/ae_host_identity.c"
    if Path(compiler).stem.lower() == "cl":
        subprocess.run([compiler, "/nologo", "/O1", "/MT", "/utf-8", "/LD",
                        f"/Fo{directory / 'ae_host_identity.obj'}", f"/Fe{output}", str(source),
                        "/link", f"/IMPLIB:{directory / 'ae_host_identity.lib'}", "user32.lib"], check=True)
        return output
    subprocess.run([compiler, "-std=c11", "-Os", "-Wall", "-Wextra", "-shared",
                    "-s", "-o", str(output), str(source),
                    "-lkernel32", "-luser32"], check=True)
    return output


def write_qt_runtime_hook(directory: Path) -> Path:
    """Run PyInstaller's original Qt setup only in processes that can use Qt."""
    import PyInstaller

    # The stock hook imports QtCore before app/main.py can dispatch --run-guard.
    # Keep the installed hook (including its license and relocation logic) for
    # the GUI, diagnostics and other scripts run through the packaged interpreter.
    stock = Path(PyInstaller.__file__).parent / "hooks/rthooks/pyi_rth_pyside6.py"
    hook_dir = directory / "rthooks"
    hook_dir.mkdir(parents=True, exist_ok=True)
    hook_name = "aelocalizer_pyside6.py"
    wrapper = (
        "import os, sys\n"
        "if not (sys.argv[1:2] == ['--run-guard'] and len(sys.argv) > 2\n"
        "        and os.path.basename(sys.argv[2]).casefold() == 'guard_uni.py'):\n"
    )
    (hook_dir / hook_name).write_text(wrapper + textwrap.indent(stock.read_text(encoding="utf-8"), "    "),
                                      encoding="utf-8")
    (directory / "rthooks.dat").write_text(repr({"PySide6": [hook_name]}), encoding="utf-8")
    return directory


def write_windows_manifest(directory: Path) -> Path:
    from xml.dom import minidom
    from PyInstaller.utils.win32.winmanifest import create_application_manifest

    # Keep the packager's supported OS list, requested privileges and common controls.
    with minidom.parseString(create_application_manifest()) as document:
        settings, = document.getElementsByTagNameNS("urn:schemas-microsoft-com:asm.v3", "windowsSettings")
        heap = document.createElement("heapType")
        heap.setAttribute("xmlns", "http://schemas.microsoft.com/SMI/2020/WindowsSettings")
        heap.appendChild(document.createTextNode("SegmentHeap"))
        settings.appendChild(heap)
        path = directory / "AeLocalizer.manifest"
        path.write_bytes(document.toxml(encoding="utf-8"))
    return path


def main() -> int:
    onefile = "--onefile" in sys.argv
    for template in ("catalog_probe.jsx", "parameter_bridge.jsx"):
        if not os.path.isfile(os.path.join(ROOT, "jsx", template)):
            print("[错误] 缺少运行时 JSX 模板：" + template)
            return 2
    try:
        import PyInstaller  # noqa: F401
    except ImportError:
        print("[错误] 未安装 PyInstaller：pip install pyinstaller")
        return 2
    try:
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey  # noqa: F401
    except ImportError:
        print("[错误] 缺少词典签名依赖，请在当前构建环境安装 requirements.txt。")
        return 2

    compiler = shutil.which("x86_64-w64-mingw32-gcc") or shutil.which("gcc") or shutil.which("cl")
    if not compiler:
        raise RuntimeError("打包需要 64 位 MinGW-w64 GCC 或 MSVC 工具链。")

    subprocess.run([sys.executable, os.path.join(HERE, "build_rust.py")], check=True)

    for d in (DIST, BUILD):
        if os.path.isdir(d):
            shutil.rmtree(d, ignore_errors=True)

    helper = build_startup_helper(Path(BUILD) / "startup", compiler)
    host_identity = build_host_identity_helper(Path(BUILD) / "native", compiler)
    qt_hooks = write_qt_runtime_hook(Path(BUILD) / "qt-hooks")
    manifest = write_windows_manifest(Path(BUILD))
    entry = os.path.join(ROOT, "app", "main.py")
    cmd = [
        sys.executable, "-m", "PyInstaller",
        "--noconfirm", "--clean",
        "--name", NAME,
        "--manifest", str(manifest),
        "--additional-hooks-dir", str(qt_hooks),
        # 调试用：AELOC_CONSOLE=1 时留控制台，能看到 Python 层 traceback / Qt 报错
        ("--console" if os.environ.get("AELOC_CONSOLE") == "1" else "--windowed"),
        "--distpath", DIST,
        "--workpath", BUILD,
        "--specpath", BUILD,
    ]
    if onefile:
        cmd.append("--onefile")
    cmd += ["--add-data", "%s%snative" % (host_identity, os.pathsep)]
    guard_directory = os.environ.get("AELOC_RUST_GUARD_DIR")
    if guard_directory:
        sys.path.insert(0, ROOT)
        from core.guardruntime import rust_guard

        rust_guard(guard_directory)
        for member in ("aelocalizer-guard-host.exe", "version.json", "LICENSE"):
            source = Path(guard_directory).resolve() / member
            cmd += ["--add-data", f"{source}{os.pathsep}native/rust-guard"]
    rust_licenses = os.path.join(ROOT, "native", "rust", "target", "rust-licenses.txt")
    cmd += ["--add-data", rust_licenses + os.pathsep + "licenses"]
    for src, dst in DATAS:
        if os.path.exists(src):
            cmd += ["--add-data", "%s%s%s" % (src, os.pathsep, dst)]
    for src, dst in multimedia_datas():
        cmd += ["--add-data", "%s%s%s" % (src, os.pathsep, dst)]
    cmd += ["--additional-hooks-dir", os.path.join(HERE, "pyinstaller_hooks")]
    for mod in EXCLUDES:
        cmd += ["--exclude-module", mod]

    # 隐藏导入：PySide6 的 QML 插件是运行时才加载的，PyInstaller 扫不到
    # ★ 2026-11-16 加 QtMultimedia：它只被 VideoBackground.qml 通过
    #   `import QtMultimedia` 用到，Python 侧没有任何 import —— 不显式带上
    #   打包版就只剩静态背景（视频壁纸会静默退化成不播放）。
    for mod in (
        "PySide6.QtQml", "PySide6.QtQuick", "PySide6.QtQuickControls2",
        "PySide6.QtGui", "PySide6.QtCore", "PySide6.QtWidgets",
        "PySide6.QtMultimedia",
    # ★ 2026-11-19：守卫（runtime/managed_guard.py）在 `--run-guard` 里 import frida，
    #   而 frida 来自 .runtime-deps（不在 PyInstaller 分析范围内）。它依赖的这几个
    #   标准库必须一起收进来，否则打包版报 "No module named 'asyncio'"。
    "asyncio", "asyncio.events", "asyncio.base_events", "concurrent.futures",
    "selectors", "ssl",
    ):
        cmd += ["--hidden-import", mod]

    # ★ 打包后剔除不需要的大文件（PyInstaller 会无条件带上）
    cmd.append(entry)
    print("执行：")
    print("  " + " ".join(cmd[:8]) + " …")
    windows_dir = os.environ["SystemRoot"]
    build_env = os.environ.copy()
    # PyInstaller scans PATH for DLLs. Qt expects Windows ICU, whose exports
    # differ from those of third-party ICU builds with the same DLL name.
    build_env["PATH"] = os.pathsep.join((
        os.path.dirname(sys.executable),
        sys.base_prefix,
        os.path.join(sys.base_prefix, "DLLs"),
        os.path.join(windows_dir, "System32"),
        windows_dir,
    ))
    proc = subprocess.run(cmd, cwd=ROOT, env=build_env)
    if proc.returncode != 0:
        print("[错误] 打包失败")
        return proc.returncode

    if not onefile:
        removed = trim_qt(Path(DIST) / NAME / "_internal")
        print("\n[瘦身] 剔除 %.1f MB" % (removed / (1024 * 1024)))

    shutil.copy2(helper, Path(DIST) if onefile else Path(DIST) / NAME)
    out = os.path.join(DIST, NAME + (".exe" if onefile else ""))
    if onefile:
        size = os.path.getsize(out) / (1024 * 1024)
        print("\n[OK] %s  %.1f MB" % (out, size))
    else:
        total = sum(
            os.path.getsize(os.path.join(dp, f))
            for dp, _, fs in os.walk(out) for f in fs
        )
        print("\n[OK] %s  目录共 %.1f MB" % (out, total / (1024 * 1024)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
