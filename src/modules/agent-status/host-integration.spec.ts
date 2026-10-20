// @vitest-environment happy-dom

import { mount } from '@vue/test-utils'
import { createPinia, setActivePinia } from 'pinia'
import type { Pinia } from 'pinia'
import { beforeEach, describe, expect, it } from 'vitest'
import FloatingModuleHost from '@/components/floating/FloatingModuleHost.vue'
import type { FloatingModuleConfig } from '@/lib/floating-modules'
import type { FloatingLayout } from '@/lib/floating-layout'
import { useFloatingModulesStore } from '@/stores/floatingModules'
import { useThemeStore } from '@/stores/theme'
import AgentStatusModule from './AgentStatusModule.vue'
import { agentStatusModule } from './index'
import { useAgentStatusStore } from './stores/agentStatus'
import codexIcon from '@/assets/icon/codex.svg'
import codexIconLight from '@/assets/icon/codex-light.svg'

/**
 * 模块 × 宿主的契约测试：**不注入假模块**，走真实注册表，
 * 验证内置的状态灯模块与宿主 / 槽位（格子需求、分槽、渲染）的契约对得上。
 *
 * 刻意放在模块目录里：宿主自己的测试只用假模块，模块的集成验证属于模块 ——
 * 这样外壳测试不会因为某个组件的内部改动而红，模块也能自己加验证。
 */
const config: FloatingModuleConfig = {
  schema_version: 1,
  revision: 5,
  modules: [{ id: 'agent-status', enabled: true, order: 0 }],
  // 本组件自己的配置块（外壳只按 id 存，不解释内容）。
  module_settings: { 'agent-status': { completed_retention_ms: 30_000, running_timeout_ms: 60_000 } },
}

/** 同一份配置，只把「隐藏无提示词的会话」那枚开关打开（仍是本组件自己的配置块）。 */
const filteredConfig: FloatingModuleConfig = {
  ...config,
  module_settings: { 'agent-status': { hide_sessions_without_prompt: true } },
}

/**
 * 造 N 个假会话（provider 默认 claude；测图标分档时用 codex —— 它两档资源不同）。
 *
 * `prompted` 是**开头**几个会话已经采到用户提问：用来验证「隐藏无提示词的会话」那枚开关
 * 只滤掉没提问的那些（默认 0 = 全都没提问，与旧行为一致）。
 */
function seedSessions(count: number, provider = 'claude', prompted = 0) {
  useAgentStatusStore().applySnapshot({
    revision: 1,
    source_health: 'healthy',
    sessions: Array.from({ length: count }, (_, index) => ({
      key: `${provider}:session-${index}`,
      provider,
      session_id: `session-${index}`,
      phase: 'running',
      source: 'hook',
      confidence: 100,
      started_at_ms: index,
      last_seen_at_ms: index,
      completed_at_ms: null,
      remove_at_ms: null,
      is_flashing: false,
      pid: null,
      error_code: null,
      base_url: null,
      upstream_url: null,
      prompt: index < prompted ? `帮我看看第 ${index} 个` : null,
      waiting_reason: null,
      tokens: null,
      last_sequence: null,
      termination_confirmed: false,
    })),
  })
}

