<script setup lang="ts">
/**
 * 主窗「悬浮窗设置」页（方案 C）：左列是组件列表（启用开关 / 需求 / 顺序 / 齿轮）+ 格子大小卡 + 版本卡，
 * 右列整块给悬浮窗在三种形态下的实时预览。
 *
 * 列表里的每一行都来自注册表（新增组件自动出现）；顺序写进配置的 `order`，
 * 与悬浮窗里的先后顺序是同一个字段。齿轮与「点悬浮窗上的组件」都打开同一个设置页。
 */
import { computed, ref, watch, type CSSProperties } from 'vue'
import { FLOATING_MODULE_DEFINITIONS } from '@/modules'
import AboutPanel from '@/components/AboutPanel.vue'
import PluginManagerCard from '@/components/plugins/PluginManagerCard.vue'
import FloatingShapePreview from './FloatingShapePreview.vue'
import { FLOATING_BASE_CELL_PX, MAX_CELL_PX, MIN_CELL_PX, clampCellPx } from '@/lib/floating-layout'
import {
  dropIndexForPointer,
  hasModuleSettings,
  orderedModuleDefinitions,
  reorderIds,
  type FloatingModuleDefinition,
} from '@/lib/floating-modules'
import { useFloatingModulesStore } from '@/stores/floatingModules'
import BaseButton from '@/components/ui/BaseButton.vue'
import BaseSlider from '@/components/ui/BaseSlider.vue'
import BaseSwitch from '@/components/ui/BaseSwitch.vue'
import SettingsHint from '@/components/ui/SettingsHint.vue'
import gearIcon from '@/assets/icon/gear.svg'

const emit = defineEmits<{
  /** 请求打开某个组件的设置页（由主窗口切到对应的 tab）。 */
  'open-settings': [moduleId: string]
}>()

const modules = useFloatingModulesStore()

/** 列表顺序 = 配置里的 order；含未启用的组件，否则没法再打开它们。 */
const definitions = computed(() => orderedModuleDefinitions(modules.config, FLOATING_MODULE_DEFINITIONS.value))
/** 当前形态下的运行时数据（各组件占几格、窗口共几格）；还没收到广播时为 null。 */
const currentRuntime = computed(() => {
  const snapshot = modules.runtime
  return snapshot ? snapshot.byLayout[snapshot.layout] : null
})
/** 已启用的组件数。 */
const enabledCount = computed(
  () => definitions.value.filter(definition => modules.moduleEnabled(definition.id, definition.defaultEnabled)).length
)
/** 组件列表的顺序 id，拖拽 / 键盘排序都改它。 */
const orderIds = computed(() => definitions.value.map(definition => definition.id))

/**
 * 格子大小输入值（物理像素）。
 *
 * 拖动时只改这个本地值（预览实时跟着变），松手才落盘 —— 否则滑块每动一像素
 * 都要写一次配置文件、还要让真窗口跟着重新吸附一次。
 */
const cellPxInput = ref(modules.cellPx)

// 配置从后端或别的窗口回来时同步滑块（首次加载完成、或取值被后端夹过）。
watch(
  () => modules.cellPx,
  value => {
    cellPxInput.value = value
  }
)

/** 松手 / 键盘调整后落盘；失败或取值没变时把滑块退回后端已知值。 */
async function commitCellPx() {
  const next = clampCellPx(cellPxInput.value)
  if (next === modules.cellPx) {
    cellPxInput.value = modules.cellPx
    return
  }
  try {
    await modules.updateCellPx(next)
  } catch {
    cellPxInput.value = modules.cellPx
  }
}

/** 恢复默认格边长（与 tauri.conf.json 的窗口初值同一口径）。 */
function resetCellPx() {
  cellPxInput.value = FLOATING_BASE_CELL_PX
  void commitCellPx()
}

/** 列表根节点：拖拽时量各行的初始位置，计算移动边界与让位距离。 */
const listRef = ref<HTMLUListElement | null>(null)

/** 一行在拖拽开始前的纵向位置（不随 transform 变化）。 */
interface DragRowMetrics {
  /** 行顶（视口坐标） */
  top: number
  /** 行底（视口坐标） */
  bottom: number
  /** 行高 */
  height: number
  /** 行中线（视口坐标），用来判断落点 */
  center: number
}

