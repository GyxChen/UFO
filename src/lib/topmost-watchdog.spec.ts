/**
 * 置顶看门狗（`src-tauri/src/topmost.rs`）的护栏。
 *
 * 为什么值得单独一条：悬浮窗驻留时没人再补置顶，样式位一丢就永久停在普通带，
 * 表现是「用久了被别的应用盖住、浏览器全屏时最明显」。这类坏法**单测绿、类型检查绿、只有真机能看见**，
 * 所以把它的几条硬约定钉在源码文本上：
 *
 * 1. 组合根必须起这条线程（漏了 = 兜底根本不存在）；
 * 2. 只在「样式位丢了 / 被别家可见窗压着（不在带的最顶）/ 提示窗次序反了」时抬，绝不每跳无条件 `SetWindowPos`；
 * 3. 抬的时候直接 `SetWindowPos(HWND_TOPMOST)`，不许走 tao 的 `set_always_on_top`（先关再开 = 中间掉出带外）；
 * 4. 左键按着整跳不抬（原生拖拽循环收尾本来就会清位，抬了白抬还可能干扰拖动）；
 * 5. 先悬浮窗、后提示窗，提示窗只在可见时看守；
 * 6. 「被压着」的判定要放过三类窗：隐藏窗 / 自己的附属窗 / 同进程且自己也在带里的窗（提示窗）；
 * 7. label 取自组合根的常量，不在模块里写裸串；
 * 8. 用到的 Win32 能力在 `Cargo.toml` 里开着。
 */

import { describe, expect, it } from 'vitest'
import cargo from '../../src-tauri/Cargo.toml?raw'
import lib from '../../src-tauri/src/lib.rs?raw'
import topmost from '../../src-tauri/src/topmost.rs?raw'

describe('置顶看门狗的护栏', () => {
  it('由组合根起线程，且只编进 Windows 构建', () => {
    expect(lib, 'lib.rs 没有声明 topmost 模块').toMatch(/#\[cfg\(windows\)\]\s*\nmod topmost;/)
    expect(lib, 'setup 里没有起看门狗线程').toMatch(/topmost::spawn\(app\.handle\(\)\.clone\(\)\)/)
  })

  it('每秒一跳', () => {
    expect(topmost).toMatch(/Duration::from_millis\(1000\)/)
  })

  it('只在样式位丢了、被别家可见窗压着或次序反了才抬，绝不每跳无条件抬', () => {
    expect(topmost, '没有读 WS_EX_TOPMOST').toContain('WS_EX_TOPMOST')
    expect(topmost, '没有按样式位判「在不在带里」').toMatch(/fn in_topmost_band/)
    // 「必须最顶」那一路：样式位还在、但被别家的可见窗压着也得抬。
    expect(topmost, '没有判「被别家可见窗压着」').toMatch(/input\.floating_covered/)
    // 抬必须包在判定结果里：两处抬各有一个 if 门。
    expect(topmost.match(/if plan\.raise_\w+ \{/g) ?? [], '抬起的次数与门控对不上').toHaveLength(2)
    expect(topmost.match(/\braise\(hwnd\)/g) ?? [], '出现了门控之外的抬起').toHaveLength(2)
  })

  it('「被压着」的判定放过隐藏窗、自己的附属窗与同进程的置顶窗', () => {
    // 这三类压上来都不算盖住：抬到隐藏窗前面没有可见效果；附属窗 Windows 本来就保持在宿主上面；
    // 提示窗本来就该在悬浮窗上面 —— 不放过的话三扇窗会每跳互相抬。
    for (const kind of ['Hidden', 'Owned', 'OwnTopmost', 'Cover']) {
      expect(topmost, `上溯分类里少了 ${kind}`).toContain(`Above::${kind}`)
    }
  })

  it('直接 SetWindowPos 抬，不走 tao 的先关再开', () => {
    expect(topmost).toMatch(/SetWindowPos\([\s\S]*?Some\(HWND_TOPMOST\)/)
    expect(topmost, '抬的时候必须 SWP_NOACTIVATE（不抢焦点）').toContain('SWP_NOACTIVATE')
    // 只查真正的调用（`.set_always_on_top`）；文档注释里提到这个名字是允许的。
    expect(topmost, '看门狗不许走 tao 的 set_always_on_top（先关再开 = 中间掉出带外）').not.toMatch(
      /\.set_always_on_top/
    )
  })

  it('左键按着整跳不抬', () => {
    expect(topmost, '没读物理左键状态').toContain('is_left_mouse_pressed')
    expect(topmost, '拖拽途中没有被判定直接挡掉').toMatch(
      /if input\.left_button_down \{\s*return TickPlan::default\(\)/
    )
  })

  it('先悬浮窗后提示窗，提示窗只在可见时看守', () => {
    const floating = topmost.indexOf('if plan.raise_floating {')
    const tooltip = topmost.indexOf('if plan.raise_tooltip {')

    expect(floating, '悬浮窗那一路找不到了').toBeGreaterThan(-1)
    expect(tooltip, '提示窗那一路找不到了').toBeGreaterThan(-1)
    expect(floating, '次序反了：提示窗必须后抬，否则会被刚抬上去的悬浮窗压住').toBeLessThan(tooltip)
    expect(topmost, '提示窗不可见时也在看守').toMatch(/input\.tooltip_visible\s*&&/)
  })

  it('label 取自组合根的常量，模块里不写裸串', () => {
    expect(topmost).toContain('use crate::{FLOATING_WINDOW, TOOLTIP_WINDOW};')
    expect(topmost, '模块里写了裸的 "floating"').not.toContain('"floating"')
    expect(topmost, '模块里写了裸的 "tooltip"').not.toContain('"tooltip"')
  })

  it('用到的 Win32 能力在 Cargo.toml 里开着', () => {
    expect(cargo).toContain('Win32_UI_WindowsAndMessaging')
  })
})
