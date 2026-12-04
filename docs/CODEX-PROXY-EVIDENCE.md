# Codex 本地代理完成证据

在 **接入工作台 → 客户端接入状态 → Codex → 代理请求证据** 查看与已保存配置关联的「最近完成的请求」、时间与响应形式（Responses JSON 或 SSE）。后续请求失败时，先前仍有效的完成记录会继续显示。用同一卡片的 **请求诊断** 查看后续请求的错误和恢复决定。

保存、客户端同步、代理运行、接管、直连生成检查和代理完成证据各自有独立状态。即使渠道当前未被选中，只要其关联条目实际承接并完成一次请求，工作台也能显示这条证据。无需再次输入密钥、运行额外的探测请求或人工比对诊断中的渠道代号。

## 记录条件

- 仅观察从 TCP 回环地址进入普通 Codex Responses 路由的 POST。实际发送给上游的地址（含查询）、Bearer 鉴权和最终模型须匹配渠道的有效保存配置。已显式关联的原 ID 与旧版生成 ID 均可匹配。重定向、替代鉴权、官方或托管账号和协议转换的归因为未知。专用 `/responses/compact` 路径和最终出站输入带有 `compaction_trigger` 的请求完成后，工作台保留已有完成时间。压缩操作的完成结果可从请求诊断查看。
- 使用实际产生响应的尝试。JSON 要有完整的 `response` 对象与 `completed` 状态。SSE 要有明确且一致的 `response.completed` 终态。终态交付给本地 HTTP 层之前断开、只有首段、缺失终态或已观察到协议冲突时，该请求不会产生完成记录。当前配置没有可关联的完成记录时显示「未知」。
- 证据沿用现有诊断的内存历史，最多涵盖 64 条近期已结束请求，最长保留 15 分钟。渠道保存修订或出站 HTTP 客户端配置变化会使旧证据失效，改回原值也需要新的完成记录。当前供应商的指针更新与渠道保存修订分开。停止或重启代理即清除完成证据。
- 工作台仅返回完成时间与响应形式。代理保留内部 HMAC 证明，凭据、地址查询值、请求与响应正文、会话标识及上游错误原文均不进入工作台证据或诊断导出。

这条证据的范围是代理观察到的一次协议完成。实际调用进程、工具往返和长会话需要各自的验收证据。源码与 Windows 验证均使用虚构密钥和模拟回环上游。

## 验收记录

