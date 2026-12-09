# 开源来源记录

YunSwitch 由 yunhanhai 独立维护，继承代码、移植代码与本项目修改保留各自来源。本文记录已核实的关系，作为后续引入代码、资源和设计的登记入口；它不是全仓依赖、图片、图标或打包许可证审计报告。项目定位见[项目说明](PROJECT.md)，当前版权与许可见[LICENSE](../LICENSE)。

## 已核实的代码来源

| 来源                                                                    | 固定记录                                                                                                                                            | 本仓库范围与处理                                                                                                                                                                                      | 许可证与核查范围                                                                                                                                                                                                                      |
| ----------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [CC Switch](https://github.com/farion1231/cc-switch)                    | `9485cf2f3d36b9ef77e8a6bf7ccc35bed2e67be6` 为 v3.20.1 版本提交；`3217f72596f2d1c0f879f0a05f83803825d9809f` 为发布说明提交，也是首个定制提交的父提交 | 继承桌面应用、客户端配置管理、本地代理和协议转换等基础；此后增加独立路由、模型别名、配置转换、请求韧性、应用身份与发布维护。差异见 [README](../README_ZH.md) 与[历史开发记录](RELEASE-NOTES-P1-P6.md) | 基线 `LICENSE` 为 MIT，署名 `Copyright (c) 2025 Jason Young`；根许可证保留该通知，并增加 yunhanhai 的修改与新增署名                                                                                                                   |
| [CodexBar](https://github.com/steipete/CodexBar)，经 CC Switch 间接继承 | CC Switch 提交 `15d5dbe065560eaca1b5dbd49b3f995b55d37391`（2026-07-23）注明 Grok 订阅额度协议移植自 CodexBar；该提交位于上述基线之前                | [subscription_grok.rs](../src-tauri/src/services/subscription_grok.rs) 注释指出凭据选择及 gRPC-web billing 解析来源。本文件相对 `3217f725` 基线未改动，属于继承能力                                   | MIT，署名 `Copyright (c) 2026 Peter Steinberger`；[原文许可副本](../licenses/CodexBar-MIT.txt)来自移植日期之前的许可提交 `c1e05761e55ddd3d66cdd43edbe7823f627ee6a8`，与当前核查快照许可文本一致。许可快照不等于已确认的原代码移植版本 |

本仓库首个定制提交为 `c6c6c4d7a579fc33259aa5e400c230bc7faaff41`（2026-10-18），其父提交是 `3217f725`。Git 中缺少本地 `v3.20.1` 标签时，仍可使用上述固定提交核查基线，不应通过重新创建上游标签来补写来源。

CodexBar 对应的公开参考文件为 [GrokAuth.swift](https://github.com/steipete/CodexBar/blob/7447bc77c2497323d9c41e40164ce705533493c8/Sources/CodexBarCore/Providers/Grok/GrokAuth.swift) 和 [GrokWebBillingFetcher.swift](https://github.com/steipete/CodexBar/blob/7447bc77c2497323d9c41e40164ce705533493c8/Sources/CodexBarCore/Providers/Grok/GrokWebBillingFetcher.swift)。现有移植提交未记录 CodexBar 的原始提交号，因此尚不能确认原移植快照与完整文件对应范围。

### CodexBar 许可副本核查

2026-11-11，核查 [2026-01-22 的许可提交](https://github.com/steipete/CodexBar/commit/c1e05761e55ddd3d66cdd43edbe7823f627ee6a8)与 [当前核查快照许可](https://github.com/steipete/CodexBar/blob/7447bc77c2497323d9c41e40164ce705533493c8/LICENSE)：两者 `LICENSE` 的 Git blob 均为 `0ae0cb57d8c6c1417f796b39fc0d6a7f2f7c5c39`。本仓库按字节保存原文至 `licenses/CodexBar-MIT.txt`，1074 字节，SHA-256 为 `14293556b79940745123d0160c71d27ed0e9fe9b8a848093f3ed78f4853caafe`。

该记录确认许可文本在 CC Switch 移植前已存在，保留完整版权与 MIT 条款；它不补写尚未找到的原代码提交号。许可副本已随 `.3` Windows 包分发，并通过实际安装与升级内容核对；见[许可分发记录](THIRD-PARTY-PACKAGING.md)。已公开 `.1`、`.2` 包保留历史内容。

### 图标与第三方通知

图标来源核查见 [ICON-SOURCES.md](ICON-SOURCES.md)：49 个独立 SVG 与历史固定包 `@lobehub/icons-static-svg@1.73.0` 逐字节一致，对应 LobeHub MIT 许可原文保存于 [LobeHub-Icons-MIT.txt](../licenses/LobeHub-Icons-MIT.txt)。运行时[内联 SVG](ICON-INLINE-DETAILS.md)、[其余独立 SVG](ICON-SVG-DETAILS.md)及[位图与平台图标](ICON-BITMAP-DETAILS.md)分别记录来源与处理证据；不能用任一匹配子集覆盖全部图标。

已确认来源的汇总见 [THIRD-PARTY-NOTICES.md](../THIRD-PARTY-NOTICES.md)。已核实副本与通知随 `.3` Windows 包公开分发，实际检查见[`.3` 发布记录](releases/3.20.1-yunswitch.3.md)。其他资源和平台的许可范围仍按逐项记录核查。

### Codex Responses shim 兼容移植

本次工作分支将 [agentrouter-responses-shim-sentry-fix](https://gitee.com/yunhanhai/agentrouter-responses-shim-sentry-fix) 提交 `ff6277e05beff1bfc61e2a3abc0741deb0d42b3c` 中 `src-patched/sanitize.mjs` 的协议历史清理和嵌套密文修复改编为 Rust，位于 `src-tauri/src/proxy/codex_responses_compat.rs`。Node HTTP 服务、重试与路由代码未复制执行，继续使用 YunSwitch 的原生实现。

基础包 `agentrouter-responses-shim@2.0.1` 使用 MIT，通知为 `Copyright (c) 2026 stevenarai`。原文副本见 [AgentRouter-Responses-Shim-MIT.txt](../licenses/AgentRouter-Responses-Shim-MIT.txt)；输入补丁由 yunhanhai 维护，已保留出处。副本取自固定提交的原始 Git blob，1067 字节，SHA-256 为 `2a9691565b7d9d3770d90c035f865153f1d830c1edd7887a338ec4165202f84c`。

改编内容包括默认关闭的 UI 开关、仅原生 Codex Responses/API Key 路径生效、协议容器限定、压缩历史/状态引用保护、对出站副本处理和回归测试。具体范围与限流边界见 [Codex 兼容说明](CODEX-RESPONSES-COMPATIBILITY.md)。新增副本将随后续新包分发，当前公开 `.3` 包不因此改变。

2026-11-23 另行评估补丁提交 `560176bbb74a0bceb2dc4836e70b99f33214c1b0` 的预算、主备切换、缓存键和流错误处理，见[优化对照](SHIM-OPTIMIZATION-REVIEW.md)。本次没有复制新代码或资源进产品；仓库内复现脚本只在临时目录读取用户指定仓库的固定 Git 对象。已发现的状态请求重放、取消后重试和错误分类问题不采用，后续改编需另记范围。

后续[供应商独立请求预算](PROVIDER-REQUEST-BUDGETS.md)借鉴该固定快照的路由预算拆分思路，按既有 Rust 转发器、恢复许可和诊断机制自行实现，没有复制 Node 重试代码或增加依赖。供应商覆盖位于 `provider.rs`、`proxy/request_budget.rs`、`forwarder.rs` 及供应商表单；保留取消、上游等待、状态请求和输出后不重放保护，验证状态见功能文档。

### 增量压缩响应依赖

`.6` 使用 `async-compression 0.4.41`、`compression-codecs 0.4.37` 和 `compression-core 0.4.31` 作为 Cargo 依赖，版本与校验值固定在 `src-tauri/Cargo.lock`。crate 的来源分别为提交 `269174b4be20e3cfcbb7e7fa4d7d9596183e287b`、`9d848a02f13f3a56542e4123be8947a8da06097e` 和 `2a28343998e67ea519b87005b9d295b134c00dd0`，原项目为 [async-compression](https://github.com/Nullus157/async-compression)。依赖许可为 MIT OR Apache-2.0，本项目采用 MIT 选项；[MIT 原文](https://github.com/Nullus157/async-compression/blob/269174b4be20e3cfcbb7e7fa4d7d9596183e287b/LICENSE-MIT)保存于 [Async-Compression-MIT.txt](../licenses/Async-Compression-MIT.txt)。

HTTP 解码接线、预算和取消管理由本项目实现，位于 `src-tauri/src/proxy/response_decompression.rs`；未复制其他代理框架。通知与许可加入 MSI/绿色包，实际随包内容由 Windows 验收检查。此记录仅覆盖本次新增来源。

## 固定 Claude Code 验收工具

2026-12-05 的 [Claude 原生文本流验收](CLAUDE-PROXY-EVIDENCE.md)使用官方 npm 包 `@anthropic-ai/claude-code-win32-x64@2.1.258`。脚本固定归档 SHA-512 和可执行文件 SHA-256，仅在干净 Windows runner 的临时目录运行合成回环请求。包内 `LICENSE.md` 为 Anthropic PBC 版权所有，适用其[法律条款](https://code.claude.com/docs/en/legal-and-compliance)。该 CLI 未被重新授权为 MIT，不随 YunSwitch 安装包分发，也未复制其实现代码；回环夹具、配置关联和终态检查由本项目编写。

## 本项目发布验收截图

2026-11-16，四语言 README 的界面预览使用 [Windows x64 `.8` 发布验收](https://github.com/yunhanhai/yunswitch/actions/runs/43592678793)中的 `installed-after-upgrade.png`，产品与验收源码为 `0a38764c9126f3aed3ba2f07d9e07e7a5d7476ce`。图片按原始字节保存至 [codex-compatibility-windows-v3.20.1.8.png](images/yunswitch/codex-compatibility-windows-v3.20.1.8.png)，SHA-256 为 `9de6b27b65ce7430220369922a4b94702774d518cd7e38f95266cf625a1b4049`。

截图由本项目在干净 Windows runner 中运行合成数据验收时生成，按本仓库 MIT 许可随文档提供；图中 Codex 加密历史兼容开关为验收时启用，默认设置仍为关闭。图像未修改、未包含个人配置或密钥，也未引入其他网站的图标或宣传素材。原验收与发布记录见[`.8` 说明](releases/3.20.1-yunswitch.8.md)。

## 文档与设计参考

[RuoYi](https://gitee.com/y_project/RuoYi)、[RuoYi-Vue-Plus](https://gitee.com/dromara/RuoYi-Vue-Plus) 和 [RuoYi-Vue-Pro](https://gitee.com/zhijiantianya/ruoyi-vue-pro) 用于参考如何说明上游关系、独立维护主体和功能差异；当前没有因此新增这些项目的框架代码。今后若引入代码或资源，应新增对应条目，核查所选版本的许可证，不能沿用“仅参考”的描述。

[yetone/magpie](https://github.com/yetone/magpie) 的模型目录维护启发了过期数据继续可用、后台单飞刷新、失败退避和按请求身份区分缓存等设计。可对照固定提交中的[目录后台刷新](https://github.com/yetone/magpie/blob/40118730018fe48db225f13ff56b8ec2f1d75fa4/internal/catalog/fresh.go)与[缓存身份](https://github.com/yetone/magpie/blob/2f1759c96c843a2e82c31c25ee5a976d5e7bdfd7/internal/catalog/cache_key.go)。YunSwitch 按自身供应商模型端点和 IPC 重新实现，没有复制代码、资源或协议；Magpie 项目标记 MIT，本次仅借鉴公开设计。

## 后续引入记录

2026-12-04 的 [Codex 压缩后续接验收](CODEX-PROXY-EVIDENCE.md#实际-codex-cli-压缩后续接)参考官方 CLI `0.162.1` 固定提交的供应商能力声明和压缩请求结构，许可为 Apache-2.0。YunSwitch 自行编写回环夹具与完成证据判断，CLI 二进制仅供验收使用。[压缩能力](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/codex-rs/model-provider-info/src/capabilities.rs) · [请求结构](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/codex-rs/core/src/compact_remote_v2_attempt.rs) · [许可](https://github.com/openai/codex/blob/092d3acd6bec3e3a14bdc7e7a2810ab628ab759d/LICENSE)

2026-12-01 的 [Codex 流式文本验证](CODEX-STREAM-VERIFICATION.md)基于本仓库 `50316566` 的单次生成确认、配置指纹和内存证据实现，复用现有 `proxy/sse.rs` 有界 SSE 观察器；事件关联与安全结果由本项目新增，没有复制新的第三方代码、资源或引入依赖。既有上游来源及随包许可保持保留。

2026-12-01 的[显式最小上游生成验证](CHANNEL-GENERATION-VERIFICATION.md)基于本仓库 `52877785` 的共享渠道有效配置、鉴权与端点适配器、HMAC 秘密和数据库变更钩子实现。新增确认、单次发送、有限结果与配置失效逻辑；没有复制新的第三方代码或资源、增加依赖或改动用户指定的本机 shim 运行目录。原许可及随包通知保持保留，源码与真实包验收分别记录于功能文档。

2026-11-30 的[渠道接入工作台](CHANNEL-WORKBENCH.md)基于本仓库 `f3747e96` 的共享渠道、显式关联签名、事务保存、客户端投影与诊断机制实现，新增产品流程和状态说明，没有复制新的第三方代码或资源。没有把此前固定快照的竞品调查当作最新版事实；本轮不更新用户指定的本机 shim 运行目录。

2026-11-23 的[流安全改进](STREAM-SAFETY.md)参考了以下固定快照的安全错误及流收尾设计，按 YunSwitch 的 Rust 转换器、用量解析器与诊断机制自行实现，没有复制代码或资源、引入依赖：

- [AI SDK](https://github.com/vercel/ai/tree/fac1d6a5882903594278edef0d58859d25c80ae8)，Apache-2.0，参考 `packages/ai/src/ui-message-stream/create-ui-message-stream.ts` 的安全错误默认值与 `ui-message-stream-outcome.ts` 的结果建模。
- [LiteLLM](https://github.com/BerriAI/litellm/tree/fdf3bab02f77b5bb28e6b4f0a062f4557d71d8ef)，该路径为 MIT，参考 `litellm/proxy/common_utils/responses_stream_errors.py` 的 Responses 错误表达；不采用其企业目录或授权条款不同的实现。
- [Bifrost](https://github.com/maximhq/bifrost/tree/e68c7358f8b0cbc0435e74120652f5ced603b40a)，Apache-2.0，参考 `core/streamfallback_test.go` 的取消与收尾验证。
- [Magpie](https://github.com/yetone/magpie/tree/6de54b464f59253ccffe913f5909ff47e1a3e8db)，MIT，参考 `internal/gateway/stream_error_shape_test.go` 的错误形状测试。

本仓涉及 `proxy/providers/stream_error.rs`、各流转换器、`proxy/sse.rs`、`response_processor.rs` 与 `usage/stream_summary.rs`。本轮只实现安全传输错误和有界统计观察；协议成功终态统一另行完成。

复制、移植或改编第三方实现与资源时，在对应 PR 中填充以下记录，合并后纳入本台账。仅借鉴设计也应说明参考依据与自行实现范围。

```text
能力或资源：
原项目与固定来源链接：
原版本 / 提交 / 文件：
许可证及版权通知（所选快照）：
本仓库涉及文件：
采用方式（复制 / 移植 / 改编 / 设计参考）：
本项目修改及未采用部分：
许可通知的保留位置与随包分发方式：
验证记录、限制与关联 PR：
```

来源记录应让后来维护者找到具体实现与许可文本。保留原文件中的版权和许可通知；针对新增来源，根据实际许可证处理署名、许可副本及资源使用要求，不能用本仓库的 MIT 声明覆盖第三方原有条款。

## 尚待补齐

- 追溯 CodexBar 原代码移植版本与范围；许可副本已在 `.3` Windows 包中验收，但不宣称覆盖所有间接来源通知。
- 逐步核查继承的图标、图片和其他复制资源，分别记录来源与使用条款；包管理依赖以固定锁文件为入口另行核查。
- 新引入能力在对应 PR 中记录固定来源，避免仅使用会随项目更新变化的默认分支链接。

AgentRouter Responses Shim 的许可与功能移植已随 `.4` Windows 包分发，通过实际安装、升级和包内兼容/限流验收，见[`.4` 记录](releases/3.20.1-yunswitch.4.md)。此验证不扩大其他图标或依赖的来源审计范围。