/** 当前这次拖拽的视觉状态：拖动行跟随指针，其余行按落点让位。 */
interface DragVisual {
  /** 被拖行的模块 id */
  id: string
  /** 按下时该行在列表里的下标 */
  fromIndex: number
  /** 此刻指针决定的最终落点下标 */
  targetIndex: number
  /** 被拖行整行沿 Y 轴的位移（已夹在列表上下边界内） */
  offsetY: number
  /** 拖拽开始前各行的位置快照（之后所有计算都基于它，不受 transform 干扰） */
  rows: DragRowMetrics[]
  /** 相邻两行的间隙：让位一行时要挪动「被拖行高 + 间隙」 */
  gap: number
  /** 纵向可移动的最小 / 最大位移（把整行夹在列表首尾之间） */
  minOffsetY: number
  maxOffsetY: number
}

/** 非 null 即正在拖拽或等待落盘：模板据此加排序态、给各行套 transform。 */
const dragVisual = ref<DragVisual | null>(null)

/** 一次指针拖拽会话（非响应式：只有位移过阈值后才进入拖拽态）。 */
interface DragSession {
  /** 被拖行的模块 id */
  id: string
  /** 发起拖拽的指针：其它指针的移动 / 松手一律忽略 */
  pointerId: number
  /** 按下时该行在列表里的下标 */
  fromIndex: number
  /** 按下时的纵坐标，用来判断是否超过拖拽阈值 */
  startY: number
  /** 位移是否已超过阈值（否则只是一次点击） */
  active: boolean
}
let dragSession: DragSession | null = null
/** 指针移动超过多少像素才算拖拽（避免按住手柄时的轻微抖动触排序）。 */
const DRAG_THRESHOLD_PX = 4

/**
 * 清掉拖拽会话与视觉状态。
 *
 * `pointercancel` / 失去指针捕获 / Esc 取消都走这里：拖拽不靠 HTML5 drag 事件
 * （Windows WebView2 上 Tauri 的原生 drag-drop 会拦掉页面内拖放），
 * 而是自己捕获指针：被拖行整行跟随指针（限 Y 轴），其余行按落点让位。
 */
function resetDrag() {
  dragSession = null
  dragVisual.value = null
}

// 新顺序一写进配置就同步收掉拖拽视图：让「DOM 按新顺序重排」与「清掉旧下标的位移」
// 落在同一次更新里，不会出现新顺序的行短暂套着旧位移的错配帧。
watch(
  orderIds,
  () => {
    if (dragSession) resetDrag()
    else dragVisual.value = null
  },
  { flush: 'sync' }
)

/** 配置里还没有该组件时补条目用的默认启用态（取注册表里的定义）。 */
function defaultEnabledOf(id: string): boolean {
  return definitions.value.find(definition => definition.id === id)?.defaultEnabled ?? false
}

/** 把指针捕获到手柄上：拖出 24px 的按钮后仍能收到 move / up。 */
function capturePointer(target: EventTarget | null, pointerId: number) {
  try {
    const element = target as HTMLElement | null
    element?.setPointerCapture?.(pointerId)
  } catch {
    // 合成事件或已失效的指针无法捕获：不影响页面内的 move / up。
  }
}

/** 释放指针捕获（已自动释放或指针已失效时忽略）。 */
function releasePointer(target: EventTarget | null, pointerId: number) {
  try {
    const element = target as HTMLElement | null
    if (element?.hasPointerCapture?.(pointerId)) element.releasePointerCapture?.(pointerId)
  } catch {
    // 收尾失败不阻塞状态清理。
  }
}

/**
 * 在手柄上按下左键 / 触摸：开始一次候选拖拽，并捕获指针。
 *
 * 显式聚焦手柄（Keyboard 排序靠它），阻止默认行为避免拖动时选中文字。
 */
function onHandlePointerDown(index: number, definition: FloatingModuleDefinition, event: PointerEvent) {
  // 上一次拖拽还在等落盘时不开新的一局：否则新局量到的是旧顺序的几何。
  if (event.button !== 0 || dragVisual.value) return
  const handle = event.currentTarget as HTMLElement | null
  handle?.focus()
  event.preventDefault()
  resetDrag()
  dragSession = {
    id: definition.id,
    pointerId: event.pointerId,
    fromIndex: index,
    startY: event.clientY,
    active: false,
  }
  capturePointer(handle, event.pointerId)
}

