# 寻枢 Rust 历史验证与当前版本差异

## Alpha.11 本地候选包验收

2026-12-02，从源码 `200a23f0c6a60cd54b3f1bf3b68145d6cc21d528` 构建 Windows x64、UOS amd64、UOS arm64 的安装包与便携包。六个文件均通过 SHA-256 复核。本地候选目录保留 `SHA256SUMS` 与 `ARTIFACTS.json`。

| 平台 | 验收范围 |
| --- | --- |
| Windows 11 Build 26300 | 使用实际 Inno 安装包将本机测试版从 Alpha.10 升级到 Alpha.11，保留上一代次。桌面快捷方式启动原生窗口，缺少安装状态时显示原生错误。独立合成目录通过八种分类、中文文件名、组合查询、SHA-256 查重、扫描 PDF 第 1 页 OCR、托盘、隐藏后恢复和出站规则核验 |
| UOS amd64 安装包 | 通过 GLIBC 2.28 上限、DEB 元数据、图标、安装及卸载脚本检查。在 Debian X11 隔离环境通过桌面快捷方式、SNI 图标注册、最小化、恢复、单实例和退出回归。目标 UOS amd64 桌面的签名策略与真实安装仍待验证 |
| UOS V20 专业版 ARM64 | 在无网卡的官方镜像虚拟机上校验并安装 `0.18.0~alpha.11-1`。使用本地 ext4 合成范围，文件名、组合查询、查重、快捷方式和扫描 PDF OCR 均通过。主窗口直接显示两份扫描 PDF 的第 1 页正文命中与高亮预览。原生窗口走 EGL，加载跟踪未出现 GLX。整组命令约 68.8 秒，含扫描、建库、搜索和窗口烟测。试用会话有寻枢的会话总线服务，但缺少 SNI Watcher，DDE 托盘图标仍待验收 |

现有 Windows 10 虚拟机配置指向已缺失的系统盘和 ISO。Windows 10、带可信包身份的系统 OCR、UOS amd64 目标桌面和 95+ 剩余性能门槛待验收。公开下载仍为 Alpha.10。

## 统信 UOS V20 ARM64 扫描 PDF 冷启动预算

2026-12-02，在无网络的 UOS V20 专业版 ARM64 虚拟机中安装候选包，证明桌面窗口可渲染并搜到合成的「设计心理学.pdf」。同一候选包的首次 OCR 请求触发 10 秒抽取上限，单独启动同一个 OCR 工作程序处理单页样本实测 45.97 秒。默认启用 OCR 的 Linux ARM64 正文重建将单次请求上限设为 90 秒。显式指定的工作进程预算、其他平台和关闭 OCR 时的默认值保持原行为。改动通过 Windows 294 项与 Debian 312 项测试，以及两端严格 Clippy。完整受限工作进程和正式候选包的实测记录见发布验收。

## 95+ 升级 M6.2 大样本性能、模糊测试与依赖复验

2026-12-03，正文快照在声明零个变更块且长度相同时，只计算一次 SHA-256，仍逐一核对基准和发布记录的摘要与文件身份。损坏基准、损坏发布摘要、取消和原有非空增量回归均通过。用同一份 100,000 文档的合成索引在 Debian WSL2 上交替启动两个版本，每版 20 次。旧版首次查询 P95 为 114.97 ms，新版为 74.74 ms，达到 80 ms 目标。三个常驻查询 P95 为 1.63、11.45、10.15 ms，1、100、1,000 个文件的增量更新也通过命中核对。首次查询包含正文库加载和 IPC，使用系统已有文件缓存。

2026-12-02，Debian WSL2 发布优化构建。300 万条文件名、八组查询、各 30 次核对。其中最慢查询的完整结果 P95 为 14.16 ms，首屏核心 P95 最高为 0.32 ms，快照加载 271.18 ms。10 万份合成 TXT 的三个常驻正文查询 P95 为 9.94、11.55、10.97 ms，首次查询含载入为 125.45 ms，前台建库 92.30 秒。以上不计桌面键入和绘制时间。

查询、EFU/CSV、USN 解码分别完成 76,461、96,864、2,710,272 轮短时模糊测试，每项目约 21 秒。OFD 异常容器由格式回归覆盖。计划的长时间模糊测试尚未完成。

RustSec 数据库 `9f3c50ad6a9b0dd1c74c5a15e16df52c7e29604c` 首次审计发现两项公告，将 `sevenz-rust2` 升至 0.21.1、`url` 升至 2.5.9 后复验为 0 项漏洞，剩 8 项停止维护提示。Windows 和 WSL Debian 全工作区严格 Clippy 和测试通过。

## 95+ 升级 M4.3 动作面板、筛选标签和跳页预览

2026-12-02，Windows 11 和 WSL Debian 通过格式、严格 Clippy 和工作区测试。真实正文工作进程完成两页合成 OFD 的收录，并验证预览按页顺序保留命中高亮、文件改动后拒绝使用旧结果。Windows 11 原生烟测验证托盘、进程切换及八种文件类别。右键点击快搜中的合成本地文件可弹出系统 Shell 菜单。第三方菜单扩展和拖出目标程序矩阵仍待验收。[Windows 原生菜单 API](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-icontextmenu)

## 95+ 升级 M4.2 Windows 文件对话框

2026-12-02，Windows 11 Build 26300 的原生打开及另存为对话框均通过合成端到端测试。两种文件名控件分别走标准 ComboboxEx 与 DirectUI 识别。托盘宿主识别前台对话框，贴靠按钮保留原焦点，点击后冷启动快搜，按 Enter 填入合成文件的完整路径，对话框仍在等待确认。通过系统消息分派验证 Ctrl+G 跳到合成资源管理器目录，UI Automation 确认目标文件出现在对话框中。Chrome/Edge 上传、WPS 另存为、微信发文件、记事本打开和物理快捷键待逐项验证。

## 95+ 升级 M5.1 接收目录

2026-12-02，Windows 11 与 WSL Debian 均通过格式检查、严格 Clippy 与工作区测试。合成目录测试覆盖微信、企业微信、QQ、钉钉、飞书、浏览器目录发现与扩展名限制，验证同级私用缓存未进入收录候选。各客户端实际默认及重定向路径待实机核对。

## 95+ 升级 M5.2 材料汇编篮

2026-12-02，Windows 11 和 WSL Debian 通过格式、严格 Clippy 和工作区测试。合成回归检查 ZIP 和目录的编号副本、双清单、已有目标拒绝、源文件内容保持及修订号变化后拒绝导出。汇编篮的原生键盘操作及正文剪贴板汇总仍需桌面交互验收。

## 95+ 升级 M6.1 后台收录节奏

2026-12-02，Windows 11 与 WSL Debian 通过格式、严格 Clippy 和完整工作区测试。自动正文收录按修改时间降序，系统采样最多每秒一次。策略回归覆盖 CPU 超过 60%、电池供电、演示或全屏、插电恢复。Windows 调低后台工作进程优先级，Linux 工作进程使用较低的调度优先级。Linux 键鼠空闲和全屏检测尚未接入。当前保留原子发布，首次收录 1 分钟内可查询与后台 CPU P95 目标仍待验证。[Windows 演示状态定义](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/ne-shellapi-query_user_notification_state)

