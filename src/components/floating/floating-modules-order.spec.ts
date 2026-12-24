// @vitest-environment happy-dom

/**
 * 「悬浮窗组件」列表的顺序调整护栏。
 *
 * 这里锁三件事：
 * ① 拖拽走 pointer 事件（Windows WebView2 上 Tauri 原生 drag-drop 会拦掉 HTML5 拖放）：
 *    被拖行整行沿 Y 轴跟手并夹在列表内，其它行按落点让位，松手后把新顺序写进配置；
 * ② 配置里还没有条目的插件（默认启用、还没被开关写过）也能排到内置组件前面 ——
 *    旧实现只改已有条目，插件的 order 永远写不进去；
 * ③ 键盘 ↑/↓ 与拖拽写同一个字段，拖拽取消不写盘。
 */
import { flushPromises, mount } from '@vue/test-utils'
import { createPinia, setActivePinia } from 'pinia'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import FloatingModulesPanel from './FloatingModulesPanel.vue'
import type { FloatingModuleConfig } from '@/lib/floating-modules'
import { useFloatingModulesStore } from '@/stores/floatingModules'

const { invokeMock } = vi.hoisted(() => ({ invokeMock: vi.fn() }))
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }))

// 注册表换成「内置状态灯 + 插件额度看板」两行；组件本体与预览 / 插件管理不是本测试的对象。
vi.mock('@/modules', async () => {
  const { computed, defineComponent, h } = await import('vue')
  const StubModule = defineComponent({ name: 'StubModule', setup: () => () => h('span') })
  const layouts = ['square', 'corner', 'horizontal', 'vertical']
  return {
    FLOATING_MODULE_DEFINITIONS: computed(() => [
      {
        id: 'agent-status',
        label: 'Agent 状态灯',
        description: '会话指示灯',
        version: 1,
        defaultEnabled: true,
        supportedLayouts: layouts,
        component: StubModule,
      },
      {
        id: 'usage-board',
        label: '额度看板',
        description: '额度看板插件',
        version: 1,
        defaultEnabled: true,
        supportedLayouts: layouts,
        component: StubModule,
      },
    ]),
  }
})
vi.mock('@/components/AboutPanel.vue', () => ({
  default: { name: 'AboutPanelStub', render: () => null },
}))
vi.mock('@/components/plugins/PluginManagerCard.vue', () => ({
  default: { name: 'PluginManagerCardStub', render: () => null },
}))
vi.mock('./FloatingShapePreview.vue', () => ({
  default: { name: 'FloatingShapePreviewStub', render: () => null },
}))

/** 后端配置只有内置状态灯：额度看板插件是默认启用、还没写过条目。 */
function configWithoutPlugin(): FloatingModuleConfig {
  return {
    schema_version: 1,
    revision: 5,
    modules: [{ id: 'agent-status', enabled: true, order: 0 }],
    module_settings: {},
  }
}

let saved: FloatingModuleConfig | null = null

beforeEach(() => {
  saved = null
  invokeMock.mockReset()
  invokeMock.mockImplementation(async (command: string, args?: { config?: FloatingModuleConfig }) => {
    if (command !== 'set_floating_module_config' || !args?.config) {
      throw new Error(`unexpected command: ${command}`)
    }
    saved = args.config
    return { ...args.config, revision: args.config.revision + 1 }
  })
})

/** 挂载组件设置页，并把两行钉在 0–40 / 44–84（行高 40、间隙 4，中线 20 / 64）。 */
function mountPanel() {
  const pinia = createPinia()
  setActivePinia(pinia)
  const store = useFloatingModulesStore()
  store.applyConfig(configWithoutPlugin())
  const wrapper = mount(FloatingModulesPanel, { global: { plugins: [pinia] } })
  const rows = wrapper.findAll('.module-row')
  rows.forEach((row, index) => {
    const element = row.element as HTMLElement
    element.getBoundingClientRect = () =>
      ({
        x: 0,
        y: index * 44,
        top: index * 44,
        left: 0,
        width: 300,
        height: 40,
        bottom: index * 44 + 40,
        right: 300,
        toJSON: () => ({}),
      }) as DOMRect
  })
  return { wrapper, store }
}

