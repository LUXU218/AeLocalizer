"""Collect Qt QML support without copying optional web plugins from the build SDK."""

from pathlib import PurePath

from PyInstaller.utils.hooks.qt import add_qt6_dependencies, pyside6_library_info


def without_web_plugins(entries):
    # PyInstaller collects installed QML plugins even when the application never imports them.
    removed = {"qtwebengine", "qtwebchannel", "qtwebview"}
    return [entry for entry in entries
            if removed.isdisjoint(part.casefold() for part in PurePath(entry[1]).parts)]


hiddenimports, binaries, datas = add_qt6_dependencies(__file__)
qml_binaries, qml_datas = pyside6_library_info.collect_qtqml_files()
binaries += without_web_plugins(qml_binaries)
datas += without_web_plugins(qml_datas)
