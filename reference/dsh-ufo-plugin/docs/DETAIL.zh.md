# UFO 状态桥

把本 Harness 的会话生命周期事件推给 **UFO** 的悬浮窗状态灯：跑一轮时绿灯、等你回答时黄灯、
会话结束收灯。UFO 这一侧不需要任何配置 —— 它读的就是别家 agent CLI 写的那同一个事件收件箱。

## 上报什么

| Harness 侧 | UFO 的灯 |
| --- | --- |
| `turn/start` | 绿（会话的灯在这一刻出现） |
| 你的提问被采纳（`user/message` 且 `source.kind = "user"`） | 绿，悬停信息卡里带提问原文 |
| agent 向你提问（`user-questions/request`） | **黄** —— 包括那些根本不进投影的阻塞式 `ask_user_question` |
| 提问被回答 / 被取消 / 超时放行 | 绿 |
| 请求授权（`approval/asked`） | 黄，并带上理由 |
| 授权已裁决（`approval/decided`） | 绿 |
| `turn/end` 且 `reason.kind = "completed"` | 绿闪，随后落黄 |
| `turn/end` 且 `reason.kind = "interrupted"` | 黄（你主动打断，不算顺利跑完） |
| `session/disposed` | 闪一下后收灯 |

每个事件起一次 `ufo --status-hook --provider deepseek` 短命进程，灯态判定全部发生在 UFO 内核里。
插件不做缓存，也不把任何凭据送出去；随事件带走的只有 UFO 本来就要显示的累计用量。

## 前置条件

- 带 `deepseek` 适配器的 UFO（本仓这一版；1.0.3 及更早只会回 `no hook adapter for Deepseek`）。
- 本 Harness 为 `0.4.0-rc.2` 及以上（限定在 `0.4` 分支内，见 `engines.dsh`）。插件通过根上下文符号
  `Context.root`（`Symbol.for('cordis.root')`）挂载提问监听，随附的 cordis 4.3.0 仍提供该符号；
  更老的 Harness 不在支持范围内，会被兼容性判定拒绝。
- `ufo` 在 `PATH` 上；否则把这一行的 `config.command` 改成可执行文件全路径 ——
  用开发版验证时就是这样做的。

## 安装

1. **插件** → **添加插件** → 选中本目录（UFO 仓库里的 `reference/dsh-ufo-plugin/`），
   或用你的 Harness 的插件管理器按本地路径安装。
2. 如果这一行装完是停用状态，手动启用。
3. **每个用到的 profile 各装一次**（`desktop` 与 `web` 是两个独立的 profile、两个独立进程，
   插件只能看到自己那个进程里的会话）。

## 验证

1. 随便跑一轮对话，UFO 的灯应该变绿。
2. 让 agent 调用一次 `ask_user_question`，或触发一次授权：灯应在一秒内变黄，你回答后回绿。
3. UFO 的**转灯日志**里应出现 `light_transition` 行，且 `source` 是 `hook`。

## 限制

- **没插件就没灯。** 这条桥上线时，UFO 自带的投影缓存采集器已经删掉：插件没装（或指到了
  没有 `deepseek` 适配器的 UFO 版本），DSH 的会话就完全不会亮。这是刻意的 —— 两条事件源
  会抢同一盏灯。
- **地址只到 provider 级。** 上报的 `base_url` 是 Harness 供应商目录里的 `defaultBaseURL`；
  你自己在 provider 档案里写的 `baseURL` 覆盖、或某个模型单独指定的端点，插件看不到，
  由 UFO 的档案读取补上。
- **暂不报子代理**：它们的事件与父会话共用 `session_id`，这条桥不送 `agent_id`。
- 每个「灯要动」的事件起一次进程（一轮大约几条）。插件绝不阻塞会话：发送是即发即忘的，
  另有 3 秒看门狗杀掉卡住的 hook。
