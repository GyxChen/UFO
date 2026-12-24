import { describe, expect, it, vi } from 'vitest'
import {
  ABS_MAX_CELLS,
  ABS_MIN_CELLS,
  FLOATING_BASE_CELL_PX,
  MIN_CELL_PX,
} from './floating-layout'
import {
  activateModules,
  allocatedCells,
  applyModuleOrder,
  configCellPx,
  dropIndexForPointer,
  enabledModuleDefinitions,
  isModuleEnabled,
  moduleCellShares,
  orderedModuleDefinitions,
  resolveWindowCells,
  type FloatingModuleConfig,
  type FloatingModuleDefinition,
} from './floating-modules'

const config: FloatingModuleConfig = {
  schema_version: 1,
  revision: 3,
  modules: [
    { id: 'agent-status', enabled: true, order: 0 },
    { id: 'future-mod', enabled: false, order: 1 },
  ],
  module_settings: {},
}

const definitions: FloatingModuleDefinition[] = [
  {
    id: 'agent-status',
    label: 'Agent 状态灯',
    description: '会话指示灯',
    version: 1,
    defaultEnabled: true,
    supportedLayouts: ['square', 'corner', 'horizontal', 'vertical'],
    component: {} as never,
  },
  {
    id: 'future-mod',
    label: 'Future',
    description: '占位模块',
    version: 1,
    defaultEnabled: false,
    supportedLayouts: ['square', 'corner', 'horizontal', 'vertical'],
    component: {} as never,
  },
]

describe('floating module helpers', () => {
  it('isModuleEnabled returns true for enabled module', () => {
    expect(isModuleEnabled(config, 'agent-status')).toBe(true)
  })

  it('isModuleEnabled returns false for disabled module', () => {
    expect(isModuleEnabled(config, 'future-mod')).toBe(false)
  })

  it('isModuleEnabled falls back to the definition default when config has no entry', () => {
    // 新增模块还没写进配置时：按定义里的默认值决定，不算被关掉。
    expect(isModuleEnabled(config, 'brand-new')).toBe(false)
    expect(isModuleEnabled(config, 'brand-new', true)).toBe(true)
    expect(isModuleEnabled(null, 'agent-status', true)).toBe(true)
  })

  it('enabledModuleDefinitions filters to enabled modules', () => {
    const result = enabledModuleDefinitions(config, definitions)
    expect(result).toHaveLength(1)
    expect(result[0].id).toBe('agent-status')
  })

  it('enabledModuleDefinitions sorts by config order', () => {
    const bothEnabled: FloatingModuleConfig = {
      ...config,
      modules: [
        { id: 'agent-status', enabled: true, order: 1 },
        { id: 'future-mod', enabled: true, order: 0 },
      ],
    }
    const result = enabledModuleDefinitions(bothEnabled, definitions)
    expect(result[0].id).toBe('future-mod')
    expect(result[1].id).toBe('agent-status')
  })

  it('enabledModuleDefinitions keeps default-enabled modules for a null config', () => {
    // 配置还没到手时按定义默认值挂载，避免悬浮窗白屏。
    const result = enabledModuleDefinitions(null, definitions)
    expect(result.map(definition => definition.id)).toEqual(['agent-status'])
  })

  it('enabledModuleDefinitions drops modules that do not support the layout', () => {
    const portraitOnly: FloatingModuleDefinition[] = [
      { ...definitions[0] },
      { ...definitions[1], id: 'vertical-only', defaultEnabled: true, supportedLayouts: ['vertical'] },
    ]
    expect(enabledModuleDefinitions(config, portraitOnly, 'vertical').map(item => item.id)).toEqual([
      'agent-status',
      'vertical-only',
    ])
    expect(enabledModuleDefinitions(config, portraitOnly, 'horizontal').map(item => item.id)).toEqual(['agent-status'])
  })

  it('enabledModuleDefinitions uses alphabetical for equal order', () => {
    const sameOrder: FloatingModuleConfig = {
      ...config,
      modules: [
        { id: 'agent-status', enabled: true, order: 0 },
        { id: 'aaa-mod', enabled: true, order: 0 },
      ],
    }
    const defs: FloatingModuleDefinition[] = [
      { ...definitions[0] },
      {
        id: 'aaa-mod',
        label: 'AAA',
        description: '同序模块',
        version: 1,
        defaultEnabled: true,
        supportedLayouts: ['square'],
        component: {} as never,
      },
    ]
    const result = enabledModuleDefinitions(sameOrder, defs)
    expect(result[0].id).toBe('aaa-mod')
    expect(result[1].id).toBe('agent-status')
  })
})

