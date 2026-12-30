# Changelog

## 0.4.0 — 2026-12-30

- 新增 **Antigravity CLI / App** 引擎与双向同步；Claude Desktop/CLI 双向同步并入统一的 Claude Code 界面。
- 会话流升级到 `narrative.v1` / `narrative.v2.1`：多段叙事与助手消息交错、通知卡片、后台任务 RPC、远程门户实时记录与完成摘要。
- 新增统一的 **软件更新中心**：App、本地模型与 `dsh-mizar` 插件三路更新检查与串行安装；Mizarllm 模型目录与自动轮询。
- 新增 macOS / Windows / Linux 原生设置页；工作区 Git 详情与文件 diff 阅读。
- 兼容 DSH `0.4.0-rc.1`：历史读取改用 `session/events`，无 turn 的用户消息正常显示；随包 `dsh-mizar` 插件升级到 **0.9.6**。
- Mizarllm v2 双档模型选择与 llama-server KV cache 量化；OpenCode 2.6.7 实时投递修复。

## 0.3.2 — 2026-12-19

- 修复 macOS 发布签名/公证与自动更新清单（`latest.json` 合并三个平台）；补齐 Windows MSI 与 Linux 便携 tarball。