## 95+ 升级 M4.1 桌面模块拆分

2026-12-03，Windows 快捷窗可在双 Ctrl、Esc 或点击「隐藏」后保留 12 秒。隐藏期间释放正文查询进程，超时回收界面，托盘和监听继续运行。Windows 11 优化版测得宿主接收热键消息到窗口可见，五次中位 14.65 ms，最慢 15.33 ms。输入框焦点与按钮隐藏后的复用由 UI Automation 单独核验。窗口回收后一次冷唤醒为 243.05 ms，仍待优化。短期保留时合计私有内存约 123 MiB、进程工作集之和约 188 MiB，宿主和文件监听的私有内存约 4.48 MiB。物理双 Ctrl 触发到首帧可输入的端到端时延仍待验收。Windows 300 项、Debian 315 项回归和两端严格 Clippy 通过。

2026-12-02，拆分后的快搜、工作台、主题、预览和结果操作在 Windows 11 与 WSL Debian 通过格式、严格 Clippy 和完整工作区测试。模块拆分保持现有行为。实际热键到输入框聚焦的 20 ms 指标待测。

## 95+ 升级 M3.3 版本组与重复文件

2026-12-03，工作台对预算内最多 1,000 个已核对的文件名命中先归组，再按组分页。文件超过上限时保留当前页折叠和原分页。Windows 11 原生 UI Automation 使用 202 条合成记录，验证按修改时间升序时在第二页显示终稿，展开可找到原先位于第一页的旧稿。取消和超过上限的回归通过。优化构建的纯归组测试对 1,000 条记录归并出 250 组，用时 1.079 毫秒。Windows 11 与 WSL Debian 的格式、严格 Clippy 和工作区测试通过。本轮不需要重建索引。内容摘要辅助归组与大结果集的跨页归组仍待完善。

2026-12-02，Windows 11 和 WSL Debian 通过格式、严格 Clippy 与工作区测试，分别通过 289 与 307 项。合成回归验证同名与同内容是不同的查重方式、索引后修改的文件会被排除、保留最新版本以及 1000 条数据中全部 250 组的预期归属。Windows 11 发布优化构建单次测得 2.012 ms。版本归组现限于名称结果当前页，内容摘要用于单独查重。真实样本的准确率有待评估。

## 95+ 升级 M3.2 公文字号及政务筛选

2026-12-02，Windows 11 和 WSL Debian 通过格式检查、严格 Clippy 与工作区测试。回归包含 30 组以上的全角数字、括号、空格、行政发文前缀、格式、日期和来源断言。真实工作进程完成合成正文的字号建库、命中归因、高亮、原文变更后的字号替换。新增索引绑定会提示旧版正文快照重新校准。

## 95+ 升级 M3.1 正文渐进调度

2026-12-02，Windows 11 与 WSL Debian 格式检查、严格 Clippy 和工作区测试通过。新增状态回归覆盖词法结果先发布、延迟提交语义请求、旧查询响应丢弃、语义失败保留词法结果，以及新输入清除未发出的语义任务。混合正文使用文档级 RRF，文件名使用独立索引和排序。原型时间目标、60 FPS 和全通道排序还需实测。

## 95+ 升级 M2.2 扫描 PDF 与离线 OCR

2026-12-02，Windows 11 和 WSL Debian 用正常受限的正文工作进程收录一个合成截图和一个大图单页 PDF。两份文档均可搜索，PDF 结果定位到第 1 页整页 OCR。Debian 在独立网络命名空间验证。两份文件从重建到查到的调试构建单次样本耗时分别为 Windows 3.08 秒、Debian 5.57 秒。此项同时计入进程启动和本地模型初始化，未通过 3 秒目标。红章样本验证了处理链路与颜色变换，缺少真实材料上的识别率对照。

