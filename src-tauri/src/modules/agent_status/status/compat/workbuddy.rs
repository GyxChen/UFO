//! WorkBuddy 桌面端平台适配器。
//!
//! ## 为什么走完整的 hook 链路（路径 A）
//!
//! WorkBuddy（引擎是 CodeBuddy）的 hook 覆盖是**完备**的：生命周期四类
//! （`SessionStart` / `Stop` / `StopFailure` / `SessionEnd`）加授权类
//! （`PermissionRequest` / `Notification` / `Elicitation`）全在，子代理与任务类事件
//! （`SubagentStart` / `SubagentStop` / `TaskCreated` / `TaskCompleted`）也有 ——
//! 满足规范里「事件能覆盖生命周期就走路径 A」的判据，不需要第二个事件源。
//!
//! ## hook 配在哪
//!
//! 用户级配置就是桌面端的 settings：`<配置根>/settings.json` 的 `hooks` 键
//! （引擎读 `CODEBUDDY_CONFIG_DIR`，桌面端把它指到自己的配置根）。格式与 Claude Code
//! 同形：`{ "hooks": { "<EventName>": [ { "hooks": [ { "type": "command", "command": "…" } ] } ] } }`。
//! ⚠️ 本机可能同时装着两份（见 [`CONFIG_ROOTS`]）：`.workbuddy` 与 `.workbuddy-ai`
//! **各读各的 settings**，hook 也得分别写进两份，只配一份就只有那一直亮。
//! ⚠️ 这里**只写配置位置**，不改用户文件；具体命令见
//! `reference/doc/rule/agent-status-hooks.md` 的 WorkBuddy 一节。
//!
//! ## 与其它适配器零引用
//!
//! 本文件独占 WorkBuddy 的全部平台知识：事件名表、等待类 `notification_type` 清单、
//! 提问提取与标签规则、endpoint 来源。`claude.rs` / `qoder.rs` 不引用这里，这里也不引用它们 ——
//! 三家的事件名恰好长得很像（引擎同源），但**共用一张表等于改一家静默带偏另一家**，
//! 所以表各写各的。只借用 `compat/mod.rs` 里与平台无关的通用工具。
//!
//! ## 三处实测差异
//!
//! 1. **工具失败不是会话失败**：`PostToolUseFailure` 带 `error`（工具没跑成的正文，如路径不存在），
//!    按通用规则「有 error 即判失败」会让每次工具报错闪一下红灯。故这一个事件**不读错误字段**，
//!    真正的本轮出错仍由 `StopFailure` 转红。
//! 2. **拿不到 token 数值**：会话日志（`<配置根>/projects/<项目>/<session>.jsonl`）里
//!    `providerData` 只有模型名，没有任何 usage 数值，所以 `uses_claude_transcript()` 为 false，
//!    tooltip 的 token 行不显示。这是已知降级，不是 bug。
//! 3. **endpoint 要自己读配置**：WorkBuddy 的 API 地址由 `env.CODEBUDDY_BASE_URL` 决定
//!    （settings 的 `env` 块，或同名进程环境变量），没配时用 [`WORKBUDDY_ENDPOINT`] 这个身份常量。
//! 4. **「等用户作答」hook 收不到**：桌面端 `AskUserQuestion` 弹窗期间引擎不派发任何 settings
//!    hook（`PermissionRequest` / `Notification` 只走 SDK hooks 或兜底分支）。这一档由
//!    `status/workbuddy_transcript.rs` 读会话 transcript 的 `function_call` / `function_call_result`
//!    配对补出 `WaitingForUser` / `Running`，本适配器不重复处理。

use std::{env, fs, path::{Path, PathBuf}};

use serde_json::Value;

use super::{
    agent_id, apply_tag_rules, build_tag_rules, fallback_kind, is_user_prompt_submit,
    normalize_base_url, normalize_event_name, number_field, payload_error, string_field,
    transcript_path, truncate_prompt, AdaptContext, AdaptedEvent, HookAdapter, TagRule,
};
use crate::modules::agent_status::status::model::AgentEventKind;

