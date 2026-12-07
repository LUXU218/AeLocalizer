# 开发与构建

## Rust x64 便携包

Rust 工作区位于 `native/rust/`。`workbench/` 负责 Slint 窗口、交互、显示状态、托盘和系统快捷键。`desktop/` 负责持久配置及迁移、词典、翻译、插件、快速找效果的偏好与排序、AE 会话及后台恢复。`shell/` 提供配置目录定位和 Windows 单实例协调，供工作台与登录助手共同使用。

工作台在后台线程向业务服务的标准输入逐行写入 UTF-8 JSON，按顺序读取标准输出中的逐条回执。所有业务请求都从客户端发起。轮询也是请求，服务在回执中返回状态、数据或错误，Slint 据此更新显示。工作台和服务均能单独编译，验收时可从各自的 Cargo 依赖树核对边界。

桌面、服务、启动助手、更新助手和守卫使用 Rust x64 MSVC 与 Visual Studio x64 构建工具。守卫使用 Frida Core 17.29.0 x64 MSVC DevKit，AE 宿主身份 DLL 使用 x64 MinGW-w64 GCC 构建。Slint 通过锁定的 Cargo 依赖构建，使用 Winit 和软件渲染。本地视频通过 Windows Media Foundation 解码。 [Frida 17.29.0 下载](https://github.com/frida/frida/releases/tag/17.29.0)

在仓库根目录运行以下命令，并把 Frida DevKit 和 MinGW 路径换成本地安装位置。首次构建需要获取 Cargo 依赖。依赖已缓存时，可给两个脚本加上 `-Offline` 离线构建。

复现同一 ZIP 时固定源码提交、`Cargo.lock`、构建路径、Rust、MSVC、MinGW、Frida DevKit 和 PowerShell 版本。可使用 SHA-256 已核对的同版本守卫目录。两个脚本使用固定的链接选项，便携包按固定顺序和时间戳打包。

公开构建可通过 `CARGO_ENCODED_RUSTFLAGS` 传入 `--remap-path-prefix`，将源码、构建目录和 Cargo 缓存的绝对路径映射为通用路径。发布前检查解包内容与二进制中的本机路径和凭据。

```powershell
# 从已经加载 vcvars64.bat 的 PowerShell 运行守卫构建。
$qa = Join-Path $PWD '.test-scratch\rust-portable'
$env:AELOC_BUILD = Join-Path $qa 'build'
$env:AELOC_DIST = Join-Path $qa 'dist'
$env:TEMP = Join-Path $qa 'tmp'
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Force $env:AELOC_BUILD,$env:AELOC_DIST,$env:TEMP | Out-Null
$env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-msvc'
$env:CARGO_TARGET_DIR = Join-Path $env:AELOC_BUILD 'guard'
.\tools\build_guard_host.ps1 -OutputDirectory (Join-Path $env:AELOC_BUILD 'guard-portable') `
    -Version '1.0.43' -FridaDevKit '<Frida Core 17.29.0 DevKit 目录>'

# 将 x64 MinGW-w64 GCC 加入 PATH，继续使用 MSVC Rust 工具链。
$env:Path = "<MinGW 13.1 x64 bin 目录>;$env:Path"
.\tools\build_rust_portable.ps1 -OutputDirectory (Join-Path $env:AELOC_DIST 'candidate') `
    -GuardDirectory (Join-Path $env:AELOC_BUILD 'guard-portable') `
    -ZipPath (Join-Path $env:AELOC_DIST 'AeLocalizer-1.0.43-win64.zip')
```

把 ZIP 完整解压到新文件夹后运行 `AeLocalizer.exe`。归档根目录放主程序，兼容旧桌面版更新器的安装路径。保留 `AeLocalizerService.exe`、启动和更新助手及整个 `resources/` 的相对位置。AE 脚本桥接使用编入平台库的 ExtendScript 模板。构建脚本检查归档中的 Qt、WebEngine、QML 和 Python 文件。

`AeLocalizerService.exe --self-check` 读取入口状态，`--command <JSON>` 执行单条命令，`--serve` 独立运行并按行返回 `{ok,data}` 或 `{ok,error}`。三种参数也可通过主 EXE 转发。输入 `exit` 或关闭标准输入会触发退出清理。工作台用 `--serve --client-pid <PID>` 启动服务，让更新助手识别需要等待的同包客户端。正常关窗时先请求停用引擎并恢复原文。已有的 `--ui-pid` 仍可用。

验证独立构建时，在上方环境下分别运行以下命令。打出整包后，挑出服务 EXE、随包 C++ 运行库和 `resources/rust-portable`，在空目录验证无界面命令。再走正常主 EXE 操作，并用独立服务读回写入结果。

```powershell
$env:CARGO_TARGET_DIR = Join-Path $env:AELOC_BUILD 'boundary'
cargo build --locked --release --manifest-path native/rust/Cargo.toml -p aelocalizer-workbench --bin AeLocalizer
cargo build --locked --release --manifest-path native/rust/Cargo.toml -p aelocalizer-desktop --bin AeLocalizerService
cargo tree --locked --manifest-path native/rust/Cargo.toml -p aelocalizer-workbench --edges normal,build
cargo tree --locked --manifest-path native/rust/Cargo.toml -p aelocalizer-desktop --edges normal,build
```

首次正常启动可把旧 Python 版的词典、设置、选择、搜索配置、加密密钥、专属下拉覆盖、按版本保存的模块哈希和 UTF-8 修复层备份复制到 `%LOCALAPPDATA%\AeLocalizer-Rust`。两份配置之后各自保存。进行自动补译验收时，使用独立用户数据目录的正常启动流程和本地模拟服务。旧 Python 版和 Rust 便携包应顺序使用，在其中一版停止引擎并恢复原文后再启动另一版的引擎。

## 旧 Python 桌面版的构建流程

此流程用于复现或维护已发布的 1.0.42 Python 版本。在对应源码目录创建 Python 3.12 虚拟环境，安装依赖，再把 Python Frida 安装到 `.runtime-deps`。从源码启动时，单独用该解释器运行 `tools/build_rust.py` 后执行 `-m app.main`。

```powershell
py -3.12 -m venv .venv
.\.venv\Scripts\python.exe -m pip install -r requirements.txt
.\.venv\Scripts\python.exe -m pip install -r requirements-build.txt
.\.venv\Scripts\python.exe -m pip install --target .runtime-deps -r requirements-runtime.txt
.\.venv\Scripts\python.exe tools/build_exe.py
```

打包机需要将 64 位 MinGW-w64 GCC 的 `bin` 目录加入 `PATH`，用于编译开机待机程序和全量枚举使用的宿主身份模块。默认输出为 `dist/AeLocalizer/`。分发时请压缩整个目录，保留 `AeLocalizer.exe`、`AeLocalizerStartup.exe` 和 `_internal/` 的相对位置。

打包命令会调用 Cargo 重建 `core/_rust_core.pyd`。Rust 业务代码在 `native/rust/src/`，Python 扩展在 `native/rust/python/`。仅运行 Rust 业务测试时无需安装 Qt 或 Python 依赖。

```powershell
cargo test --locked --manifest-path native/rust/Cargo.toml -p aelocalizer-core
```

使用 64 位 MinGW-w64 GCC 时，可运行 `python tools/build_native.py` 构建 `native/` 下的可选辅助 DLL。`native/utf8fixer/` 中保留修复组件的源码。构建该组件时，请从 [Adobe After Effects 开发者站点](https://developer.adobe.com/after-effects/) 自行取得适当版本的 SDK，按本地工具链配置头文件和构建工具。

## 本地测试

Rust 服务入口在 `native/rust/desktop/src/main.rs`。Slint 窗口、托盘和全局快捷键在 `native/rust/workbench/`，登录等待助手在 `native/rust/platform/src/bin/AeLocalizerStartup.rs`。窗口和托盘使用默认入口检查。

应用的离线回归工具和用法见 [回归记录校验器](SGLOW_REGRESSION.md)。

测试请使用独立的数据根目录。修改 Rust 工作台或平台功能时，按影响范围运行对应 crate 的测试。维护正式版 Python 实现时，先用该解释器运行 `tools/build_rust.py`，再按以下示例选择遗留测试。

```powershell
$env:AELOC_DATA_ROOT = Join-Path $PWD '.test-scratch\data'
$env:QT_QPA_PLATFORM = 'offscreen'
.\.venv\Scripts\python.exe -m unittest tests.test_window_geometry tests.test_updater tests.test_panel_integration
```

需要真实 AE、专用旧词典或编译产物的用例，依各用例的前置条件启用。JavaScript 回归用例需要 Node.js。

## 迁移本地数据

| 环境变量 | 用途 |
| --- | --- |
| `AELOC_DATA_ROOT` | 指定应用的数据目录 |
| `AELOC_PARAM_DUMP_DIR` | 指定离线补词语料所在目录，文件按 `dump_<AE 年份>.json` 命名 |
| `AELOC_LEGACY_DICT_KEY` | 迁移旧词典时本地提供对应的格式密钥，让兼容读写沿用旧格式参数 |
| `AELOC_LEGACY_AES_MASTER_HEX` | 导入 LXAE2 词典时，本地提供 32 字节主密钥的十六进制表示 |
| `AELOC_LEGACY_ENUM_PATH` | 指定已有下拉值词典的本地文件位置 |
| `AELOC_LEGACY_GUARD_PATH` | 指定旧守护脚本的位置，供迁移时检查旧进程锁 |
| `AELOC_LEGACY_TEST_LOADER` | 本地交叉验证用的旧词典读取脚本路径 |

需要迁移旧词典时，请先备份原文件，并给迁移进程配置对应的格式密钥。新数据目录可以直接使用仓库版本的默认格式参数。

## 引擎基线

性能对照使用同一宿主、AE 完整构建号、临时工程与词典，分别登记每个包的 SHA-256。基线脚本只读采样，启停和原生界面检查由对应测试单独执行。区分首次启用、守卫仍运行时的再启用、AE 进程重连与停用退出。

```powershell
powershell -File tools/baseline/collect_engine_baseline.ps1 `
  -Label before-python-frida -OutDir E:\baseline\before `
  -DataRoot E:\baseline\profile -DurationSeconds 600 `
  -PackagePaths E:\packages\AeLocalizer-before.zip `
  -FunctionalResultsPath E:\baseline\functional-before.json
powershell -File tools/baseline/compare_engine_baseline.ps1 `
  -Before E:\baseline\before\summary.json `
  -After E:\baseline\after\summary.json
```

`FunctionalResultsPath` 使用 `{"checks":[{"id":"...","ok":true,"detail":"..."}]}` 结构。功能基线至少覆盖：效果标题、参数名、按效果下拉译名（不串译、选择值不变）、复选框文字与勾选值、停用还原、词典热更新和词条采集。每项记录 AE 完整构建号、包 SHA-256、宿主机或 VMware 环境及结果。运行时指标只作比较依据，功能回归仍需在 AE 原界面和同包 VMware 中确认。

## Windows 发布资料

为公开更新源准备 Release 时，Rust 工作台版本取自 `native/rust/platform/src/updater/mod.rs` 的 `APP_VERSION`。使用 `vX.Y.Z` 标签和 `AeLocalizer-X.Y.Z-win64.zip` 资产文件名。更新器会核对下载资产的 SHA-256。发版前从 ZIP 解压到空目录，验证默认入口、业务服务、版本和本次修改。
