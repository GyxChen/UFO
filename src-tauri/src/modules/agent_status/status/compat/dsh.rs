//! DeepSeek Harness（DSH）的 hook 适配器：吃的是**我们自己写的 DSH 插件**产出的负载。
//!
//! ## 为什么这家要插件
//!
//! DSH 没有「事件触发跑外部命令」这种 hook 扩展点，但它有 cordis 插件面：`reference/dsh-ufo-plugin/`
//! 那个 Host 插件订阅会话事件流（`session/event`）、提问 waterfall（`user-questions/request`）与会话
//! 生命周期（`session/disposed`），把 UFO 关心的事件翻译成下面的方言，再 spawn
//! `ufo --status-hook --provider deepseek`。于是 DSH 与其它四家走同一条链路：payload → 适配器 →
//! inbox → 内核，**不需要第二个事件源**（投影缓存采集器已随这条链路一起下线）。
//!
//! ## 方言（`dialect: "ufo-dsh-plugin"`，v1）
//!
//! ```json
//! {
//!   "dialect": "ufo-dsh-plugin",
//!   "dialect_version": 1,
//!   "hook_event_name": "QuestionAsked",
//!   "session_id": "session-<uuid>",
//!   "seq": 2314,
//!   "pid": 12345,
//!   "provider": "commandcode",
//!   "model": "deepseek/deepseek-v4.1-flash",
//!   "base_url": "https://…",
//!   "prompt": "重试",
//!   "waiting_reason": "这版拆分的可以入库了吗？",
//!   "outcome": "completed",
//!   "tokens": { "input": 1, "cache_read": 2, "cache_write": 0, "output": 3 }
//! }
//! ```
//!
//! 只有 `session_id` 与 `hook_event_name` 是必需的，其余字段缺了都按「没提供」处理 ——
//! 插件改一版少带一个字段，代价应该只是 tooltip 少一行，而不是整条信号消失。
//!
//! ## 事件表只覆盖「灯真的要动」的点
//!
//! `turn/start`、`turn/end`、提问与审批的开合、会话结束。**没有** `tool/call`：一轮里可能有几十条，
//! 每条都要起一个短命进程，而灯色并不需要那个粒度（绿常亮由 turn 边界概括）。
//!
//! ⚠️ `turn/end.reason.kind == "interrupted"` 是用户按 Esc 打断本轮，语义是「停下等你下一条指令」，
//! 因此归 [`AgentEventKind::WaitingForUser`]（黄不闪），而不是 `TurnFinished`（那会先闪一下绿，
//! 把「用户主动中断」演成「顺利跑完」）。

use serde_json::Value;

use super::deepseek_harness::resolve_endpoint_with_hint;
use super::{
    normalize_base_url, number_field, string_field, truncate_prompt, AdaptContext, AdaptedEvent,
    HookAdapter,
};
use crate::modules::agent_status::status::model::{AgentEventKind, TokenTotals};

/// 本适配器认的方言名。插件写它，UFO 才认这条负载是给自己家的。
pub(crate) const DSH_DIALECT: &str = "ufo-dsh-plugin";

/// 会话 id 长度上限：与其它适配器同一口径，只防异常负载撑大事件文件。
const MAX_SESSION_ID_LEN: usize = 256;

/// DSH 插件事件适配器单例；`compat::adapter_for(Provider::Deepseek)` 直接返回它。
pub(crate) struct DshAdapter;

