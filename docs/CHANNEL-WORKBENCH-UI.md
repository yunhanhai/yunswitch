# 接入工作台体验复查

2026-12-02，以 YunSwitch `26b33a1f` 为基线。复查任务是在两端使用同一渠道，调整一次连接或模型，核对将写入的配置，并在单端失败后继续操作。

## 同类工具对照

抽样覆盖桌面切换器、订阅账户管理器和本地代理。以下能力来自固定版本的公开 README、发布说明或其中链接的用户指南。YunSwitch 的操作结论来自源码和合成场景验收，尚无同一环境下的跨产品实测排名。此处将「mageic」理解为此前讨论过的 Magpie。AI Switch 与同名 AiSwitch 分别记录。

| 工具与快照 | 可核对的场景 | 对 YunSwitch 的取舍 |
| --- | --- | --- |
| CC Switch `v4.0.47` / `95d4ce7b` | 通用供应商可同步 Claude Code、Codex、Gemini CLI，添加供应商时可按名称或域名搜索；文档列出未保存离开提醒及各工具覆盖。 [配置与日常维护](https://github.com/farion1231/cc-switch/blob/95d4ce7bfdd1814b239ec8961d6dd29cc69e4945/README.md#provider-management) | 共享接入已有先例。先补工作台的名称搜索和逐端恢复衔接，保留现有客户端入口。 |
| CCS `v8.11.1` / `90ca63a9` | CLI Profile 选择、CLIProxyAPI OAuth 账号集中管理、仪表盘权限与健康状态、套餐额度观察。 [可视操作与账户管理](https://github.com/kaitranntt/ccs/blob/90ca63a9055683e8428b216f717e6012a435dbc2/README.md#see-ccs-in-action) | 订阅账户管理是另一条主任务。保留渠道接入、配置同步和请求证据的区别。 |
| AI Switch `v0.22.0` / `23265d82` | 桌面和自托管服务共用后端。原生配置写入支持变更前快照、并发检查和受保护回滚。 [原生配置写入](https://github.com/ai-switch/ai-switch/blob/23265d828ce03485e4b5cd5f8ac291d33b025a6c/README.md#平台支持) | 有条件撤回已应用的客户端同步，值得单独评估。现有工作台提供重试、客户端配置和诊断。 |
| Magpie `v0.1.5407` / `cab9c8ae` | 跨工具可搜索模型选择，命名 Profile 恢复多个工具的设置，账户池可切换订阅并在路由视图解释决策。 [配置和路由](https://github.com/yetone/magpie/blob/cab9c8ae293e9703ecad6222c6084ecaccaeb65f/README.md#what-it-does) | 采用就地搜索减少查找成本。账户池、自动选路和可搜索模型目录分别属于不同任务。 |
| Folkbench Switch `switch-v0.1.0-beta.12` / `93d598d9` | 保存已选服务的连接参数，预览配置差异、应用或恢复原配置。另有组合档案与托盘切换。 [Switch 使用流程](https://github.com/Folkbench/folkbench/blob/93d598d9c81370661c1efdfb42e0691365910884/README.md#folkbench-switch) | 将「预览、应用、恢复」作为同类基线。YunSwitch 在同一渠道继续呈现实际文件同步和代理请求证据。 |
| ThinkWatch-Lite `v2026.12.2` / `cc6cb955` | 接入到稳定本地代理地址前提供预览、原配置备份和恢复。请求详情显示命中规则、尝试过的上游及格式转换。 [接入及诊断](https://github.com/ThinkWatchProject/ThinkWatch-Lite/blob/cc6cb9553f3234aa02f3f96f62c1a145808dae4e/README.md#highlights) | 继续打通接入到诊断的跳转。YunSwitch 的证据范围以脱敏元数据为限。 |
| z-switch `v0.5.0` / `60fcfa90` | 区分端点连通性、模型列表、HTTP 延迟和真实流式测试。配置切换提供原子写入、自动备份与恢复。 [客户端测试与恢复](https://github.com/ZtestAi/z-switch/blob/60fcfa90c608f0acd94e94807f631379e3ef553d/README.md#english) | 继续按操作类型写明验证范围，一次生成、流式文本与工具往返分别取证。 |
| ccMesh `v0.2.12` / `2c9cf556` | 以渠道管理 Claude Code 与 Codex 文件，保存渠道和应用覆写分开，应用前自动备份。 [配置文件](https://github.com/VkRainB/ccMesh/blob/2c9cf556c3bafaf07901d51cfeff10efb42df520/README.md#配置文件) | 保持保存和写入的区别，将已写入配置的恢复另立场景。 |
| Claude Code Router `v3.1.6` / `beff3fc9` | 多客户端使用同一固定网关端点，路由、供应商和故障转移集中管理。 [网关运行方式](https://github.com/musistudio/claude-code-router/blob/beff3fc92b4e262ade755fab21fd14427a80f54f/README.md#why-use-claude-code-router) | 本地代理是可选运行方式。继续保留直连、代理运行与客户端接管三种可观察事实。 |
| CLIProxyAPI `v8.1.11` / `52532d8f` | 面向 CLI 和 SDK 提供多协议代理及多账号入口。 [支持范围](https://github.com/router-for-me/CLIProxyAPI/blob/52532d8f3d082d21360a192c6d76c8783847de97/README.md) | 以网关能力作参考，将比较重点放在用户执行一次本地配置变化所需的操作。 |
| AiSwitch `v0.2.1` / `bc2e082b` | 下载与展示页说明桌面客户端原生配置切换、Claude 模型档位和 Codex 自定义目录。 [产品说明](https://github.com/wfb927/AiSwitch/blob/bc2e082b0d0d89d41dee4b4e9d61889dff8cab78/README.md) | 证据限于公开说明。YunSwitch 的验收聚焦保留用户选择和可重复的配置验证。 |

## 本轮实施

1. 渠道列表支持本地按名称搜索。清空后焦点回到搜索框。保存改名或关联后显示该渠道，原搜索条件仍匹配时继续保留。
2. 编辑、关联与诊断采用具名对话框。键盘能在当前对话框内循环，Enter 从表单生成预览，确认应用使用独立动作。取消返回原控件，保存或前往修复时聚焦对应渠道的状态。
3. 窄屏工具栏与操作底栏换行。地址格式错误标记具体输入，滚动到字段及说明。预览拒绝、到期、应用结果未确认各有可执行的下一步。
4. 局部同步失败显示发生问题的客户端。可以从提示重试失败目标，也可以带着失败状态打开对应渠道的逐端状态与诊断。预览和状态使用现有数据与命令。

以 Windows Chrome 运行真实前端和合成 Tauri IPC。900×600、460×630、320×568 CSS px 共 8 组，覆盖四语、深浅色、长名称、键盘预览与取消、错误反馈、局部失败和关联恢复。900×600 是桌面窗口最小配置，另外两种为前端重排检查。真实读屏器仍待验收。公开产品对照使用只读资料，未运行竞品客户端或调用付费服务。

设计参考采用上述公开资料。搜索、对话框和失败恢复复用 YunSwitch 现有实现与 IPC，未引入外部代码、截图或依赖。此前的本机 AgentRouter shim 为 `560176bbb74a0bceb2dc4836e70b99f33214c1b0`，范围是 Responses 兼容。该参考目录仅做只读核对。

## 验收记录

产品源码 `d1bb3e4adc1cd8d349bf1aa069dbf41cb4d31a26` 的前端 CI 共 155 文件、1215 项通过。最终本机定向测试 35 项、TypeScript、Prettier、renderer 构建、Rustfmt 和严格 Clippy 通过。本机全量首轮有一个 Pi 表单用例超时，隔离复跑该文件 46 项通过。独立审查复现了关联部分成功后丢失恢复入口的问题，修复后用合成 IPC 验证失败目标保留及焦点返回。[前端 CI 46888371773](https://github.com/yunhanhai/yunswitch/actions/runs/46888371773)

同一源码经干净 Windows runner 的 x64 便携版和公开 `.8` 升级 MSI 验收，288 项全部通过。两种形态均从打包后的界面操作了搜索、键盘预览与取消，并验证了 Claude Code 写入失败后定向重试和 Codex 文件原样保留。首轮 `46884649483` 在键盘入口超时。最终脚本为 CDP 的 Enter 事件提供字符，并使用正确的 Tab、Escape 事件类型。最终验收包含三份 artifact 摘要、包校验文件、程序内提交、运行 EXE 和随包许可的回读。英文浅色 900×600 WebView 截图已核对。产物属于 build-only。[Windows 验收 46888366419](https://github.com/yunhanhai/yunswitch/actions/runs/46888366419)

| Windows 验收产物 | SHA-256 |
| --- | --- |
| MSI | `1d1074a2052dcce80abc2d7af2a2127401b2b39a046c4604f9ff6a09d57d68b0` |
| 便携 ZIP | `acde211802337092535956011542e7f76a0e818441045b05e8196ffb23d3b408` |
| 运行 EXE | `ffe2ffa914c02926daf22291dd241140948bebbf888c1d1809a2834f04462dff` |

交付审阅使用 [GitHub #41](https://github.com/yunhanhai/yunswitch/pull/41) 和 [Gitee !33](https://gitee.com/yunhanhai/yunswitch/pulls/33)。

## 后续取舍

下一项工作台改进是试验「撤回一个客户端最近一次同步」。先预览恢复范围，在目标文件已经被外部修改时阻止覆盖。原生 Codex 工具调用交付、工具结果回传和最终响应继续作为单独的端到端验证场景。

## 从渠道直接打开客户端状态

2026-12-03，以已集成模型撤回的 `5e93637c` 为基线。用同一组双客户端、单客户端和长名称渠道在 Chromium 实渲染。原列表的客户端标签不能进入详情，共享地址会呈现查询值。新版将客户端做成可点击的入口，直接定位到对应状态，并在单端同步失败时显示该端的问题。需要同时比较两端时可展开 **客户端接入状态**。编辑入口以文字标明，列表显示共享主机和端口。

键盘激活客户端入口后，焦点定位到该客户端标题。请求慢时，用户主动移走的焦点会保留。首次读取失败聚焦错误说明，Tab 可进入「重试读取状态」。如后台刷新失败需要移除聚焦中的客户端操作，焦点会留在状态区的重试按钮。

### 上游改版与同类流程

CC Switch `v3.20.4`（`43e1d990`）和 `v4.0.0`（`412579f9`）的依赖均声明 React `^18.2.0`、Vite `^7.3.0`、Tailwind `^3.4.17`、Radix Dialog `^1.1.15`，Rust 端均声明 Tauri `2.8.2`。4.0 的侧栏和托盘改版为应用、配置、用量、会话等全局任务提供固定位置。新增的直连、路由和聚合模式为单个客户端的供应商管理提供清楚的入口。发布说明同时记录配置写入改用关键字段替换。2026-12-03 查询时，最新公开版为 `v4.0.47`（`95d4ce7b`）。[3.20.4 依赖](https://github.com/farion1231/cc-switch/blob/43e1d99084ed9b2f5dc252fd35c5adaf29d6876e/package.json) · [4.0.0 依赖](https://github.com/farion1231/cc-switch/blob/412579f9ad81ed3c045476198aa9f8d1de36a2ae/package.json) · [4.0.0 发布说明](https://github.com/farion1231/cc-switch/releases/tag/v4.0.0) · [4.0.47](https://github.com/farion1231/cc-switch/releases/tag/v4.0.47)

当日另核对 CCS `v8.11.1`（`90ca63a9`）的登录账号与 Profile 管理、AI Switch `v0.22.0`（`23265d82`）的快照和受保护回滚，以及 Magpie `v0.1.5480`（`327231fd`）的跨工具 Profile、模型选择和本地网关。对于同一渠道的两个独立客户端，YunSwitch 优先缩短从修改共同连接到发现并恢复单端失败的路径。出处为固定版本的公开资料。任务耗时、使用成功率和兼容范围仍需要同条件对照实测。[CCS](https://github.com/kaitranntt/ccs/blob/90ca63a9055683e8428b216f717e6012a435dbc2/README.md) · [AI Switch](https://github.com/ai-switch/ai-switch/blob/23265d828ce03485e4b5cd5f8ac291d33b025a6/README.md) · [Magpie](https://github.com/yetone/magpie/blob/327231fdca3c14a93242bed0817ea9aa0452729c/README.md)

### 源码和视觉验证

合成 IPC 实渲染覆盖 900×600、460×630 和 320×568 CSS px、四语、深浅色和长名称。独立复查包含键盘和鼠标直达、慢响应、读取失败就地重试、部分同步失败及限定目标写入。复查发现后台读取失败会把焦点落到页面主体，修复后复现步骤确认焦点回到读取重试。900×600 是桌面最小窗口，较窄视口用于验证前端重排，实际读屏待测。

产品界面构建来源为 `d4bf3338`。前端 CI 155 个文件、1218 项通过。本机 43 项相关测试、TypeScript、Prettier、Rustfmt 和严格 Clippy 通过。全量首轮的 App 初始化超时，隔离复跑 9 项通过。工程改动复用原有前端组件、同步和诊断接口。[前端 CI](https://github.com/yunhanhai/yunswitch/actions/runs/47068050061)

### Windows 实包复验

`d4bf3338` 的 x64 便携 ZIP 与 MSI 由任务 `47068041103` 构建，验收脚本提交 `b780397b` 在干净 Windows runner 对同一批包复验，便携与公开 `.8` 升级后的 MSI 共 **304 项通过**。两种形态均从键盘直达 Codex 的状态，验证列表呈现共享主机并隐藏路径和查询值。原有预览取消、部分写入失败、定向重试与撤回冲突继续通过。[构建 47068041103](https://github.com/yunhanhai/yunswitch/actions/runs/47068041103) · [实包复验 47073417240](https://github.com/yunhanhai/yunswitch/actions/runs/47073417240)

前两轮包验收分别暴露了旧 MCP 夹具依赖供应商快照，以及前序案例保留的加密历史兼容设置拦截续接。复验把合成 MCP 记录设在统一管理入口，检查轮换与代理恢复后实际投影。工具往返临时采用原生模式，结束后恢复此前测试设置。测试修正只涉及验收脚本。[合成工具往返范围](CODEX-PROXY-EVIDENCE.md#原生工具往返验收)

已回读三份工作流产物的 SHA-256、原构建与复验包的一致性、包内源码标识、运行 EXE 和随包许可，并查看便携版和升级 MSI 的工作台 WebView 截图。

| Windows 验收产物 | SHA-256 |
| --- | --- |
| MSI | `4aa5283cc7ce15146c2cb20831494a8c53ab6630563b15921d201a7c6bd934b1` |
| 便携 ZIP | `fe38fc5635f3a969b59c1996f11fdf055a2712eb531a678d3758052f568872d5` |
| 运行 EXE | `7f222fd348127eed7869aca023cef9ff8998c1890ff50dae7740c41e5b32bf96` |

该批包为 build-only。读屏、真实供应商、非 Windows 安装与公开 `.9` 到同版本构建的 MSI 升级待单独验收。[GitHub #43](https://github.com/yunhanhai/yunswitch/pull/43) · [Gitee !35](https://gitee.com/yunhanhai/yunswitch/pulls/35)