/**
 * 量一次拖拽几何：各行原始位置、间隙、被拖行能移动的纵向范围。
 *
 * 必须在任何 transform 生效之前量（阈值刚过、拖拽态还没挂上时），
 * 之后 pointermove 只用这份快照，不会因为行已经平移而越量越偏。
 */
function measureDrag(session: DragSession): DragVisual | null {
  const elements = listRef.value ? Array.from(listRef.value.querySelectorAll<HTMLElement>('.module-row')) : []
  const rows: DragRowMetrics[] = elements.map(element => {
    const rect = element.getBoundingClientRect()
    return {
      top: rect.top,
      bottom: rect.bottom,
      height: rect.height,
      center: rect.top + rect.height / 2,
    }
  })
  const dragged = rows[session.fromIndex]
  if (!dragged || rows.length === 0) return null
  const first = rows[0]
  const last = rows[rows.length - 1]
  return {
    id: session.id,
    fromIndex: session.fromIndex,
    targetIndex: session.fromIndex,
    offsetY: 0,
    rows,
    gap: rows.length > 1 ? Math.max(0, rows[1].top - rows[0].bottom) : 0,
    // 被拖行不能整行跑出列表首尾：上移最多贴到首行顶，下移最多贴到尾行底。
    minOffsetY: Math.min(0, first.top - dragged.top),
    maxOffsetY: Math.max(0, last.bottom - dragged.bottom),
  }
}

/**
 * 指针移动：过了阈值后让整行跟随指针（X 不动、Y 夹在列表内），
 * 并按被拖行中心线越过了几行来更新最终落点；其它行在 rowStyle 里据此让位。
 */
function onHandlePointerMove(event: PointerEvent) {
  const session = dragSession
  if (!session || event.pointerId !== session.pointerId) return
  if (!session.active) {
    if (Math.abs(event.clientY - session.startY) < DRAG_THRESHOLD_PX) return
    const visual = measureDrag(session)
    if (!visual) {
      resetDrag()
      return
    }
    session.active = true
    dragVisual.value = visual
  }
  const visual = dragVisual.value
  if (!visual) return
  const delta = event.clientY - session.startY
  visual.offsetY = Math.min(Math.max(delta, visual.minOffsetY), visual.maxOffsetY)
  // 用被拖行的中心线（起点中线 + 指针位移）而不是指针本身判断落点：
  // 按住手柄偏上 / 偏下时，让位时机仍与整行卡片的位置一致。
  const draggedCenterY = (visual.rows[session.fromIndex]?.center ?? session.startY) + delta
  visual.targetIndex = dropIndexForPointer(
    visual.rows.map(row => row.center),
    session.fromIndex,
    draggedCenterY
  )
}

/**
 * 某一行的位移样式。
 *
 * - 被拖行：整行 translate3d 跟随指针的 Y 位移（X 恒为 0）。
 * - 其它行：被拖行从原位移到 targetIndex 时，中间经过的行反方向让出
 *   「被拖行高 + 间隙」的空位（下拖时上方的行上移，上拖时上方的行下移）。
 */
function rowStyle(index: number): CSSProperties | undefined {
  const visual = dragVisual.value
  if (!visual) return undefined
  if (index === visual.fromIndex) {
    return { transform: `translate3d(0, ${visual.offsetY}px, 0)` }
  }
  const dragged = visual.rows[visual.fromIndex]
  if (!dragged) return undefined
  const step = dragged.height + visual.gap
  let shift = 0
  if (visual.targetIndex > visual.fromIndex && index > visual.fromIndex && index <= visual.targetIndex) {
    shift = -step
  } else if (visual.targetIndex < visual.fromIndex && index >= visual.targetIndex && index < visual.fromIndex) {
    shift = step
  }
  return shift === 0 ? undefined : { transform: `translate3d(0, ${shift}px, 0)` }
}

