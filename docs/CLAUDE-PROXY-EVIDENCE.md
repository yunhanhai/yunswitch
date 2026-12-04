# Claude Code 原生文本流的完成证据

开发源码在「接入工作台 → 渠道 → Claude Code」显示最近一次与保存配置匹配的原生 Messages 文本流完成时间。它与 Codex 的 Responses 证据放在同一状态区，用户无需切换到另一个页面核对渠道。公开 `.9` 安装包尚不包含此项。

## 记录条件

本机客户端请求必须经过 YunSwitch，且实际承接请求的共享渠道、最终出站地址、鉴权和模型能与已保存配置对应。只记录原生 `/v1/messages` SSE 文本响应；固定 Claude Code 客户端使用的 `beta=true` 查询标志可以匹配，其他查询参数、出站代理、自定义请求头、协议转换、官方托管鉴权和完整 URL 模式保留未知。

流必须依次包含有效 `message_start`、按顺序打开及关闭的文本块、非空文本、`end_turn` 或 `stop_sequence`，最后收到 `message_stop`。单独的停止事件、截断、工具或推理块、矛盾事件及观察超限不生成这条文本完成证据。原有请求诊断和成功计数口径保持独立。

工作台只显示完成时间和 `Messages SSE`，沿用最多 15 分钟的内存记录。配置变化（包括改回原值）、代理重启或记录被淘汰后显示未知。一次后续失败不会把历史完成时间改成失败时间；从同一客户端状态中的「请求诊断」查看后续结果。保存、同步和客户端自身报告成功均不能代替协议终态。

证明只保留带密钥的配置摘要。密钥、请求与响应文本、会话 ID 和上游消息 ID 不进入工作台证据或诊断导出。本轮不增加后台验证请求，也不改动重试、路由或客户端接管偏好。

## 固定客户端验收

验收脚本使用官方 npm 包 `@anthropic-ai/claude-code-win32-x64@2.1.258`，下载时核对归档 SHA-512 和可执行文件 SHA-256（`22f5f3a44093e14c75a4d1c8ce25c730b21dd634318fbe3268e9057d12b17c41`）。CLI 仅在干净 Windows runner 的临时目录运行，不随 YunSwitch 分发。[官方包](https://www.npmjs.com/package/@anthropic-ai/claude-code-win32-x64/v/2.1.258) · [脚本](../scripts/windows-claude-cli-smoke.mjs)

CLI 读取 YunSwitch 接管生成的合成配置，使用虚构密钥访问回环上游，关闭工具、会话持久化和非必要流量。依次检查首次缺终态、正常文本完成、完成后再次缺终态；每轮只发送一次。工作台区分 Claude 与 Codex，密钥修改及恢复后旧时间均失效。实际 WebView 还需核对完成与未知状态。

在 **YunSwitch prerelease** 或 **YunSwitch Windows package recheck** 中启用 `verify_claude_cli` 可执行本项；`verify_codex_cli` 可同时保留已有 Codex 检查。使用 `source_ref` 做 build-only 验收，不创建或替换公开版本。

## 本轮验证状态

当前正在完成源码检查、四语界面复查和干净 Windows 便携／升级 MSI 验收。最终结果在本阶段完成后补齐；仅凭脚本或源码测试不能宣称实际安装包验收通过。

验证范围限于固定 Windows x64 Claude Code、原生 Messages SSE 和回环文本响应。真实供应商、工具往返、推理、多轮会话、其他客户端版本及非 Windows 安装需分别验证。
