//! 置顶看门狗（外壳，Windows）：把常驻的**悬浮窗**与**提示窗**按需放回 topmost 带。
//!
//! 为什么需要它：`alwaysOnTop` 只在建窗时下发一次（`tauri.conf.json` → tao 的 `WS_EX_TOPMOST`），
//! 而 topmost 只是「带」不是「永远在最上面」——
//!
//! 1. **样式位会丢**：Windows 原生拖拽循环收尾会清掉 `WS_EX_TOPMOST`（本仓库实测：拖过的窗
//!    `Top=False`），前端只在松手贴边那一次补（`src/lib/window.ts` 的 `repinTopmost`），
//!    那一次没补上就永久停在普通带；
//! 2. **前端没人再举手**：悬浮窗驻留时既不 `show()` 也不动，于是永远不再补置顶。
//!
//! 于是「驻留久了被别的应用盖住」是必然的：一个非置顶的全屏浏览器盖不住真在 topmost 带里的窗口，
//! 会被盖住就说明它已经不在带里了。
//!
//! 这里的做法：**每秒只读检查一次，需要才抬**；悬浮窗要在 topmost 带的**最顶**。
//!
//! - 「需要」= 样式位丢了（不在带里），或者在带里却被别家的**可见**窗压着。读一次 `GWL_EXSTYLE`
//!   加一段有界 z 序上溯（实测合计不到 2µs）就够判；绝不每跳无条件抬（那会每跳触发
//!   `WM_WINDOWPOSCHANGED` 与 DWM 重排）。
//! - 上溯时三种窗不算「压着我」：隐藏窗（抬到它前面没有可见效果）、我自己的附属窗（Windows
//!   本来就把它保持在宿主上面）、同进程且自己也在带里的窗（提示窗本来就该在悬浮窗上面）。
//! - 抬的时候直接 `SetWindowPos(hwnd, HWND_TOPMOST, …)`：一次调用、不掉带、不抢焦点，也不动
//!   tao 的内部标志（走 `set_always_on_top` 得先关再开，中间有一瞬间掉出带外）。
//! - 左键按着就整跳不抬：多半正在原生拖拽，循环收尾本来就会清位，抬了白抬还可能干扰拖动。
//! - 提示窗只在**可见**时看守，且次序固定为「先悬浮窗、后提示窗」——提示窗必须留在悬浮窗上面。
//!
//! ⚠️ 代价：悬浮窗因此会压在**别的置顶应用**上面（它们后抬起来就压住我们，我们一秒内抬回去）。
//! 遇到那种自己也在持续重抬的置顶应用，两边会按 1s 的节奏抢次序 —— 这是「必须最顶」的代价，
//! 要退让就把 `floating_covered` 那一路去掉。
//!
//! 线程本身睡 1s 醒来一次，睡着时不占 CPU；整条链路没有任何锁，`panic = "abort"` 下也不 unwrap。

use std::{thread, time::Duration};

use tauri::{AppHandle, Manager, Runtime};
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        GetWindow, GetWindowLongW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, SetWindowPos,
        GWL_EXSTYLE, GW_HWNDPREV, GW_OWNER, HWND_TOPMOST, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, WS_EX_TOPMOST,
    },
};

use crate::{FLOATING_WINDOW, TOOLTIP_WINDOW};

/// 两跳之间的间隔。
///
/// 1s 是「用户察觉不到 + 开销可忽略」的折中：实测读一次样式位约 0.02µs、抬一次约 20µs，
/// 每秒一跳合计不到单核的 0.01%。
const TICK: Duration = Duration::from_millis(1000);

/// z 序上溯的步数上限。
///
/// 上面堆的绝大多数是隐藏窗（输入法、壳层那类）。走满上限还没走到顶就没法证明自己在最顶，
/// 按「被压着」处理、抬一次 —— 抬完自己就在最前了，下一跳要走的步数也就短了。
const MAX_Z_ORDER_WALK: usize = 64;

/// 判定「上面那扇窗是不是我的附属窗」时，owner 链最多走几步（防环）。
const MAX_OWNER_STEPS: usize = 8;

