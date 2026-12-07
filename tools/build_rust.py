"""Build the Rust extension used by the Windows workbench."""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[1]
RUST_ROOT = ROOT / "native" / "rust"


def _write_dependency_licenses(cargo: str, env: dict[str, str], path: Path, triple: str) -> None:
    metadata = subprocess.check_output([
        cargo, "metadata", "--format-version", "1", "--locked",
        "--filter-platform", triple,
        "--manifest-path", str(RUST_ROOT / "Cargo.toml"),
    ], cwd=ROOT, env=env, encoding="utf-8")
    packages = sorted(json.loads(metadata)["packages"], key=lambda item: (item["name"], item["version"]))
    panel_license = ROOT / "core" / "panel_localization" / "LICENSE"
    notices = ["ScriptUI and CEP localization (MIT)\n" + panel_license.read_text(encoding="utf-8").rstrip()]
    for package in packages:
        if package["source"] is None:
            continue
        folder = Path(package["manifest_path"]).parent
        license_files = sorted(
            file for file in folder.iterdir()
            if file.is_file() and file.name.upper().startswith(("LICENSE", "COPYING", "COPYRIGHT", "UNLICENSE"))
        )
        if not license_files:
            raise RuntimeError("缺少 Rust 依赖的许可文本：" + package["id"])
        notices.append(f'{package["name"]} {package["version"]} ({package["license"]})')
        for file in license_files:
            notices.append(f"{file.name}\n{file.read_text(encoding='utf-8').rstrip()}")
    path.write_text("\n\n".join(notices) + "\n", encoding="utf-8")


def build_extension() -> Path:
    cargo = shutil.which("cargo")
    if not cargo:
        raise RuntimeError("构建 Rust 扩展需要 Cargo，请安装 Rust 工具链。")
    target = RUST_ROOT / "target"
    env = dict(os.environ, PYO3_PYTHON=sys.executable, PYO3_BUILD_EXTENSION_MODULE="1")
    triple = env.get("CARGO_BUILD_TARGET")
    if not triple:
        version = subprocess.check_output([cargo, "-vV"], env=env, text=True)
        triple = next(line.removeprefix("host: ") for line in version.splitlines() if line.startswith("host: "))
    result = subprocess.run([
        cargo, "build", "--release", "--locked", "-p", "aelocalizer-python",
        "--manifest-path", str(RUST_ROOT / "Cargo.toml"), "--target-dir", str(target), "--target", triple,
        "--message-format=json-render-diagnostics",
    ], cwd=ROOT, env=env, check=True, stdout=subprocess.PIPE, encoding="utf-8")
    libraries = set()
    for line in result.stdout.splitlines():
        artifact = json.loads(line)
        if artifact["reason"] != "compiler-artifact" or artifact["target"]["name"] != "_rust_core":
            continue
        libraries.update(Path(name) for name in artifact["filenames"] if name.endswith(".dll"))
    if len(libraries) != 1:
        raise RuntimeError("Cargo 未返回唯一的 Rust 扩展 DLL，请检查 Windows x64 构建目标。")
    library, = libraries
    _write_dependency_licenses(cargo, env, target / "rust-licenses.txt", triple)
    extension = ROOT / "core" / "_rust_core.pyd"
    with TemporaryDirectory(dir=extension.parent) as folder:
        pending = Path(folder) / extension.name
        shutil.copyfile(library, pending)
        pending.replace(extension)
    return extension


if __name__ == "__main__":
    print(build_extension())
