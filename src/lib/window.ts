import { getAllWindows, getCurrentWindow, type Window as TauriWindow } from '@tauri-apps/api/window'

/** 显示并聚焦主窗口。 */
export async function showMainWindow() {
  const main = (await getAllWindows()).find(({ label }) => label === 'main')
  if (!main) {
    return
  }

  await main.unminimize()
  await main.show()
  await main.setFocus()
}

/** 隐藏主窗口（关闭按钮走托盘隐藏，不退出进程）。 */
export async function hideMainWindow() {
  const main = (await getAllWindows()).find(({ label }) => label === 'main')
  if (!main) {
    return
  }
  await main.hide()
}

/** 开始拖拽当前窗口（自绘标题栏用）。 */
export async function startCurrentWindowDrag() {
  await getCurrentWindow().startDragging()
}

/**
 * 把窗口重新插回 topmost 带的最前（补置顶）。
 *
 * ⚠️ 必须先关再开：`SetWindowPos(HWND_TOPMOST)` 只在 `ALWAYS_ON_TOP` 标志**发生变化**时才下发（tao
 * `WindowState::apply_diff` 里 diff 为空直接 return），而它从建窗起恒为 true，单发「开」是空操作。
 * ⚠️ 不许拿 `isAlwaysOnTop()` 当门控：它读的就是那个内部标志，带上次序丢了它照样报 true，一当门这里就成死代码。
 * 除这条以外没有任何窗口操作会重排 z 序（`show()` 只是 ShowWindow，尺寸与位置更新全带 `SWP_NOZORDER`），
 * 所以别的置顶窗一旦冒出来就永远压在这扇窗上面 —— 每次「弹出」都得自己补一次。
 * 返回的 promise 永不 reject：补置顶失败不该拖垮调用方后面的窗口操作。
 *
 * 兜底在 Rust 侧：`src-tauri/src/topmost.rs` 的看门狗每秒只读检查一次，样式位丢了、或被别家的置顶窗
 * 压住了，就自己抬回带的最顶。也就是说这里哪怕漏补、甚至「关」那一下成功了「开」那一下没落下去，
 * 最迟一秒也会被补上。
 */
export function repinTopmost(win: TauriWindow): Promise<void> {
  return win
    .setAlwaysOnTop(false)
    .then(() => win.setAlwaysOnTop(true))
    .catch(error => console.warn('failed to restore always-on-top', error))
}