/// 起一条守护线程，进程活多久它就活多久。
pub fn spawn<R: Runtime>(app: AppHandle<R>) {
    thread::spawn(move || {
        let mut floating = HandleSlot::default();
        let mut tooltip = HandleSlot::default();
        loop {
            thread::sleep(TICK);
            tick(&app, &mut floating, &mut tooltip);
        }
    });
}

/// 一扇常驻窗的句柄缓存：窗口建出来之后句柄不再变，没必要每跳都向 Tauri 要一次。
#[derive(Default)]
struct HandleSlot {
    /// 上一次要到的句柄；窗口被销毁后它会失效，靠 `IsWindow` 复检。
    hwnd: Option<HWND>,
}

impl HandleSlot {
    /// 取句柄：缓存里有且窗口还在就直接用，否则向 Tauri 要一次。
    ///
    /// ⚠️ `hwnd()` 是一次主线程往返：主线程忙（比如正在原生拖拽）时这条线程跟着等，
    /// 不会反过来卡住界面。窗口还没建出来就返回 `None`，下一跳再试。
    fn resolve<R: Runtime>(&mut self, app: &AppHandle<R>, label: &str) -> Option<HWND> {
        if let Some(hwnd) = self.hwnd {
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Some(hwnd);
            }
        }
        let window = app.get_webview_window(label)?;
        let hwnd = window.hwnd().ok()?;
        self.hwnd = Some(hwnd);
        Some(hwnd)
    }
}

/// 一跳：读状态 → 纯判定 → 只在需要时抬。
fn tick<R: Runtime>(app: &AppHandle<R>, floating: &mut HandleSlot, tooltip: &mut HandleSlot) {
    let own_pid = std::process::id();
    let floating_hwnd = floating.resolve(app, FLOATING_WINDOW);
    let tooltip_hwnd = tooltip.resolve(app, TOOLTIP_WINDOW);
    let floating_visible = floating_hwnd.is_some_and(is_visible);
    let tooltip_visible = tooltip_hwnd.is_some_and(is_visible);
    let plan = plan_tick(TickInput {
        left_button_down: crate::mouse::is_left_mouse_pressed().unwrap_or(false),
        floating_visible,
        floating_ex_style: floating_hwnd.and_then(read_ex_style),
        floating_covered: floating_visible
            && floating_hwnd.is_some_and(|hwnd| floating_is_covered(hwnd, own_pid)),
        tooltip_visible,
        tooltip_ex_style: tooltip_hwnd.and_then(read_ex_style),
        floating_above_tooltip: tooltip_visible
            && matches!((tooltip_hwnd, floating_hwnd), (Some(tip), Some(float)) if target_is_above(tip, float)),
    });
    // 顺序即次序：悬浮窗先抬，提示窗后抬 —— 提示窗必须留在悬浮窗上面。
    if plan.raise_floating {
        if let Some(hwnd) = floating_hwnd {
            raise(hwnd);
        }
    }
    if plan.raise_tooltip {
        if let Some(hwnd) = tooltip_hwnd {
            raise(hwnd);
        }
    }
}

/// 一跳里读到的全部状态（纯数据，判定与副作用分开，好单测）。
struct TickInput {
    /// 物理左键此刻是否按着：多半正在原生拖拽，整跳不抬。
    left_button_down: bool,
    /// 悬浮窗是否可见（隐藏时不碰它，等它显示出来那一跳再说）。
    floating_visible: bool,
    /// 悬浮窗的 `GWL_EXSTYLE`；`None` = 窗口不存在。
    floating_ex_style: Option<i32>,
    /// 有没有别家的**可见**窗压在悬浮窗上面（= 它不在带的最顶）。
    floating_covered: bool,
    /// 提示窗是否可见（收着的时候不碰它）。
    tooltip_visible: bool,
    /// 提示窗的 `GWL_EXSTYLE`；`None` = 窗口不存在。
    tooltip_ex_style: Option<i32>,
    /// 悬浮窗此刻是否压在提示窗上面（提示窗不可见时无意义，填 `false`）。
    floating_above_tooltip: bool,
}

/// 这一跳该动哪些窗口。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TickPlan {
    /// 把悬浮窗抬回 topmost 带。
    raise_floating: bool,
    /// 把提示窗抬回 topmost 带（顺带压回悬浮窗之上）。
    raise_tooltip: bool,
}

