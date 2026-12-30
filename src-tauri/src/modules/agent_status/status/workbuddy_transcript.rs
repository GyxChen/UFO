//! WorkBuddy 的「等用户作答」补漏：读会话 transcript（JSONL），只认提问类工具调用。
//!
//! ## 为什么需要它
//!
//! WorkBuddy 桌面端（5.13.4）在 `AskUserQuestion` 弹窗等人回答期间**不派发任何 settings hook**：
//! 引擎的 `requestHostPermission` / `requestSessionAskUserQuestion` 只走 SDK hooks
//! （`sdkHooksManager`），`Notification` 也只在没有 ask handler 的兜底分支才调；实测日志里
//! 10 秒的 pending 窗口内 `HookExecutor` 零 spawn，唯一一条 hook 是作答之后的 `Stop`。
//! 所以 hook 侧永远收不到「它在等我回答」，灯一直是绿的。
//!
//! 但会话 transcript 里有：弹窗出现后约 20ms 就写入提问工具的 `function_call` 行，
//! 用户作答 / 跳过后再写入同 `callId` 的 `function_call_result` 行（实测两轮：状态机进入
//! `pending` 与 `function_call` 的时间差 18ms / 27ms）。这个文件是会话存档（与 Claude 的
//! transcript、Codex 的 rollout 同类），按会话分文件、只追加、带 `callId` 配对，比读
//! `sdk/conversations/*.log` 那种带日期目录、可被关掉的调试日志干净得多。
//!
//! ## 边界（与 hook 的分工）
//!
//! - **只认提问类工具**（[`QUESTION_TOOLS`]）：普通工具调用同样「有 call 没 result」（长跑
//!   Bash 一跑几分钟），不能据此判等人。
//! - **只补两条灯态**：提问 `function_call` 没有配对 result → `WaitingForUser`；
//!   配对 result 到达 → `Running`（把黄灯放回绿）。其余生命周期（Stop / SessionEnd /
//!   子代理 / 错误）全由 hook 驱动，这里一概不碰。
//! - **播种不产事件**：首次登记时把文件已有内容读一遍，只为拿到「末尾是否有未闭合的提问」，
//!   不会把历史会话复读成灯色动画（与 `codex_rollout` 同一纪律）。
//! - **与 hook 同步去抖基线**：hook 事件改灯（比如作答后的 `PreToolUse`）会把基线同步过来，
//!   免得 result 行到达时再补一条重复的 `Running`；子代理 hook 事件不参与同步（它们不改主线程灯）。
//! - 登记入口是 hook payload 的 `transcript_path`（`apply_status_event` 里调用 [`observe`]），
//!   不扫目录、不猜路径；只接受 `.jsonl` 后缀。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::lines::LineCursor;
use super::model::{now_ms, AgentEvent, AgentEventKind, Provider, SCHEMA_VERSION};

/// 会被 WorkBuddy 当作「停下来问用户」的工具名。
///
/// `AskUserQuestion` 是选择框提问（实测）；`ExitPlanMode` 是计划审批（同走审批弹窗，
/// 批准前同样在等人）；`AskUserForStructuredInput` 是结构化输入工具。三者都只在提问期间
/// 存在「有 call 没 result」的窗口，普通工具不在此列。
const QUESTION_TOOLS: [&str; 3] = [
    "AskUserQuestion",
    "ExitPlanMode",
    "AskUserForStructuredInput",
];

/// 单行 transcript 的解析结果：只区分「提问调用」与「任意结果」。
enum TranscriptLine {
    /// 一条提问类工具的 `function_call`（携带 `callId`）。
    QuestionCall(String),
    /// 一条 `function_call_result`（携带 `callId`，配对用）。
    Result(String),
    /// 其它行（普通工具调用、消息、推理…）一律忽略。
    Other,
}

/// 被巡检的一个会话 transcript。
struct WatchedTranscript {
    /// 会话 id（内核 key 的另一半）。
    session_id: String,
    /// transcript 绝对路径（来自 hook payload 的 `transcript_path`）。
    path: PathBuf,
    /// 增量行读取（与 Claude transcript / Codex rollout 共用同一套游标语义）。
    lines: LineCursor,
    /// 当前未闭合的提问调用 id（有 `function_call`、还没有配对的 result）。
    pending_call: Option<String>,
    /// 最近一次推给内核（或由 hook 同步过来）的灯态：只在变化时产出事件。
    last_kind: Option<AgentEventKind>,
}

