/**
 * UFO 状态桥：把 DSH 的会话生命周期事件推给 UFO 的悬浮窗状态灯。
 *
 * DSH 没有「事件触发跑一条外部命令」这种 hook 扩展点，但它有 cordis 插件面 ——
 * 本插件就是 UFO 那一侧的「生命周期 hook」：
 *
 * - `session/event`：一轮开始 / 用户提交提问 / 一轮结束（含 interrupted）/ 审批问答；
 * - `user-questions/request`：**提问 waterfall**，legacy 阻塞版与 timed 版都会经过
 *   （这正是「灯该变黄」的那一刻，旧方案读投影时看不到它）；
 * - `session/disposed`：会话结束，灯该收掉。
 *
 * 每个关心的事件被翻译成 UFO 的线协议方言（`compat::dsh` 认 `dialect: ufo-dsh-plugin`），
 * 再 spawn 一次 `ufo --status-hook --provider deepseek`。进程一次、快进快出，与其它四家
 * 平台走的是同一条链路（inbox → 内核），所以灯态判定仍然只发生在 UFO 内核里。
 *
 * 设计约束（改之前先读 UFO 的 `reference/doc/rule/agent-status-hooks.md`）：
 * - **不许阻塞会话**：spawn 不 await、不写 stdout，失败只记日志；
 * - **不许抛异常**：插件跑在 DSH Host 进程里，一个未捕获异常会打断用户正在跑的会话；
 * - **不许假设 DSH 的 cordis 版本**：`ctx.root` 在 cordis 4.0.0-rc.12 就被删了（0.3.0-rc.1 上是
 *   4.2.0，0.4.0-rc.2 上是 4.3.0），改按全局符号取根 ctx（见 `ROOT_CONTEXT`）—— 否则注册 waterfall 那一句就抛
 *   TypeError，DSH 会把整行插件标成未生效，灯一盏都不亮；
 * - **只报灯要动的事件**：`tool/call` / `tool/result` 一律不报 —— 一轮里几十条，
 *   每条起一个进程不值得，绿常亮由 turn 边界概括；
 * - 同一会话的事件**串行发送**：spawn 是异步的，并发会让「黄」和「绿」乱序到达。
 */

import { spawn } from 'node:child_process'

/** 插件行名（与 `cordis.patch.yml` 的 id 对应，便于日志里认出来）。 */
export const name = 'ufo-status-bridge'

/**
 * 只在问答服务在位的 profile 里激活。
 *
 * 缺了它，插件唯一不可替代的能力（提问 waterfall）就没了，剩下的 turn 边界跟投影缓存
 * 能给的差不多 —— 与其半瞎地亮灯，不如整块不激活（DSH 的插件面板会显示未生效）。
 */
export const inject = ['userQuestions']

/** 线协议方言：UFO 的 `compat::dsh` 只认这个名字。 */
const DIALECT = 'ufo-dsh-plugin'
/** 方言版本：字段增删时递增，UFO 侧据此决定要不要认。 */
const DIALECT_VERSION = 1

/** 默认命令：安装器会把 `UFO.exe` 所在的目录写进用户 PATH（大小写不敏感）。 */
const DEFAULT_COMMAND = 'ufo'
/** 一次 hook 进程的最长存活时间；超时直接杀掉，绝不让队列堵住后面的灯。 */
const DEFAULT_TIMEOUT_MS = 3_000

/**
 * 一轮跑着时的保活间隔。
 *
 * UFO 的「无响应超时」默认 60 秒 —— 一轮里没有新事件就把灯收掉。长任务（跑测试、生图）
 * 轻松超过这个数，所以 turn 开着期间每 30 秒补一条 Running（与投影采集器当年的做法一致）。
 * 「正在等你回答 / 批准」的时候**不发**：那时该保持黄灯，发绿会把它顶回去。
 */
const KEEPALIVE_MS = 30_000
/** 一次 spawn 最多允许多少字节的延迟（防止慢磁盘把队列拖成雪崩）。 */
const MAX_PROMPT_CHARS = 4_000

/**
 * 根上下文的符号键。
 *
 * cordis 4.0.0-rc.12 起 `ctx.root` 这个属性已被移除，只剩 `ctx[Context.root]`；而 `Context.root`
 * 就是全局符号 `Symbol.for('cordis.root')`（cordis 的 `utils.ts` 里就是这么定义的）。用全局符号
 * 去取，插件不必 `import '@deepseek-ai/cordis'` —— 本包是按目录 link 装进 profile 的，
 * 解析不到 DSH 自己的 node_modules。
 */