/// 纯判定：按上面读到的状态决定这一跳动不动手。
fn plan_tick(input: TickInput) -> TickPlan {
    if input.left_button_down {
        return TickPlan::default();
    }
    let raise_floating = input.floating_visible
        && match input.floating_ex_style {
            // 窗口没了就别碰。
            None => false,
            // 不在带里（样式位丢了），或者在带里却不是最顶（被别家的可见窗压着）：都要抬回最顶。
            Some(ex_style) => !in_topmost_band(ex_style) || input.floating_covered,
        };
    let raise_tooltip = input.tooltip_visible
        && match input.tooltip_ex_style {
            // 窗口没了就别碰。
            None => false,
            Some(ex_style) => {
                // 样式位丢了要抬；悬浮窗刚被抬上去、或次序本来就反了，也要抬回来保住「提示窗在上」。
                !in_topmost_band(ex_style) || raise_floating || input.floating_above_tooltip
            }
        };
    TickPlan {
        raise_floating,
        raise_tooltip,
    }
}

/// 扩展样式里有没有 `WS_EX_TOPMOST`（= 这扇窗在不在 topmost 带里）。
fn in_topmost_band(ex_style: i32) -> bool {
    ex_style as u32 & WS_EX_TOPMOST.0 != 0
}

/// 有界上溯：从 `start` 往 z 序上方走，看 `target` 在不在它上面。
///
/// 窗口链由调用方喂（真实现用 `GetWindow(GW_HWNDPREV)`），所以不需要真窗口也能单测。
/// 走到带顶还没遇到目标、或者步数用尽，都按「不在上面」处理。
fn walks_to_target<H: Copy + PartialEq>(
    mut next_above: impl FnMut(H) -> Option<H>,
    start: H,
    target: H,
) -> bool {
    let mut current = start;
    for _ in 0..MAX_Z_ORDER_WALK {
        match next_above(current) {
            Some(handle) if handle == target => return true,
            Some(handle) => current = handle,
            None => return false,
        }
    }
    false
}

/// `target` 是否压在 `start` 上面（z 序上溯，带步数上限）。
fn target_is_above(start: HWND, target: HWND) -> bool {
    walks_to_target(
        |current| unsafe { GetWindow(current, GW_HWNDPREV) }.ok(),
        start,
        target,
    )
}

/// 上溯时对一扇窗的分类：决定它算不算「盖住我」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Above {
    /// 隐藏窗：抬到它前面没有任何可见效果，跳过。
    Hidden,
    /// 我的附属窗（菜单、弹出层那类）：Windows 本来就把它保持在宿主上面，抬也压不过去，跳过。
    Owned,
    /// 同进程且自己也在 topmost 带里的窗（提示窗压在悬浮窗上面是正常次序），跳过。
    OwnTopmost,
    /// 别家的可见窗：真正盖住我了。
    Cover,
}

/// 有界上溯：从 `start` 往 z 序上方走，看有没有被分类成 [`Above::Cover`] 的窗。
///
/// 窗口链与分类都由调用方喂（真实现用 `GetWindow(GW_HWNDPREV)` + [`classify_above`]），
/// 所以不需要真窗口也能单测。走到带顶（没有更上面的窗）算「没被压着」；步数用尽还没走到顶
/// 算「被压着」—— 没法证明自己在最顶，就按最顶的要求抬一次。
fn has_cover_above<H: Copy>(
    mut next_above: impl FnMut(H) -> Option<H>,
    mut classify: impl FnMut(H) -> Above,
    start: H,
) -> bool {
    let mut current = start;
    for _ in 0..MAX_Z_ORDER_WALK {
        let Some(above) = next_above(current) else {
            return false;
        };
        if classify(above) == Above::Cover {
            return true;
        }
        current = above;
    }
    true
}

/// `candidate` 是不是 `owner` 的附属窗（owner 链最多走几步，防环）。
fn owned_by(candidate: HWND, owner: HWND) -> bool {
    let mut current = candidate;
    for _ in 0..MAX_OWNER_STEPS {
        let Ok(next) = (unsafe { GetWindow(current, GW_OWNER) }) else {
            return false;
        };
        if next == owner {
            return true;
        }
        current = next;
    }
    false
}