产品提交 `677c00bda95cd2fc309a9dcb01423e8050c7e559` 的跨平台源码 CI 全部通过。前端 155 文件、1209 项测试通过，Windows 后端 3073 项单元和 128 项集成测试通过，6 项既有忽略。Linux、macOS 和 Windows + WSL2 也通过。独立源码审查和复审覆盖代理重启、替代鉴权、矛盾终态与请求预算。4 项定向回环回归通过，其中同址重定向的 HTTP 客户端用例连续通过 30 次。[源码 CI](https://github.com/yunhanhai/yunswitch/actions/runs/46830330481)

本机通过 TypeScript、Prettier、Rustfmt、严格 Clippy、renderer 生产构建和 179 项供应商服务测试。前端全量首轮 1194 项通过、6 项失败、9 项因初始化超时跳过，涉及的 3 个文件放宽本机单次执行时限后共 60 项通过。代理回归 1634 项通过，既有 Alpha Search 用例发生回环连接中止，隔离复验通过。

干净 Windows x64 runner 上，便携版与从公开 `.8` 升级的 MSI 共通过 **284 项**，其中 12 项覆盖代理归因、JSON/SSE、未知状态、密钥编辑与复原、compact、重启及实际 WebView 状态。回读了三份 artifact 的摘要、MSI/ZIP 校验文件、运行 EXE、内置构建标识和随包许可。首轮 Runner 在解析 `react/jsx-runtime` 时中断，随后两轮完整构建及验收成功。最终交付使用 `677c00bd` 的构建产物。[最终 Windows 验收](https://github.com/yunhanhai/yunswitch/actions/runs/46830474775)

浏览器实渲染采用实际工作台组件和合成 IPC，覆盖简中、英文、繁中、日文，明暗主题、460px/1100px、长渠道名和完成转未知，10 张图对应的检查均通过。另回读了便携版与升级 MSI 的 4 张 WebView 截图。

| 产物 | SHA-256 |
| --- | --- |
| Windows MSI | `28cc132eaab3d928ddd7ce883325d9c2635bfe5aed445942154a5431566f6f38` |
| Windows 便携 ZIP | `4e49e5663d1ef3451edf7226cbe7a85b32f192ccd7a1f7aa73a05085dd13ebfc` |
| 运行 EXE | `b69667825091fa1d7f364223502b3eae1f897b25347be2e743a472758c042f3b` |

上述包属于 build-only 验收。真实供应商、客户端进程、工具往返、长会话、非 Windows 安装与公开 `.9` 同版本 MSI 升级待单独验证。[GitHub #40](https://github.com/yunhanhai/yunswitch/pull/40) · [Gitee !32](https://gitee.com/yunhanhai/yunswitch/pulls/32)

## 原生工具往返验收

2026-12-03，Windows 便携和 `.8` 升级 MSI 均使用回环上游与合成客户端，覆盖四项检查。客户端收到了工具调用及参数。客户端在同一渠道使用 `previous_response_id` 和对应的 `call_id` 回传计算结果，收到最终 `response.completed`。只收到工具活动便断流时，请求显示未完成，此配置的完成证据为未知。状态型结果请求遇到一次 HTTP 503，仅发出一次，诊断记录停止自动恢复的原因。状态与诊断只含脱敏字段，验收检查了工具内容和上游标识未进入输出。[实包复验 47073417240](https://github.com/yunhanhai/yunswitch/actions/runs/47073417240)

这是加密历史兼容关闭、原生 Responses SSE 路径下的合成客户端场景。后续的实际 CLI 检查见下节。

## 实际 Codex CLI 工具往返

2026-12-04，在干净 Windows x64 runner 使用官方 Codex CLI `0.162.1`（提交 `092d3acd6bec3e3a14bdc7e7a2810ab628ab759d`）。验收脚本核对官方归档与可执行文件的 SHA-256。CLI 读取临时目录中由 YunSwitch 接管写入的配置，通过同一个已保存的合成渠道访问原生 Responses SSE。MCP 工具只将合成字符串转成大写。Codex 二进制仅供 runner 验收，YunSwitch 安装包继续独立分发。[官方发行](https://github.com/openai/codex/releases/tag/rust-v0.162.1) · [Apache-2.0 许可](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/LICENSE) · [验收脚本](../scripts/windows-codex-cli-smoke.mjs)

便携版与从公开 `.8` 升级的 MSI 均核对了两种结果。

- 正常完成时，CLI 实际执行工具一次，第二个上游请求带相匹配的调用和结果，CLI 输出最终文本并发出 `turn.completed`。此版本在测试的 HTTP 连接中以 `store: false` 发送显式历史，另有上节的合成客户端覆盖状态型续接。
- 最终响应缺少 `response.completed` 时，CLI 发出 `turn.failed` 并以非零状态退出。代理诊断记录「响应未完成」和「响应已开始交付，避免重复请求」。两个上游请求各发送一次。工作台保留工具调用响应的完成时间，缺终态的响应没有新增完成记录。

产品与验收源码为 `b1b10de2588fbe1729b2b4ad350cb0612351f647`。跨平台源码 CI 和独立审查通过。Windows 便携与升级 MSI 共 **311 项通过**，包括 CLI 二进制身份及两种安装形态各两项实际 CLI 检查。已核对归档摘要、运行 EXE、构建标识和随包许可，并检查验收日志与 JSON 中的合成敏感字段。[源码 CI](https://github.com/yunhanhai/yunswitch/actions/runs/47149473437) · [Windows 实包](https://github.com/yunhanhai/yunswitch/actions/runs/47149461496)

工作台四语文案明确显示「最近完成的请求」，问号中补充单次响应范围和后续失败入口。本机 39 项工作台与翻译测试、27 项代理相关回归、TypeScript、Prettier、前端生产构建及脚本检查通过。Chromium 使用合成 IPC 做 10 组修改前后对照，覆盖四语、深浅色、900 / 460 / 320 CSS px、长渠道名、键盘打开状态和帮助、焦点恢复及诊断中的后续失败。另核对了真实包的英文浅色 WebView 截图。

本次 build-only 验收覆盖固定 Windows x64 CLI、原生 Responses SSE、关闭加密历史兼容、回环上游及单轮工具调用。第二轮续接见下节。[GitHub #45](https://github.com/yunhanhai/yunswitch/pull/45) · [Gitee !37](https://gitee.com/yunhanhai/yunswitch/pulls/37)

## 实际 Codex CLI 跨进程续接

2026-12-04，沿用官方 Codex CLI `0.162.1` 和回环上游。第一轮完成工具往返并退出，CLI 将合成会话保存在一次性目录里。第二个进程按首轮的会话 ID 执行 `codex exec resume`，上游检查收到的顺序为首轮用户消息、工具调用、对应工具结果、首轮回答、第二轮用户消息。

- 第二轮在同一会话中发出一次原生 Responses SSE 请求，使用 `store: false` 和显式历史。两轮合计三次模型请求，工具合计执行一次。CLI 收到第二轮文本并发出 `turn.completed`。
- 请求诊断显示第二轮请求尝试一次并成功。工作台状态接口返回更新后的「最近完成的请求」时间，范围为该次响应。单轮缺终态场景继续检查中断提示和已交付后的单次发送。
- 合成会话在独立目录中保存，验收结束时清理。CLI 输出在内存中核对，CLI 专项结果只记录版本、计数和检查结果。

验收脚本提交为 `1d6197a8048323f09955876552a587939ed7c00f`。干净 Windows x64 runner 复用 `b1b10de2588fbe1729b2b4ad350cb0612351f647` 构建的原便携 ZIP 与 MSI，从公开 `.8` 升级的场景也完成复验。共 **313 项通过**，其中新增两种安装形态各一项续接检查。已核对包、运行 EXE、构建标识和随包许可。脚本语法、格式、本机回环试跑和独立审查通过。[原包构建](https://github.com/yunhanhai/yunswitch/actions/runs/47149461496) · [Windows 实包复验](https://github.com/yunhanhai/yunswitch/actions/runs/47268974471)

本次结果覆盖固定 Windows x64 CLI、原生 HTTP Responses SSE 和两轮合成会话。上下文压缩的独立场景见下节。

## 实际 Codex CLI 压缩后续接

2026-12-04，使用官方 Codex CLI `0.162.1`、虚构密钥和回环上游。验收在临时配置中显式启用远程压缩 v2，通过合成用量触发一次压缩。CLI 将含 `compaction_trigger` 的请求发往普通 `/v1/responses`，与后续生成共用端点。修复前，压缩响应会提前刷新工作台的「最近完成的请求」时间。现在按最终出站输入判断，供应商请求覆盖加入压缩标记时也适用。

- 压缩请求携带本轮用户消息、工具调用和匹配的结果。压缩后的第一次请求含原样传递的 `compaction` 项及保留的用户消息。CLI 总共执行一次工具，收到最终文本并报告该轮完成。
- 压缩响应在请求诊断中记录成功，工作台保留此前的完成时间。后续生成到达终态时，工作台更新该时间。后续请求收到 HTTP 503 时，代理只发送一次并保留上一条完成记录，CLI 报告失败。请求诊断提供 HTTP 状态和停止恢复的原因。验收检查了密钥、压缩内容、工具内容、会话 ID 及原始错误不会出现在工作台证据和诊断记录中。

产品和验收脚本提交为 `931a6632dc5a4fe24ee8eb520f15c151bf29f53b`。本机代理回归首轮 1635 项通过，既有 Alpha Search 用例发生回环连接中止，串行复跑 1636 项全部通过。严格 Clippy、Rustfmt、TypeScript、脚本格式与语法、46 项前端定向测试和 5 项 CLI 回环检查通过。Chromium 使用合成 IPC 检查了四语、深浅色、900／460／320 CSS px、长名称及键盘打开诊断。

干净 Windows x64 runner 的新便携包和公开 `.8` 升级 MSI 共 **317 项通过**，两种安装形态各新增一组正常续接和一组 503 检查。核对了归档摘要、包校验文件、运行 EXE、内置构建来源及随包许可，并回读两种包的完成和未知状态截图。13 份验收日志与 JSON 未检出所检查的合成敏感字段。[源码 CI](https://github.com/yunhanhai/yunswitch/actions/runs/47278069727) · [Windows 实包](https://github.com/yunhanhai/yunswitch/actions/runs/47278064035)

在 **YunSwitch prerelease** 或 **YunSwitch Windows package recheck** 中启用 `verify_codex_cli` 可复验。证据覆盖固定 Windows x64 CLI、原生 HTTP Responses SSE、远程压缩 v2、一次合成压缩及关闭加密历史兼容的场景。真实供应商生成压缩摘要的质量、多次压缩、其他版本或协议组合仍待验证。
