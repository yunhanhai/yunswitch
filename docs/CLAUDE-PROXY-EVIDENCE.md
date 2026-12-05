# Claude Code 原生文本流的完成证据

开发源码在「接入工作台 → 渠道 → Claude Code」显示最近一次与保存配置匹配的原生 Messages 文本流完成时间。它与 Codex 的 Responses 证据放在同一状态区，用户无需切换到另一个页面核对渠道。公开 `.9` 安装包尚不包含此项。

## 记录条件

本机客户端请求必须经过 YunSwitch，且实际承接请求的共享渠道、最终出站地址、鉴权和模型能与已保存配置对应。只记录原生 `/v1/messages` SSE 文本响应；固定 Claude Code 客户端使用的 `beta=true` 查询标志可以匹配，其他查询参数、出站代理、自定义请求头、协议转换、官方托管鉴权和完整 URL 模式保留未知。

流必须依次包含有效 `message_start`、按顺序打开及关闭的文本块、非空文本、`end_turn` 或 `stop_sequence`，最后收到 `message_stop`。单独的停止事件、截断、工具或推理块、矛盾事件及观察超限不生成这条文本完成证据。原有请求诊断和成功计数口径保持独立。

工作台只显示完成时间和 `Messages SSE`，沿用最多 15 分钟的内存记录。配置变化（包括改回原值）、代理重启或记录被淘汰后显示未知。一次后续失败不会把历史完成时间改成失败时间；从同一客户端状态中的「请求诊断」查看后续结果。保存、同步和客户端自身报告成功均不能代替协议终态。

证明只保留带密钥的配置摘要。密钥、请求与响应文本、会话 ID 和上游消息 ID 不进入工作台证据或诊断导出。本轮不增加后台验证请求，也不改动重试、路由或客户端接管偏好。

## 固定客户端验收

验收脚本使用官方 npm 包 `@anthropic-ai/claude-code-win32-x64@2.1.258`，下载时核对归档 SHA-512 和可执行文件 SHA-256（`22f5f3a44093e14c75a4d1c8ce25c730b21dd634318fbe3268e9057d12b17c41`）。CLI 仅在干净 Windows runner 的临时目录运行，不随 YunSwitch 分发。[官方包](https://www.npmjs.com/package/@anthropic-ai/claude-code-win32-x64/v/2.1.258) · [脚本](../scripts/windows-claude-cli-smoke.mjs)

CLI 读取 YunSwitch 接管生成的合成配置，使用虚构密钥访问回环上游，关闭工具、会话持久化和非必要流量。依次检查首次缺终态、正常文本完成、完成后再次缺终态；每轮只发送一次。工作台区分 Claude 与 Codex，密钥修改及恢复后旧时间均失效。实际 WebView 已核对完成与未知状态。

本机隔离回环复验中，固定 CLI 在收到文本但缺少 `message_stop` 时仍报告 `is_error: false`。这就是工作台独立核对终态的原因；该行为仅描述此版本的合成场景，不推广为其他版本的结论。Claude Code 本身受 Anthropic 的[许可条款](https://code.claude.com/docs/en/legal-and-compliance)约束，并非 YunSwitch 的 MIT 源码组成部分。

在 **YunSwitch prerelease** 或 **YunSwitch Windows package recheck** 中启用 `verify_claude_cli` 可执行本项；`verify_codex_cli` 可同时保留已有 Codex 检查。使用 `source_ref` 做 build-only 验收，不创建或替换公开版本。

## 本轮验证状态

最终产品及验收脚本提交为 `6f7dfc3245b4b0590a4a0a8acf24357565a281d5`。本机相关代理回归 1679 项、工作台／诊断／翻译 46 项通过，TypeScript、前端格式、Rustfmt、严格 Clippy 和 renderer 生产构建通过。新增分片回归覆盖完整、截断、乱序、空文本、工具块、矛盾事件与无效 JSON。固定 CLI 的直接回环三轮各发送一次。

Chromium 使用实际应用与合成 IPC 检查简中、英文、繁中、日文，深浅色、900／460／320 CSS px、长渠道名、键盘打开客户端状态及断流诊断、完成转未知。5 组通过并保留 15 张图；首次预览启动超过 14 秒，预热后复跑通过。读屏未验证。

独立源码审查未发现需要修复的问题，独立复跑 18 项 Rust 测试及两轮固定 CLI 回环均通过。完整跨平台源码 CI 通过，包含前端、Windows、Linux、macOS 与 Windows／WSL2。首轮 CI 记录前端 155 文件／1218 项、Windows 后端 3088 单元及 128 集成（6 项既有忽略）；最终修复再次完成全套 CI。[最终源码 CI](https://github.com/yunhanhai/yunswitch/actions/runs/47390416431)

首轮 `5b86745f` 的 Windows 328 项功能检查通过，但回读应用日志发现旧用量去重警告输出了合成上游消息 ID。修复移除警告及极端碰撞错误中的标识，去重存储规则不变；新增包验收检查实际日志，已确认该检查拒绝旧包日志、接受新包日志。本机 7 项用量记录回归和严格 Clippy 通过，修复另经独立复审。首轮包保留为问题复现材料，不作为最终验收产物。[首轮记录](https://github.com/yunhanhai/yunswitch/actions/runs/47383139847)

最终干净 Windows x64 便携包与公开 `.8` 升级 MSI 共 **329 项通过**。核对了三份归档摘要、MSI／ZIP 校验文件、运行 EXE、内置源码标识及随包许可，回读了两种安装形态的完成与未知 WebView 截图。18 份验收日志及 JSON 未检出本轮检查的合成敏感字段。固定 Codex CLI 的工具往返、续接和压缩场景继续通过。[最终 Windows build-only](https://github.com/yunhanhai/yunswitch/actions/runs/47390406013)

| 产物 | SHA-256 |
| --- | --- |
| Windows MSI | `0492092ce232bc3c1de13d7bf81c9b26869a1d5cb53a88df2b4146c5b27bcb38` |
| Windows 便携 ZIP | `dbdbf4aac9b10dbd3afcf84d1eb890d7de5e52393f9141f239658b89405114ba` |

本批仅做 build-only 验收，未创建新标签或公开版本，公开 `.9` 保持原包。[GitHub #50](https://github.com/yunhanhai/yunswitch/pull/50) · [Gitee !41](https://gitee.com/yunhanhai/yunswitch/pulls/41)

验证范围限于固定 Windows x64 Claude Code、原生 Messages SSE 和回环文本响应。真实供应商、工具往返、推理、多轮会话、其他客户端版本、非 Windows 安装及公开 `.9` 到同版本开发包的 MSI 升级需分别验证。
