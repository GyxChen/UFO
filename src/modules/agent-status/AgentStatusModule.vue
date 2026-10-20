<script setup lang="ts">
import { computed, inject, onMounted, watch } from 'vue'
import { colorForSession, colorLabel, type SessionSnapshot } from './lib/agent-status'
import { providerFallbackMark, providerIcon, providerMeta } from './lib/provider-registry'
import { lightClassesOf, transitionsBetween, type LightClass } from './lib/agent-sound'
import { playLightSound, preloadLightSounds } from './lib/sound-player'
import {
  overflowHoverKey,
  overflowRingGradient,
  overflowSegments,
  partitionIndicatorSessions,
} from './lib/agent-status-layout'
import { cellsGrid, type FloatingLayout } from '@/lib/floating-layout'
import { floatingModuleKey } from '@/lib/floating-module-context'
import { useAgentStatusStore } from './stores/agentStatus'
import { useFloatingModulesStore } from '@/stores/floatingModules'
import { useThemeStore } from '@/stores/theme'
import { agentStatusDemand } from './demand'
import { agentStatusSettings } from './settings'
import robotIcon from '@/assets/icon/robot.svg'

const props = defineProps<{ layoutMode: FloatingLayout }>()
const store = useAgentStatusStore()
// 宿主注入的模块上下文：没有时（单独渲染组件）退化成「独占窗口」，不影响显示。
const moduleApi = inject(floatingModuleKey, null)
// 外壳的主题 store：平台图标按档取对应的那份 svg。
const theme = useThemeStore()

/** 本模块在当前形态下要的格子数：与定义里声明的需求同源（见 `demand.ts`）。 */
const demand = computed(() => agentStatusDemand(props.layoutMode))
/**
 * 实际可用格子 = 自身需求与宿主分配取小。
 * 窗口被同级模块挤小时（或配置上限调小），灯会自动减到 `+N` 溢出格。
 */
const cellBudget = computed(() => Math.min(demand.value, moduleApi?.allocatedCells.value ?? demand.value))
const grid = computed(() => cellsGrid(props.layoutMode, cellBudget.value))
// 超出容量时留出最后一格显示 +N（`hidden` = 被折叠的会话，占比环与悬停清单共用同一份）。
// 取 `lightSessions`：开了「隐藏无提示词的会话」时，被隐藏的那些根本不参与分格，不占 `+N`、也不撑窗口。
const partitioned = computed(() =>
  partitionIndicatorSessions(store.lightSessions, props.layoutMode, cellBudget.value)
)
const gridStyle = computed(() => ({
  gridTemplateColumns: `repeat(${grid.value.cols}, minmax(0, 1fr))`,
  gridTemplateRows: `repeat(${grid.value.rows}, minmax(0, 1fr))`,
}))

/**
 * 溢出格的占比环：按折叠会话的灯色占比切开的 `conic-gradient` 字符串
 * （红 → 黄 → 绿，从 12 点顺时针），挂成 CSS 变量给环与两圈光晕共用。
 */
const ringStyle = computed(() => ({
  '--agent-overflow-ring': overflowRingGradient(overflowSegments(partitioned.value.hidden)),
}))

/**
 * 溢出格的合成悬停 key：把当前形态与格子数一起带过去。
 * 提示窗（另一个窗口，不知道悬浮窗的形态与格数）据此用同一个纯函数重算折叠清单，
 * 屏上的环与清单里的行因此必然一致。
 */
const overflowKey = computed(() => overflowHoverKey(props.layoutMode, cellBudget.value))

/** 溢出格的读屏文案：折叠数量 + 按灯色分组的状态（环本身是纯装饰，aria-hidden）。 */
const overflowLabel = computed(() => {
  const parts = overflowSegments(partitioned.value.hidden).map(
    segment => `${segment.count} 个${colorLabel(segment.color)}`
  )
  return `还有 ${partitioned.value.overflow} 个会话：${parts.join('、')}`
})

/**
 * 一个 CLI 会话都没有 = **空态**：窗口里什么都不画会像「挂了」，所以铺一层机器人图标的鬼影
 * （见模板里那段与 `.agent-status-module__idle` 样式），说明「这块窗是 agent 灯，只是现在没在跑」。
 * 判据只看会话数：`+N` 溢出格必须同时为空，否则那是「有会话但放不下」，不是空态。
 */
const isEmpty = computed(() => partitioned.value.visible.length === 0 && partitioned.value.overflow === 0)

/**
 * 可见灯 + 各自的平台元信息 + 按当前主题解析出的图标，一次算好。
 *
 * 模板里不再按 provider 现查注册表：未登记平台没有图标（解析结果为 null），
 * 要换成首字符徽标，两种节点得在同一个 `v-if` 下分流，取两次 `providerMeta()` 既啰嗦也拿不到收窄。
 * 图标按主题取对应的那份 svg（浅色档用深色墨版本），不再靠 CSS 反相。
 */
const indicators = computed(() =>
  partitioned.value.visible.map(session => {
    const meta = providerMeta(session.provider)
    return { session, meta, icon: providerIcon(meta, theme.isDark) }
  })
)

/** 指示灯的读屏文案：provider + 会话 id 前 8 位 + 阶段。 */
function labelFor(session: SessionSnapshot) {
  return `${providerMeta(session.provider).label} ${session.session_id.slice(0, 8)}: ${session.phase}`
}