impl HookAdapter for DshAdapter {
    /// 把插件的一个事件翻译成内核事件；不认识的方言 / 事件名一律静默忽略。
    ///
    /// 三种返回值的分界与其它适配器一致：`Ok(None)` = 这条事件不归我们管（hook 侧只记一行日志），
    /// `Err` = 真的坏了（缺 session id、id 过长），`Ok(Some(..))` = 落盘喂内核。
    fn adapt(
        &self,
        payload: &Value,
        _ctx: &AdaptContext<'_>,
    ) -> Result<Option<AdaptedEvent>, String> {
        // 方言不认识 → 不是我们的插件发的（可能是别人照葫芦画瓢调了 `--provider deepseek`）。
        if string_field(payload, &["dialect"]).as_deref() != Some(DSH_DIALECT) {
            return Ok(None);
        }

        let session_id = string_field(payload, &["session_id", "sessionId"])
            .filter(|value| !value.is_empty() && value.len() <= MAX_SESSION_ID_LEN)
            .ok_or_else(|| "dsh payload has no usable session id".to_string())?;

        let event = string_field(payload, &["hook_event_name", "event"]);
        let Some(event) = event else {
            return Ok(None);
        };
        let normalized = super::normalize_event_name(&event);
        let outcome = string_field(payload, &["outcome", "reason"]);
        let Some(kind) = classify(&normalized, outcome.as_deref()) else {
            // 插件上报了 UFO 不关心的事件（例如它自己加的诊断事件）：忽略，不落盘。
            return Ok(None);
        };

        // 「正在等你回答 / 等你审批」的理由原文：审批用审批说明，提问用问题正文。
        // 它与 `prompt` 分工不同 —— 后者是用户上一轮说的话，不能被理由覆盖。
        let waiting_reason = string_field(payload, &["waiting_reason"])
            .and_then(|raw| truncate_prompt(&raw))
            .filter(|_| kind == AgentEventKind::WaitingForUser);

        Ok(Some(AdaptedEvent {
            session_id,
            kind,
            event,
            // 子代理事件二期再接：现在插件不上报 agent_id，主线程与子代理不混。
            agent_id: None,
            error_code: None,
            outcome,
            notification_type: None,
            base_url: endpoint(payload),
            prompt: string_field(payload, &["prompt"]).and_then(|raw| truncate_prompt(&raw)),
            waiting_reason,
            // DSH 的 transcript 是多帧 zstd，TokenTracker 读不了；用量由插件按事件带上来。
            transcript_path: None,
            sequence: number_field(payload, &["seq", "sequence"]),
            occurred_at_ms: None,
            tokens: tokens(payload),
        }))
    }
}

/// 事件名（已归一化成 snake_case）→ 内核语义。
///
/// 表外的事件返回 None（不落盘）。`turn_end` 的三种结局分开处理：正常跑完是「绿闪后落黄」，
/// 用户中断是「直接黄、不闪」，出错才是红灯。
fn classify(normalized_event: &str, outcome: Option<&str>) -> Option<AgentEventKind> {
    match normalized_event {
        // 开始干活：会话在这一刻出灯。
        "turn_start" | "prompt_submit" | "question_settled" | "approval_decided" => {
            Some(AgentEventKind::Running)
        }
        // 等用户操作：提问栏与审批弹窗都在这两档。
        "question_asked" | "approval_asked" => Some(AgentEventKind::WaitingForUser),
        // 一轮结束：按结局分流。
        "turn_end" => Some(match outcome.map(str::to_ascii_lowercase).as_deref() {
            Some("interrupted" | "cancelled" | "canceled" | "aborted") => {
                AgentEventKind::WaitingForUser
            }
            Some("failed" | "error") => AgentEventKind::Failed,
            _ => AgentEventKind::TurnFinished,
        }),
        "session_end" => Some(AgentEventKind::SessionFinished),
        _ => None,
    }
}

/// 会话实际连的地址：用户覆盖 > 插件给的目录值 > 内置目录表 > 身份常量。
///
/// 事件里的 `base_url` 是 DSH 运行时目录（`ctx.llm.listConfigurableProviders()`）的现行值，
/// 比 UFO 内置快照新，但它只是**目录默认值** —— 用户自己在 profile 里写的 `baseURL` 覆盖
/// 仍然更权威，所以求值顺序由 [`resolve_endpoint_with_hint`] 统一决定，这里不自己拼。
fn endpoint(payload: &Value) -> Option<String> {
    let provider = string_field(payload, &["provider"]);
    let hint = string_field(payload, &["base_url", "baseURL"])
        .and_then(|raw| normalize_base_url(&raw));
    Some(resolve_endpoint_with_hint(provider.as_deref(), hint.as_deref()))
}

