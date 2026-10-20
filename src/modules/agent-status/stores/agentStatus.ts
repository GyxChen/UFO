import { defineStore } from 'pinia'
import { retryOnStartupRace } from '@/lib/startup-retry'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import {
  colorForSession,
  getAgentStatusSnapshot,
  hasPromptText,
  listenToAgentStatus,
  type SessionSnapshot,
  type StatusColor,
  type StatusSnapshot,
} from '../lib/agent-status'
import { agentStatusSettings } from '../settings'
import { useFloatingModulesStore } from '@/stores/floatingModules'
import { buildMockStatusSnapshot, mockSessionCount, mockSessionsFlash, shouldInjectMockSessions } from '../lib/mock'

let stopListener: (() => void) | undefined
let stopHookListener: (() => void) | undefined

export const useAgentStatusStore = defineStore('agent-status', {
  state: () => ({
    snapshot: null as StatusSnapshot | null,
    connection: 'starting' as 'starting' | 'connected' | 'degraded',
    lastRevision: 0,
    started: false,
  }),

  getters: {
    sessions: (state): SessionSnapshot[] => state.snapshot?.sessions ?? [],
    /**
     * 灯上可见的会话：按本组件的 `hide_sessions_without_prompt` 滤掉还没采到提问的那些。
     *
     * 过滤口径放在 store 而不是视图里：悬浮窗（灯、`+N` 环、格子需求）与提示窗（折叠清单、
     * 卡片尺寸、`hasContent`）是**两个窗口**，任何一侧漏跟就会出现「环说还有 3 个、清单只列 1 行」。
     * ⚠️ 会话记录面板用的是原始 `sessions`：被灯过滤掉的会话仍是真实会话，在那边显示成「已结束」是假报。
     */
    lightSessions(state): SessionSnapshot[] {
      const sessions = state.snapshot?.sessions ?? []
      if (!agentStatusSettings(useFloatingModulesStore().config).hide_sessions_without_prompt) return sessions
      return sessions.filter(hasPromptText)
    },
    sessionColor: () => (session: SessionSnapshot): StatusColor => colorForSession(session),
    hasSessions: (state) => (state.snapshot?.sessions.length ?? 0) > 0,
  },

  actions: {
    applySnapshot(snapshot: StatusSnapshot) {
      if (snapshot.revision < this.lastRevision) return
      this.snapshot = snapshot
      this.lastRevision = snapshot.revision
      this.connection = snapshot.source_health === 'healthy' ? 'connected' : 'degraded'
    },

    /** Removes one visible status light and applies the returned snapshot immediately. */
    async dismissSession(key: string) {
      const snapshot = await invoke<StatusSnapshot>('dismiss_status_session', { key })
      this.applySnapshot(snapshot)
    },

    async start() {
      if (this.started) return
      this.started = true
      // 开发期假会话（.env 的 VITE_AGENT_STATUS_MOCK_COUNT > 0）：直接用 mock 快照占位并跳过真实 IPC，
      // 让没有真实 CLI 会话时也能调试悬浮窗多灯布局 / 信息卡内容。生产构建 DEV=false 恒不走这条。
      if (shouldInjectMockSessions()) {
        this.applySnapshot(buildMockStatusSnapshot(mockSessionCount(), { flashing: mockSessionsFlash() }))
        this.connection = 'connected'
        return
      }
      try {
        stopListener = await listenToAgentStatus((snapshot) => this.applySnapshot(snapshot))
        // 首帧 IPC 可能早于后端 .manage()：重试几次，别让一次竞态退化成「连不上」。
        this.applySnapshot(await retryOnStartupRace(getAgentStatusSnapshot))
      } catch (error) {
        this.connection = 'degraded'
        console.warn('agent status channel unavailable', error)
      }
      stopHookListener = await listen('status-hook-event', (event) => {
        console.log('[status-hook-event]', event.payload)
      })
    },

    stop() {
      stopListener?.()
      stopListener = undefined
      stopHookListener?.()
      stopHookListener = undefined
      this.started = false
    },
  },
})