/// 这扇窗属于哪个进程（取不到按 0 算，不会等于自己的 pid）。
fn process_of(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32)) };
    pid
}

/// 压在悬浮窗上面的这扇窗，算不算「盖住它」。
fn classify_above(above: HWND, owner: HWND, own_pid: u32) -> Above {
    if !is_visible(above) {
        return Above::Hidden;
    }
    if owned_by(above, owner) {
        return Above::Owned;
    }
    // 同进程的窗只有「自己也在带里」的那几扇（提示窗）可以压在悬浮窗上面；
    // 同进程的非置顶窗（主窗 / 面板窗）压上来，说明悬浮窗其实已经掉出带外，必须抬。
    if process_of(above) == own_pid && in_topmost_band(unsafe { GetWindowLongW(above, GWL_EXSTYLE) }) {
        return Above::OwnTopmost;
    }
    Above::Cover
}

/// 悬浮窗此刻是不是被别家的可见窗压着（= 不在 topmost 带的最顶）。
fn floating_is_covered(hwnd: HWND, own_pid: u32) -> bool {
    has_cover_above(
        |current| unsafe { GetWindow(current, GW_HWNDPREV) }.ok(),
        |above| classify_above(above, hwnd, own_pid),
        hwnd,
    )
}

/// 这扇窗此刻的扩展样式；窗口已经不在了就返回 `None`。
fn read_ex_style(hwnd: HWND) -> Option<i32> {
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }
    Some(unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) })
}