/// 插件带上来的累计用量；没带或全零（会话还没产出）时返回 None。
///
/// 字段名是方言自己的短名（`input` / `cache_read` / `cache_write` / `output`），
/// 落成线协议时才展开成 `TokenTotals` 的四个长名。
fn tokens(payload: &Value) -> Option<TokenTotals> {
    let tokens = payload.get("tokens")?;
    let uint = |key: &str| tokens.get(key).and_then(Value::as_u64).unwrap_or(0);
    let totals = TokenTotals {
        input_tokens: uint("input"),
        cache_creation_input_tokens: uint("cache_write"),
        cache_read_input_tokens: uint("cache_read"),
        output_tokens: uint("output"),
    };
    (totals != TokenTotals::default()).then_some(totals)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一条最小负载：只填方言、会话与事件名，其余按需补。
    fn payload(event: &str) -> Value {
        serde_json::json!({
            "dialect": DSH_DIALECT,
            "dialect_version": 1,
            "hook_event_name": event,
            "session_id": "session-abc",
        })
    }

    /// 走一遍适配器并取出事件（测试里绝大多数用例都要求「被接受」）。
    fn adapt(value: Value) -> AdaptedEvent {
        DshAdapter
            .adapt(&value, &AdaptContext { cwd: None })
            .expect("不该报错")
            .expect("应当被接受")
    }

    /// 方言不对：不是我们的插件发的，静默忽略而不是硬吃下来。
    #[test]
    fn a_foreign_dialect_is_ignored() {
        let value = serde_json::json!({
            "dialect": "someone-else",
            "hook_event_name": "QuestionAsked",
            "session_id": "s1",
        });
        assert!(DshAdapter
            .adapt(&value, &AdaptContext { cwd: None })
            .expect("不报错")
            .is_none());
        // 干脆没有方言字段也一样。
        let bare = serde_json::json!({"hook_event_name": "TurnEnd", "session_id": "s1"});
        assert!(DshAdapter
            .adapt(&bare, &AdaptContext { cwd: None })
            .expect("不报错")
            .is_none());
    }

    /// 缺会话 id：这是真的坏了，要报错让 hook 记一行，而不是假装收下。
    #[test]
    fn a_payload_without_a_session_id_is_rejected() {
        let mut value = payload("TurnStart");
        value.as_object_mut().map(|map| map.remove("session_id"));
        assert!(DshAdapter.adapt(&value, &AdaptContext { cwd: None }).is_err());
    }

    /// 表外事件：不落盘（否则每加一个诊断事件都要占一个 inbox 文件）。
    #[test]
    fn an_unrelated_event_is_ignored() {
        assert!(DshAdapter
            .adapt(&payload("SomethingElse"), &AdaptContext { cwd: None })
            .expect("不报错")
            .is_none());
    }

    /// 一轮结束的三种结局：跑完 → 绿闪落黄；用户中断 → 直接黄；出错 → 红。
    #[test]
    fn turn_end_splits_by_its_reason() {
        let completed = adapt(payload("TurnEnd"));
        assert_eq!(completed.kind, AgentEventKind::TurnFinished);

        let mut interrupted = payload("TurnEnd");
        interrupted["outcome"] = serde_json::json!("interrupted");
        assert_eq!(
            adapt(interrupted).kind,
            AgentEventKind::WaitingForUser,
            "用户按 Esc 打断不是「顺利跑完」，不能先闪绿"
        );

        let mut failed = payload("TurnEnd");
        failed["outcome"] = serde_json::json!("failed");
        assert_eq!(adapt(failed).kind, AgentEventKind::Failed);
    }

    /// 提问与审批：黄灯 + 理由原文；理由不会被当成用户的提问写进 prompt。
    #[test]
    fn a_question_waits_for_the_user_with_its_own_reason() {
        let mut value = payload("QuestionAsked");
        value["waiting_reason"] = serde_json::json!("这版拆分的可以入库了吗？");
        value["prompt"] = serde_json::json!("重试");
        let adapted = adapt(value);
        assert_eq!(adapted.kind, AgentEventKind::WaitingForUser);
        assert_eq!(
            adapted.waiting_reason.as_deref(),
            Some("这版拆分的可以入库了吗？")
        );
        // 用户的提问与「等你回答的理由」是两件事，不能互相污染。
        assert_eq!(adapted.prompt.as_deref(), Some("重试"));

        // 回答之后回到「在跑」。
        assert_eq!(adapt(payload("QuestionSettled")).kind, AgentEventKind::Running);
        assert_eq!(adapt(payload("ApprovalAsked")).kind, AgentEventKind::WaitingForUser);
        assert_eq!(adapt(payload("ApprovalDecided")).kind, AgentEventKind::Running);
    }

    /// 非等待态的 `waiting_reason` 一律丢掉：黄灯的理由不能挂到绿灯上。
    #[test]
    fn a_reason_is_dropped_outside_the_waiting_kind() {
        let mut value = payload("TurnStart");
        value["waiting_reason"] = serde_json::json!("不该出现");
        assert_eq!(adapt(value).waiting_reason, None);
    }

    /// endpoint：插件给的值优先；没给就按 provider 查目录表 / 身份常量。
    #[test]
    fn the_endpoint_prefers_the_plugin_and_falls_back_to_the_catalog() {
        let mut with_url = payload("TurnStart");
        with_url["base_url"] = serde_json::json!(" https://gw.example.com/v1 ");
        assert_eq!(
            adapt(with_url).base_url.as_deref(),
            Some("https://gw.example.com/v1")
        );

        let mut with_provider = payload("TurnStart");
        with_provider["provider"] = serde_json::json!("opencode-go");
        assert_eq!(
            adapt(with_provider).base_url.as_deref(),
            Some("https://opencode.ai/zen/go")
        );

        // 认不出 provider：回落到身份常量，但**始终有值**（信息卡拓展要有键可用）。
        assert_eq!(
            adapt(payload("TurnStart")).base_url.as_deref(),
            Some(super::super::deepseek_harness::DEEPSEEK_HARNESS_ENDPOINT)
        );
    }

    /// 用量：四个短名映射到四个长名；全零等于没带。
    #[test]
    fn tokens_map_onto_the_wire_fields() {
        let mut value = payload("TurnStart");
        value["tokens"] = serde_json::json!({
            "input": 11, "cache_read": 22, "cache_write": 3, "output": 44
        });
        assert_eq!(
            adapt(value).tokens,
            Some(TokenTotals {
                input_tokens: 11,
                cache_creation_input_tokens: 3,
                cache_read_input_tokens: 22,
                output_tokens: 44,
            })
        );

        // 全零（插件刚起来还没跑过一轮）：当作没带，别把 tooltip 的 0 推给内核。
        let mut zeros = payload("TurnStart");
        zeros["tokens"] = serde_json::json!({
            "input": 0, "cache_read": 0, "cache_write": 0, "output": 0
        });
        assert_eq!(adapt(zeros).tokens, None);
    }

    /// `seq` 透传成内核的序号水位，用于挡住乱序到达的旧事件。
    #[test]
    fn the_session_sequence_becomes_the_watermark() {
        let mut value = payload("TurnStart");
        value["seq"] = serde_json::json!(2314);
        assert_eq!(adapt(value).sequence, Some(2314));
    }
}
