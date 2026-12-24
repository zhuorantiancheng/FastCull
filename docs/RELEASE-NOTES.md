# FastCull 2.12.0 · 选片时自动显影 RAW 与软件更新

- 单图和双图对比先显示内嵌 JPEG 等快速预览。停留后在后台显影 RAW，就绪后原位替换，保留缩放和查看位置。可在「设置 → 选片预览」关闭，显影失败时仍可看预览并按 R 重试。
- 选片时的曝光快调会同步到 RAW 显影和独立编辑窗口。显影过程中继续调整或将曝光归零，也会采用最后保存的值。
- 加快部分 ARW、NEF、CR2 和 DNG 的解码。符合条件的 JPEG XL 压缩 DNG 可直接在内存中解码。Windows 独立显卡在资源允许时会沿翻片方向提前显影下一张。
- 欢迎页和选片设置可检查 GitHub 正式版。默认每天自动检查一次，可关闭。确认下载并校验后，程序等到正常退出才开始更新。

**首次升级**　使用 2.11.0 或更早版本的 Windows 用户，请手动下载适合的安装包或便携包。Windows 安装版请关闭 Adobe 应用后运行安装向导。便携版若需同步更新 Adobe 插件脚本，请使用完整发行包。

本次提供 Windows x64 安装包（未签名）、便携版和源码包。macOS 用户请继续使用 [v2.11.0](https://github.com/zhuorantiancheng/FastCull/releases/tag/v2.11.0)。附件校验值见 SHA256SUMS.txt。

## FastCull 2.11.0 · 选片设置、对焦定位与 RAW 编辑

- 选片工作台左下角新增设置菜单，支持浅色、深色及跟随系统，外观在选片与 RAW 编辑窗口之间同步。
- 新增可选的 100% 切图对焦点定位。开启后，切到本次首次浏览的照片时自动定位相机记录的可见对焦点。回到已浏览的照片会恢复此前的查看位置。
- Windows RAW 编辑可在同一选片会话内复用编辑器进程和 GPU 设备。部分 ARW 和线性 DNG 支持并行瓦片解码，部分全尺寸处理复用 GPU 纹理。
- 调整正曝光时的 SDR 高光过渡，减轻亮部过早变白。RAW 显示、直方图和保存使用可追溯的编辑配方版本。
- macOS 改用系统 ImageIO 按需缩小 JPEG 预览，减少生成小图时的解码开销，并补充相机方向回归测试。

提供 Windows x64 安装与便携版、源码包，以及 macOS Apple Silicon 和 Intel 版。Windows 安装包未签名，macOS 包采用 ad-hoc 签名。RAW 效果和性能仍取决于照片、相机配置及设备，FastCull 与 Lightroom/ACR 使用不同的渲染引擎。

## FastCull 2.10.0 · 原生图形后端、对焦点与新图标

- Windows 主窗口、曝光预览及 RAW 编辑统一使用 DirectX 12，优先选择 NVIDIA GPU；macOS 使用 Metal，并为显示图层设置 sRGB 色彩空间。
- 支持 JPEG XL 压缩 DNG 的预览与全尺寸解码，覆盖全景照片的必要多项式映射和透明掩膜处理。
- 新增对焦点显示按钮与 O 快捷键，在单图、对比和 RAW 编辑中显示支持的 Sony、Nikon、Canon 相机记录，随旋转、裁切和缩放对齐。具体记录格式见 [对焦点说明](https://github.com/zhuorantiancheng/FastCull/blob/v2.10.0/docs/FOCUS-POINTS.md)。
- RAW 编辑增加配置文件选择，读取 DNG 内嵌配置及本机匹配配置；改进 Adobe Color 资源处理和选择项的 XMP 保存。
- Bridge 的 Windows 快捷键通过原生请求队列交接照片，缩短外部命令等待；RAW 查看支持单击居中放大、再次单击适配，拖动后保持当前倍率。
- 启用新的圆角光圈相册图标：紧密叠放、逐层灰度递变，放大主体并减少黑边；Windows EXE、程序窗口与 macOS 应用包使用同一图稿。

Windows 安装版、便携版、源码包及 macOS Apple Silicon/Intel 包从同一标签构建。本地 RAW 渲染与 Lightroom/ACR 仍有差异；相机对焦坐标的支持范围见文档。Windows 包未签名；macOS 包仅 ad-hoc 签名、未公证。本版不包含独立 Bridge/DxO PureRAW 扩展及其维护脚本。

## 2.9.0 · RAW 色彩、编辑工作流与对比浏览

- RAW 显影改用高精度线性浮点管线，支持机型 DCP 的双光源矩阵、Hue/Sat 校正、Look 表与色调曲线；保留高光余量，在显示末端转换为 sRGB。配置文件从本机只读加载，发行包不包含 Adobe 配置文件。
- 新增 RGB/亮度直方图和实际配置文件提示；改进原片白平衡、自定义色温/色调与灰点吸管。曝光和七项基础调整通过 GPU 实时预览。
- RAW 窗口支持以鼠标为中心的滚轮缩放、拖动平移、适屏/100% 切换与按需全尺寸加载，切换清晰度时保留查看位置。
- RAW 编辑期间锁定主选片器；支持评分、裁切与关闭时自动保存。保存失败保留窗口及草稿，确认回执后恢复主窗口。
- 对比模式改为单击切换适屏/100%，拖动结束不触发切换；按分栏尺寸请求预览，后台全尺寸图仅在可见放大或裁切需要时上传，减少普通浏览的纹理上传负担。
- Windows 安装版、便携版、源码包及 macOS Apple Silicon/Intel 包同步更新，源码包补齐共享白点表、原生头文件与色彩管线文档。

本地渲染仍不保证与 Lightroom/ACR 像素等价；增强 XMP 配置文件和蒙版等设置保留，但不参与本地显影。见 [RAW 编辑说明](https://github.com/zhuorantiancheng/FastCull/blob/v2.9.0/docs/RAW-EDITING.md)。本版不包含独立 Bridge/DxO PureRAW 扩展及其维护脚本。Windows 包未签名；macOS 包仅 ad-hoc 签名、未公证。

## 2.8.0 · 本地 RAW 显影与独立编辑窗口

- 新增 ARW、NEF、DNG 独立 RAW 编辑窗口；主选片窗口可继续切图、评分和筛选。显影使用随包提供的 LibRaw，不启动 Photoshop 或 Camera Raw。
- 支持曝光、白平衡、色温、色调、灰点估计吸管，以及对比度、高光、阴影、白色、黑色、自然饱和度和饱和度。预览目标为 sRGB。
- 自动读取旁车 XMP，DNG 无旁车时读取内嵌 XMP；从 Lightroom 打开可按需取得目录中的完整配方。保存保留未知字段，ARW/NEF 写旁车，DNG 使用本地原子内嵌更新并保留图像载荷。
- DNG 选片新增有界 TIFF/SubIFD 预览与 RGB8 小图读取，修复旧 Bridge 入口拒绝 DNG 的问题，覆盖 DxO PureRAW 输出。
- 先快速预览、后台适屏显影，七项基础调节直接由 GPU 显示；曝光/WB 请求去抖、可取消，并复用当前 RAW 解包缓存；全尺寸按需加载。
- macOS 提供 Apple Silicon 和 Intel 构建及安装注册脚本；本版补齐新 RAW 文档、原生显影接口检查和独立窗口间的 LR 邮箱锁。
- 本地色彩模型不完整复现 Adobe DCP Look、曲线、蒙版及专有处理；Tint 标度与 Adobe 不保证等价。XMP 数值互通不等于两个引擎画面一致，见 `docs/RAW-EDITING.md`。

Windows 安装包和便携包包含 Bridge/LR 注册入口；Mac 包含安装注册脚本。macOS 运行及 Adobe 宿主的人工验收仍与构建、单元测试分开，见 `docs/MACOS.md`。本版不包含独立的 Bridge/DxO PureRAW 调用集成。

## 2.7.7 · macOS 源码构建修复

- 修复源码包内 `scripts/build-macos.py` 的 LibRaw 构建目标：改用 `lib/libraw_r.la` 和 `lib/.libs/libraw_r.a`，macOS 工作流在 Apple Silicon 和 Intel 上都能完成构建、测试和打包。2.7.6 的源码包在 Mac 上按文档构建会失败，请使用本版源码包。
- 功能与 2.7.6 相同，见下。

## 2.7.6 的载入已有裁切与预览提速

- 载入已有裁切：从 Lightroom Classic 打开时后台直接读取目录中的裁切边界、角度和方向，无需先把修改保存到 XMP；Bridge 和独立打开读取 RAW 旁车或 JPEG 内嵌 XMP 中已保存的 ACR/LR 裁切。读取不写照片，也不登记为需要同步的新修改。
- 100% 全尺寸显示不再逐像素复制 25.6 MP 缓冲，6192×4128 图片的纹理准备从约 27 ms 降到可忽略。
- 网格与胶片带先用相机内嵌小图占位，200 px 预览到达后原位替换；Sony 等大 TIFF 源首屏和滚动更快。
- 解码线程上限从 4 提到 12：缩略图批量吞吐 8 线程约为 4 线程的 1.9 倍，12 线程再快 25～35%，16 线程以上饱和。
- 2.7.4 的 100% 切图过渡、裁切工具、曝光快调、整理计划及 LR/Bridge 同步行为保持不变。

## 2.7.4 的 100% 切图过渡

- 修复 100% 过片时先显示适屏预览再放大的跳变。
- 单图和对比模式下，过渡预览沿用当前倍率与相对查看位置，全尺寸图就绪后只更新清晰度。
- 全尺寸信息由实际解码来源提前提供，不按后缀、机型或上一张照片猜测；信息尚未就绪时保持加载提示，不插入适屏画面。

## 2.7.3 的星级筛选文案

- 星级比较选项改为“大于等于”和“小于等于”，保持原有筛选逻辑。

## 2.7.2 的 Bridge 快捷键恢复

- 修复 Bridge 快捷键助手退出后，Ctrl+Alt+K 持续无响应的问题。
- 增加助手心跳与自动恢复，启动暂时失败也会自动重试；健康状态不重复启动进程。

## 2.7.1 的 Windows 分发功能

- 提供 Windows x64 安装程序与完整便携包，无需 Python 或 Rust 运行环境。
- 安装时可选择注册 Adobe Bridge 和 Lightroom Classic，支持 Ctrl+Alt+K 启动。
- 支持升级、取消注册及卸载，保留照片、XMP 和恢复备份。
- 修复 Lightroom 插件安装位置变更后仍引用旧内置程序的问题。
- 保留 2.7.0 的界面、快捷键、启动优化和预览缓存行为。

支持 Windows 10/11 x64；选片支持 ARW、CR2、NEF、DNG 和 JPG/JPEG；RAW 编辑首先支持 ARW、NEF、DNG。安装器界面为英文，应用为中文。安装包暂未签名。

Bridge 需先启动过一次，安装后允许 FastCull 启动脚本。Lightroom 仅支持 Classic；详情见 README。