const ROOT_CONTEXT = Symbol.for('cordis.root')

/**
 * 安装一个 DSH 插件行。
 *
 * @param {import('@deepseek-ai/cordis').Context} ctx - 插件上下文。
 * @param {{ command?: string, timeoutMs?: number, enabled?: boolean }} [config] - 行配置。
 *   `command` 是 UFO 可执行文件的命令名或绝对路径（开发期指向 debug 产物）；
 *   `enabled: false` 让插件在原地停用（不用改 patch 就能比对有无插件的差异）。
 */
export function apply(ctx, config = {}) {
  const enabled = config.enabled !== false
  if (!enabled) return

  const command =
    typeof config.command === 'string' && config.command.trim() !== ''
      ? config.command.trim()
      : DEFAULT_COMMAND
  const timeoutMs =
    Number.isFinite(config.timeoutMs) && config.timeoutMs > 0
      ? config.timeoutMs
      : DEFAULT_TIMEOUT_MS

  /** 每个会话的上一次发送：spawn 串行化，保证「黄 → 绿」不乱序。 */
  const queues = new Map()
  /** 每个会话的保活定时器（turn 开着期间每 30 秒补一条）。 */
  const keepalives = new Map()
  /** 正在等人（提问 / 审批）的会话：这期间不发保活，否则黄灯会被自己顶回绿。 */
  const waiting = new Set()
  /** 每个会话最近一次请求记录里的路由（provider / model），由 `request/header` 更新。 */
  const routes = new Map()

  /** 失败只警告一次：hook 每条事件都会调，刷屏会把宿主日志里真正有用的行淹掉。 */
  let warned = false

  /**
   * 根上下文。提问 waterfall 只能挂在它上面（原因见 `user-questions/request` 那段注释）。
   *
   * 三级兜底：符号（cordis ≥4.0.0-rc.12）→ 老属性 `ctx.root`（更早的 cordis）→ 自身
   * （最老的形态，至少不抛；那时 waterfall 收不到 scope，黄灯会缺，但绿灯照常）。
   */
  const root = ctx[ROOT_CONTEXT] ?? ctx.root ?? ctx

  /**
   * 按名取一个**可选**服务（不写进 `inject`，缺了不该拦住插件激活）。
   *
   * `ctx.get` 是 cordis 4 的「不带 inject 读取」入口：服务没提供（或提供它的 fiber 不在
   * active）时返回 `undefined`，不抛；直接写 `ctx.sessionProjections` 则会走 cordis 的访问检查。
   *
   * @param {string} name - 服务键（`llm` / `sessionProjections` …）。
   * @returns {object | undefined} 服务实例，取不到就是 undefined。
   */
  function service(name) {
    try {
      return ctx.get?.(name) ?? undefined
    } catch {
      return undefined
    }
  }

  /**
   * 记一条告警（只记第一条）。
   *
   * @param {string} message - 给维护者看的一句话。
   */
  function warnOnce(message) {
    if (warned) return
    warned = true
    ctx.logger?.warn?.(`ufo-status-bridge: ${message}`)
  }

  /**
   * 记下这条会话这一轮用的模型路由（endpoint 由它求值）。
   *
   * @param {string} sessionId - 会话 id。
   * @param {{ provider?: string, model?: string } | undefined} route - 请求头里的路由记录。
   */
  function rememberRoute(sessionId, route) {
    if (route === undefined || typeof route !== 'object') return
    const provider = typeof route.provider === 'string' ? route.provider : undefined
    const model = typeof route.model === 'string' ? route.model : undefined
    if (provider === undefined && model === undefined) return
    routes.set(sessionId, { provider, model })
  }

  /**
   * 查 provider 的目录入口地址（DSH 运行时目录的现行值）。
   *
   * UFO 侧仍会按 provider 再查一遍自己的快照；这里给的是「DSH 自己认的那个地址」，
   * 能覆盖 UFO 表里没有的 provider。查不到就返回 undefined，让 UFO 自己回落。
   *
   * @param {string | undefined} provider - provider id。
   * @returns {string | undefined} 目录里的默认入口。
   */
  function endpointOf(provider) {
    if (provider === undefined) return undefined
    try {
      const entries = service('llm')?.listConfigurableProviders?.() ?? []
      const hit = entries.find(entry => entry?.provider === provider)
      return typeof hit?.defaultBaseURL === 'string' ? hit.defaultBaseURL : undefined
    } catch {
      return undefined
    }
  }

  /**
   * 读这条会话的累计用量（DSH 的真值，UFO 不必再读投影缓存）。
   *
   * @param {object} session - DSH 的 Session 对象。
   * @returns {{ input: number, cache_read: number, cache_write: number, output: number } | undefined}
   *   四项用量；投影服务不在或会话还没用量时返回 undefined。
   */
  function tokensOf(session) {
    try {
      // `getProjections` 是现行读脸；旧的 `snapshot` 在 0.3.0-rc.1 上只剩一条 deprecated 转发。
      // 0.4.0-rc.2 仍返回 `values.tokenUsage`，四个计数字段未变。
      const snapshot = service('sessionProjections')?.getProjections?.(session, ['tokenUsage'])
      const usage = snapshot?.values?.tokenUsage
      if (usage === undefined || usage === null) return undefined
      return {
        input: Number(usage.uncachedInputTokens ?? 0),
        cache_read: Number(usage.cacheReadTokens ?? 0),
        cache_write: Number(usage.cacheWriteTokens ?? 0),
        output: Number(usage.outputTokens ?? 0),
      }
    } catch {
      return undefined
    }
  }

  /**
   * 把一条事件排进该会话的发送队列（不 await，失败只记一行警告）。
   *
   * @param {object} session - DSH 的 Session 对象（取 id 与用量）。
   * @param {string} eventName - 方言里的事件名（`TurnStart` / `QuestionAsked` …）。
   * @param {object} [extra] - 附加字段（`seq` / `prompt` / `outcome` / `waiting_reason`）。
   */
  function emit(session, eventName, extra = {}) {
    const sessionId = session?.id
    if (typeof sessionId !== 'string' || sessionId === '') return

    const route = routes.get(sessionId) ?? {}
    const payload = {
      dialect: DIALECT,
      dialect_version: DIALECT_VERSION,
      hook_event_name: eventName,
      session_id: sessionId,
      seq: extra.seq,
      pid: process.pid,
      provider: route.provider,
      model: route.model,
      base_url: endpointOf(route.provider),
      prompt: clip(extra.prompt),
      waiting_reason: clip(extra.waiting_reason),
      outcome: extra.outcome,
      tokens: tokensOf(session),
    }
    // undefined / 空串一律不写：UFO 的适配器按「缺字段 = 没提供」处理。
    for (const key of Object.keys(payload)) {
      if (payload[key] === undefined || payload[key] === '') delete payload[key]
    }

    const previous = queues.get(sessionId) ?? Promise.resolve()
    const next = previous.then(() => run(payload)).catch(() => {})
    queues.set(sessionId, next)
    void next.finally(() => {
      if (queues.get(sessionId) === next) queues.delete(sessionId)
    })
  }

  /**
   * 起一次 `ufo --status-hook`，把 JSON 从 stdin 喂进去。
   *
   * 永远 resolve：hook 失败只影响这一条信号，不能让队列里的下一条一起卡死。
   *
   * @param {object} payload - 方言负载。
   * @returns {Promise<void>} 进程结束（或超时被杀）后 resolve。
   */
  function run(payload) {
    return new Promise(resolve => {
      let settled = false
      const finish = () => {
        if (settled) return
        settled = true
        resolve()
      }
      try {
        const child = spawn(command, ['--status-hook', '--provider', 'deepseek'], {
          stdio: ['pipe', 'ignore', 'pipe'],
          windowsHide: true,
        })
        const timer = setTimeout(() => {
          try {
            child.kill()
          } catch {
            // 进程已经走了：杀掉失败不影响结果。
          }
          finish()
        }, timeoutMs)
        child.on('error', error => {
          clearTimeout(timer)
          // 最常见的原因：`command` 指向的可执行文件不存在 / 不在 PATH 上。
          warnOnce(`${command} could not start (${String(error)}); check the plugin's command`)
          finish()
        })
        child.on('close', code => {
          clearTimeout(timer)
          // 非零退出最常见的原因是 UFO 太旧：它没有 deepseek 适配器，会回
          // `no hook adapter for Deepseek`。超时被杀时 code 是 null，不算失败。
          if (typeof code === 'number' && code !== 0) {
            warnOnce(
              `${command} --status-hook exited with ${code}; an older UFO answers "no hook adapter for Deepseek"`
            )
          }
          finish()
        })
        // 不读走 stderr 会让管道写满、子进程阻塞在写日志上。
        child.stderr?.resume?.()
        child.stdin?.on?.('error', () => {})
        child.stdin?.end?.(JSON.stringify(payload))
      } catch (error) {
        ctx.logger?.warn?.(`ufo-status-bridge: dispatch failed: ${String(error)}`)
        finish()
      }
    })
  }

  /**
   * 一轮开跑：起（或重起）这条会话的保活定时器。
   *
   * @param {object} session - DSH 的 Session 对象。
   */
  function startKeepalive(session) {
    const sessionId = session?.id
    if (typeof sessionId !== 'string' || sessionId === '') return
    stopKeepalive(sessionId)
    const timer = setInterval(() => {
      if (waiting.has(sessionId)) return
      // 用会话当前的 seq：内核按 `sequence <= 水位` 丢迟到事件，复用开头那个 seq 会被当成旧事件。
      emit(session, 'TurnStart', { seq: session.seq })
    }, KEEPALIVE_MS)
    // 定时器不该把宿主进程钉住（Node 的 timer 有 unref；浏览器环境没有）。
    timer.unref?.()
    keepalives.set(sessionId, timer)
  }

  /**
   * 一轮结束 / 会话结束：停掉保活。
   *
   * @param {string} sessionId - 会话 id。
   */
  function stopKeepalive(sessionId) {
    const timer = keepalives.get(sessionId)
    if (timer === undefined) return
    clearInterval(timer)
    keepalives.delete(sessionId)
  }

  /**
   * 这些事件意味着「刚才那个问题 / 审批已经结束了」。
   *
   * 不能只靠 waterfall 的 `finally`：实测提问被回答后它并没有把控制权还回来（灯会一直黄）。
   * 但等回答期间 DSH 不会产生事件，所以**下游出现的第一条事件**就足以判定人已经答完。
   * 只认这四类，避免后台 job 之类的杂事件把黄灯误判成绿。
   */
  const SETTLE_EVENTS = new Set(['tool/result', 'step/end', 'turn/end', 'user/message'])

  /**
   * 会话不再等人：清掉标记并补一条「回绿」；本来就没在等就什么都不做。
   *
   * @param {object} session - DSH 的 Session 对象。
   * @param {number} seq - 触发这条判定的事件的序号（当内核的水位）。
   */
  function settleWaiting(session, seq) {
    if (!waiting.delete(session.id)) return
    emit(session, 'QuestionSettled', { seq })
  }

  // ── 会话事件流：只挑灯真的要动的几个点 ──
  ctx.on('session/event', (session, event) => {
    try {
      if (session === undefined || event === undefined) return
      // 等回答 / 等批准期间不会有别的事件；下游一有动静就说明人已经处理完了。
      if (SETTLE_EVENTS.has(event.type)) settleWaiting(session, event.seq)
      switch (event.type) {
        case 'request/header':
          rememberRoute(session.id, event.data?.header?.config)
          return
        case 'turn/start':
          startKeepalive(session)
          emit(session, 'TurnStart', { seq: event.seq })
          return
        case 'user/message': {
          // 只报用户亲手敲的那条：注入的提醒、goal 轮次、问答回执都不是「一轮开始」。
          if (event.data?.source?.kind !== 'user') return
          emit(session, 'PromptSubmit', { seq: event.seq, prompt: textOf(event.data?.content) })
          return
        }
        case 'turn/end':
          stopKeepalive(session.id)
          emit(session, 'TurnEnd', { seq: event.seq, outcome: event.data?.reason?.kind })
          return
        case 'approval/asked':
          waiting.add(session.id)
          emit(session, 'ApprovalAsked', {
            seq: event.seq,
            waiting_reason: approvalReason(event.data),
          })
          return
        case 'approval/decided':
          if (waiting.delete(session.id)) emit(session, 'ApprovalDecided', { seq: event.seq })
          return
        default:
          return
      }
    } catch (error) {
      ctx.logger?.warn?.(`ufo-status-bridge: session event failed: ${String(error)}`)
    }
  })

  // ── 提问 waterfall：legacy 阻塞版与 timed 版都经过这里 ──
  //
  // 这就是「黄灯」的来源。`next()` 返回 = 用户答完 / 取消 / 超时放行，这一刻回到绿。
  //
  // ⚠️ 必须挂在**根 ctx** 上，并且带 `{ global: true, prepend: true }`：
  //
  // - DSH 派发它时带的是 agent 的 scope（`ctx.waterfall(scopeTarget(agent, agent), …)`），
  //   cordis 会用该 scope 过滤监听器；`global: true` 让这条监听器跳过过滤，任何会话的提问都收得到。
  //   只靠「根 ctx 是祖先」在 0.3.0-rc.1 上**不够**：实测（2026-12-14）根 ctx 上的监听依旧收不到，
  //   而 `session/event` 一直正常 —— 于是灯能变绿、就是不变黄，这种半瘫最难查。
  //   0.4.0-rc.2 的 waterfall 仍按 scope 过滤，因此这里保留 global。
  // - `prepend: true` 让它在任何「认领请求」的应答方之前跑；waterfall 里后来者一认领，后面的监听器就
  //   不会再执行，插件必须排在前面才看得见这一档。
  // - 根 ctx 上的监听不会被插件自动回收，所以自己用 `ctx.effect` 登记 disposer。
  const disposeQuestions = root.on(
    'user-questions/request',
    async (request, next) => {
      const session = request?.agent?.session
      if (session !== undefined) waiting.add(session.id)
      try {
        if (session !== undefined) {
          emit(session, 'QuestionAsked', { waiting_reason: questionText(request?.questions) })
        }
      } catch (error) {
        ctx.logger?.warn?.(`ufo-status-bridge: question notify failed: ${String(error)}`)
      }
      try {
        return await next()
      } finally {
        try {
          // 正常路径：答案一到就回绿。没走到这里也不要紧 —— 下游第一条事件会由 `settleWaiting` 兜住。
          if (session !== undefined) settleWaiting(session, session.seq)
        } catch (error) {
          ctx.logger?.warn?.(`ufo-status-bridge: question settle notify failed: ${String(error)}`)
        }
      }
    },
    { global: true, prepend: true },
  )
  ctx.effect(() => () => disposeQuestions?.())

  // ── 会话结束：停保活、收灯。同时丢掉这条会话的路由缓存，避免长期运行越攒越多。 ──
  ctx.on('session/disposed', session => {
    try {
      if (session === undefined) return
      stopKeepalive(session.id)
      waiting.delete(session.id)
      emit(session, 'SessionEnd', {})
      routes.delete(session.id)
    } catch (error) {
      ctx.logger?.warn?.(`ufo-status-bridge: session end failed: ${String(error)}`)
    }
  })
}