Windows 系统 OCR 代码已接入，普通 Win32 无包身份时跳过系统 OCR。针对拥有可信包身份的安装环境，原生无模型中英文识别、耗时及部署周期仍待证实。[微软支持条件](https://learn.microsoft.com/en-us/uwp/api/windows.media.ocr)

## 95+ 升级 M2.1 政务格式和压缩包

2026-12-02，Windows 11 与 WSL Debian 的 Rustfmt、严格 Clippy 和全工作区测试通过。六组政务格式测试由真实正文工作进程运行，核验 OFD 页面次序与页码、文档引用越界拒绝、旧版 DOC/XLS/PPT、Office 兼容的 WPS/ET/DPS、嵌套 ZIP、TAR 链接跳过及 7z。旧版 Office 样本由合成文本经本机 LibreOffice 生成。WPS 厂商私有变体与真实业务 OFD 样本待补。测试使用 [国家标准 GB/T 33190-2016](https://openstd.samr.gov.cn/bzgk/std/newGbInfo?hcno=3AF6682D939116B6F5EED53D01A9DB5D) 的 OFD 主清单、文档清单与页文本结构。

正文抽取和界面直接预览使用保留访问时间的文件句柄。摘要、查询、文件版本和取消回归保持通过。压缩包的 20 MiB 默认边界可调整，改动会绑定到正文覆盖策略。当前正文结果按归档文件聚合，展示本次最佳命中所在的成员。

## 95+ 升级 M1.2 本地保密巡检

2026-12-02，Windows 11 与 WSL Debian 均通过 Rustfmt、锁定依赖的全工作区全目标 Clippy 及全工作区测试。正文工作进程构造合成样本，验证密级、自定义词、手机号和身份证号样式，旧版本文件与范围外文件被排除。CSV 和 Markdown 仅记录路径、规则编号、源文件修改时间和 SHA-256。拒绝覆盖目标，取消时不创建台账。取证读取的回归用例验证了文件访问时间、修改时间及只读权限位。

内存 SQLite 的十万条短正文中有 100 条合成命中，调试构建的规则扫描耗时 Windows 380 ms、Debian 290 ms。该计时从规则和数据库准备完成后开始，包含正文逐条匹配与命中元数据解析，文件版本复核、哈希与写盘另计。Debian 端到端验证了两个搜索命令及 Markdown 导出。部署方法与界面入口见 [升级进度](../docs/UPGRADE_95.md)。

## 95+ 升级 M1.1 离线自检与模型导入

2026-12-02，基于 `0.18.0-alpha.10` 的开发分支。Windows 11 Build 26300 与 WSL Debian 通过锁定构建、格式检查、全工作区全目标严格 Clippy、全工作区测试。测试包含模型包摘要错误、逐文件摘要错误、校验后源包变更、越界路径，以及 Linux IPv4/IPv6、子进程继承和 Unix IPC。

Debian 在只有关闭状态回环接口的独立网络命名空间内，用拆分 ZIP 和 TAR.ZST 两种载荷分别实测安装、启动核验、文件名扫描和查询、ONNX OCR、扫描 PDF 正文搜索与 X11 原生预览。两种载荷均命中合成扫描 PDF 并显示预览。Windows 11 用拆分 ZIP 完成安装与清理、文件名查询、OCR、扫描 PDF 正文检索和诊断。安装版诊断显示规则已核验，未安装的开发二进制显示规则未核验。两端诊断均显示六个已校验资源的 SHA-256。使用非管理员 LocalService 执行新启动校验，规则完整返回 0，缺失规则返回 1。

UOS 兼容目标的 amd64 与 ARM64 `xs-install` 均完成交叉构建及直接 ELF 审计，最高强引用均为 GLIBC 2.28。两个交叉链接器分别报告优化参数过时和旧链接器不识别 GNU 属性的警告，产物均通过 ABI 审计。该项只覆盖安装管理器 ELF。

此次使用软件网络隔离和合成样本，待补 Windows 10、UOS 目标机及物理隔离环境的本轮验收。M1.1 使用已有系统出站约束，签名认证和宿主系统全局流量审计属于独立验收事项。本轮导入使用随载荷提供的可信版本清单，沿用原安装数据与回退机制。参见 [升级进度与离线部署](../docs/UPGRADE_95.md)。

## 首次引导与搜索排查

2026-12-02，`0.18.0-alpha.10`。新装和升级均在第一次打开正常主窗口时展示一次引导，随后通过左栏重播。示例用内存索引验证 `动议 2026 pdf`，确认收录前不保存范围。原生 Debian X11 验证了首次展示、跳过后重启、独立快捷窗不触发展示、帮助重播和示例命中。升级样本设置与当前索引指针的 SHA-256 保持一致。已检查 125% 和 150% 缩放以及长英文数字输入和中文粘贴。

查询过程中按首次扫描、部分覆盖、未完成和无文件名匹配展示状态。清除分类保留查询，空结果可直接打开路径诊断并聚焦路径输入框。正文待收录、已关闭和部分覆盖使用各自提示。设计参考短、可跳过的引导与按场景教学。 [Apple Human Interface Guidelines](https://developer.apple.com/design/human-interface-guidelines/onboarding) · [Microsoft Fluent](https://fluent2.microsoft.design/onboarding) · [Listary](https://help.listary.com/search-file) · [Everything](https://www.voidtools.com/en-us/support/everything/using_everything/)

此次 Windows 和 Linux 工作区分别通过 268 项和 286 项测试。Windows 11 Build 26300 最终包通过覆盖升级、配置保留、桌面快捷方式、托盘及普通权限验证。UOS amd64 用 Debian X11 验证应用入口和托盘。UOS ARM64 使用官方 UOS Desktop 20 Professional 1070 镜像在 DDE/X11 安装最终包并实测引导，确认 GLVND 1.1.0.3 环境只载入 EGL。该虚拟机使用软件图形。Windows 10、UOS amd64 原生 DDE 与用户环境中的特定输入法组合仍待复验。

同一 Debian X11 虚拟显示下用 1,000 份合成文件和同一个索引交替测量五轮。进程启动至原生窗口可见的中位数由 `alpha.9` 的 120 ms 到 `alpha.10` 的 123 ms。文件名查询首批 20 项的核心耗时中位数分别为 0.146 ms 和 0.153 ms，该指标不含键入和绘制。

## 空格组合搜索、输入响应和本地诊断

2026-12-02，`0.18.0-alpha.9`。主窗口和快捷窗复用空格组合条件，普通多词查询末尾的常见后缀参与类型过滤。例如 `动议 2026 pdf` 在文件名或正文中同时匹配两个词，并只返回 PDF。显式语法和现有分类继续生效。

输入事件短暂合并，输入法提交后再触发查询，过期响应不能覆盖较新的查询。原生 Debian X11 的主窗口和快捷窗通过连续英文数字输入、中文粘贴及后续编辑回归。报告中的具体 UOS 输入法组合故障仍待用户环境复验。

扫描期间已消失的子条目与访问失败分开统计。非 UTF 文件名仍会跳过并计入部分覆盖，界面按数量提示。桌面启动、窗口就绪、慢查询、超时和扫描等事件写入本地轮换日志。从「索引状态与诊断」可导出脱敏反馈。Windows 和 Linux 测试包含后缀交集、子条目消失与真实访问失败的区分，以及日志轮换和脱敏导出。

最终 Windows 安装包在 Windows 11 Build 26300 完成覆盖升级，保留配置，通过桌面入口、托盘和普通权限防火墙校验。两个 DEB 通过 GLIBC 2.28 检查。amd64 使用 Debian X11 验证应用入口和托盘，ARM64 在 Debian 12 QEMU 虚拟机覆盖升级，关闭 GLX 扩展后成功绘制 EGL 窗口，并产生 `window_ready` 日志。

## UOS ARM64 EGL 启动修复

2026-11-26，`0.18.0-alpha.8`。用户提供的 UOS 20 ARM64 回溯显示旧 GLVND 在 `glXGetProcAddress` 中触发信号 11。上游 eframe 的 X11 启动先尝试 GLX。Linux ARM64 已改用 EGL，同时保留 X11 与 Wayland 窗口支持。修复进入正式的 `xs-ui` 二进制，安装器与桌面快捷方式照常调用该程序。

GitHub Actions 使用原生 Ubuntu ARM64 runner，在关闭 GLX 扩展的 X11 上绘制窗口。动态加载记录显示载入 `libEGL.so.1`，没有加载 GLX。Windows 和 Linux x64 分别走自己的回归项目。[GitHub Actions 运行记录](https://github.com/linsky-dev/Xunshu/actions/runs/45786149884)

本机 QEMU Debian 12 ARM64 使用同一 X11 环境对比，旧包会加载 `libGLX.so.0`，新 DEB 从 `0.18.0~alpha.7-1` 升级到 `0.18.0~alpha.8-1` 后通过 EGL、中文文件名和正文检索、桌面快捷方式、托盘恢复和退出。两个 DEB 继续通过 GLIBC 2.28 审计。Windows 11 Build 26200 本机完成升级、桌面快捷方式启动、托盘及普通权限防火墙校验。

本机还通过官方 UOS Desktop 20 Professional 1070 ARM64 镜像进入 DDE/X11，会话内安装同一 DEB。使用 GLVND `1.1.0.3-deepin1`、Mesa `19.2.6.11-1` 和 glibc 2.28，确认原生窗口绘制、EGL 已加载且 GLX 未加载，并在隔离的本地 ext4 上通过中文文件名和正文检索。Live 会话的 OverlayFS 受产品本地路径规则约束，检索验证将应用与合成数据放在单独的 ext4 上。虚拟机通过软件图形运行，用户报错机器上的 Radeon RX 550 和厂商签名环境仍待实机复验。

## 普通权限启动与 UOS 桌面集成

2026-11-26 第二轮候选。Windows 10 用户报告安装后从桌面启动时，`Get-NetFirewallRule -PolicyStore ActiveStore` 返回系统错误 5。桌面启动改由 Windows 防火墙 COM 接口只读校验，各应用的出站阻断继续生效。高权限安装、回退及补偿仍使用 ActiveStore。启动器以 UTF-8 读取校验错误。

最终 Windows 安装包源码为 `5cd2326`。在 Windows 11 专业版 Build 26200 实测安装升级、现有配置保留、桌面入口原生窗口及托盘，隔离配置的窗口首次显示约 1.8 秒。使用非管理员 LocalService 运行安装包中的启动策略校验，规则完整时返回 0，缺失规则测试返回 1。Windows 10 目标机仍待验证。[Microsoft 防火墙接口](https://learn.microsoft.com/en-us/windows/win32/api/netfw/nn-netfw-inetfwpolicy2)

UOS amd64 与 ARM64 安装包源码为 `a11e918`。安装包通过 GLIBC 2.28 兼容性检查，携带应用菜单、桌面快捷方式、托盘图标和登录补建入口。安装钩子以当前图形会话用户创建快捷方式，离线安装时在下一次图形登录补建。同名自建快捷方式保留。面板提供 StatusNotifierItem 托盘后，用户可以收起窗口、重新打开和从托盘退出。Debian amd64（WSL）与 Debian 12 ARM64（QEMU）使用 X11 和模拟托盘验证快捷方式、图标、最小化、恢复、单实例和退出。目标统信系统的 DDE 展示及签名环境仍待验证。

## UOS ARM64 候选包

2026-11-26 发布的 ARM64 安装包和便携包使用源码 `29345c5`，含同版本的 ARM64 ONNX Runtime 1.24.4、离线 OCR 和语义模型、中文字体、应用菜单和图标。打包器验证 Debian 架构、五个应用程序及推理库的 ELF 架构和 GLIBC 2.28 上限。23 项载荷的字节和摘要在两种包中一致。ARM64 的 Linux 离线约束在虚拟机验证了 TCP 和 UDP 阻断及 Unix IPC 可用，AMD64 离线回归亦通过。

该轮安装包在 QEMU 的 Debian 12 ARM64 系统验证了 apt 依赖补装、安装、Xvfb 原生窗口、正文预览、覆盖安装、卸载和合成数据保留。独立模型自检通过。仿真下默认 10 秒的抽取时限曾触发，完整扫描 PDF OCR 和语义索引在 60 秒验收时限内通过，发布程序仍沿用默认时限。UOS ARM64 实机、DDE 与厂商签名仍待验收。[ONNX Runtime 上游发行记录](https://pypi.org/project/onnxruntime/1.24.4/)

## Windows 安装后启动

桌面和开始菜单快捷方式使用无控制台的启动器，由它调用原有的命令行安装管理程序。启动前仍检查活动版本、载荷摘要和有效离线规则。失败时桌面入口给出明确错误，命令行继续提供退出码和重定向输出。启动器和桌面宿主也分别报告进程加载阶段的 Windows 退出码。

Windows 启动回归检查启动器 PE 子系统、无效安装的错误输出和正常安装的原生工作台。GitHub 托管 Windows x64 runner 使用 Windows Server。Windows 10 客户端验收须使用 Windows 10 x64 机器或配置相同系统的自托管 runner，并记录实际系统版本。[GitHub 托管 runner](https://docs.github.com/en/actions/reference/runners/github-hosted-runners) · [自托管 runner](https://docs.github.com/en/actions/reference/runners/self-hosted-runners)

2026-11-26 本机 Windows 11 专业版 Build 26200 使用最终安装包完成覆盖升级。桌面快捷方式启动正式安装目录中的原生搜索工作台，隔离配置的首次显示约 10.3 秒。测试故意移除隔离目录里的安装管理程序，启动器显示「寻枢启动失败」，关闭提示后返回退出码 1。原配置保持一致，并保留上一验证版本的回退入口。锁定离线构建、严格 Clippy 和安装管理负向合同通过。GitHub Actions 在 Windows Server 2022 上通过 Windows 原生测试、Release 构建、安装器负向测试、恢复测试和监听重启回归。Windows 10 目标机的原始闪退仍需复现。[对应源码的 GitHub Actions 回归](https://github.com/linsky-dev/Xunshu/actions/runs/45741217050)

## 统一搜索与后台正文收录

- 首次确认文件范围时默认开启正文收录。可选全部固定本地磁盘，设置也支持独立正文范围、关闭正文。已完成配置的旧用户保留原有选择。OCR、语义默认关闭。
- 主窗口与快捷窗使用同一输入框，普通关键词可同时查询文件名与正文。后台发布代次后，正在使用的搜索框刷新正文结果。文件名查询语法、应用和连接器前缀保留原行为。分类先应用到正文索引再计数和分页。
- Windows 托盘用低优先级子进程收录正文，Linux 在桌面应用运行时收录。已授权范围仍受访问权限、文件系统边界及文件格式限制。全范围校准可以发布已成功收录的部分，设置中可查看上一全范围校准状态。
- 参考 Listary 的键盘启动与筛选、Everything 的后台正文收录限额、Recoll 的监听和周期校准。快捷窗自行实现最近打开、类型筛选、正文片段与键盘打开。[Listary 文件搜索](https://help.listary.com/search-file) · [Everything 正文索引](https://voidtools.com/forum/viewtopic.php?t=9793) · [Recoll 手册](https://recoll.org/usermanual/usermanual.html)

2026-11-26 验证，发布源码 `8b0c0f2`。两平台分别对 1,200 份可读合成文档核对命中数，另有 1 份损坏文档计入失败、50 份不支持的二进制文件按规则跳过。两平台原生主窗和快捷窗均用只在正文中出现的查询通过预览验收。Windows UI Automation 核验空白快捷窗的最近文件与正文命中，托盘子进程低优先级运行。本机测试安装目录完成原位升级，配置文件散列一致，桌面快捷方式、托盘和上一版本回退指针已核验。

| 合成正文检索 | Windows 11 | Debian（WSL） |
| --- | ---: | ---: |
| 1,200 份文档首次后台发布 | 2.43 s | 1.24 s |
| 常驻查询进程首次查询 | 9.87 ms | 6.64 ms |
| 60 次不同关键词查询 P95 | 4.74 ms | 1.71 ms |
| 监听新增至可搜索 | 1.13 s | 1.07 s |

查询耗时包含本机 IPC，测试使用合成文档和已有系统页缓存。权限、文件类型、磁盘性能和文档体积均会影响实际覆盖与速度。正文索引有容量与单文件限制，未做真实全盘压测。

UOS amd64 安装包与便携包已重建，ELF 符号上限 GLIBC 2.28 核验通过，Debian 隔离安装、升级、卸载保留数据和 Xvfb 原生窗口通过。UOS Desktop 20 1070 的同一可写 ext4 目录内，系统自带程序的副本可运行，本机 GCC 生成的最小程序却退出 139。该机内核启用 `elfverify`，候选 CLI、安装管理器与 UI 也退出 139。当前证据指向系统级可执行文件信任校验。UOS 原生运行仍未通过验收，需要使用统信认可的签名产物复测。[统信软件签名说明](https://faq.uniontech.com/desktop/app/133f) · [软件验证失败说明](https://faq.uniontech.com/desktop/app/9f30)

回退到旧安装版前，若当前配置已启用「跟随文件收录范围」，可用新版 CLI 的 `content-configure --disable` 关闭该设置，或先导出配置再用旧版重新指定范围。只需回退程序不涉及用户文件迁移。

## 部分覆盖与指定目录补扫

2026-12-02 修复 Windows 全盘扫描时因局部访问失败丢弃新索引的问题。标准重扫现在提交本轮已观察到的记录，仅保留同一范围中无法读取的分支的旧记录。已扫描分支的删除和改名照常生效。完整性标记延续到搜索响应，主窗口折叠显示扫描详情，快捷搜索仍显示命中。范围设置与索引格式兼容已有数据，无需迁移。需要回退时可使用现有安装管理器的回退命令。

Windows 11 本机验证使用 [NTFS 权限与覆盖脚本](scripts/verify-windows-scan.ps1)。样本包含真正拒绝访问的文件和目录、独占打开的文件及重定向布局中的合成桌面 PDF。本轮逐个比对了 4,096 条预期路径。Windows 的单测另外核验了文件身份不可读时的错误分类和记录降级。原生界面使用 [宿主验收脚本](crates/xs-ui/verify-host.ps1) 的 `-CheckPartialScan`。Windows 10 目标机仍需复验。

2026-12-03，Windows x64 候选包使用源码 `533c068`。安装包内部数据完整性检查和便携 ZIP 校验通过。从便携包运行同一批样本，4,096 条路径全部命中且无重复，首次扫描 1.06 秒，部分重扫 0.86 秒，恢复权限后重扫 1.00 秒，500 条一页的查询中最慢为 1.00 毫秒。原生快搜、分类、托盘及正文预览通过。Windows 11 与 Debian 的工作区回归和严格 Clippy 均通过。数据为合成本地盘样本，实际全盘性能与 Windows 10 原机表现仍待验证。

标准扫描优先处理单独配置的深层目录。首扫遇到访问错误时保留已验证的文件，其中包括尚未达到批次发布阈值的尾批，快照仍标为部分覆盖。取消首扫时只保留此前已经提交的批次。

对已存在的部分索引，可在侧栏补扫一个明确配置的目录。成功后仅替换该目录及其嵌套授权范围内的本地记录，其他目录与离线清单沿用原索引。补扫失败或设置变化时保留原代次。输入未收录文件的路径后，诊断与扫描器共用授权、本地路径和扩展名检查。

安装目录中的另一版本仍在托盘运行时，新启动会提示退出旧实例并重开快捷方式，避免悄悄把启动请求交给旧版。升级沿用现有配置和索引。

2026-11-26 在 Windows 11 用候选便携包验证了侧栏菜单、宿主补扫和分类按钮。Debian 以普通用户访问权限受限的合成目录，核验首批及尾批可读数据保留、失败重扫保留原代次、指定目录补扫保持全局部分覆盖，以及恢复权限后完整重建。UOS amd64 候选通过 GLIBC 2.28 审计、Debian 隔离安装、升级、卸载及 Xvfb 界面验证。UOS 1070 虚拟机能解包，但执行候选 CLI 或安装管理器时仍退出 139。

## 文件类别筛选与覆盖验证

文件名工作台支持全部、文件、文件夹、文档、图片、音频、视频、压缩包与其他。类别复用查询引擎的后缀规则，在全局计数、排序和分页前生效。其他包含未分类或无扩展名的文件，切回全部可恢复原搜索结果。已新增 215 条同类命中的跨页验证和 Windows 原生分类按钮验收。

Windows 合成覆盖验证按完整路径核对 1,223 个授权范围内文件，含隐藏文件、无扩展名、空文件、同名文件、表情字符和 360 字符长路径，全部命中且无重复。扩展名限定、全拼与简拼、实时新增与改名也通过。独立正文范围内的 UTF-8、GB18030、Markdown、HTML 和 DOCX 五份支持文档全部命中。范围外文件、目录链接指向的未授权文件和 ZIP 内部成员按预期不收录。权限、排除规则与正文支持格式仍决定真实目录的覆盖范围。

2026-11-25 分类候选版在 Windows 11 通过锁定离线构建、严格 Clippy、工作区回归及原生 UIA 分类切换。使用便携包复验了托盘、向导、正文预览、EFU、扫描 PDF OCR、语义检索和取消恢复。UOS amd64 兼容包通过 GLIBC 2.28 的 ELF 检查，并在 Debian 隔离环境验证安装、升级、卸载保留数据与 Xvfb 原生界面。该安装包在 UOS Desktop 20 1070 amd64 测试虚拟机上解包并找到应用菜单图标，但 CLI 和安装管理器均以 139 退出，目标系统原生安装与 DDE 验收仍待完成。

## 搜索工作台与品牌图标

第 1 版原型已用于原生文件名搜索。搜索框位于顶部，结果表展示名称、所在位置、类型、大小与本地修改时间。宽窗口在右侧显示选中文件的路径和操作，窄窗口在列表下方提供操作。正文搜索保留独立入口。安装或升级无需迁移索引和配置。

品牌素材以用户选定的深绿定位图形为准。窗口和 Linux 应用菜单共用透明 PNG，Windows 安装程序与桌面快捷方式使用 16 至 256 像素多规格 ICO，通知区域使用单独的 32 像素 PNG。Windows 原生测试验证通知区域素材能被系统解码，`verify-host.ps1` 可复验通知图标、最小化和恢复。

Windows 启动阶段安排短时重绘，以覆盖桌面合成器接管窗口的时间差。实机复查时应在任何鼠标或键盘交互前确认搜索工作台可见。

## Windows 桌面入口更新

Windows 测试安装包新增桌面快捷方式和完成页启动选项，快捷方式经固定安装管理器解析当前有效版本。启动持有只读共享安装锁，安装、升级、回退及卸载持有独占锁。Windows 原生窗口最小化时保留托盘和文件名监听，正在运行的正文任务与未提交的向导留在隐藏窗口，恢复时接续同一状态。空闲窗口可释放渲染进程。

`crates/xs-ui/verify-host.ps1` 核验 Explorer 通知图标、实际系统最小化消息、空闲渲染进程回收、托盘重新唤起及向导状态保留。平台放行仍需分别覆盖 Windows 10 和统信 UOS 的原生环境。

## Alpha8 内部测试候选

本轮基于 `08713dbc5d3703dbb079cf9b4445aaefd64f6a47`，产品版本为 `0.18.0-alpha.7`。测试包用于目标系统验收，发行状态为内部测试候选。

- **正文恢复**的确定性实验复现了 Linux 并发 fork 继承同一打开文件描述时的 `EAGAIN`。正文任务结束时显式解锁，并通过持有额外描述的回归验证。
- Windows Server 2022 的**候选分支检查**通过。Ubuntu 的 X11 窗口冒烟缺少 `libxkbcommon-x11`，已补平台依赖。本地 Debian 完成 Xvfb、中文字体和正文预览检查。 [候选运行日志](https://github.com/linsky-dev/Xunshu/actions/runs/45391368879)
- **BGE INT8** 的最低对照余弦为 0.994016，门槛为 0.98。Linux 在隔离网络命名空间中通过原生 ONNX 语义、中文 OCR、扫描 PDF、混合 PDF、在途取消和模型篡改拒绝测试。
- 专用 1 MiB Linux tmpfs 触发真实**磁盘满**。安装器保留原活动版本和合成用户数据，并清理失败载荷。
- **文件名性能**使用同一 300 万条合成快照，在 Debian WSL2 进行 12 次交替测量及 2,880 次独立真值核对。固定 4 核时，宽 OR 候选 P95 为 17.68–18.44 ms，组合查询为 10.03–10.63 ms。交付证据保存原始样本和采样范围。

最终产品源码在 Windows 11 x64 和 Debian 13 x86_64 上通过格式检查、锁定离线类型检查、严格 Clippy、工作区回归和 Release 构建。测试日志分别统计 255 和 274 个成功摘要，含跨进程子测试。Windows 本机构建使用 GNU x64，候选基线另有 Windows Server MSVC 通过证据。两端原生模型专项通过。Windows 向导完成中文试扫、确认后授权、发布和合成文件命中，Linux 完成窗口及正文预览。

Windows 11 测试安装包通过安装、窗口启动、同版本升级、回退、损坏修复和卸载保留数据。Linux 测试包以 GLIBC 2.28 为兼容目标，5 个程序及 ONNX Runtime 通过 ABI 检查，在 Debian 完成安装和模型验证。

统信 UOS Desktop 20 1070 amd64 虚拟机实测 GLIBC 2.28。该环境的新编译探针、Rust 工具链和候选安装管理器均在启动时出现段错误，原生安装、运行和桌面验收待完成。Windows 10、目标平台人工项目、有效签名和 72 小时稳定性仍需单独取证。六维复评暂为 88.25/100。见 [双平台实机验收](docs/PLATFORM_ACCEPTANCE.md)。

## 历史验证

> **2026-11-24 Alpha8 第15轮开发检查点（未放行）**：见 [第15轮开发记录](../docs/CLOUD_95_PROGRESS_20261124_15.md)。ODS有界展开、正文指纹及两处Windows测试模块顺序已修复。Linux全工作区270成功摘要（含跨进程重复计数）、28项Python合同、ODS原生Debug受限进程6/6通过；基线云端Linux Release及安装负向通过，ENOSPC环境故障未过，Windows首次两轮Clippy失败已修复待复测。云端3M严格50ms为0/3，独立真值全过。真实模型、目标平台、正常安装签名与72小时未放行。旧正文索引需重建；未制作正式安装包。

> **2026-11-24 Alpha8 第14轮开发检查点（未放行）**：见 [第14轮开发记录](../docs/CLOUD_95_PROGRESS_20261124_14.md)。XLSX稀疏抽取和共享公式内存故障修复，真实前后对照2/2及正文索引迁移5/5通过；264个Rust成功摘要（含重复计数）、28项Python合同、完整Linux Release、Xvfb、7类恢复、12项安装负向及8项监听合同通过。三轮3M正确性通过，严格50ms仅2/3通过；真实模型、目标系统、正常安装、签名、72小时稳定性未验收。旧正文索引需重建，文件名索引不变。以下为历史证据。

> **2026-11-24 Alpha8 第13轮开发检查点（未放行）**：见 [第13轮开发记录](../docs/CLOUD_95_PROGRESS_20261124_13.md)。PDF绘制资源发现和旧OCR索引版本绑定已修复；260个Rust成功摘要（含重复计数）、28项Python合同、完整Linux Release、Xvfb、7类恢复、12项安装负向及8项原生监听重启合同通过。三轮3M正确性均通过，严格50ms仅2/3通过；真实模型、目标系统、正常安装、签名、72小时稳定性尚未验收。以下为历史记录。

> **2026-11-24 Alpha8 第12轮开发检查点（未放行）**：最新证据见 [第12轮开发记录](../docs/CLOUD_95_PROGRESS_20261124_12.md)。完整 Linux Release、Xvfb 窗口、7类恢复及12项安装负向合同通过；254个Rust成功摘要（含跨进程重复），28项Python合同通过。三轮独立3M基准新增排名真值与原始样本校验均通过；历史尾延迟超标仍保留。五个原生程序直接ABI已核验，真实模型、目标系统、正常安装生命周期、签名、72小时稳定性均未放行。以下为历史证据。

> **2026-11-24 Alpha8 第10轮开发检查点（未放行）**：最新证据见 [第10轮开发记录](../docs/CLOUD_95_PROGRESS_20261124_10.md)。完整 Linux Release 工作区构建、Xvfb 原生窗口、7类恢复合同、12项安装负向合同均通过；253 个 Rust 成功摘要（含跨进程重复计数），14 项 Python 构建/载荷合同通过。独立三轮 300 万合成文件名严格延迟门槛均通过，交替 A/B 仍有超标，不代表真实磁盘稳定性。真实模型、目标平台原生验收、正常安装生命周期、数字签名及72小时稳定性仍未通过；禁止正式发行。以下均为历史记录。

> **2026-11-24 alpha.7 开发检查点（未放行）**：当前源码版本为 `0.18.0-alpha.7`。本轮 Linux 工作区 219 项独立测试通过、0 失败、0 忽略；Rustfmt、严格 Clippy、版本一致性、Debug 原生构建和 Xvfb 窗口冒烟通过。Release CLI 和正文抽取程序实际构建，并完成 300 万条合成文件名、2 万份合成正文及 1/100/1000 文件增量发布基准。Windows、国产系统、真实模型、长时稳定性及同机竞品对跑仍未验收。参见 [ALPHA7_DEVELOPMENT.md](ALPHA7_DEVELOPMENT.md)，以下为历史资料，不用于当前发布放行。

> **2026-11-23 新一轮修复注记**：当前源码版本已提高至 `0.18.0-alpha.3`，本页以下历史记录仅适用于原先的 `0.18.0-alpha.2` 或标注的特定提交。新一轮修复源码改动、验证缺口和实机指令参见 [REMEDIATION_2026-11-23.md](REMEDIATION_2026-11-23.md)。**本轮未在无 Rust/Cargo 的环境中完成重新编译或实机验收。** 不可把历史通过情况转移认定为修复版通过。

最后核对日期为 2026-11-10。源码从原始 Rust M1 检查点 `a27613c` 恢复。原始 M1 报告可用 `git show a27613c:rust/VALIDATION.md` 查看，历史测试和性能数据单独保留。

## M2 升级基线

2026-11-10 在现有 Windows 11 x64 主机（版本 26200）复测 `834cfc5` 的发布构建。语料为 300 万条确定性中英文合成元数据，每个查询 100 次，包含未命中、稀有词、中文和跨分支宽查询。快照由新进程打开并校验，操作系统页缓存未清除。验收阈值以用户确认的 M2–M6 计划为准。

| 测量 | 基线结果与证据 |
| --- | --- |
| 核心快照加载 | 209.60 ms，快照 86,022,857 字节。[原始数据](evidence/m2-baseline-core-windows.json) |
| 核心完整宽查询 | “干部”、`readme ext:rs`、`budget \| meeting` 的 P95 分别为 57.29、95.87、186.99 ms，均超过 50 ms。[原始数据](evidence/m2-baseline-core-windows.json) |
| 桌面烟测 | 原生窗口、单实例、系统消息激活、隐藏监听及退出回收通过。小样本隐藏宿主私有内存 3,031,040 字节。[原始数据](evidence/m2-baseline-desktop-windows.json) |
| 待验 | 物理双 Ctrl、真实中文输入法、键入到绘制、300 万条校准期间整棵隐藏进程树峰值、首装到首次命中、5 名用户及同机竞品评测。 |

```powershell
# 在 Rust 工作区运行，数据目录使用专用空目录
xunshu --data-dir <合成数据目录> benchmark --entries 3000000 --iterations 100 --output <本地证据文件>
pwsh -File crates/xs-ui/verify-host.ps1 -Ui target/release/xs-ui.exe -Cli target/release/xunshu.exe -SkipContent
```

基线 CLI SHA-256 为 `ae3a6e934ed1137c1ee0b16acace407b75b39e951a95f9919fd52c01fa84044ff`，桌面 SHA-256 为 `ea262868b901ac20ae10991b14c933f172eb76ffe4548c624d793775a27c8b42`。核心查询时间只含索引查询调用。桌面烟测使用原生消息分派，内存读数来自小样本宿主。

### M2 首个实现检查点

源码版本保留 `0.18.0-alpha.2`，本检查点对应 M2 的已实施项。Rust `1.99.1` 使用提交内锁文件。Windows 构建为原生 GNU x64，Debian WSL2 在 ext4 工作副本上以普通用户执行，并设置 `XS_REQUIRE_UNPRIVILEGED_TESTS=1`。

| 项目 | 本轮结果与证据 |
| --- | --- |
| Windows 工作区 | 154 项通过，严格 Clippy 与发布构建通过。[测试](evidence/m2-tests-windows.log) · [Clippy](evidence/m2-clippy-windows.log) · [构建](evidence/m2-release-windows.log) |
| Debian WSL2 工作区 | 167 项通过，严格 Clippy 与发布构建通过。[测试](evidence/m2-tests-debian.log) · [Clippy](evidence/m2-clippy-debian.log) · [构建](evidence/m2-release-debian.log) |
| 日期、设置与诊断 | 覆盖 UTC+8 跨日、夏令时、原子替换与损坏设置、撤权取消，以及诊断只读和脱敏导出。发布程序通过两端 CLI 合成流程。[Windows](evidence/m2-cli-windows.log) · [Debian](evidence/m2-cli-debian.log) |
| Windows 桌面 | 原生烟测通过，UI Automation 读到中文标题和结果，正文预览、CJK 字体、隐藏监听与退出回收通过。小样本隐藏私有内存为 3,186,688 字节。[原始数据](evidence/m2-desktop-windows.json) |
| 模糊测试接线 | Debian 上用 `cargo-fuzz 0.13.2` 和 `nightly-2026-11-09` 分别执行约 16 秒，查询 45,543 次、EFU/CSV 54,791 次、USN 1,894,181 次，均以 0 退出。8 小时及正式 24 小时门槛待验。[查询](evidence/m2-fuzz-query.log) · [EFU/CSV](evidence/m2-fuzz-efu_csv.log) · [USN](evidence/m2-fuzz-usn_decode.log) |
| 新构建的 300 万条核心测量 | 首屏核心调用 P95 最高约 0.44 ms，P99 最高约 0.48 ms。新进程校验加载约 251.58 ms。宽查询完整响应 P95 最高约 244.10 ms，超过 50 ms 门槛。本次与短时模糊测试有重叠，另做空闲复测。[原始数据](evidence/m2-release-core-windows.json) |

同一快照、两版二进制各 100 次的空闲复测中，最宽查询的 P95 从约 222.90 ms 增至 253.86 ms。已知宽查询超标仍存在，新增退化需要单独处理。[基线复测](evidence/m2-baseline-core-windows-repeat.json) · [新构建复测](evidence/m2-release-core-windows-repeat.json)

将默认相关度查询与列排序热循环分开编译后，Windows 单独构建 `xs-cli` 的同快照 P95 为 221.81 ms（`budget | meeting`）、129.65 ms（`readme ext:rs`）和 78.86 ms（“干部”）。最宽查询接近原版复测，中文宽查询仍比原版慢，三条均超 50 ms。此项仅测核心。[优化后数据](evidence/m2-specialized-core-windows.json) · [CLI 单包构建](evidence/m2-specialized-release-windows.log)

修正后 Windows 154 项、Debian WSL2 167 项工作区测试均通过，两端严格 Clippy 和发布构建通过。Windows CLI、UI Automation 和 Debian Xvfb 烟测也通过。Windows 的实际本地日期与 `utc:` 查询分别命中正确日历日期。Windows 最终工作区构建的 CLI 和桌面 SHA-256 收录在 CLI 日志。 [Windows 测试](evidence/m2-specialized-tests-windows.log) · [Windows Clippy](evidence/m2-specialized-clippy-windows.log) · [Windows 构建](evidence/m2-specialized-release-workspace-windows.log) · [Windows CLI](evidence/m2-specialized-cli-windows.log) · [Windows 桌面](evidence/m2-specialized-desktop-windows.json) · [Windows 日期](evidence/m2-date-windows.json) · [Debian 测试](evidence/m2-specialized-tests-debian.log) · [Debian Clippy](evidence/m2-specialized-clippy-debian.log) · [Debian 构建](evidence/m2-specialized-release-debian.log) · [Debian 桌面](evidence/m2-specialized-desktop-debian.log)

阶段出口仍待验。原生文件拖放、向导范围耗时估算、完整诊断面板、旧缺陷 L-01–L-09 全量映射尚需补齐。首装到首次命中、五人向导测试、NVDA 实读、实际中文输入法、物理双 Ctrl、系统缩放及端到端绘制时延需各自取证。M3–M6 仍待实施与验收，正式发布门禁单独保留。

工作区门禁使用 `cargo test --locked --offline --workspace`、`cargo clippy --locked --offline --workspace --all-targets -- -D warnings`、`cargo build --locked --offline --release --workspace`。两端的 `verify.ps1 -BinDir` 和 `verify.sh --bin-dir` 可对同一批构建单独复跑合成 CLI 契约。Windows 原生烟测增加 `-CheckAccessibility`。从 Linux 本地副本运行 `bash scripts/fuzz.sh query 15`，目标也可选 `efu_csv` 或 `usn_decode`，省略时长即运行 8 小时。

### CLI 能力开关

| `status` 字段 | 预期值 |
| --- | --- |
| `filename_search` | `true` |
| `stdio_ipc` | `true` |
| `stdio_ipc_v2` | `true` |
| `mmap_snapshot` | `true` |
| `native_ui` | `true` |
| `directory_watch` | `true` |
| `content_search` | `true` |
| `mcp_content` | `true` |
| `fast_service` | `false` |
| `ocr` | `true` |
| `semantic` | `true` |
| `legacy_query_full_parity` | `false` |

运行 `python scripts/check-validation.py --status <verify 生成的 status.json>` 核对证据链接及能力开关。`mft_usn` 随目标平台变化，Windows 的已验路径见下方原生 VHD 证据。

## alpha.2 恢复阶段验证证据

| 验证项目 | 结果与证据 |
| --- | --- |
| Windows 11 x64 工作区 | 148 项通过，含 M1 只读迁移、代次恢复、范围撤销、硬链接、正文 worker 和桌面逻辑。严格 Clippy 与发布构建通过。见 [测试日志](evidence/recovery-final-tests-windows.log)、[Clippy](evidence/recovery-final-clippy-windows.log)、[构建](evidence/recovery-release-windows.log) |
| Debian 13.5 WSL2 工作区 | 161 项通过，含普通用户执行、IPv4/IPv6 TCP/UDP 拒绝、Unix IPC 保留、子进程超时清理。严格 Clippy 与发布构建通过。见 [全流程日志](evidence/recovery-final-debian.log) |
| Windows CLI 端到端 | 扫描、监听、v2 常驻协议、EFU 审阅/另存/比较、空值、正文工作进程、MCP 授权与撤销。见 [端到端日志](evidence/recovery-cli-e2e-windows.log) |
| Debian CLI 和桌面 | 发布程序通过相同的合成 CLI 流程，Xvfb 原生窗口通过正文 IPC、预览和字体验收。见 [构建和 CLI](evidence/recovery-final-build-debian.log)、[安装和 Xvfb](evidence/recovery-install-debian-final.log) |
| Windows 11 原生文件系统 | 独立 160 MiB NTFS VHD 实测 MFT 枚举、双硬链接身份、改名旧/新路径、改写双路径、游标推进、日志不匹配回退和取消。真实用户卷未扫描。见 [VHD 日志](evidence/recovery-native-vhd-windows.log) |
| Windows 11 原生桌面 | 快捷框与主窗口切换、单实例、隐藏释放、隐藏时监听、退出回收、正文和字体。键盘手势逻辑由单测覆盖，原生烟测使用系统消息分派。见 [最终日志](evidence/recovery-desktop-windows.log) 和 [验证脚本](crates/xs-ui/verify-host.ps1) |
| 模型真实推理 | BGE 量化对照的最小余弦为 0.994016。原生 ONNX 自检识别“本地文件”和“XUNSHU OFFLINE”，并覆盖长文尾部。安装自检要求扫描 PDF OCR 命中。见 [模型日志](evidence/recovery-model-selftest-windows.log) |
| 隔离安装生命周期 | Windows 和 Debian 均通过真实模型自检、新装、同版本重新安装、清单摘要拒绝、回退、损坏修复和卸载保留数据。Windows 安装验证应用出站规则在 ActiveStore 生效，卸载后测试路径规则数为 0。见 [Windows](evidence/recovery-install-windows-final.log)、[Debian](evidence/recovery-install-debian-final.log) |

Windows 原始 M1 复跑曾因对已存在的卷根目录调用创建 API 而返回拒绝访问。恢复版验证已存在的目录句柄，只创建缺失分量。原始复现与最终通过记录可分别查看 [M1 日志](evidence/recovery-m1-windows.log) 和本页工作区测试。

依赖审计先发现 9 项公告，涉及 calamine、lopdf、zip、quick-xml 和 libsqlite3-sys。升级并锁定修复版本后，同一 RustSec 数据库复验为 0 项漏洞、3 项停止维护提示。见 [升级前](evidence/recovery-rustsec.json) 和 [复验](evidence/recovery-rustsec-final.json)。

## 性能测量

Debian WSL2，Intel i7-11800H，发布构建。合成语料为 300 万条中英混合文件名，独立读取进程，每条查询 30 次，包含 CRC 和结构校验，系统页缓存未强制清除。

| 测量 | 结果 |
| --- | --- |
| 快照大小和核心读取 | 86,022,857 字节，约 82.04 MiB。加载约 199.07 ms |
| 读取进程内存 | 查询后 RSS 89,928 KiB，查询峰值 103,696 KiB |
| 首屏核心调用 | 所测查询 P95 最高约 0.20 ms，P99 最高约 0.24 ms |
| 完整宽查询 | “干部”P95 约 51.48 ms，`readme ext:rs` 约 74.15 ms，`budget \| meeting` 约 177.49 ms |
| 构建 | 约 3.74 秒，构建进程峰值 209,392 KiB |

原始数据和环境见 [300 万基准](evidence/recovery-catalog-3m-debian.json) 和 [环境](evidence/recovery-catalog-3m-debian-environment.txt)。首屏核心调用与桌面键入到绘制首屏分别记账。Windows 发布构建小样本隐藏私有内存为 2,945,024 字节。包含 300 万条校准的隐藏进程树峰值仍待达标。

Debian 另以 10 万份合成 TXT 验证常驻正文 IPC，每种查询 30 次。稀有词、宽泛中文和宽泛英文 P95 分别约 1.48、60.79 和 56.73 ms，三组均达到 100 ms。首次查询含加载约 76.56 ms，系统页缓存未强制清除。前台重建约 108.61 秒，平均占单逻辑 CPU 的 92.65%。后台收录 15% 门槛尚无通过证据。见 [正文基准](evidence/recovery-content-100k-debian.log) 和 [复现程序](crates/xs-content/examples/benchmark.rs)。

## 当前保留的验收项

- Windows 提权服务生命周期、Explorer 菜单注册维护与外部文件对话框切换仍待接通。当前有显式提权的卷采集、目录范围启动入口和继承式本地 IPC。
- Windows 物理双 Ctrl、实际中文输入法、高 DPI、ReFS、Windows 10 和统信 UOS V20 1070 实机矩阵仍需补证。通用 Debian 结果不作为 UOS 兼容证明。
- Windows 已验证应用出站规则实际安装及移除。全链路 Windows IPv4、IPv6、DNS 出站探针和采集证据待补。
- OCR 已验证图片与嵌入 JPEG 等栅格图像的扫描 PDF。一般 PDF 页面光栅化及所有编码仍待覆盖，OCR 内容保留原识别文本。首轮样本曾把“搜”识别为“捜”。
- 正式签名、全目标系统安装、依赖许可覆盖和完整性能门槛继续阻挡正式发布。当前载荷仅用于本地隔离验收。

使用方式及重新验证命令见 [恢复版说明](docs/RECOVERY.md)。