/**
 * ── 状态音效 ──
 *
 * 音效挂在**模块视图**上而不是 store 里：模块视图只在悬浮窗（状态灯所在的那个窗口）挂载，
 * 提示窗 / 主窗都渲染它不到，因此不会三个窗口各响一遍；组件被关掉时就该彻底没有声音。
 * 判据与播放分开：这里只负责「比出该响什么」，播放在 `lib/sound-player.ts`。
 */
const moduleSettings = useFloatingModulesStore()
/** 音效开关（本组件自己的配置，缺省开）。 */
const soundEnabled = computed(() => agentStatusSettings(moduleSettings.config).sound_enabled)

/**
 * 上一帧每盏灯的音效类别。
 *
 * 初值取**挂载那一刻**的灯：窗口刚起来 / 模块刚被启用时，已有灯不算「刚跳色」，
 * 不该补一串音效出来（这正是 `immediate: true` 首跑静默的原因）。
 * 基线与响音都取 `lightSessions`：被「隐藏无提示词的会话」滤掉的那批不参与跳色 ——
 * 屏上没有这盏灯却为它响一声，只会变成一个找不到来源的噪音。
 */
let lightClasses: Map<string, LightClass> = lightClassesOf(store.lightSessions)

watch(
  () => store.snapshot,
  () => {
    const next = lightClassesOf(store.lightSessions)
    // ⚠️ 关掉开关时也要推进基线：否则重新打开会把关闭期间的变化一次性补响。
    if (soundEnabled.value) {
      for (const sound of transitionsBetween(lightClasses, next)) playLightSound(sound)
    }
    lightClasses = next
  },
  { immediate: true }
)

// 音频按需从安装目录读字节：挂载时先预热三段，第一盏灯跳色就不必等这一次 IPC。
onMounted(preloadLightSounds)
</script>

<template>
  <div
    class="agent-status-module"
    :class="`agent-status-module--${props.layoutMode}`"
    :style="gridStyle"
    aria-label="Agent 状态"
  >
    <!--
      指示灯刻意不设 title：title 会触发系统原生文字提示，与悬浮窗自己的 tooltip 重复且更简陋。
      无障碍信息只走 aria-label（不产生可见提示），保证读屏仍能朗读 provider / phase。
    -->
    <span
      v-for="item in indicators"
      :key="item.session.key"
      class="agent-status-module__item"
      :class="[
        `agent-status-module__item--${colorForSession(item.session)}`,
        { 'is-flashing': item.session.is_flashing },
      ]"
      :aria-label="labelFor(item.session)"
      @pointerenter="moduleApi?.reportHover(item.session.key)"
      @pointerleave="moduleApi?.reportHover(null)"
    >
      <span class="agent-status-module__dot" aria-hidden="true" />
      <span class="agent-status-module__identity" aria-hidden="true">
        <!-- 平台图标按主题取对应的那份 svg（注册表 + providerIcon）；未登记平台没有图标，退化成首字符徽标（灯照常亮）。 -->
        <img v-if="item.icon" :src="item.icon" :alt="item.meta.label" class="agent-status-module__icon" />
        <span v-else class="agent-status-module__icon agent-status-module__icon--fallback">{{
          providerFallbackMark(item.session.provider)
        }}</span>
      </span>
    </span>

    <!--
      溢出格（「分片环」）：外圈按折叠会话的状态占比分色，环外两圈同色模糊光晕做层次，
      中间深色核心托住 +N。悬停上报的是**合成 key** —— 提示窗据此渲染整张折叠清单，
      而不是单个会话（单选一盏灯时仍走上面那套）。
    -->
    <span
      v-if="partitioned.overflow > 0"
      class="agent-status-module__item agent-status-module__item--overflow"
      :style="ringStyle"
      :aria-label="overflowLabel"
      @pointerenter="moduleApi?.reportHover(overflowKey)"
      @pointerleave="moduleApi?.reportHover(null)"
    >
      <span class="agent-status-module__halo agent-status-module__halo--far" aria-hidden="true" />
      <span class="agent-status-module__halo agent-status-module__halo--near" aria-hidden="true" />
      <span class="agent-status-module__ring" aria-hidden="true" />
      <span class="agent-status-module__overflow-core">
        <!-- 三位数的字宽会顶到核心圆边，收窄一档（见样式里的 --wide）。 -->
        <span
          class="agent-status-module__overflow"
          :class="{ 'agent-status-module__overflow--wide': partitioned.overflow >= 10 }"
          >+{{ partitioned.overflow }}</span
        >
      </span>
    </span>

    <!--
      空态：一个会话都没有时，居中铺一层机器人图标的「鬼影」（见样式里的 `.agent-status-module__idle`）。
      比留一块空玻璃强 —— 空窗看着像挂了，鬼影一眼说明「这块窗是 agent 状态灯，只是现在没在跑」。
      整块跨满网格（`.agent-status-module__idle` 的 grid-area），否则会被塞进第一格；
      图标纯装饰，读屏文案走 sr-only 那句。
    -->
    <div v-if="isEmpty" class="agent-status-module__idle">
      <img :src="robotIcon" alt="" class="agent-status-module__idle-icon" aria-hidden="true" />
      <span class="sr-only">当前没有 CLI 会话在运行</span>
    </div>
  </div>
</template>