describe('floating window cell aggregation', () => {
  it('keeps a single module at its own demand', () => {
    expect(resolveWindowCells([4], 8)).toBe(4)
    expect(resolveWindowCells([6], 8)).toBe(6)
  })

  it('floors the window at one cell and caps it at the layout max', () => {
    expect(resolveWindowCells([], 8)).toBe(ABS_MIN_CELLS)
    expect(resolveWindowCells([0], 8)).toBe(ABS_MIN_CELLS)
    // 需求超过上限时夹到上限（配置上限 3 → 3，不再被抬到旧默认容量）。
    expect(resolveWindowCells([4], 3)).toBe(3)
    expect(resolveWindowCells([9, 9], 16)).toBe(ABS_MAX_CELLS)
  })

  it('sums the demands of peer modules', () => {
    // 两个同级模块共享窗口：需求相加，各自按比例分到空间。
    expect(resolveWindowCells([4, 2], 8)).toBe(6)
    expect(resolveWindowCells([2, 2, 2], 8)).toBe(6)
  })

  it('treats non-finite or negative demands as one cell', () => {
    // NaN 与负数都按 1 格算：NaN + 3 = 4、四个 -5 = 4。
    expect(resolveWindowCells([Number.NaN, 3], 8)).toBe(4)
    expect(resolveWindowCells([-5, -5, -5, -5], 8)).toBe(4)
  })

  it('derives integer shares that match the demands', () => {
    expect(moduleCellShares([4, 2])).toEqual([4, 2])
    expect(moduleCellShares([0, 1.9, Number.NaN])).toEqual([1, 1, 1])
  })

  it('splits the window between modules proportionally, never below one cell', () => {
    const shares = moduleCellShares([4, 2])
    // 6 格按 4:2 切 → 4 格 + 2 格。
    expect(allocatedCells(6, shares, 0)).toBe(4)
    expect(allocatedCells(6, shares, 1)).toBe(2)
    // 窗口被上限压小时仍然至少 1 格，不让模块消失。
    expect(allocatedCells(4, moduleCellShares([8, 8, 8]), 2)).toBe(1)
    // 没有任何权重信息时退回「整个窗口都给它」。
    expect(allocatedCells(5, [], 0)).toBe(5)
  })
})

/**
 * 模块生命周期：外壳只遍历注册表调用 `activate`，因此新增组件不需要改任何外壳文件。
 * 这里锁三件事：按注册表顺序启动、清理按逆序执行、单个模块抛错不影响其它模块。
 */
describe('activateModules', () => {
  const definition = (id: string, activate?: FloatingModuleDefinition['activate']) =>
    ({
      id,
      label: id,
      description: '',
      version: 1,
      defaultEnabled: true,
      supportedLayouts: ['square'],
      component: { render: () => null },
      activate,
    }) as FloatingModuleDefinition

  it('activates every module in registry order and disposes in reverse', () => {
    const calls: string[] = []
    const stop = activateModules([
      definition('first', () => {
        calls.push('start:first')
        return () => calls.push('stop:first')
      }),
      definition('second', () => {
        calls.push('start:second')
        return () => calls.push('stop:second')
      }),
    ])

    expect(calls).toEqual(['start:first', 'start:second'])
    stop()
    expect(calls).toEqual(['start:first', 'start:second', 'stop:second', 'stop:first'])
  })

  it('falls back to the default cell size when the config has none', () => {
    // `cell_px` 是可选的：旧配置文件 / 测试夹具里都可能没有这个键。
    expect(configCellPx(null)).toBe(FLOATING_BASE_CELL_PX)
    expect(configCellPx({ ...config, cell_px: undefined })).toBe(FLOATING_BASE_CELL_PX)
  })

  it('reads and clamps the configured cell size', () => {
    expect(configCellPx({ ...config, cell_px: 64 })).toBe(64)
    expect(configCellPx({ ...config, cell_px: 0 })).toBe(MIN_CELL_PX)
  })

  it('keeps going when a module throws on activate or dispose', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const stop = activateModules([
      definition('broken', () => {
        throw new Error('nope')
      }),
      definition('ok', () => () => {
        throw new Error('dispose nope')
      }),
    ])

    expect(() => stop()).not.toThrow()
    expect(warn).toHaveBeenCalledTimes(2)
    warn.mockRestore()
  })
})

