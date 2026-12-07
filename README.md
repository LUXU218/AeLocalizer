# AeLocalizer · 映

AeLocalizer 是 Windows 上的 After Effects 插件本地化工具。选择需要汉化的插件后，可以分别启用效果名和参数名、下拉值的汉化。工具也支持管理词条、调用自配的翻译服务，以及处理兼容的 CEP 面板和明文 JSX 脚本。

项目面向 AE 2021–2026。运行条件和停用说明见 [AE 兼容性说明](docs/COMPATIBILITY.md)。AE 本体、第三方插件和翻译服务均需自行安装或配置。

## 下载与升级

当前 Windows x64 正式版为 **1.0.43**，采用 Rust 后端和 Slint 工作台。

首次安装时，下载 `AeLocalizer-1.0.43-win64.zip`，完整解压到新文件夹后运行 `AeLocalizer.exe`。 [下载 Windows x64 便携包](https://github.com/LUXU218/AeLocalizer/releases/download/v1.0.43/AeLocalizer-1.0.43-win64.zip)

已安装 Python 或 Rust 版 1.0.42 的用户可在「设置 → 更新」中检查、下载并安装新版。

发布页提供更新说明和 SHA-256 校验文件。 [v1.0.43 发布页](https://github.com/LUXU218/AeLocalizer/releases/tag/v1.0.43)

## 从源码运行

按 [Rust 便携包构建说明](docs/DEVELOPMENT.md#rust-x64-便携包) 配置工具链，构建后运行输出目录里的 `AeLocalizer.exe`。默认配置位于 `%LOCALAPPDATA%\AeLocalizer-Rust`。首次启动可从旧 Python 版迁入词典和设置。离线测试可用 `AELOC_DATA_ROOT` 隔离数据。自动补译监听用隔离账户的正常启动验证。

## 主要功能

- **效果名和参数名**可在「引擎」中分别切换。参数名和下拉值使用同一个开关。
- 引擎页的开关表示你选择了哪些通道。核对某个译名时，还要看该通道的运行回执和 AE 原生「效果控件」里的实际文字。点击「停止引擎」可恢复原文并继续使用工作台。
- **后台汉化**就绪时，点击右上角「转入后台」。点击 Windows 托盘中的 AeLocalizer 图标或再次运行 EXE 可恢复原工作台，也可以在托盘菜单选「打开 AeLocalizer」后修改设置。
- **完全退出**时，点击右上角 × 或托盘菜单的「退出 AeLocalizer」。AeLocalizer 会先让 AE 恢复原文，再退出守卫和工作台。AE 工程可以继续使用。
- **AI 翻译**在「插件翻译 → 接口设置」配置服务地址、模型和 API Key。Windows 使用 DPAPI 保存 API Key。调用翻译服务时，选中的待译文本会发给该服务。
- **面板与脚本**支持扫描兼容的 CEP 面板与明文 JSX，读取词条后可手动编辑、翻译、预览和恢复。明文 JSX 可导出汉化副本。带签名的第三方 CEP 可借助 Adobe 官方 ZXPSignCmd 安装独立汉化副本。
- **外观**可选择本地图片或视频，调整画面、主题和字体。从旧版迁入实时场景配置时，工作台使用主题背景。
- **开机自动启动**在「设置 → 常规 → 启动」中开启，默认关闭。登录时启动助手等待 AE 编辑窗口。上次选择了「转入后台」时，工作台尝试在托盘恢复汉化。两分钟后仍未确认就绪，托盘提示「自动恢复超时，点击查看」。
- **更新源**默认使用本仓库的 GitHub Releases。可在「设置 → 更新」填写其他公开仓库，留空恢复官方更新源。

## 源码与开发

| 目录 | 内容 |
| --- | --- |
| `native/rust/workbench/` | Slint 工作台、系统托盘和快捷键 |
| `native/rust/desktop/` | 独立 Rust 业务服务及逐行 JSON 命令 |
| `app/`、`core/`、`runtime/` | 遗留 Python / Qt 工作台、业务和汉化引擎 |
| `native/` | 本机辅助库及 UTF-8 修复组件源码 |
| `native/rust/` | Rust 桌面入口、守卫、业务与 Windows 平台库，以及旧 Python 版使用的扩展 |
| `jsx/` | AE 内运行的 ExtendScript 桥接脚本 |
| `data/` | 应用自带的词条数据 |
| `spec/` | 词典包格式规范 |
| `tests/` | 测试及合成夹具 |

构建、测试和旧词典迁移见 [开发指南](docs/DEVELOPMENT.md)。版本记录见 [CHANGELOG](CHANGELOG.md)，依赖的来源和许可见 [第三方声明](THIRD_PARTY_NOTICES.md)。

AeLocalizer 的原创代码采用 [MIT 许可证](LICENSE)。第三方组件使用各自的许可证。