/// WorkBuddy 的 API endpoint **身份常量**（`product.json` 的 `endpoint`）。
///
/// 为什么要有它：用户没配 `CODEBUDDY_BASE_URL` 时（绝大多数情况 —— 官方云端服务），
/// endpoint 若为空，信息卡拓展（流程脚本）就按 endpoint 身份建不了档案，这盏灯永远配不了
/// 拓展字段。给一个稳定常量后就绪条件成立，代价是 Endpoint 行显示的是这个身份常量本身。
/// ⚠️ 它不随模型 / 会话变化，也不可用来判断「用户走的是哪个上游」—— 那是代理解析器的活。
pub(crate) const WORKBUDDY_ENDPOINT: &str = "https://www.workbuddy.ai";

/// WorkBuddy 的 endpoint 环境变量名（settings 的 `env` 块 key 与进程环境变量同名）。
pub(crate) const WORKBUDDY_BASE_URL_KEY: &str = "CODEBUDDY_BASE_URL";

/// WorkBuddy 适配器单例；`compat::adapter_for(Provider::Workbuddy)` 直接返回它。
pub(crate) struct WorkbuddyAdapter;

impl HookAdapter for WorkbuddyAdapter {
    /// 把一次 WorkBuddy hook 的原始 JSON 负载归一化成内核事件。
    fn adapt(&self, payload: &Value, ctx: &AdaptContext<'_>) -> Result<Option<AdaptedEvent>, String> {
        let session_id = string_field(payload, &["session_id", "sessionId", "conversation_id"])
            .ok_or_else(|| "hook payload has no session id".to_string())?;
        if session_id.len() > 256 {
            return Err("session id is too long".to_string());
        }

        let event = string_field(
            payload,
            &[
                "hook_event_name",
                "event",
                "event_name",
                "event_type",
                "type",
            ],
        )
        .unwrap_or_else(|| "unknown".to_string());
        let normalized = normalize_event_name(&event);

        // ⚠️ 工具失败（`PostToolUseFailure`）的 `error` 是「这次工具没跑成」，不是「本轮出错」：
        // agent 拿到错误文本会自行修正重试，会话没坏。见模块文档第 1 条。
        let tool_failure = normalized == "post_tool_use_failure";
        let error_code = if tool_failure {
            None
        } else {
            string_field(payload, &["error_code", "error", "failure_reason"])
        };
        let outcome = if tool_failure {
            None
        } else {
            string_field(payload, &["outcome", "reason", "status", "stop_reason"])
        };
        let notification_type = string_field(payload, &["notification_type", "notificationType"]);

        let prompt = user_prompt(&event, payload);

        // 错误字段优先于事件名；否则查本平台的事件名表。
        let kind = if payload_error(error_code.as_deref(), outcome.as_deref()) {
            AgentEventKind::Failed
        } else {
            classify(&normalized, notification_type.as_deref())
        };

        // transcript 里带着「这条会话属于哪个安装」（`…/.workbuddy[-ai]/projects/…`），
        // endpoint 的配置根要跟着它走：两份安装各有一份 settings，读错那份就是把别人的上游
        // 记到这条会话头上。
        let transcript = transcript_path(payload);

        // 事件名表覆盖 WorkBuddy 配置的全部事件，不返回「忽略」（`Ok(None)`）：
        // 与 Claude / Qoder 一样，每个事件对灯都是信号。
        Ok(Some(AdaptedEvent {
            session_id,
            kind,
            event,
            agent_id: agent_id(payload),
            error_code,
            outcome,
            notification_type,
            base_url: workbuddy_base_url(ctx.cwd, transcript.as_deref()),
            prompt,
            // 授权弹窗的 `tool_name` / `tool_input` 不转成理由原文：那是工具参数，
            // 既不是用户能读的一句话，也可能夹带路径与命令。理由只由平台明确给出时才有。
            waiting_reason: None,
            transcript_path: transcript,
            sequence: number_field(payload, &["sequence", "seq"]),
            occurred_at_ms: number_field(payload, &["occurred_at_ms", "timestamp_ms"])
                .and_then(|value| i64::try_from(value).ok()),
            // WorkBuddy 的会话日志里没有任何 usage 数值（见模块文档第 2 条），所以没有 token。
            tokens: None,
        }))
    }
}