/// 这扇窗此刻是否可见。
fn is_visible(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

/// 把自己插回 topmost 带的最前；返回是否真的抬成功。
///
/// 标志位与 tao 自己对 `always_on_top` 下发的那一套一致（`SWP_ASYNCWINDOWPOS` 把请求投递给窗口
/// 自己的线程，看门狗线程因此绝不会被界面线程卡住），外加 `SWP_NOACTIVATE` 不抢焦点。
fn raise(hwnd: HWND) -> bool {
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
        .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 带 `WS_EX_TOPMOST` 的扩展样式（再混几个无关位，确认真的是按位判）。
    fn topmost() -> i32 {
        (WS_EX_TOPMOST.0 | 0x0000_0080) as i32
    }

    /// 不带 `WS_EX_TOPMOST` 的扩展样式。
    fn plain() -> i32 {
        0x0000_0080
    }

    fn input() -> TickInput {
        TickInput {
            left_button_down: false,
            floating_visible: true,
            floating_ex_style: Some(topmost()),
            floating_covered: false,
            tooltip_visible: false,
            tooltip_ex_style: None,
            floating_above_tooltip: false,
        }
    }

    #[test]
    fn only_the_topmost_bit_counts_as_in_band() {
        assert!(in_topmost_band(topmost()));
        assert!(!in_topmost_band(plain()));
        assert!(!in_topmost_band(0));
    }

    #[test]
    fn a_window_sitting_in_the_band_is_left_alone() {
        // 已经在带里、提示窗又收着：这一跳什么都不做（只读检查不产生任何窗口操作）。
        assert_eq!(plan_tick(input()), TickPlan::default());
    }

    #[test]
    fn a_window_that_lost_the_bit_is_raised() {
        let plan = plan_tick(TickInput {
            floating_ex_style: Some(plain()),
            ..input()
        });
        assert!(plan.raise_floating);
        assert!(!plan.raise_tooltip);
    }

    #[test]
    fn a_missing_window_is_skipped() {
        let plan = plan_tick(TickInput {
            floating_ex_style: None,
            tooltip_visible: true,
            tooltip_ex_style: None,
            ..input()
        });
        assert_eq!(plan, TickPlan::default());
    }

    #[test]
    fn a_drag_in_progress_freezes_the_whole_tick() {
        // 左键按着：样式位丢了、被压着也不抬 —— 原生循环收尾本来就会清位，抬了白抬还可能干扰拖动。
        let plan = plan_tick(TickInput {
            left_button_down: true,
            floating_visible: true,
            floating_ex_style: Some(plain()),
            floating_covered: true,
            tooltip_visible: true,
            tooltip_ex_style: Some(plain()),
            floating_above_tooltip: true,
        });
        assert_eq!(plan, TickPlan::default());
    }

    #[test]
    fn a_floating_window_buried_under_a_foreign_window_is_raised() {
        // 样式位还在（人在带里），但被别家的可见窗压着：必须抬回最顶。
        let plan = plan_tick(TickInput {
            floating_covered: true,
            ..input()
        });
        assert!(plan.raise_floating);
    }

    #[test]
    fn a_hidden_floating_window_is_left_alone() {
        // 隐藏时不碰它（抬一个看不见的窗没有意义），等它显示出来那一跳再判。
        let plan = plan_tick(TickInput {
            floating_visible: false,
            floating_ex_style: Some(plain()),
            floating_covered: true,
            ..input()
        });
        assert!(!plan.raise_floating);
    }

    #[test]
    fn a_hidden_tooltip_is_never_touched() {
        let plan = plan_tick(TickInput {
            tooltip_visible: false,
            tooltip_ex_style: Some(plain()),
            floating_above_tooltip: true,
            ..input()
        });
        assert!(!plan.raise_tooltip);
    }

    #[test]
    fn raising_the_floating_window_also_raises_a_visible_tooltip() {
        // 悬浮窗一抬就到带的最前，会压到提示窗头上 —— 同一跳里必须把提示窗再抬回来。
        let plan = plan_tick(TickInput {
            floating_ex_style: Some(plain()),
            tooltip_visible: true,
            tooltip_ex_style: Some(topmost()),
            ..input()
        });
        assert!(plan.raise_floating);
        assert!(plan.raise_tooltip);
    }

    #[test]
    fn a_tooltip_buried_under_the_floating_window_is_raised_back() {
        // 两扇都在带里，但次序反了（悬浮窗在提示窗上面）：只抬提示窗。
        let plan = plan_tick(TickInput {
            tooltip_visible: true,
            tooltip_ex_style: Some(topmost()),
            floating_above_tooltip: true,
            ..input()
        });
        assert!(!plan.raise_floating);
        assert!(plan.raise_tooltip);
    }

    #[test]
    fn the_z_walk_finds_a_target_above() {
        // 链：3 → 2 → 1（1 在最顶）。从 3 往上找 1：它在上面。
        let next = |current: u32| match current {
            3 => Some(2),
            2 => Some(1),
            _ => None,
        };
        assert!(walks_to_target(next, 3, 1));
        assert!(!walks_to_target(next, 1, 3));
        assert!(!walks_to_target(next, 3, 3), "自己不算压在自己上面");
    }

    #[test]
    fn the_z_walk_gives_up_after_the_step_budget() {
        // 一条永远走不到头的链：步数用尽就按「不在上面」处理，不去和别的置顶窗抢。
        let next = |current: u32| Some(current + 1);
        assert!(!walks_to_target(next, 0, u32::MAX));
    }

    #[test]
    fn the_cover_walk_reports_a_visible_foreign_window() {
        // 链：3 → 2 → 1（1 在最顶），2 是别家的可见窗。
        let next = |current: u32| match current {
            3 => Some(2),
            2 => Some(1),
            _ => None,
        };
        let classify = |handle: u32| if handle == 2 { Above::Cover } else { Above::Hidden };
        assert!(has_cover_above(next, classify, 3));
    }

    #[test]
    fn the_cover_walk_skips_hidden_owned_and_own_topmost_windows() {
        // 上面只有隐藏窗 / 我的附属窗 / 提示窗：都不算盖住我，这一跳不抬。
        let next = |current: u32| match current {
            3 => Some(2),
            2 => Some(1),
            _ => None,
        };
        let classify = |handle: u32| match handle {
            2 => Above::Hidden,
            1 => Above::Owned,
            _ => Above::OwnTopmost,
        };
        assert!(!has_cover_above(next, classify, 3));
    }

    #[test]
    fn the_cover_walk_stops_at_the_top_of_the_band() {
        // 上面已经没有窗：没被压着。
        assert!(!has_cover_above(|_| None, |_| Above::Cover, 7));
    }

    #[test]
    fn the_cover_walk_treats_an_unfinished_walk_as_covered() {
        // 一条永远走不到头的链：没法证明自己在最顶，按「被压着」处理（抬一次就到底了）。
        let next = |current: u32| Some(current + 1);
        assert!(has_cover_above(next, |_| Above::Hidden, 0));
    }
}
