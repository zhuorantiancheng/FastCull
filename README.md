# FastCull

轻量 RAW/JPEG 选片器，使用 Rust 开发，可独立运行，也可从 Adobe Bridge 和 Lightroom Classic 打开。支持 Windows 安装版、便携版，以及 macOS Apple Silicon 和 Intel 独立构建包。Mac 桌面与 Adobe 宿主的人工验收范围见下文。

A fast RAW/JPEG photo culler with local RAW development, Adobe Bridge and Lightroom Classic integration. Windows installer and separate Apple Silicon / Intel macOS packages.

[v2.12.3](https://github.com/zhuorantiancheng/FastCull/releases/tag/v2.12.3) 提供 Windows x64 安装包和便携版。macOS 用户请下载 [v2.11.0](https://github.com/zhuorantiancheng/FastCull/releases/tag/v2.11.0) 的 Apple Silicon 或 Intel 包。macOS 的构建、安装和验证范围见 [macOS 说明](docs/MACOS.md)。下述安装包和快捷键说明针对 Windows。

**软件更新**　从 2.12.0 起，欢迎页的「软件更新」和选片窗口左下角的齿轮都能检查 [GitHub 正式版](https://github.com/zhuorantiancheng/FastCull/releases/latest)。默认启动时后台检查，成功后 24 小时内不再自动请求。可关闭自动检查，随时手动检查。检查时仅请求发布清单，不上传照片、路径或选片数据。

看到「有新版」后，点击下载并等待校验通过。显示「待更新」后可继续选片，也可取消本次更新。正常退出时程序再次校验安装包。Windows 安装版启动安装向导，请关闭 Adobe 应用并沿用原目录和组件。便携版更新当前主程序、配套 DLL 和许可说明，Mac 更新当前应用包，旧文件保留在同目录的 `FastCull-backup-*`。单独部署的 Adobe 脚本和热键助手需用完整包更新。旧版首次升级请手动下载安装包或解压便携包。

**Windows 图形后端**使用 DirectX 12，优先选择 NVIDIA GPU。主选片器、曝光预览和独立 RAW 编辑窗口均使用 DirectX。迁移与验证范围见 [RAW DirectX 记录](docs/diagnostics/RAW-DIRECTX-2026-11-02.md)，故障对照见 [NVIDIA 图形后端记录](docs/diagnostics/FASTCULL-NVIDIA-2026-11-02.md)。

**相机配置与 macOS 适配**：未显式指定 XMP 配置时优先读取 DNG 内嵌配置，再回退机型对应的本机 DCP 或相机矩阵；保留实际来源提示。macOS 使用 Metal，并标记 sRGB 图层供系统颜色匹配。两个架构的发布构建与自动验证以同一版本标签的 Actions 为准，人工 Adobe 宿主验收范围见 [macOS 说明](docs/MACOS.md)。

**按文件夹筛选**　在“文件夹”中选定目录后，星级、旗标、相机等筛选项的数量随之更新。“包含子文件夹”控制是否计入下级目录。切换目录或选择“全部照片”时，已选的筛选条件保持不变。

**选片自动显影**先显示相机内嵌 JPEG，照片和元数据就绪后通常停留 75 毫秒开始后台显影，快速翻片时延长到 160 毫秒。单张和对比视图等 RAW 就绪后原位替换，此时可在底栏调整 **RAW 曝光、高光和阴影**。可在 **设置 → 选片预览** 关闭自动显影。

**独立 RAW 编辑窗口**：支持 ARW/NEF/CR2/DNG，编辑曝光、白平衡、七项基础调整、裁切与星级。配置文件下拉框列出照片实际内嵌项和本机机型匹配项；DNG 首次编辑默认 Adobe Color，已保存的选择继续保留。编辑期间锁定主选片器，关闭时自动保存 XMP，失败保留草稿。基本显影不依赖 Adobe 软件；Adobe Color 读取本机已安装的配置资源，运行时不需要启动 Photoshop。线性浮点预览使用 NVIDIA DirectX / macOS Metal；色调及滑块模型与 LR/ACR 仍有差异，蒙版等未支持设置保留在 XMP 中。见 [RAW 编辑说明](docs/RAW-EDITING.md)。

## 下载与安装

在本仓库的 [Releases](https://github.com/zhuorantiancheng/FastCull/releases) 页面下载：

- **FastCull-Setup-版本-windows-x64.exe**：推荐。安装程序可同时注册 Bridge 和 Lightroom Classic 插件。
- **FastCull-Portable-版本-windows-x64.zip**：免安装，解压到固定目录后运行 `FastCull.exe`；需要 Adobe 集成时运行 `register-adobe.cmd`。
- `SHA256SUMS.txt`：下载文件的 SHA-256 校验值。`FastCull-Source-版本.zip` 是供开发者使用的源码。
- macOS 分别下载 `FastCull-版本-macos-arm64.zip`（Apple Silicon）或 `FastCull-版本-macos-x86_64.zip`（Intel），各自有 `.sha256`。包内 `scripts/install-macos.command` 可安装应用并注册 Bridge/LR；仅独立使用可直接复制应用。Mac 包仅做 ad-hoc 签名，未做 Apple 公证。

需要 Windows 10/11 x64 及 DirectX 12 驱动。用户无需安装 Rust、Python、LibRaw、PowerShell 7 或 Imaging Edge。当前安装包未做代码签名，Windows 可能显示“未知发布者”；请核对下载来源及校验值。

安装前退出 FastCull、Bridge 和 Lightroom Classic。安装程序默认仅安装给当前 Windows 用户，不需要管理员权限。安装界面目前为英文，选片器及使用说明为中文。

### Adobe Bridge

先至少启动过一次 Bridge，让它建立用户配置目录。安装时保留 **Register / update Adobe Bridge integration** 勾选。安装程序会为检测到的 `Bridge 20xx` 用户目录注册脚本。重新打开 Bridge，允许 FastCull 启动脚本；也可在“编辑 → 首选项 → 启动脚本”中启用 FastCull 后重启。

选中照片或文件夹，在右键菜单中选择 FastCull，或按 **Ctrl + Alt + K**。快捷键仅在宿主应用位于前台时生效。首次安装 Bridge 或升级到新年份版本后，重新运行 FastCull 安装程序注册即可。

### Lightroom Classic

安装时保留 **Register / update Lightroom Classic integration** 勾选，插件会安装到 `%APPDATA%\Adobe\Lightroom\Modules\FastCull.lrplugin`。重启 Lightroom Classic，在“文件 → 增效工具管理器”确认 FastCull 已启用。如果未自动显示，点击“添加”并选择上述目录。

选中照片，按 **Ctrl + Alt + K**，或使用“图库 → 增效工具额外命令”中的 FastCull 入口。LR 的原生照片右键菜单没有开放可自由扩展的插件接口，因此使用菜单及快捷键。仅支持 Lightroom Classic，不支持云端 Lightroom。

已有手动安装版用户应先在增效工具管理器移除旧的 FastCull 注册，再使用新目录，避免同一插件重复注册。旧的内置程序路径会自动迁移；用户手动指定的自定义程序路径仍保留。

## 使用

独立打开程序后选择照片或文件夹，或将文件/文件夹拖入窗口。支持 **Sony ARW、Canon CR2、Nikon NEF、DNG、JPG/JPEG**；自动跳过其他类型。DNG 优先按 TIFF 索引直接读取内嵌 JPEG，网格选小预览、适屏选大预览。没有可用 JPEG 时回退 LibRaw。预览尺寸由机型和拍摄设置决定，不保证与 RAW 传感器分辨率相同，100% 查看会检查有效输出尺寸。详见 [DNG 支持与性能](docs/DNG.md)。

- **E / G / C**：单图、网格、对比。左右方向键切图；缩略图栏内滚轮快速切图。
- 在网格或底部缩略图条按住 **Ctrl/Cmd** 逐张多选，按住 **Shift** 选连续范围，**Ctrl/Cmd+A** 选中当前可见照片。点星级或按 **0–5** 可统一修改星级，**0** 清除星级。
- 在 Bridge 和独立模式，按 **Delete** 或点击「标记删除」来切换待删除状态。退出时选「删除并关闭」，一次将所有已标记的照片及独有的 XMP／ACR 旁车移到系统回收站。Lightroom Classic 目录中的照片请在 Lightroom 中删除。
- **外观**：在窗口顶部选择浅色模式、深色模式或跟随系统，即时切换并自动保存。欢迎页、选片、裁切和独立 RAW 编辑共用平面化样式；已打开的窗口会同步外观选择。
- 支持按星级、旗标、颜色及拍摄元数据筛选，支持双图独立或联动查看。快调只作用于当前选中的照片。
- 100% 查看支持点击位置放大，切图保留相对查看位置。
- **T / 裁切**：自由与固定比例裁切、自定义比例预设、角度微调及 90° 旋转；编辑结果保存在 XMP，移动照片时一起携带。详见 [裁切说明](docs/CROPPING.md)。
- **RAW 编辑**：在独立窗口调整曝光、白平衡、对比度、高光、阴影、白色、黑色、自然饱和度和饱和度；与选片一致，单击居中放大至 100%、再次单击返回适配，拖动平移；保留滚轮缩放和 F / Z 切换，放大时按需加载全尺寸。灰点吸管给出可微调的估计值，保存后可通过 XMP 与 LR/ACR 交换参数。
- **对焦点显示**：选片、对比与 RAW 编辑均可点击“对焦点”按钮或按 O，显示相机记录的位置或区域，随旋转、裁切和缩放对齐。可用范围见 [对焦点说明](docs/FOCUS-POINTS.md)。
- 载入已有裁切：LR 插件直接读取目录中的裁切与旋转（无需预先保存 XMP）；Bridge/独立打开读取 RAW 旁车或 JPEG 内嵌 XMP 中已保存的裁切。
- 从 LR 打开后选择 **同步全部并关闭**，自动同步本次修改的星级、色标、旗标、曝光、白平衡、基础调整、裁切和旋转；失败保留重试，其他显影设置不变。详见 [退出同步说明](docs/LR-SYNC.md) 及 [RAW 编辑说明](docs/RAW-EDITING.md)。
- 退出时可确认同步评分。Bridge/独立版使用 RAW 旁车 XMP 或 JPEG 内嵌 XMP；LR 会话可将修改同步回目录。
- Bridge/独立版可实际移动照片；LR 使用整理计划，由 LR 原生完成文件移动，以保留编辑历史、集合和虚拟副本。

主窗口的 RAW 快调直接使用线性显影结果。选片底栏按曝光、高光、阴影分组，每组有四个按钮。曝光每次增减 ⅓ 或 1 EV，高光和阴影每次增减 10 或 30。点击组末的数值可单独归零。快调写入同名 XMP 旁车。独立 RAW 窗口保存 DNG 显影时还会更新其内嵌 XMP 及文件哈希。单独打开 JPEG 时仅提供 **JPEG 曝光**。

## 升级和卸载

关闭 Adobe 应用及 FastCull，运行新版安装程序并使用原目录。未勾选某个集成组件不代表移除已有注册；要移除本安装器管理的集成，请卸载 FastCull。

安装版在 Windows“已安装的应用”中卸载；便携版先运行 `unregister-adobe.cmd`，然后自行处理程序目录。卸载只清理仍属于本次安装的插件文件和注册项，并尝试恢复安装前的文件；已被用户修改的插件文件会保留。照片、XMP、用户会话及恢复备份不清理。

安装版和便携版共用当前用户的集成记录，同一用户请只保留一个注册来源。切换发行方式前先卸载/取消旧注册。便携版注册后不要移动所在目录；需要移动时先取消注册，移动后重新注册。

## 构建与发布

源码、归档分支与日常提交方式见 [Git 版本管理](docs/VERSION-CONTROL.md)。安装包和编译缓存不纳入 Git。

见 [Windows 分发与 GitHub 发布](docs/DISTRIBUTION.md)。开发环境需要 Rust 1.90.0、Visual Studio C++ Build Tools、Python 3.11+ 和 Inno Setup 6；这些不是最终用户运行依赖。

FastCull 源码按 [MIT](LICENSE) 许可发布。第三方依赖遵守各自许可证，发行包提供 `THIRD-PARTY-NOTICES.txt`。LibRaw 按 CDDL 1.0 选项链接，发行包附上完整上游源码及适配层重建脚本。
