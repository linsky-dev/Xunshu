# 寻枢 R29 第三方来源与通知

0.20.0-rc.1 R8 Windows x64 增加离线 PDFium 153.0.7999.0，来源为本机 pypdfium2 5.13.0 发行包中的 pdfium-binaries 原生组件。2026-12-13 按该分发包 RECORD 校验 18 个文件。组件、版本和原始许可位于 [assets/pdfium-win64](assets/pdfium-win64)，打包脚本核对 DLL 摘要并纳入发布清单。应用不依赖 Python。上游构建和依赖的 16 份通知随包放在 resources/PDFium-LICENSES 中。

| 离线资源 | 来源与许可 |
| --- | --- |
| 中文 BGE 模型 | [BAAI 官方 BGE-small-zh-v1.5](https://huggingface.co/BAAI/bge-small-zh-v1.5)，MIT。对锁定的官方权重完成 ONNX 转换及数值对照 |
| PP-OCRv5 ONNX 检测和识别 | [检测发行](https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_det_onnx) 与 [识别发行](https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_rec_onnx)，Apache-2.0 |
| ONNX Runtime | [Microsoft 1.24.4 CPU 发行](https://github.com/microsoft/onnxruntime/releases/tag/v1.24.4)，MIT 及随附第三方通知 |
| 中文界面字体 | [Noto Sans SC](https://github.com/notofonts/noto-cjk/tree/Sans2.004)，SIL OFL 1.1 |

| 组件 | 使用目的 | 声明来源 |
|---|---|---|
| regex、unicode-normalization、pinyin | 查询、Unicode 与拼音数据 | 对应 crate 的原始通知 |
| memmap2、crc32fast、fs2 | 映射读取、损坏校验、文件锁 | 对应 crate 的原始通知 |
| rusqlite / libsqlite3-sys | 旧 schema4 的只读迁移 | SQLite 随 crate 提供的说明与对应通知 |
| csv、serde、serde_json、clap | EFU、设置、协议与 CLI 参数 | 对应 crate 的原始通知 |
| windows-sys、libc、winit、glutin | 系统调用与原生窗口 | 对应 crate 与上游通知 |

本版依赖以 Cargo.lock 为准。离线采集脚本 collect_licenses.py 按 Cargo 元数据列出来源、声明许可、文件与校验值。部分上游 crate 没有随包提供独立通知文本，正式分发前仍需复核。ARM64 的 glutin-winit 兼容修改及 MIT 许可见 vendor/glutin-winit。

统信包复用同一仓库 v0.18.0-alpha.11 对应架构中经摘要固定的 resources 及 self-test。BGE、PP-OCRv5、ONNX Runtime、Noto Sans SC 的来源和许可随资源提供。系统图形库由目标系统提供。直接 ELF 依赖及 GLIBC 核验记录见包内 /usr/share/doc/xunshu-test/linux-abi.json。