/**
 * 松手：只有真的拖动过且落点变了才写盘。
 *
 * 落盘期间保留拖拽视图（行已让位、被拖行停在松手处），等 store 回来换了顺序再一起清掉，
 * 避免「先弹回原位、下一帧再跳到新位置」的闪动。
 */
async function onHandlePointerUp(event: PointerEvent) {
  const session = dragSession
  if (!session || event.pointerId !== session.pointerId) return
  const visual = dragVisual.value
  const target = visual?.targetIndex ?? session.fromIndex
  // 先摘掉会话：紧接着的 lostpointercapture 不能再把等待落盘的视觉状态清掉。
  dragSession = null
  releasePointer(event.currentTarget, event.pointerId)
  if (!session.active || target === session.fromIndex) {
    dragVisual.value = null
    return
  }
  await moveModule(session.fromIndex, target)
  // 落盘期间若又开始了新的拖拽，别清掉它；否则与本次落盘一起收掉视觉状态。
  if (dragVisual.value === visual) dragVisual.value = null
}

/** 指针被系统取消 / 失去捕获：放弃这次拖拽，不写盘。 */
function onHandlePointerCancel(event: PointerEvent) {
  if (!dragSession || event.pointerId !== dragSession.pointerId) return
  resetDrag()
}

/** 某组件此刻占几格；未启用或没数据时显示占位。 */
function demandOf(definition: FloatingModuleDefinition): number | null {
  if (!modules.moduleEnabled(definition.id, definition.defaultEnabled)) return null
  return currentRuntime.value?.demands[definition.id] ?? null
}

/** 切换组件启用状态；失败时把开关回滚到后端已知状态。 */
async function toggleModule(definition: FloatingModuleDefinition, event: Event) {
  const input = event.target as HTMLInputElement
  try {
    await modules.updateModuleEnabled(definition.id, input.checked)
  } catch {
    input.checked = modules.moduleEnabled(definition.id, definition.defaultEnabled)
  }
}

/** 把 from 位置的组件移动到 to 位置并落盘。 */
async function moveModule(from: number, to: number) {
  const next = reorderIds(orderIds.value, from, to)
  if (next.join() === orderIds.value.join()) return
  try {
    await modules.updateModuleOrder(next, defaultEnabledOf)
  } catch {
    // 写入失败时配置未变，列表自然回到原顺序，无需回滚。
  }
}

/** 键盘排序（拖拽的无障碍替代）：↑/↓ 把这一行上移 / 下移一位。 */
async function onHandleKeydown(index: number, event: KeyboardEvent) {
  if (dragSession) {
    if (event.key === 'Escape') {
      event.preventDefault()
      releasePointer(event.currentTarget, dragSession.pointerId)
      resetDrag()
    }
    return
  }
  const delta = event.key === 'ArrowUp' ? -1 : event.key === 'ArrowDown' ? 1 : 0
  if (!delta) return
  event.preventDefault()
  await moveModule(index, index + delta)
}
</script>