describe('agent-status 与宿主的契约', () => {
  beforeEach(() => {
    setActivePinia(createPinia())
  })

  it('mounts through the registry and reports its cell demand', async () => {
    const pinia = createPinia()
    setActivePinia(pinia)
    useFloatingModulesStore().applyConfig(config)
    seedSessions(5)

    // 不注入 definitions：走真实注册表，验证内置模块与新宿主 / 槽位的契约对得上。
    const wrapper = mount(FloatingModuleHost, {
      props: { layoutMode: 'horizontal' },
      global: { plugins: [pinia] },
    })
    await wrapper.vm.$nextTick()

    // 5 个会话 → 5 盏灯；窗口按模块上报的 5 格汇总，分槽也是单模块独占。
    expect(wrapper.findAll('.agent-status-module__item')).toHaveLength(5)
    const cells = wrapper.emitted('cells') as [number][] | undefined
    expect(cells?.at(-1)?.[0]).toBe(5)
    expect(wrapper.find('.floating-module-host').attributes('style')).toContain('grid-template-columns: 5fr')
  })

  it('平台图标按主题换资源，不靠 CSS 反相', async () => {
    const pinia = createPinia()
    setActivePinia(pinia)
    seedSessions(1, 'codex')
    const theme = useThemeStore(pinia)

    const wrapper = mount(AgentStatusModule, { props: { layoutMode: 'corner' }, global: { plugins: [pinia] } })
    const icon = () => wrapper.get('.agent-status-module__icon')
    // 深色档取白色那份；浅色档取深色墨那份 —— 两档各有各的资源。
    expect(icon().attributes('src')).toBe(codexIcon)

    theme.$patch({ theme: 'light' })
    await wrapper.vm.$nextTick()
    expect(icon().attributes('src')).toBe(codexIconLight)
    // ⚠️ 反相滤镜只留给纯白单色的控件图标：平台 mark 上再挂 `.ufo-mono-icon` 就是把老方案请回来，
    // 白 + 品牌绿的 Qoder 会被翻成品红。
    expect(icon().classes()).not.toContain('ufo-mono-icon')
  })
})

/**
 * 「隐藏无提示词的会话」开关的落地面：灯、格子需求、空态、信息卡必须按同一批会话走。
 *
 * 这四样分属悬浮窗与提示窗两个窗口，任何一处漏跟过滤就会出现
 * 「窗缩到 5 格但只亮 2 盏」「环上有它、点开却是空卡」。
 */
describe('隐藏无提示词的会话', () => {
  /** 挂真实宿主，返回它上报的格子数与渲染出的灯。 */
  async function mountHost(pinia: Pinia, layoutMode: FloatingLayout) {
    useFloatingModulesStore().applyConfig(filteredConfig)
    const wrapper = mount(FloatingModuleHost, { props: { layoutMode }, global: { plugins: [pinia] } })
    await wrapper.vm.$nextTick()
    return wrapper
  }

  it('开关打开后没提问的会话不占灯，格子需求跟着一起减', async () => {
    const pinia = createPinia()
    setActivePinia(pinia)
    seedSessions(5, 'claude', 2)

    const wrapper = await mountHost(pinia, 'horizontal')
    // 只有开头 2 个采到提问的占灯；横条按 2 格收缩，不是按全量 5 撑出一条空长的边条。
    expect(wrapper.findAll('.agent-status-module__item')).toHaveLength(2)
    const cells = wrapper.emitted('cells') as [number][] | undefined
    expect(cells?.at(-1)?.[0]).toBe(2)
  })

  it('开关默认关时，一个会话都不许凭空消失', async () => {
    // 回归护栏：过滤是明确动作，缺配置 / 没打开过时 5 个会话就得亮 5 盏灯。
    const pinia = createPinia()
    setActivePinia(pinia)
    seedSessions(5, 'claude', 0)
    useFloatingModulesStore().applyConfig(config)

    const wrapper = mount(FloatingModuleHost, { props: { layoutMode: 'horizontal' }, global: { plugins: [pinia] } })
    await wrapper.vm.$nextTick()
    expect(wrapper.findAll('.agent-status-module__item')).toHaveLength(5)
  })

  it('全都没提问时回到空态鬼影', async () => {
    const pinia = createPinia()
    setActivePinia(pinia)
    seedSessions(3, 'claude', 0)

    const wrapper = await mountHost(pinia, 'square')
    // 过滤后窗上一盏灯都没有 = 空态（鬼影说明「这块窗是 agent 灯，只是现在没在跑」），不是「挂了」。
    expect(wrapper.findAll('.agent-status-module__item')).toHaveLength(0)
    expect(wrapper.find('.agent-status-module__idle').exists()).toBe(true)
  })

  it('被滤掉的会话不弹信息卡，采到提问的照常弹', () => {
    const pinia = createPinia()
    setActivePinia(pinia)
    seedSessions(3, 'claude', 1)
    useFloatingModulesStore().applyConfig(filteredConfig)

    const hasContent = agentStatusModule.tooltip!.hasContent!
    expect(hasContent({ moduleId: 'agent-status', key: 'claude:session-0' })).toBe(true)
    expect(hasContent({ moduleId: 'agent-status', key: 'claude:session-1' })).toBe(false)
  })
})