/**
 * 取消息里的第一段文本（用户提问 / 工具参数摘要都走这里）。
 *
 * @param {readonly object[] | undefined} content - 消息的 content 块数组。
 * @returns {string | undefined} 文本；没有文本块时 undefined。
 */
function textOf(content) {
  if (!Array.isArray(content)) return undefined
  const block = content.find(item => item?.type === 'text' && typeof item.text === 'string')
  return block?.text
}

/**
 * 提问正文：只取第一条问题的文字（够用户看清「它在问什么」，不必把整批塞进灯里）。
 *
 * @param {readonly { question?: string }[] | undefined} questions - 本次请求的问题列表。
 * @returns {string | undefined} 问题正文。
 */
function questionText(questions) {
  if (!Array.isArray(questions)) return undefined
  const first = questions.find(item => typeof item?.question === 'string' && item.question.trim() !== '')
  return first?.question
}

/**
 * 审批的理由：优先用平台给的 reason 原文，没有就退成「工具名」。
 *
 * @param {{ reason?: string, toolName?: string } | undefined} data - `approval/asked` 的负载。
 * @returns {string | undefined} 一句给用户看的理由。
 */
function approvalReason(data) {
  if (data === undefined || data === null) return undefined
  if (typeof data.reason === 'string' && data.reason.trim() !== '') return data.reason
  if (typeof data.toolName === 'string' && data.toolName.trim() !== '') {
    return `等待批准：${data.toolName}`
  }
  return undefined
}

/**
 * 截断一段文本（UFO 侧再截一次，这里只防止大 payload 撑大 stdin）。
 *
 * @param {unknown} value - 任意值；非字符串一律当作没提供。
 * @returns {string | undefined} 截断后的文本。
 */
function clip(value) {
  if (typeof value !== 'string') return undefined
  const trimmed = value.trim()
  if (trimmed === '') return undefined
  return trimmed.length <= MAX_PROMPT_CHARS ? trimmed : `${trimmed.slice(0, MAX_PROMPT_CHARS)}…`
}