<template>
  <div class="module-catalog">
    <div class="module-catalog__column">
      <section class="ufo-card module-catalog__list" aria-labelledby="module-catalog-title">
        <div class="ufo-card__header">
          <div class="ufo-heading-row">
            <h2 id="module-catalog-title" class="ufo-card__title">悬浮窗组件</h2>
            <SettingsHint text="拖动行尾的手柄排序，焦点在手柄上时也能用上下方向键；齿轮打开该组件自己的设置页。" />
          </div>
          <span class="ufo-card__hint">{{ enabledCount }} / {{ definitions.length }} 已启用</span>
        </div>

        <ul
          ref="listRef"
          class="module-catalog__rows"
          :class="{ 'module-catalog__rows--sorting': dragVisual !== null }"
        >
          <li
            v-for="(definition, index) in definitions"
            :key="definition.id"
            class="module-row"
            :class="{
              'module-row--off': !modules.moduleEnabled(definition.id, definition.defaultEnabled),
              'module-row--dragging': dragVisual?.id === definition.id,
            }"
            :style="rowStyle(index)"
          >
            <span class="module-row__order" aria-hidden="true">
              {{ modules.moduleEnabled(definition.id, definition.defaultEnabled) ? index + 1 : '–' }}
            </span>

            <div class="module-row__copy">
              <span class="module-row__label">{{ definition.label }}</span>
              <span class="module-row__hint">{{ definition.description }}</span>
            </div>

            <span class="module-row__demand">
              {{ demandOf(definition) === null ? '—' : `${demandOf(definition)} 格` }}
            </span>

            <button
              v-if="hasModuleSettings(definition)"
              type="button"
              class="module-row__gear"
              :aria-label="`${definition.label}的设置`"
              :title="`${definition.label}的设置`"
              @click="emit('open-settings', definition.id)"
            >
              <img :src="gearIcon" alt="" class="ufo-mono-icon" aria-hidden="true" />
            </button>

            <BaseSwitch
              :model-value="modules.moduleEnabled(definition.id, definition.defaultEnabled)"
              :aria-label="`启用 ${definition.label}`"
              :title="`启用 ${definition.label}`"
              @change="toggleModule(definition, $event)"
            />

            <button
              type="button"
              class="module-row__handle"
              :aria-label="`拖拽排序 ${definition.label}（或用上下方向键）`"
              @pointerdown="onHandlePointerDown(index, definition, $event)"
              @pointermove="onHandlePointerMove"
              @pointerup="onHandlePointerUp"
              @pointercancel="onHandlePointerCancel"
              @lostpointercapture="onHandlePointerCancel"
              @keydown="onHandleKeydown(index, $event)"
            >
              ⋮⋮
            </button>
          </li>
        </ul>

        <p class="module-catalog__summary" role="status">
          已启用 {{ enabledCount }} 个组件 · 需求 {{ currentRuntime?.windowCells ?? '—' }} 格 · 窗口尺寸随贴边形态变化
        </p>
      </section>

      <!--
        格子大小自成一卡，紧贴组件列表下方：它是**整个悬浮窗**的尺寸基准（同级组件共享一格边长），
        不属于任何一个组件，也不只是预览卡的附属项。预览独占右列。
      -->
      <section class="ufo-card module-catalog__cell-card" aria-labelledby="module-cell-size-title">
        <div class="ufo-card__header">
          <div class="ufo-heading-row">
            <h2 id="module-cell-size-title" class="ufo-card__title">格子大小</h2>
            <SettingsHint
              text="每一格的边长；横条 / 竖条按格数成倍放大，方形与四角保持正方形。拖动时预览实时变化，松手后悬浮窗按新尺寸重新吸附。"
            />
          </div>
          <span class="ufo-card__hint">所有组件共用</span>
        </div>

        <!-- 说明已挂到卡片标题的角标上，这里只剩控件本身：卡片是 grid + gap，不需要再套一层字段壳。 -->
        <div class="module-catalog__cell-size">
          <BaseSlider
            v-model="cellPxInput"
            :min="MIN_CELL_PX"
            :max="MAX_CELL_PX"
            :step="1"
            aria-labelledby="module-cell-size-title"
            :aria-value-text="`${cellPxInput} 像素`"
            @change="commitCellPx"
          />
          <span class="module-catalog__cell-value">{{ cellPxInput }}px</span>
          <BaseButton
            variant="ghost"
            size="sm"
            :disabled="cellPxInput === FLOATING_BASE_CELL_PX"
            title="恢复默认格子大小"
            @click="resetCellPx"
          >
            默认
          </BaseButton>
        </div>
      </section>

      <!-- 版本一行读完，收在左列最下面；右列整块都给预览，它要跟着格子大小实时长缩。 -->
      <AboutPanel />
    </div>

    <div class="module-catalog__column">
      <section class="ufo-card module-catalog__preview" aria-labelledby="module-preview-title">
        <div class="ufo-card__header">
          <h2 id="module-preview-title" class="ufo-card__title">悬浮窗预览</h2>
          <span class="ufo-card__hint">贴边即变形</span>
        </div>

        <FloatingShapePreview
          :snapshot="modules.runtime"
          :definitions="definitions"
          :cell-px="cellPxInput"
        />
      </section>
    </div>

    <!--
      插件管理：压在两列下面的**满宽**卡（`grid-column: 1 / -1`，见 main.css）。
      它排在注册表合并之后，所以它左栏那一点 ●/– 读的就是本卡这一枚开关写的同一个 `enabled`。
    -->
    <PluginManagerCard />
  </div>
</template>