/// 把 WorkBuddy 的事件名（已归一化成 snake_case）翻译成内核事件种类。
///
/// 表里的名字取自 WorkBuddy 引擎的 hook 事件枚举（共 29 个，逐个对照过），
/// 灯色语义与 `reference/doc/rule/agent-status-hooks.md` 一致：
/// 绿常亮 = 执行中；黄 = 等人操作；绿闪落黄 = Stop；绿闪移除 = SessionEnd；红 = StopFailure。
fn classify(normalized_event: &str, notification_type: Option<&str>) -> AgentEventKind {
    match normalized_event {
        // ── 正在执行（绿常亮） ──
        // 工具失败也在这一档：见 `adapt` 里 `tool_failure` 的注释。
        "session_start" | "setup" | "user_prompt_submit" | "user_prompt_expansion" | "pre_tool_use"
        | "post_tool_use" | "post_tool_use_failure" | "permission_denied" | "pre_compact"
        | "post_compact" | "config_change" | "instructions_loaded" | "cwd_changed"
        | "file_changed" | "worktree_create" | "worktree_remove" | "task_created"
        | "task_completed" | "teammate_idle" | "elicitation_result" => AgentEventKind::Running,

        // ── 子代理生命周期 ──
        // 子代理与主会话共用 `session_id`，只有 `agent_id` 分得开；内核据此维护活跃集合，
        // 避免后台子代理把「等你授权」的黄灯顶回绿。
        "subagent_start" => AgentEventKind::SubagentStarted,
        "subagent_stop" => AgentEventKind::SubagentStopped,

        // ── 等待用户操作 ──
        // Stop：一轮回复跑完、等下一条提问 → 内核先绿闪，保留期后落黄常亮。
        "stop" => AgentEventKind::TurnFinished,
        // PermissionRequest / Elicitation：弹框等人选或输入 → 黄灯常亮、不闪。
        "permission_request" | "elicitation" => AgentEventKind::WaitingForUser,
        // Notification：只有「等人」的类型进黄（见 `is_waiting_notification`）。
        "notification" => {
            if is_waiting_notification(notification_type) {
                AgentEventKind::WaitingForUser
            } else {
                AgentEventKind::Running
            }
        }

        // ── 会话结束 ──
        // `FinalStop` 是会话收尾的终态钩子（带 `final_stop_reason`），与 `SessionEnd` 一起出现；
        // 两个都映射到「结束」是幂等的，重复一条不会把灯弄乱。
        "session_end" | "final_stop" => AgentEventKind::SessionFinished,

        // ── 本轮 API/模型错误 ──
        "stop_failure" => AgentEventKind::Failed,

        // ── 未知事件名：靠共享兜底猜测，猜不出就是 Unknown（不驱灯色） ──
        _ => fallback_kind(normalized_event),
    }
}

/// 判断 Notification 是否属于「等待用户操作」类型。
///
/// 取值来自 WorkBuddy 引擎的 notification_type 枚举（`permission_prompt` / `idle_prompt` /
/// `auth_success` / `elicitation_dialog` / `agent_needs_input` / `agent_completed`），
/// 这里只列**需要用户动手**的那三个：漏列会退化成 Running，症状是「该等用户了灯还是绿的」。
/// `auth_success` / `agent_completed` 是纯提示，不进黄灯。
fn is_waiting_notification(notification_type: Option<&str>) -> bool {
    notification_type
        .map(|value| value.to_ascii_lowercase())
        .is_some_and(|value| {
            matches!(
                value.as_str(),
                "idle_prompt" | "permission_prompt" | "elicitation_dialog" | "agent_needs_input"
            )
        })
}