/** 向手柄派发一次指针事件。 */
function firePointer(target: Element, type: string, init: PointerEventInit) {
  target.dispatchEvent(new PointerEvent(type, { bubbles: true, cancelable: true, pointerId: 11, button: 0, ...init }))
}

/** 列表里此刻显示的名字。 */
function labels(wrapper: ReturnType<typeof mountPanel>['wrapper']): string[] {
  return wrapper.findAll('.module-row__label').map(label => label.text())
}

/** 某一行的行内位移（没有位移时为空字符串）。 */
function transformOf(wrapper: ReturnType<typeof mountPanel>['wrapper'], index: number): string {
  return (wrapper.findAll('.module-row')[index].element as HTMLElement).style.transform
}

/** 期望的纵向位移（浏览器会把 `translate3d(0, Npx, 0)` 原样序列化）。 */
function offsetY(px: number): string {
  return `translate3d(0, ${px}px, 0)`
}

describe('FloatingModulesPanel · 组件顺序', () => {
  it('lifts the plugin row, follows the pointer on Y, and lets the built-in row move down', async () => {
    const { wrapper } = mountPanel()
    expect(labels(wrapper)).toEqual(['Agent 状态灯', '额度看板'])

    const handle = wrapper.findAll('.module-row__handle')[1].element
    firePointer(handle, 'pointerdown', { clientY: 64 })
    // 指针上移 12px：被拖行同步上移 12px（X 不动），还没越过首行中线，首行暂不让位。
    firePointer(handle, 'pointermove', { clientY: 52 })
    await wrapper.vm.$nextTick()
    expect(transformOf(wrapper, 1)).toBe(offsetY(-12))
    expect(transformOf(wrapper, 0)).toBe('')

    // 继续拖到列表顶端以外：位移被夹在 −44px（整行贴列表顶），首行向下让出 44px。
    firePointer(handle, 'pointermove', { clientY: -20 })
    await wrapper.vm.$nextTick()
    const rows = wrapper.findAll('.module-row')
    expect(rows[1].classes()).toContain('module-row--dragging')
    expect(wrapper.get('.module-catalog__rows--sorting').exists()).toBe(true)
    expect(transformOf(wrapper, 1)).toBe(offsetY(-44))
    expect(transformOf(wrapper, 0)).toBe(offsetY(44))
    // 预览阶段只挪视觉位置：DOM 顺序与配置都还没动。
    expect(labels(wrapper)).toEqual(['Agent 状态灯', '额度看板'])
    expect(saved).toBeNull()

    firePointer(handle, 'pointerup', { clientY: -20 })
    await flushPromises()

    // 插件原本不在配置里：补条目时按定义默认启用，order 才能写进去。
    expect(saved?.modules).toEqual([
      { id: 'agent-status', enabled: true, order: 1 },
      { id: 'usage-board', enabled: true, order: 0 },
    ])
    // 列表按持久化回来的新顺序落定，行内位移与排序态一并收掉。
    expect(labels(wrapper)).toEqual(['额度看板', 'Agent 状态灯'])
    expect(transformOf(wrapper, 0)).toBe('')
    expect(transformOf(wrapper, 1)).toBe('')
    expect(wrapper.find('.module-catalog__rows--sorting').exists()).toBe(false)
  })

  it('moves lower rows up when dragging down, clamping the dragged row inside the list', async () => {
    const { wrapper } = mountPanel()
    const handle = wrapper.findAll('.module-row__handle')[0].element
    firePointer(handle, 'pointerdown', { clientY: 20 })
    // 下移 18px：尚未越过第二行中线（64），整行跟手下移 18px，第二行不动。
    firePointer(handle, 'pointermove', { clientY: 38 })
    await wrapper.vm.$nextTick()
    expect(transformOf(wrapper, 0)).toBe(offsetY(18))
    expect(transformOf(wrapper, 1)).toBe('')

    // 拖到列表底部以外：被拖行最多下移 44px 贴住列表底，第二行上移 44px 让出顶部空间。
    firePointer(handle, 'pointermove', { clientY: 200 })
    await wrapper.vm.$nextTick()
    expect(transformOf(wrapper, 0)).toBe(offsetY(44))
    expect(transformOf(wrapper, 1)).toBe(offsetY(-44))

    firePointer(handle, 'pointerup', { clientY: 200 })
    await flushPromises()
    expect(saved?.modules.map(entry => [entry.id, entry.order])).toEqual([
      ['agent-status', 1],
      ['usage-board', 0],
    ])
    expect(labels(wrapper)).toEqual(['额度看板', 'Agent 状态灯'])
  })

  it('keeps the displaced rows in place until the new order is saved', async () => {
    let finishSave: (() => void) | undefined
    invokeMock.mockImplementation(
      (command: string, args?: { config?: FloatingModuleConfig }) =>
        new Promise(resolve => {
          if (command !== 'set_floating_module_config' || !args?.config) {
            throw new Error(`unexpected command: ${command}`)
          }
          saved = args.config
          finishSave = () => resolve({ ...args.config!, revision: args.config!.revision + 1 })
        })
    )
    const { wrapper } = mountPanel()
    const handle = wrapper.findAll('.module-row__handle')[1].element
    firePointer(handle, 'pointerdown', { clientY: 64 })
    firePointer(handle, 'pointermove', { clientY: -20 })
    firePointer(handle, 'pointerup', { clientY: -20 })
    await wrapper.vm.$nextTick()

    // 落盘还在路上：被拖行留在松手处、其它行保持让位后的位置，不先弹回旧顺序。
    expect(saved?.modules).toEqual([
      { id: 'agent-status', enabled: true, order: 1 },
      { id: 'usage-board', enabled: true, order: 0 },
    ])
    expect(labels(wrapper)).toEqual(['Agent 状态灯', '额度看板'])
    expect(transformOf(wrapper, 1)).toBe(offsetY(-44))
    expect(transformOf(wrapper, 0)).toBe(offsetY(44))

    finishSave?.()
    await flushPromises()

    // 保存回来：新顺序落定，拖拽视图一次收干净。
    expect(labels(wrapper)).toEqual(['额度看板', 'Agent 状态灯'])
    expect(transformOf(wrapper, 0)).toBe('')
    expect(transformOf(wrapper, 1)).toBe('')
    expect(wrapper.find('.module-catalog__rows--sorting').exists()).toBe(false)
  })

  it('does not persist a click, a cancelled drag, or a drop on its own position', async () => {
    const { wrapper } = mountPanel()
    const handle = wrapper.findAll('.module-row__handle')[1].element

    // 只按下、没超过阈值就松手：当成点击，不写盘。
    firePointer(handle, 'pointerdown', { clientY: 64 })
    firePointer(handle, 'pointermove', { clientY: 66 })
    firePointer(handle, 'pointerup', { clientY: 66 })
    await flushPromises()
    expect(saved).toBeNull()

    // 拖起来了但被系统取消：放弃这次排序，不写盘。
    firePointer(handle, 'pointerdown', { clientY: 64 })
    firePointer(handle, 'pointermove', { clientY: 4 })
    await wrapper.vm.$nextTick()
    expect(transformOf(wrapper, 1)).toBe(offsetY(-44))
    expect(transformOf(wrapper, 0)).toBe(offsetY(44))
    firePointer(handle, 'pointercancel', { clientY: 4 })
    await flushPromises()
    expect(saved).toBeNull()
    expect(labels(wrapper)).toEqual(['Agent 状态灯', '额度看板'])
    expect(transformOf(wrapper, 0)).toBe('')
    expect(transformOf(wrapper, 1)).toBe('')

    // 拖动后仍在原下标松手：顺序没变，不必写盘。
    firePointer(handle, 'pointerdown', { clientY: 64 })
    firePointer(handle, 'pointermove', { clientY: 50 })
    firePointer(handle, 'pointerup', { clientY: 50 })
    await flushPromises()
    expect(saved).toBeNull()
    expect(transformOf(wrapper, 1)).toBe('')
  })

  it('keyboard ArrowUp on the handle writes the same order', async () => {
    const { wrapper } = mountPanel()
    await wrapper.findAll('.module-row__handle')[1].trigger('keydown', { key: 'ArrowUp' })
    await flushPromises()

    expect(saved?.modules.map(entry => [entry.id, entry.order])).toEqual([
      ['agent-status', 1],
      ['usage-board', 0],
    ])
    expect(labels(wrapper)).toEqual(['额度看板', 'Agent 状态灯'])
  })
})