/// WorkBuddy transcript 巡检器：monitor 线程独占，无需加锁。
#[derive(Default)]
pub(crate) struct WorkbuddyTranscriptWatcher {
    /// 内核 key（`workbuddy:<session_id>`）→ 巡检状态。
    sessions: HashMap<String, WatchedTranscript>,
}

impl WorkbuddyTranscriptWatcher {
    /// 创建一个空的巡检器。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 登记一个会话的 transcript；已登记或路径不是 `.jsonl` 时忽略。
    ///
    /// 首次登记会播种：把已有内容读一遍，只为了还原「末尾是否有未闭合的提问调用」，
    /// **不产出任何事件**（否则 UFO 一启动就会把当天所有历史提问复读一遍）。
    pub(crate) fn observe(&mut self, key: &str, session_id: &str, path: &Path) {
        if self.sessions.contains_key(key) {
            return;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            return;
        }
        let mut watched = WatchedTranscript {
            session_id: session_id.to_string(),
            path: path.to_path_buf(),
            lines: LineCursor::new(),
            pending_call: None,
            last_kind: None,
        };
        let mut pending_call: Option<String> = None;
        watched.lines.read_appended(path, |line| {
            match parse_line(line) {
                TranscriptLine::QuestionCall(call_id) => pending_call = Some(call_id),
                TranscriptLine::Result(call_id) => {
                    if pending_call.as_deref() == Some(call_id.as_str()) {
                        pending_call = None;
                    }
                }
                TranscriptLine::Other => {}
            }
        });
        watched.pending_call = pending_call;
        self.sessions.insert(key.to_string(), watched);
    }

    /// 每轮调用：增量读取所有已登记 transcript 的新增行，产出等待 / 恢复两条灯态。
    pub(crate) fn poll(&mut self) -> Vec<AgentEvent> {
        let now = now_ms();
        let mut events = Vec::new();
        for watched in self.sessions.values_mut() {
            let mut pending = watched.pending_call.clone();
            let mut opened: Vec<String> = Vec::new();
            let mut closed: Vec<String> = Vec::new();
            let path = watched.path.clone();
            watched.lines.read_appended(&path, |line| {
                match parse_line(line) {
                    TranscriptLine::QuestionCall(call_id) => {
                        pending = Some(call_id.clone());
                        opened.push(call_id);
                    }
                    TranscriptLine::Result(call_id) => {
                        // 只认当前未闭合那个提问的结果；别的 result 行与我们无关。
                        if pending.as_deref() == Some(call_id.as_str()) {
                            pending = None;
                            closed.push(call_id);
                        }
                    }
                    TranscriptLine::Other => {}
                }
            });
            watched.pending_call = pending;

            for call_id in opened {
                // 文件被截断重读时同一条 call 可能再出现一次：基线已是等待态就跳过。
                if watched.last_kind == Some(AgentEventKind::WaitingForUser) {
                    continue;
                }
                watched.last_kind = Some(AgentEventKind::WaitingForUser);
                events.push(watched.event(
                    AgentEventKind::WaitingForUser,
                    "question_pending",
                    format!("workbuddy-question-open-{}", sanitize_id(&call_id)),
                    now,
                ));
            }
            for call_id in closed {
                // 作答后 hook 的 `PreToolUse` 往往先到并把基线同步成 Running；
                // 基线已经不是等待态就不再补一条重复的绿。
                if watched.last_kind != Some(AgentEventKind::WaitingForUser) {
                    continue;
                }
                watched.last_kind = Some(AgentEventKind::Running);
                events.push(watched.event(
                    AgentEventKind::Running,
                    "question_resolved",
                    format!("workbuddy-question-close-{}", sanitize_id(&call_id)),
                    now,
                ));
            }
        }
        events
    }

