// @vitest-environment happy-dom

/**
 * 外壳配置 store 的启动路径：**首帧 IPC 可能比后端状态注册更早**，
 * 这里锁住「失败要重试、重试用尽才退化成兜底配置」。
 */
import { createPinia, setActivePinia } from 'pinia'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { useFloatingModulesStore } from './floatingModules'
import type { FloatingModuleConfig } from '@/lib/floating-modules'

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(async () => () => {}),
}))

vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }))
vi.mock('@tauri-apps/api/event', () => ({ listen: listenMock, emitTo: vi.fn(async () => {}) }))

/** 后端真配置：带一个启用的组件，用来区分「拿到真配置」与「兜底配置」。 */
function backendConfig(): FloatingModuleConfig {
  return {
    schema_version: 1,
    revision: 7,
    modules: [{ id: 'stub-module', enabled: true, order: 0 }],
    module_settings: {},
  }
}

beforeEach(() => {
  setActivePinia(createPinia())
  invokeMock.mockReset()
  listenMock.mockClear()
})

describe('floatingModules store 启动', () => {
  it('首帧 IPC 失败后重试，拿到真配置就不会退化成兜底配置', async () => {
    invokeMock
      .mockRejectedValueOnce(new Error('state not managed for field `state`'))
      .mockResolvedValueOnce(backendConfig())

    const store = useFloatingModulesStore()
    await store.start()

    expect(invokeMock).toHaveBeenCalledTimes(2)
    expect(store.connection).toBe('connected')
    expect(store.config?.modules).toEqual([{ id: 'stub-module', enabled: true, order: 0 }])
  })

  it('重试用尽仍失败时落到兜底配置并标记 degraded', async () => {
    invokeMock.mockRejectedValue(new Error('state not managed for field `state`'))

    const store = useFloatingModulesStore()
    await store.start()

    expect(invokeMock.mock.calls.length).toBeGreaterThan(1)
    expect(store.connection).toBe('degraded')
    // 兜底配置不点名任何模块：启用状态一律回落到各组件定义里的默认值。
    expect(store.config?.modules).toEqual([])
  })

  it('成功后再 start 不会重复订阅', async () => {
    invokeMock.mockResolvedValue(backendConfig())

    const store = useFloatingModulesStore()
    await store.start()
    await store.start()

    expect(listenMock).toHaveBeenCalledTimes(1)
  })
})

describe('floatingModules store 排序', () => {
  it('writes order for a default-enabled plugin that is not in config yet', async () => {
    const store = useFloatingModulesStore()
    store.applyConfig({
      schema_version: 1,
      revision: 3,
      modules: [
        { id: 'agent-status', enabled: true, order: 0 },
        { id: 'legacy-module', enabled: false, order: 1 },
      ],
      module_settings: { 'usage-board': { token_unit: 'usd' } },
    })
    let saved: FloatingModuleConfig | undefined
    invokeMock.mockImplementation(async (command: string, args?: { config?: FloatingModuleConfig }) => {
      if (command !== 'set_floating_module_config' || !args?.config) throw new Error(`unexpected command: ${command}`)
      saved = args.config
      return { ...args.config, revision: args.config.revision + 1 }
    })

    await store.updateModuleOrder(['usage-board', 'agent-status'], id => id === 'usage-board')

    expect(saved?.modules).toEqual([
      { id: 'agent-status', enabled: true, order: 1 },
      { id: 'legacy-module', enabled: false, order: 3 },
      { id: 'usage-board', enabled: true, order: 0 },
    ])
    // 其它配置块整块原样保留。
    expect(saved?.module_settings).toEqual({ 'usage-board': { token_unit: 'usd' } })
    // 回写的新配置已应用到本地 store：列表顺序立刻以它为准。
    expect(store.config?.modules.find(entry => entry.id === 'usage-board')?.order).toBe(0)
  })
})