/// 读取当前会话的 API endpoint。
///
/// 取值顺序：**配置文件优先，环境变量兜底，最后回落到身份常量**。
/// 配置文件按 WorkBuddy 自己的优先级读：用户级 `<home>/<配置根>/settings.json` <
/// 项目级 `<cwd>/<配置根>/settings.json`（后者覆盖前者）。
///
/// 只按名字取 `env.CODEBUDDY_BASE_URL` 这一个 key —— settings 的 `env` 块同时可能放着
/// 鉴权变量，整块读取或上报都是越界。
fn workbuddy_base_url(cwd: Option<&Path>, transcript: Option<&str>) -> Option<String> {
    let from_settings = read_settings_base_url(&settings_paths(cwd, transcript), WORKBUDDY_BASE_URL_KEY);
    let resolved = from_settings
        .or_else(|| env::var(WORKBUDDY_BASE_URL_KEY).ok())
        .or_else(|| Some(WORKBUDDY_ENDPOINT.to_string()));
    resolved.as_deref().and_then(normalize_base_url)
}

/// 本机可能同时装着的两份 WorkBuddy，各用自己的配置根。
///
/// 桌面端把引擎的 `CODEBUDDY_CONFIG_DIR` 指到其中一个：主安装是 `.workbuddy`，
/// 另一份（`.workbuddy-ai`）是早期接入时用的那个。两份的 settings 各写各的，
/// 所以「读哪个」必须由**会话自己**说了算，不能取全局第一份。
///
/// 顺序是「低优先级在前」：认不出会话属于谁时两张表都读，`.workbuddy-ai` 排在后面 =
/// 与本次改造前的行为一致（老用户配置照旧生效）。
const CONFIG_ROOTS: [&str; 2] = [".workbuddy", ".workbuddy-ai"];

/// 从 transcript 路径认出这条会话属于哪个安装的配置根。
///
/// 形态：`…/.workbuddy[-ai]/projects/<项目>/<会话>.jsonl`（Windows 下分隔符是 `\`）。
/// 认不出返回 `None` —— 那意味着 payload 没带 transcript，或路径形态变了。
fn config_root_from_transcript(transcript: &str) -> Option<&'static str> {
    // 统一成 `/` 再比较：同一段路径在 Windows / POSIX 上分隔符不同，大小写也不保证。
    let normalized = transcript.replace('\\', "/").to_ascii_lowercase();
    CONFIG_ROOTS
        .iter()
        .find(|root| normalized.contains(&format!("/{root}/")))
        .copied()
}

/// WorkBuddy 配置文件路径，按优先级**从低到高**排列（后者覆盖前者）。
///
/// cwd 缺失时只读用户级；文件缺失 / JSON 非法都静默跳过（hook 必须快进快出）。
fn settings_paths(cwd: Option<&Path>, transcript: Option<&str>) -> Vec<PathBuf> {
    let roots: Vec<&str> = match transcript.and_then(config_root_from_transcript) {
        // 认得出归属：只读它自己那份，避免把另一份安装的上游记到这条会话头上。
        Some(root) => vec![root],
        None => CONFIG_ROOTS.to_vec(),
    };
    let mut paths = Vec::new();
    for root in &roots {
        if let Some(home) = super::home_dir() {
            paths.push(home.join(root).join("settings.json"));
        }
    }
    if let Some(cwd) = cwd {
        for root in &roots {
            paths.push(cwd.join(root).join("settings.json"));
        }
    }
    paths
}