    /// hook 事件改了这盏灯 —— 把去抖基线同步过来（与 `codex_rollout::note_light` 同一目的）。
    ///
    /// 子代理事件不改主线程灯，直接忽略；主线程的终态（一轮结束 / 会话结束 / 出错）
    /// 顺手清掉未闭合的提问，避免 result 行丢失时一直记着旧 pending。
    pub(crate) fn note_light(&mut self, key: &str, kind: AgentEventKind, from_subagent: bool) {
        let Some(watched) = self.sessions.get_mut(key) else {
            return;
        };
        if from_subagent {
            return;
        }
        watched.last_kind = Some(kind);
        if matches!(
            kind,
            AgentEventKind::TurnFinished | AgentEventKind::SessionFinished | AgentEventKind::Failed
        ) {
            watched.pending_call = None;
        }
    }

    /// 丢弃已不存在的会话（由 monitor 在清理后调用）。
    pub(crate) fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&str) -> bool,
    {
        self.sessions.retain(|key, _| keep(key));
    }
}

impl WatchedTranscript {
    /// 组装一条内核事件：只带会话 id、灯态与 transcript 路径，其余字段留空。
    fn event(
        &self,
        kind: AgentEventKind,
        name: &str,
        event_id: String,
        received_at_ms: i64,
    ) -> AgentEvent {
        AgentEvent {
            schema_version: SCHEMA_VERSION,
            event_id: event_id.clone(),
            // 与 Codex rollout 同口径：事件 id 是自己拼的确定性串（已过 `sanitize_id`），
            // 没有 inbox 文件可当贯穿 id，直接复用它。
            trace_id: Some(event_id),
            provider: Provider::Workbuddy,
            session_id: self.session_id.clone(),
            kind,
            event: name.to_string(),
            sequence: None,
            occurred_at_ms: None,
            received_at_ms,
            pid: None,
            error_code: None,
            outcome: None,
            notification_type: None,
            // endpoint 由 hook 事件带进来；这里不重复解析配置。
            base_url: None,
            prompt: None,
            transcript_path: Some(self.path.to_string_lossy().to_string()),
            waiting_reason: None,
            agent_id: None,
            tokens: None,
        }
    }
}

/// 解析一行 transcript：只挑出提问类工具的调用与任意结果行，其余一律 `Other`。
///
/// 先做一次廉价的字节预筛再进 `serde_json`：transcript 里绝大多数行是消息正文与工具参数，
/// 整行反序列化没必要（与 `compat::codex::cares` 的预筛同一思路）。
fn parse_line(line: &[u8]) -> TranscriptLine {
    if !might_be_question(line) {
        return TranscriptLine::Other;
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return TranscriptLine::Other;
    };
    let kind = value.get("type").and_then(Value::as_str).unwrap_or_default();
    let call_id = value
        .get("callId")
        .and_then(Value::as_str)
        .or_else(|| value.get("call_id").and_then(Value::as_str));
    match kind {
        "function_call" => {
            let name = value.get("name").and_then(Value::as_str).unwrap_or_default();
            if QUESTION_TOOLS.contains(&name) {
                if let Some(call_id) = call_id {
                    if !call_id.is_empty() {
                        return TranscriptLine::QuestionCall(call_id.to_string());
                    }
                }
            }
            TranscriptLine::Other
        }
        "function_call_result" => match call_id {
            Some(call_id) if !call_id.is_empty() => TranscriptLine::Result(call_id.to_string()),
            _ => TranscriptLine::Other,
        },
        _ => TranscriptLine::Other,
    }
}

/// 字节级预筛：只有同时出现 `"function_call` 与某个提问工具名才值得解析 JSON。
fn might_be_question(line: &[u8]) -> bool {
    if !contains_bytes(line, b"\"function_call") {
        return false;
    }
    QUESTION_TOOLS
        .iter()
        .any(|tool| contains_bytes(line, tool.as_bytes()))
}