describe('组件排序的纯函数', () => {
  /** 造一条最小定义：排序只读 id / defaultEnabled。 */
  function definition(id: string, defaultEnabled = false): FloatingModuleDefinition {
    return {
      id,
      label: id,
      description: '',
      version: 1,
      defaultEnabled,
      supportedLayouts: ['square'],
      component: {} as never,
    }
  }

  it('dragging a row across another row midpoint changes its final index', () => {
    // 三行中心分别在 10 / 30 / 50：被拖行自己的中线不参与比较。
    const centers = [10, 30, 50]
    expect(dropIndexForPointer(centers, 0, 5)).toBe(0)
    expect(dropIndexForPointer(centers, 0, 31)).toBe(1)
    expect(dropIndexForPointer(centers, 0, 49)).toBe(1)
    expect(dropIndexForPointer(centers, 0, 60)).toBe(2)
    expect(dropIndexForPointer(centers, 2, 25)).toBe(1)
    expect(dropIndexForPointer(centers, 2, 5)).toBe(0)
    // 指针拖出列表上下界时夹在首尾，空列表不崩。
    expect(dropIndexForPointer(centers, 1, -100)).toBe(0)
    expect(dropIndexForPointer(centers, 1, 999)).toBe(2)
    expect(dropIndexForPointer([], 0, 10)).toBe(0)
  })

  it('materializes a missing plugin entry with its default enabled state', () => {
    const next = applyModuleOrder(
      [
        { id: 'agent-status', enabled: true, order: 0 },
        { id: 'legacy-module', enabled: false, order: 1 },
      ],
      ['usage-board', 'agent-status', 'quiet-module'],
      id => id !== 'quiet-module'
    )

    // 已有条目只改 order；缺的插件补 enabled（按定义默认值）；卸载残留保持相对顺序排在后面。
    expect(next).toEqual([
      { id: 'agent-status', enabled: true, order: 1 },
      { id: 'legacy-module', enabled: false, order: 4 },
      { id: 'usage-board', enabled: true, order: 0 },
      { id: 'quiet-module', enabled: false, order: 2 },
    ])
    // 写回后的排序读出来就是用户拖出来的先后（插件在前），残留条目不影响列表。
    const config: FloatingModuleConfig = {
      schema_version: 1,
      revision: 1,
      modules: next,
      module_settings: {},
    }
    const ordered = orderedModuleDefinitions(config, [
      definition('agent-status', true),
      definition('usage-board', true),
      definition('quiet-module'),
    ])
    expect(ordered.map(item => item.id)).toEqual(['usage-board', 'agent-status', 'quiet-module'])
  })

  it('keeps existing plugin entries untouched and never duplicates them', () => {
    const next = applyModuleOrder(
      [
        { id: 'agent-status', enabled: true, order: 0 },
        { id: 'usage-board', enabled: false, order: 1 },
      ],
      ['usage-board', 'agent-status'],
      () => true
    )

    // 插件原本被用户关掉：拖动不能顺手把它打开。
    expect(next).toEqual([
      { id: 'agent-status', enabled: true, order: 1 },
      { id: 'usage-board', enabled: false, order: 0 },
    ])
  })
})
