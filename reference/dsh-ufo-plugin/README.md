# @ufo/dsh-status-bridge

DSH 的 Host 插件：把会话生命周期事件推给 UFO 的悬浮窗状态灯。

UFO 从本仓这一版起不再读 DSH 的投影缓存，改为「插件 → `ufo --status-hook --provider deepseek`」这条链路，
与 Claude Code / Codex / Qoder / WorkBuddy 完全同构。原因写在 UFO 仓库的
`reference/doc/rule/agent-status-hooks.md`：投影里只折 timed 形态的 `ask_user_question`，而 DSH 默认用
阻塞版，于是「它在等我回答」这一档永远看不见。

## 装

1. 确认 `ufo --status-hook --provider deepseek` 存在（旧版本会回 `no hook adapter for Deepseek`）。
2. DSH 里 **插件** → **添加插件** → 选本目录；或按本地路径用插件管理器安装。
3. **每个用到的 profile 各装一次**（`desktop` 与 `web` 是两个独立进程）。

## 配

`cordis.patch.yml` 里那一行可以改：

| 键 | 默认 | 说明 |
|---|---|---|
| `command` | `ufo` | UFO 可执行文件的命令名或绝对路径。开发期指向 `src-tauri/target/debug/tauri-app.exe` |
| `timeoutMs` | `3000` | 单次 hook 进程的最长存活时间 |
| `enabled` | `true` | 置 `false` 在原地停用（不用改 patch 就能对比有无插件） |

## 验证

跑一轮对话 → 灯变绿；触发一次提问或授权 → 灯变黄；回答后回绿；会话关闭 → 收灯。
UFO 的转灯日志里应出现 `writer: "hook"` 的行。

## 边界

- 只报「灯要动」的事件：`turn/start`、`user/message`、提问开合、审批开合、`turn/end`、`session/disposed`。
- 不报子代理（不送 `agent_id`），不报 `tool/call`（一轮几十条，不值得各起一个进程）。
- 地址只到 provider 级：用户在网关配置里写的 `baseURL` 覆盖由 UFO 自己读，插件看不到。