/// 在字节切片里找一段子串（不依赖额外 crate）。
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// 把平台给的 `callId` 收敛成可安全拼进 `event_id` / `trace_id` 的形态：
/// 只留 ASCII 字母数字与 `-` / `_`，其余替换成 `_`，并截到 80 字符。
///
/// `callId` 来自 transcript 文件（平台生成，但格式不受我们控制），而 `trace_id` 会进日志、
/// `event_id` 会进内核去重键 —— 不保留原始形态是基本纪律（虽然这里不拼文件路径）。
fn sanitize_id(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(80)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::agent_status::status::test_support::TempDir;
    use crate::modules::agent_status::status::{SessionPhase, StatusRegistry};
    use std::fs::OpenOptions;
    use std::io::Write;

    /// 追加写一行到 transcript（模拟引擎的追加写盘）。
    fn append_line(path: &Path, line: &str) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open transcript");
        file.write_all(line.as_bytes()).expect("append line");
        file.write_all(b"\n").expect("append newline");
    }

    /// 造一行 `function_call`。
    fn call_line(name: &str, call_id: &str) -> String {
        format!(
            r#"{{"id":"row-{call_id}","timestamp":1798615322545,"type":"function_call","callId":"{call_id}","name":"{name}","arguments":"{{}}"}}"#
        )
    }

    /// 造一行 `function_call_result`。
    fn result_line(name: &str, call_id: &str) -> String {
        format!(
            r#"{{"id":"row2-{call_id}","timestamp":1798615333059,"type":"function_call_result","callId":"{call_id}","name":"{name}","status":"completed"}}"#
        )
    }

    /// 造一条普通工具调用行（非提问类）。
    fn ordinary_call_line(name: &str, call_id: &str) -> String {
        call_line(name, call_id)
    }

    #[test]
    fn question_call_emits_waiting_and_result_emits_running() {
        let dir = TempDir::new("wb-transcript-basic");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        append_line(&path, &call_line("AskUserQuestion", "call-1"));
        let events = watcher.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::WaitingForUser);
        assert_eq!(events[0].provider, Provider::Workbuddy);
        assert_eq!(events[0].session_id, "s1");
        assert_eq!(events[0].event, "question_pending");
        assert_eq!(events[0].event_id, "workbuddy-question-open-call-1");
        assert_eq!(
            events[0].transcript_path.as_deref(),
            Some(path.to_string_lossy().as_ref())
        );

        append_line(&path, &result_line("AskUserQuestion", "call-1"));
        let events = watcher.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::Running);
        assert_eq!(events[0].event, "question_resolved");
        assert_eq!(events[0].event_id, "workbuddy-question-close-call-1");
    }

    #[test]
    fn ordinary_tool_calls_are_ignored() {
        // 长跑 Bash 同样「有 call 没 result」，绝不能据此判等人。
        let dir = TempDir::new("wb-transcript-ordinary");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        append_line(&path, &ordinary_call_line("Bash", "call-bash"));
        assert!(watcher.poll().is_empty());
        append_line(&path, &result_line("Bash", "call-bash"));
        assert!(watcher.poll().is_empty());
    }

    #[test]
    fn existing_history_is_seeded_without_emitting_events() {
        // 播种只读历史，不能把当天所有旧提问复读成灯色动画。
        let dir = TempDir::new("wb-transcript-seed");
        let content = format!(
            "{}\n{}\n",
            call_line("AskUserQuestion", "old-call"),
            result_line("AskUserQuestion", "old-call")
        );
        let path = dir.write("s1.jsonl", &content);
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);
        assert!(watcher.poll().is_empty(), "历史已闭合的提问不产事件");

        // 登记之后新写入的提问才产出等待态。
        append_line(&path, &call_line("AskUserQuestion", "new-call"));
        let events = watcher.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::WaitingForUser);
    }

    #[test]
    fn seeded_open_question_is_remembered_but_not_emitted() {
        // UFO 中途启动、登记时文件末尾正好挂着未闭合的提问：只记 pending，不补黄灯；
        // 结果到达时基线也不是等待态，不再补一条绿（避免凭空造灯）。
        let dir = TempDir::new("wb-transcript-seed-open");
        let path = dir.write("s1.jsonl", &format!("{}\n", call_line("AskUserQuestion", "open-1")));
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);
        assert!(watcher.poll().is_empty());
        append_line(&path, &result_line("AskUserQuestion", "open-1"));
        assert!(watcher.poll().is_empty());
    }

    #[test]
    fn exit_plan_mode_is_treated_as_a_question() {
        let dir = TempDir::new("wb-transcript-plan");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        append_line(&path, &call_line("ExitPlanMode", "plan-1"));
        let events = watcher.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::WaitingForUser);
    }

    #[test]
    fn question_open_and_closed_in_one_batch_emit_both_in_order() {
        // 用户秒答（不到一个巡检周期）：同一批里先黄后绿，顺序不能颠倒。
        let dir = TempDir::new("wb-transcript-fast");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        append_line(&path, &call_line("AskUserQuestion", "fast-1"));
        append_line(&path, &result_line("AskUserQuestion", "fast-1"));
        let events = watcher.poll();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, AgentEventKind::WaitingForUser);
        assert_eq!(events[1].kind, AgentEventKind::Running);
    }

    #[test]
    fn hook_running_sync_prevents_duplicate_running_on_result() {
        // 作答后 PreToolUse hook 往往先到并把基线同步成 Running；result 行到达时不再补重复的绿。
        let dir = TempDir::new("wb-transcript-sync");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        append_line(&path, &call_line("AskUserQuestion", "c1"));
        assert_eq!(watcher.poll().len(), 1);
        watcher.note_light("workbuddy:s1", AgentEventKind::Running, false);
        append_line(&path, &result_line("AskUserQuestion", "c1"));
        assert!(watcher.poll().is_empty());
    }

    #[test]
    fn subagent_hook_events_do_not_sync_the_baseline() {
        // 子代理事件不改主线程灯：主线程在等用户回答时，它不能把基线改掉。
        let dir = TempDir::new("wb-transcript-subagent");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        append_line(&path, &call_line("AskUserQuestion", "c1"));
        assert_eq!(watcher.poll().len(), 1);
        watcher.note_light("workbuddy:s1", AgentEventKind::Running, true);
        append_line(&path, &result_line("AskUserQuestion", "c1"));
        let events = watcher.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::Running);
    }

    #[test]
    fn terminal_hook_clears_pending_question() {
        // 一轮结束 / 会话结束 / 出错后旧 pending 必须清掉，否则 result 行丢失时会一直记着它。
        let dir = TempDir::new("wb-transcript-terminal");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        append_line(&path, &call_line("AskUserQuestion", "c1"));
        assert_eq!(watcher.poll().len(), 1);
        watcher.note_light("workbuddy:s1", AgentEventKind::TurnFinished, false);
        append_line(&path, &result_line("AskUserQuestion", "c1"));
        assert!(watcher.poll().is_empty());
    }

    #[test]
    fn partial_line_waits_for_the_newline() {
        // 追加写到一半的行不能提前解析（与 LineCursor 的契约一致）。
        let dir = TempDir::new("wb-transcript-partial");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        let line = call_line("AskUserQuestion", "half-1");
        {
            let mut file = OpenOptions::new().append(true).open(&path).expect("open");
            file.write_all(line.as_bytes()).expect("write half line");
        }
        assert!(watcher.poll().is_empty(), "没有换行不能算一行");
        append_line(&path, "");
        let events = watcher.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::WaitingForUser);
    }

    #[test]
    fn non_jsonl_paths_are_not_watched() {
        let dir = TempDir::new("wb-transcript-ext");
        let path = dir.write("s1.txt", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);
        append_line(&path, &call_line("AskUserQuestion", "c1"));
        assert!(watcher.poll().is_empty());
    }

    #[test]
    fn retain_drops_sessions_that_are_gone() {
        let dir = TempDir::new("wb-transcript-retain");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);
        watcher.retain(|key| key != "workbuddy:s1");
        append_line(&path, &call_line("AskUserQuestion", "c1"));
        assert!(watcher.poll().is_empty());
    }

    #[test]
    fn watcher_events_drive_kernel_waiting_and_back_to_running() {
        // 端到端：提问调用 → 内核黄灯；作答结果 → 内核回绿（不闪）。
        let dir = TempDir::new("wb-transcript-kernel");
        let path = dir.write("s1.jsonl", "");
        let mut watcher = WorkbuddyTranscriptWatcher::new();
        watcher.observe("workbuddy:s1", "s1", &path);

        let mut registry = StatusRegistry::new();
        append_line(&path, &call_line("AskUserQuestion", "c1"));
        for event in watcher.poll() {
            registry.apply_event(event, 30_000);
        }
        let snapshot = registry.snapshot(100);
        assert_eq!(snapshot.sessions[0].phase, SessionPhase::Waiting);
        assert!(!snapshot.sessions[0].is_flashing, "等用户操作不闪");

        append_line(&path, &result_line("AskUserQuestion", "c1"));
        for event in watcher.poll() {
            registry.apply_event(event, 30_000);
        }
        let snapshot = registry.snapshot(200);
        assert_eq!(snapshot.sessions[0].phase, SessionPhase::Running);
    }
}