/// 依次读取配置文件，后面的文件覆盖前面的（用户级 → 项目级）。
///
/// 与 `env_from_settings` 同一口径：只取点名的那一个 key，缺失 / 非字符串 / 空白都算未设置。
fn read_settings_base_url(paths: &[PathBuf], key: &str) -> Option<String> {
    let mut found = None;
    for path in paths {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(settings) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let value = settings
            .get("env")
            .and_then(|block| block.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(value) = value {
            found = Some(value.to_string());
        }
    }
    found
}

/// 从 hook payload 中提取「用户手输」的提问。
///
/// 只认 `UserPromptSubmit`：`UserPromptExpansion` 紧随其后触发、也带 `prompt`，
/// 但那是斜杠命令展开后的模板文本，放行它会把用户真正的提问覆盖掉。
fn user_prompt(event_name: &str, payload: &Value) -> Option<String> {
    if !is_user_prompt_submit(event_name) {
        return None;
    }
    string_field(payload, &["prompt", "user_prompt", "prompt_text"])
        .and_then(|value| normalize_prompt(&value))
}

/// 构建期由 `build.rs` 从仓库根 `.env` 注入的**本平台**规则表。
///
/// hook 是独立短命进程、cwd 是被监测 agent 的项目目录，运行时读不到仓库的 `.env`，
/// 所以列表在构建期注入 —— 改 `.env` 需重新构建才生效。未注入 / 值为空时用下面的默认表。
const TAG_RULES_FROM_ENV: Option<&str> = option_env!("UFO_TAG_RULES_WORKBUDDY");

/// 没配变量时的内置默认：一律 `drop`（连内文一起删）。
///
/// 方向依据是 WorkBuddy 自己的注入形态：用户消息正文前面挂着
/// `<system-reminder data-role="user-context">` 这类块（会话日志里可直接看到），
/// 标签与内文都是平台上下文，用户一个字都没说过 —— 与「正文被包进标签」那种
/// 需要 `extract` 的形态方向相反，所以本平台默认表里没有任何 `extract`。
const DEFAULT_TAG_RULES: &str = "system-reminder,ide_opened_file,ide_selection,local-command,bash_input,bash_output,cli-message,command-message,command-name,command-args,allowed-prompts,env,permission_mode,task-notification";

/// 归一化提问内容：先按本平台的规则表清掉注入标签，再交给共用的裁剪（去空白 + 超长截断）。
fn normalize_prompt(raw: &str) -> Option<String> {
    let rules = tag_rules();
    if rules.is_empty() {
        return truncate_prompt(raw);
    }
    truncate_prompt(&apply_tag_rules(raw, &rules).unwrap_or_default())
}

/// 本适配器的规则表（扫描机制在 [`super::apply_tag_rules`]，这里只出策略）。
fn tag_rules() -> Vec<TagRule> {
    build_tag_rules(TAG_RULES_FROM_ENV, DEFAULT_TAG_RULES)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::modules::agent_status::status::model::{Provider, SessionPhase};
    use crate::modules::agent_status::status::test_support::TempDir;
    use crate::modules::agent_status::status::StatusRegistry;

    use super::super::{EventEnvelope, TagAction, MAX_PROMPT_CHARS};

    /// 用一份真实形态的 payload 跑一遍适配器 + 内核，断言最终灯态。
    fn light_for_payload(payload: Value, received_at_ms: i64) -> (SessionPhase, bool) {
        let adapted = WorkbuddyAdapter
            .adapt(&payload, &AdaptContext { cwd: None })
            .expect("workbuddy payload adapts")
            .expect("workbuddy 每个事件都归一出结果");
        let event = adapted.into_event(EventEnvelope {
            provider: Provider::Workbuddy,
            event_id: "e2e".to_string(),
            trace_id: "trace-e2e".to_string(),
            received_at_ms,
            pid: None,
        });
        let mut registry = StatusRegistry::new();
        registry.apply_event(event, 30_000);
        let snapshot = registry.snapshot(received_at_ms);
        let session = &snapshot.sessions[0];
        (session.phase, session.is_flashing)
    }

    // ── 适配器端到端：payload → kind / 灯态 ──

    #[test]
    fn stop_payload_drives_flashing_waiting() {
        let payload = serde_json::json!({"session_id": "s1", "hook_event_name": "Stop"});
        let (phase, flashing) = light_for_payload(payload, 100);
        assert_eq!(phase, SessionPhase::Waiting);
        assert!(flashing);
    }

    #[test]
    fn session_end_payload_drives_completed() {
        let payload = serde_json::json!({
            "session_id": "s1",
            "hook_event_name": "SessionEnd",
            "reason": "clear",
        });
        let (phase, flashing) = light_for_payload(payload, 100);
        assert_eq!(phase, SessionPhase::Completed);
        assert!(flashing);
    }

    #[test]
    fn error_code_wins_over_event_name() {
        let payload = serde_json::json!({
            "session_id": "s1",
            "hook_event_name": "PreToolUse",
            "error_code": "overloaded",
        });
        let (phase, _) = light_for_payload(payload, 100);
        assert_eq!(phase, SessionPhase::Error);
    }

    #[test]
    fn tool_failure_keeps_the_light_green() {
        // 现场：agent 敲了个不存在的路径，工具报错但它会自己重试 —— 会话没坏，不许闪红。
        let payload = serde_json::json!({
            "session_id": "s1",
            "hook_event_name": "PostToolUseFailure",
            "tool_name": "Read",
            "error": "ENOENT: no such file or directory",
        });
        let (phase, _) = light_for_payload(payload, 100);
        assert_eq!(phase, SessionPhase::Running);
    }

    #[test]
    fn notification_permission_prompt_drives_plain_waiting() {
        let payload = serde_json::json!({
            "session_id": "s1",
            "hook_event_name": "Notification",
            "notification_type": "permission_prompt",
        });
        let (phase, flashing) = light_for_payload(payload, 100);
        assert_eq!(phase, SessionPhase::Waiting);
        assert!(!flashing);
    }

    #[test]
    fn adapt_preserves_raw_event_and_diagnostic_fields() {
        let payload = serde_json::json!({
            "session_id": "s1",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "帮我看看这个 bug",
            "agent_id": "agent-abc",
            "transcript_path": "C:\\Users\\me\\.workbuddy-ai\\projects\\p\\s1.jsonl",
        });
        let adapted = WorkbuddyAdapter
            .adapt(&payload, &AdaptContext { cwd: None })
            .expect("adapts")
            .expect("workbuddy 每个事件都归一出结果");
        assert_eq!(adapted.kind, AgentEventKind::Running);
        assert_eq!(adapted.event, "UserPromptSubmit");
        assert_eq!(adapted.prompt.as_deref(), Some("帮我看看这个 bug"));
        assert_eq!(adapted.agent_id.as_deref(), Some("agent-abc"));
        assert!(adapted.transcript_path.is_some());
    }

    #[test]
    fn adapt_missing_session_id_is_an_error() {
        let payload = serde_json::json!({"hook_event_name": "Stop"});
        assert!(WorkbuddyAdapter
            .adapt(&payload, &AdaptContext { cwd: None })
            .is_err());
    }

    // ── 事件名表：WorkBuddy 事件名 → 种类 ──

    #[test]
    fn lifecycle_events_map_to_their_kinds() {
        for name in [
            "SessionStart",
            "Setup",
            "UserPromptSubmit",
            "UserPromptExpansion",
            "PreToolUse",
            "PostToolUse",
            "PreCompact",
            "PostCompact",
            "InstructionsLoaded",
            "ConfigChange",
            "CwdChanged",
            "FileChanged",
            "WorktreeCreate",
            "WorktreeRemove",
            "TaskCreated",
            "TaskCompleted",
            "TeammateIdle",
            "PermissionDenied",
            "ElicitationResult",
        ] {
            assert_eq!(classify(&normalize_event_name(name), None), AgentEventKind::Running, "{name}");
        }
        assert_eq!(classify("stop", None), AgentEventKind::TurnFinished);
        assert_eq!(classify("session_end", None), AgentEventKind::SessionFinished);
        assert_eq!(classify("final_stop", None), AgentEventKind::SessionFinished);
        assert_eq!(classify("stop_failure", None), AgentEventKind::Failed);
        assert_eq!(classify("subagent_start", None), AgentEventKind::SubagentStarted);
        assert_eq!(classify("subagent_stop", None), AgentEventKind::SubagentStopped);
        assert_eq!(classify("permission_request", None), AgentEventKind::WaitingForUser);
        assert_eq!(classify("elicitation", None), AgentEventKind::WaitingForUser);
    }

    #[test]
    fn waiting_notification_types_map_to_waiting_for_user() {
        for notification_type in ["idle_prompt", "permission_prompt", "elicitation_dialog", "agent_needs_input"] {
            assert_eq!(
                classify("notification", Some(notification_type)),
                AgentEventKind::WaitingForUser,
                "{notification_type}"
            );
        }
    }

    #[test]
    fn non_waiting_or_missing_notification_type_maps_to_running() {
        // auth_success / agent_completed 只是提示，不该把灯按成黄。
        assert_eq!(classify("notification", Some("auth_success")), AgentEventKind::Running);
        assert_eq!(classify("notification", Some("agent_completed")), AgentEventKind::Running);
        assert_eq!(classify("notification", None), AgentEventKind::Running);
    }

    #[test]
    fn unrecognized_event_name_falls_back_to_unknown() {
        assert_eq!(classify("something_weird", None), AgentEventKind::Unknown);
    }

    // ── endpoint ──

    #[test]
    fn settings_paths_orders_user_then_project() {
        // 认不出会话归属时两张配置表都读，项目级仍压在最后（覆盖用户级）。
        let paths = settings_paths(Some(Path::new("C:/proj")), None);
        assert_eq!(paths.last().map(PathBuf::as_path), Some(Path::new("C:/proj/.workbuddy-ai/settings.json")));
        // cwd 缺失时只读用户级（若 home 探测不到则整表为空，同样合法）。
        assert!(settings_paths(None, None).len() <= CONFIG_ROOTS.len());
    }

    #[test]
    fn settings_paths_follow_the_session_install() {
        // 会话写着它属于哪个安装，就只读那一份 settings —— 两份安装各配各的上游。
        let main = settings_paths(Some(Path::new("C:/proj")), Some(r"C:\Users\me\.workbuddy\projects\p\s1.jsonl"));
        assert_eq!(main.last().map(PathBuf::as_path), Some(Path::new("C:/proj/.workbuddy/settings.json")));
        assert!(main.iter().all(|path| !path.to_string_lossy().contains(".workbuddy-ai")));

        let old = settings_paths(Some(Path::new("C:/proj")), Some("C:/Users/me/.workbuddy-ai/projects/p/s1.jsonl"));
        assert_eq!(old.last().map(PathBuf::as_path), Some(Path::new("C:/proj/.workbuddy-ai/settings.json")));
        assert!(old.iter().all(|path| path.to_string_lossy().contains(".workbuddy-ai")));
    }

    #[test]
    fn config_root_falls_back_when_transcript_is_unrecognized() {
        // payload 没带 transcript，或路径形态变了：两个根都试，不硬猜一个。
        assert_eq!(config_root_from_transcript(""), None);
        assert_eq!(config_root_from_transcript("/tmp/some-other/session.jsonl"), None);
        assert_eq!(config_root_from_transcript(r"C:\Users\me\.workbuddy\projects\p\s.jsonl"), Some(".workbuddy"));
        assert_eq!(
            config_root_from_transcript("C:/Users/me/.workbuddy-ai/projects/p/s.jsonl"),
            Some(".workbuddy-ai")
        );
    }

    #[test]
    fn settings_base_url_reads_only_the_named_key() {
        let temp = TempDir::new("workbuddy-endpoint");
        // 真实形态：env 块里同时放着鉴权变量，只取 endpoint 那一个 key。
        let user = temp.write(
            ".workbuddy-ai/settings.json",
            r#"{"env":{"CODEBUDDY_AUTH_TOKEN":"secret","CODEBUDDY_BASE_URL":"https://gw.example.com"}}"#,
        );
        assert_eq!(
            read_settings_base_url(&[user], WORKBUDDY_BASE_URL_KEY).as_deref(),
            Some("https://gw.example.com")
        );
    }

    #[test]
    fn settings_base_url_project_overrides_user() {
        let temp = TempDir::new("workbuddy-override");
        let user = temp.write(
            ".workbuddy-ai/settings.json",
            r#"{"env":{"CODEBUDDY_BASE_URL":"https://user.example"}}"#,
        );
        let project = temp.write(
            "proj/.workbuddy-ai/settings.json",
            r#"{"env":{"CODEBUDDY_BASE_URL":"https://project.example"}}"#,
        );
        assert_eq!(
            read_settings_base_url(&[user, project], WORKBUDDY_BASE_URL_KEY).as_deref(),
            Some("https://project.example")
        );
    }

    #[test]
    fn settings_base_url_skips_missing_and_broken_files() {
        let temp = TempDir::new("workbuddy-broken");
        let missing = temp.path().join("nope").join("settings.json");
        let broken = temp.write(".workbuddy-ai/settings.json", "{ not json");
        let ok = temp.write("ok/.workbuddy-ai/settings.json", r#"{"env":{"CODEBUDDY_BASE_URL":"https://ok"}}"#);
        assert_eq!(
            read_settings_base_url(&[missing, broken, ok], WORKBUDDY_BASE_URL_KEY).as_deref(),
            Some("https://ok")
        );
    }

    #[test]
    fn endpoint_falls_back_to_the_identity_constant() {
        // 没有配置文件、环境变量也没配时，仍要有一个稳定身份（否则档案与流程脚本配不上）。
        assert_eq!(normalize_base_url(WORKBUDDY_ENDPOINT).as_deref(), Some(WORKBUDDY_ENDPOINT));
    }

    // ── prompt 提取 / 元标签剔除 ──

    #[test]
    fn user_prompt_accepts_only_user_prompt_submit() {
        let payload: Value = serde_json::json!({"prompt": "帮我看看这个 bug"});
        assert_eq!(user_prompt("UserPromptSubmit", &payload).as_deref(), Some("帮我看看这个 bug"));
        assert_eq!(user_prompt("user_prompt_submit", &payload).as_deref(), Some("帮我看看这个 bug"));
        // 展开后的模板文本：不认，否则会覆盖用户真正的提问。
        assert_eq!(user_prompt("UserPromptExpansion", &payload), None);
        assert_eq!(user_prompt("PreToolUse", &payload), None);
    }

    #[test]
    fn user_prompt_rejects_blank() {
        let blank: Value = serde_json::json!({"prompt": "   "});
        assert_eq!(user_prompt("UserPromptSubmit", &blank), None);
    }

    #[test]
    fn normalize_prompt_drops_platform_context_blocks() {
        // 真实形态：用户正文前挂着 data-role 的 system-reminder 块。
        let raw = "<system-reminder data-role=\"user-context\">\nOS: win32\n</system-reminder>\n把 workbuddy 加进来";
        assert_eq!(normalize_prompt(raw).as_deref(), Some("把 workbuddy 加进来"));
    }

    #[test]
    fn normalize_prompt_returns_none_when_only_tags_remain() {
        let raw = "<system-reminder>nothing here</system-reminder>";
        assert_eq!(normalize_prompt(raw), None);
    }

    #[test]
    fn normalize_prompt_truncates_oversized_input() {
        let long = "字".repeat(MAX_PROMPT_CHARS + 500);
        let result = normalize_prompt(&long).expect("prompt kept");
        assert_eq!(result.chars().count(), MAX_PROMPT_CHARS + 1);
        assert!(result.ends_with('…'));
    }

    #[test]
    fn default_rules_are_all_drop() {
        // 本平台的注入形态只有「删标签连同内文」：默认表里出现 extract 就会把正常提问
        // 判成「没有正文」（那是别的平台的模板形态），所以这条要钉住。
        assert!(tag_rules().iter().all(|rule| rule.action == TagAction::Drop));
        assert!(tag_rules().iter().any(|rule| rule.name == "system-reminder"));
    }
}
