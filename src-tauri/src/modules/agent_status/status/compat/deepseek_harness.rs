//! DeepSeek Harness（DSH）的平台知识：会话投影怎么读、服务端 API 从哪来。
//!
//! ## 为什么这一家没有 `HookAdapter`
//!
//! 前四家（Claude / Qoder / WorkBuddy / Codex）都靠「平台在事件发生时跑一条外部命令、
//! 把 JSON 喂进 stdin」把状态推过来。DSH **没有这个扩展点**：它的扩展面是 cordis 插件
//! （`@deepseek-ai/dsh-base` 那套 bundle），源码里既没有 `hook_event_name` 这种 payload 形态，
//! 也没有「配置一条命令、事件触发时执行」的入口。所以：
//!
//! - `compat::adapter_for(Provider::Deepseek)` 返回 **None** —— 谁照着别家的样子给它配 hook，
//!   `ufo --status-hook --provider deepseek` 会明确报 `no hook adapter`，而不是假装收下了；
//! - 事件改由 [`crate::modules::agent_status::status::deepseek_harness`] 采集（路径 B）。
//!
//! ## 数据源：会话**投影缓存**，不是那份 zstd 会话日志
//!
//! DSH 把每个会话写成 `<DSH_HOME>/sessions/--<cwd>--/session-<uuid>/session.v4.jsonl.zstd`，
//! 那是**多帧 zstd** 且正文动辄数百 KB —— 为它引入一个 zstd 依赖、再加一条增量解码链路，
//! 只为了拿几个数字，不划算。
//!
//! 同一份事件流另有一个投影产物：`<DSH_HOME>/storages/session_projcache/sessions/session-<uuid>.json`
//! （`@deepseek-ai/dsh-session-projection-cache` 写的，给 UI 用的**整份快照**，每推进一步重写一次）。
//! 它是纯 JSON、几 KB、字段齐全：
//!
//! | 我们取的 | 投影里的位置 | 用途 |
//! |---|---|---|
//! | `identity.cwd` / `createdAt` | `record.identity` | 会话身份 |
//! | `tokenUsage.totals` | `rows.tokenUsage.val.totals` | 四个用量数字（**DSH 确实有真值**，与 WorkBuddy 不同） |
//! | `sessionStats.openStep` | `rows.sessionStats.val` | 非 null = 这一步正在跑 → 绿灯 |
//! | `turnBoundary.lastStepBoundary.kind` | `rows.turnBoundary.val` | `start` / `end`，openStep 的兜底判据 |
//! | `turnOutline.turns[].prompt` | `rows.turnOutline.val` | 最近一次提问（tooltip 展示） |
//! | `userQuestions.questions.active` | `rows.userQuestions.val` | 非空 = 正在等用户回答 → 黄灯 |
//! | `modelSelection.lastUsed` | `rows.modelSelection.val` | `provider` + `model` → endpoint 的来源 |
//!
//! ⚠️ 每一行的形状都是 `{ "ver": N, "seq": N, "val": … }`，`seq` 单调递增 ——
//! 采集侧用它判「这一轮有没有变」。
//!
//! ## 服务端 API 从哪来
//!
//! DSH 的模型路由是**两层**：`cordis.patch.yml` 里选 `provider` + `model`，真正的 base URL
//! 在 pi-ai 的 provider 目录里（`@earendil-works/pi-ai`，每个模型条目带 `baseUrl`）。
//! 那份目录打在 `app.asar` 里，UFO 读不到，也不该去读一个别人的包 —— 于是按这个顺序求值：
//!
//! 1. **用户在 profile 里写的覆盖值**：`<DSH_HOME>/profiles/<profile>/cordis.patch.yml` 的
//!    `llm-pi-ai.config.providers.<id>.baseURL`。自建网关的真实地址只可能在这里。
//! 2. **内置目录表**（[`PROVIDER_BASE_URLS`]）：pi-ai 目录快照，覆盖 DSH 默认会出现的那些
//!    provider id。DSH 升级后按需补，认不出就落到第 3 步。
//! 3. **身份常量** [`DEEPSEEK_HARNESS_ENDPOINT`]：与 Qoder / WorkBuddy 同一套处理 —— 不可请求、
//!    不代表任何用户配置，只为让「信息卡拓展」的 endpoint 档案有键可用。
//!    代价是 tooltip 的 Endpoint 行会显示这个常量本身，已在 `agent-status-hooks.md` 写明。
//!
//! 只按名字读 `baseURL` 一个键：同一份 patch 里的 `apiKeyEnv` / `apiKey` 一律不读取、
//! 不缓存、不上报。

use std::{
    env, fs,
    path::PathBuf,
};

use serde_json::Value;

use super::{home_dir, normalize_base_url, truncate_prompt};
use crate::modules::agent_status::status::model::TokenTotals;

/// DSH 的身份常量 endpoint：认不出 provider、或用户没配覆盖值时回落到它。
///
/// ⚠️ 它**不是**用户实际连的地址，只是「这是 DSH 的会话」这个事实的稳定写法。
pub(crate) const DEEPSEEK_HARNESS_ENDPOINT: &str = "https://www.deepseek.com";

/// DSH 的家目录：`$DSH_HOME` 优先（与 DSH 自身口径一致），否则 `~/.dsh`。
pub(crate) fn home() -> Option<PathBuf> {
    env::var_os("DSH_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| home_dir().map(|home| home.join(".dsh")))
}

/// 会话投影缓存目录。
pub(crate) fn projection_dir() -> Option<PathBuf> {
    home().map(|home| home.join("storages").join("session_projcache").join("sessions"))
}

/// 各 profile 的目录（`<DSH_HOME>/profiles/*`）：endpoint 覆盖值从这些目录里的 patch 读。
pub(crate) fn profile_dirs() -> Vec<PathBuf> {
    let Some(root) = home().map(|home| home.join("profiles")) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    // 目录名排序只为一件事：多 profile 都写了覆盖值时，结果稳定可复现（不随 readdir 顺序漂）。
    dirs.sort();
    dirs
}

/// 一份会话投影里被我们采信的字段。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Projection {
    /// 会话 id（取自文件名，形如 `session-<uuid>`）。
    pub session_id: String,
    /// 会话的工作目录（`identity.cwd`）。
    pub cwd: Option<String>,
    /// 会话创建时间（毫秒）。
    pub created_at_ms: Option<i64>,
    /// 这一步是否正在跑（`openStep` 非空，或 step 边界停在 `start`）。
    pub running: bool,
    /// 正在等用户回答的提问数（`userQuestions.questions.active`）。
    pub active_questions: usize,
    /// 最近一次提问（已 trim + 截断）。
    pub prompt: Option<String>,
    /// 累计用量：**DSH 有真值**，不是从别处推算的。
    pub tokens: TokenTotals,
    /// 模型供应商 id（如 `opencode-go`）：endpoint 解析的输入。
    pub provider: Option<String>,
    /// 模型名（如 `deepseek-v4.1-flash`）：只进日志，不参与 endpoint。
    pub model: Option<String>,
    /// 投影里见到过的最大 `seq`：采集侧据此判「有没有变」。
    pub seq: u64,
}

impl Projection {
    /// 这一步是否处于「等用户操作」：提问栏非空。
    ///
    /// ⚠️ DSH 的**授权弹窗**（工具调用待批准）没有进投影 —— 那条路径在 `dsh-user-approval`
    /// 里，属于会话事件流而不在投影行内。因此「等审批」这一档在这家是缺失的，会退化成
    /// 绿灯直到「无响应超时」收灯（与 Codex 同一个退化档位，见接入指南 §3「缺授权类怎么退化」）。
    pub(crate) fn waiting(&self) -> bool {
        self.active_questions > 0
    }
}

/// 从投影 JSON 文本解析出 [`Projection`]；结构对不上就返回 None（宁可不显示，也不瞎猜）。
pub(crate) fn parse_projection(session_id: &str, raw: &str) -> Option<Projection> {
    let root: Value = serde_json::from_str(raw).ok()?;
    let record = root.get("record")?;
    let identity = record.get("identity");
    let rows = record.get("rows");

    let mut projection = Projection {
        session_id: session_id.to_string(),
        cwd: identity
            .and_then(|value| value.get("cwd"))
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at_ms: identity
            .and_then(|value| value.get("createdAt"))
            .and_then(Value::as_i64),
        ..Projection::default()
    };

    let rows = rows?;

    // ── 运行态：`openStep` 非空是主判据，`lastStepBoundary.kind == "start"` 是兜底 ──
    // 两者会在同一轮里短暂不一致（快照是分步写的），任一命中都算在跑：
    // 少算了绿会熄，多算了最多是多亮一条保活（内核按事件去抖，代价不对称）。
    let open_step = row(rows, "sessionStats")
        .and_then(|stats| stats.get("openStep"))
        .is_some_and(|value| value.is_object());
    let step_started = row(rows, "turnBoundary")
        .and_then(|boundary| boundary.get("lastStepBoundary"))
        .and_then(|boundary| boundary.get("kind"))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("start"));
    projection.running = open_step || step_started;

    // ── 等用户回答 ──
    projection.active_questions = row(rows, "userQuestions")
        .and_then(|questions| questions.get("questions"))
        .and_then(|questions| questions.get("active"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    // ── 最近一次提问：`turns` 末尾那条带 prompt 的 ──
    projection.prompt = row(rows, "turnOutline")
        .and_then(|outline| outline.get("turns"))
        .and_then(Value::as_array)
        .and_then(|turns| {
            turns
                .iter()
                .rev()
                .filter_map(|turn| turn.get("prompt").and_then(Value::as_str))
                .find(|prompt| !prompt.trim().is_empty())
        })
        .and_then(truncate_prompt);

    // ── 用量 ──
    if let Some(totals) = row(rows, "tokenUsage").and_then(|usage| usage.get("totals")) {
        projection.tokens = TokenTotals {
            input_tokens: uint(totals, "uncachedInputTokens"),
            cache_creation_input_tokens: uint(totals, "cacheWriteTokens"),
            cache_read_input_tokens: uint(totals, "cacheReadTokens"),
            output_tokens: uint(totals, "outputTokens"),
        };
    }

    // ── 模型路由：endpoint 的唯一输入 ──
    if let Some(last_used) = row(rows, "modelSelection").and_then(|value| value.get("lastUsed")) {
        projection.provider = last_used
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        projection.model = last_used
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
    }

    projection.seq = rows
        .as_object()
        .map(|rows| {
            rows.values()
                .filter_map(|row| row.get("seq").and_then(Value::as_u64))
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);

    Some(projection)
}

/// 取 `rows.<name>.val`。
fn row<'a>(rows: &'a Value, name: &str) -> Option<&'a Value> {
    rows.get(name)?.get("val")
}

/// 从一个对象里取非负整数（缺省 / 类型不对都按 0：token 行宁可少显示，也不能出错）。
fn uint(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// 解析该会话实际连的服务端 API。
///
/// 顺序见模块文档：profile 覆盖值 → 内置目录表 → 身份常量。**永不返回 None**：最后一级
/// 一定给得出身份常量，这样「信息卡拓展」的 endpoint 档案始终有键。
pub(crate) fn resolve_endpoint(provider: Option<&str>) -> String {
    let Some(provider) = provider else {
        return DEEPSEEK_HARNESS_ENDPOINT.to_string();
    };
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        return DEEPSEEK_HARNESS_ENDPOINT.to_string();
    }
    override_from_profiles(trimmed)
        .or_else(|| catalog_base_url(trimmed).map(str::to_string))
        .unwrap_or_else(|| DEEPSEEK_HARNESS_ENDPOINT.to_string())
}

/// 在全部 profile 的 patch 里找该 provider 的 `baseURL` 覆盖值（先命中者生效）。
fn override_from_profiles(provider: &str) -> Option<String> {
    for dir in profile_dirs() {
        for name in ["cordis.patch.yml", "cordis.yml"] {
            let path = dir.join(name);
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(value) = provider_base_url_override(&raw, provider) {
                return normalize_base_url(&value);
            }
        }
    }
    None
}

/// 从一份 profile patch 的 YAML 文本里取 `<provider id>` 下面的 `baseURL`。
///
/// ⚠️ 这不是通用 YAML 解析器，也不打算变成那个东西：只为 `.env` 式的那一种嵌套形态服务 ——
///
/// ```yaml
/// - id: llm-pi-ai
///   config:
///     providers:
///       my-gateway:
///         baseURL: https://gw.example.com/v1
/// ```
///
/// 规则（认不出就返回 None，绝不猜）：
/// - 找到缩进后**恰好**等于 `<provider id>:` 的那一行当作 provider 层；
/// - 往后看缩进更深、且在同一层级上先出现的 `baseURL:`（也认 `base-url:`）；
/// - 缩进回到 provider 层或更浅就停 —— 那已经走到下一个 provider / 下一个键了；
/// - 值是 `!!js …` 表达式 / 空 / 带尖括号的占位符时一律放弃（UFO 不执行也不展开）。
fn provider_base_url_override(patch: &str, provider: &str) -> Option<String> {
    let key = format!("{provider}:");
    let mut provider_indent: Option<usize> = None;
    for raw_line in patch.lines() {
        let line = strip_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len().saturating_sub(line.trim_start().len());
        match provider_indent {
            None => {
                if trimmed == key {
                    provider_indent = Some(indent);
                }
            }
            Some(base) => {
                // 回到同级或更浅：这个 provider 的块结束了（后面的 `baseURL` 属于别人）。
                if indent <= base {
                    return None;
                }
                if let Some(rest) = trimmed
                    .strip_prefix("baseURL:")
                    .or_else(|| trimmed.strip_prefix("base-url:"))
                {
                    return yaml_scalar(rest);
                }
            }
        }
    }
    None
}

/// 去掉行尾注释（YAML 的 `#` 前面得有空白；URL 里的 `#` 属于值本身）。
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut previous_is_space = true;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'#' && previous_is_space {
            return &line[..index];
        }
        previous_is_space = byte.is_ascii_whitespace();
    }
    line
}

/// 解析 YAML 标量：去引号、丢掉表达式的引号形式。
fn yaml_scalar(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    let unquoted = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')))
        .unwrap_or(value)
        .trim();
    // `!!js` 是 patch 层允许的表达式：UFO 不执行它，也就猜不出结果。
    if unquoted.is_empty()
        || unquoted.starts_with("!!")
        || unquoted.contains('{')
        || unquoted.contains('<')
    {
        return None;
    }
    Some(unquoted.to_string())
}

/// pi-ai provider 目录的 base URL 快照（DSH 0.2.1 实测）。
///
/// 为什么不现读目录：那份数据打在 `app.asar` 里（`@earendil-works/pi-ai/dist/providers/data/*.json`），
/// UFO 既解不开 asar，也不该去翻别人的安装目录。这里只留**真的会出现在 DSH 里**的那些 id；
/// 认不出的 id 由调用方回落身份常量，不会凭空编一个地址。
///
/// ⚠️ 同一个 provider 下不同模型偶尔带不同 baseUrl（目录里就存在 `/v1` 与不带的两种写法），
/// 这里取的是该 provider 的标准入口。要精确到模型，只能等 DSH 把 URL 写进会话记录。
const PROVIDER_BASE_URLS: &[(&str, &str)] = &[
    ("anthropic", "https://api.anthropic.com"),
    ("deepseek", "https://api.deepseek.com"),
    ("fireworks", "https://api.fireworks.ai/inference"),
    ("github-copilot", "https://api.individual.githubcopilot.com"),
    ("google", "https://generativelanguage.googleapis.com/v1beta"),
    ("groq", "https://api.groq.com/openai/v1"),
    ("huggingface", "https://router.huggingface.co/v1"),
    ("kimi-coding", "https://api.kimi.com/coding"),
    ("minimax", "https://api.minimax.io/anthropic"),
    ("minimax-cn", "https://api.minimaxi.com/anthropic"),
    ("mistral", "https://api.mistral.ai"),
    ("moonshotai", "https://api.moonshot.ai/v1"),
    ("moonshotai-cn", "https://api.moonshot.cn/v1"),
    ("nvidia", "https://integrate.api.nvidia.com/v1"),
    ("openai", "https://api.openai.com/v1"),
    ("openai-codex", "https://chatgpt.com/backend-api"),
    ("opencode", "https://opencode.ai/zen"),
    ("opencode-go", "https://opencode.ai/zen/go"),
    ("openrouter", "https://openrouter.ai/api/v1"),
    ("together", "https://api.together.ai/v1"),
    ("vercel-ai-gateway", "https://ai-gateway.vercel.sh"),
    ("xai", "https://api.x.ai/v1"),
    ("xiaomi", "https://api.xiaomimimo.com/v1"),
    ("zai", "https://api.z.ai/api/coding/paas/v4"),
    ("zai-coding-cn", "https://open.bigmodel.cn/api/coding/paas/v4"),
];

/// 在目录表里查 provider 的标准入口（大小写不敏感）。
fn catalog_base_url(provider: &str) -> Option<&'static str> {
    PROVIDER_BASE_URLS
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(provider))
        .map(|(_, url)| *url)
}

/// 供测试与排障：这条 projection 的来源目录是否可读。
#[cfg(test)]
fn default_dir_is_optional() -> bool {
    projection_dir().is_none_or(|dir| !dir.exists() || dir.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一份最小投影：只填我们读的那几行，其余留空。
    fn projection_json(rows: &str) -> String {
        format!(
            r#"{{"version":7,"record":{{"identity":{{"formatVersion":4,"createdAt":1793539633090,"cwd":"E:\\workspace\\ufo"}},"rows":{{{rows}}}}}}}"#
        )
    }

    #[test]
    fn parses_identity_tokens_and_model_route() {
        let raw = projection_json(
            r#""tokenUsage":{"ver":2,"seq":347,"val":{"totals":{"uncachedInputTokens":119041,"outputTokens":16424,"cacheReadTokens":3199360,"cacheWriteTokens":7}}},
               "modelSelection":{"ver":2,"seq":347,"val":{"lastUsed":{"provider":"opencode-go","model":"deepseek-v4.1-flash","reasoningEffort":"high"}}}"#,
        );
        let projection = parse_projection("session-x", &raw).expect("投影应当解析成功");
        assert_eq!(projection.session_id, "session-x");
        assert_eq!(projection.cwd.as_deref(), Some("E:\\workspace\\ufo"));
        assert_eq!(projection.created_at_ms, Some(1793539633090));
        assert_eq!(
            projection.tokens,
            TokenTotals {
                input_tokens: 119041,
                cache_creation_input_tokens: 7,
                cache_read_input_tokens: 3199360,
                output_tokens: 16424,
            }
        );
        assert_eq!(projection.provider.as_deref(), Some("opencode-go"));
        assert_eq!(projection.model.as_deref(), Some("deepseek-v4.1-flash"));
        assert_eq!(projection.seq, 347);
    }

    #[test]
    fn running_comes_from_open_step_or_a_step_boundary_that_has_not_ended() {
        // 两步都没有：空闲。
        let idle = parse_projection("s", &projection_json(r#""sessionStats":{"val":{}}"#)).unwrap();
        assert!(!idle.running);

        // openStep 非空：在跑。
        let open = parse_projection(
            "s",
            &projection_json(r#""sessionStats":{"val":{"openStep":{"turn":2,"step":16}}}"#),
        )
        .unwrap();
        assert!(open.running);

        // openStep 已经落空、但边界停在 start：同一份快照分步写出来的中间态，也算在跑。
        let boundary = parse_projection(
            "s",
            &projection_json(
                r#""sessionStats":{"val":{"openStep":null}},
                   "turnBoundary":{"val":{"lastStepBoundary":{"kind":"start","seq":459}}}"#,
            ),
        )
        .unwrap();
        assert!(boundary.running);

        // 边界写成 end 才算这一步收工。
        let ended = parse_projection(
            "s",
            &projection_json(
                r#""turnBoundary":{"val":{"lastStepBoundary":{"kind":"end","seq":115}}}"#,
            ),
        )
        .unwrap();
        assert!(!ended.running);
    }

    #[test]
    fn waiting_requires_a_non_empty_active_question_list() {
        let none = parse_projection(
            "s",
            &projection_json(r#""userQuestions":{"val":{"questions":{"active":[],"settled":[]}}}"#),
        )
        .unwrap();
        assert!(!none.waiting());

        let asked = parse_projection(
            "s",
            &projection_json(
                r#""userQuestions":{"val":{"questions":{"active":[{"id":"q1"}],"settled":[]}}}"#,
            ),
        )
        .unwrap();
        assert!(asked.waiting());
        assert_eq!(asked.active_questions, 1);
    }

    #[test]
    fn prompt_comes_from_the_last_turn_that_has_one() {
        let projection = parse_projection(
            "s",
            &projection_json(
                r#""turnOutline":{"val":{"turns":[
                    {"turn":1,"seq":4,"prompt":"/commit","response":"ok"},
                    {"turn":2,"seq":209,"prompt":"  把 DSH 接进来  ","response":""}
                ]}}"#,
            ),
        )
        .unwrap();
        assert_eq!(projection.prompt.as_deref(), Some("把 DSH 接进来"));
    }

    #[test]
    fn broken_or_foreign_json_yields_none_instead_of_panicking() {
        // 不是 JSON / 缺 record / 缺 rows：一律 None，既不 panic 也不编出半个会话。
        assert!(parse_projection("s", "not json").is_none());
        assert!(parse_projection("s", "{}").is_none());
        assert!(parse_projection("s", r#"{"record":{"identity":{}}}"#).is_none());
        // rows 是空对象：能解析，但什么都取不到（字段全默认）。
        let empty = parse_projection("s", &projection_json("")).unwrap();
        assert_eq!(empty.tokens, TokenTotals::default());
        assert!(empty.provider.is_none());
        assert!(!empty.running);
    }

    #[test]
    fn endpoint_prefers_the_profile_override_then_the_catalog_then_the_constant() {
        // 目录表命中：opencode-go 的标准入口。
        assert_eq!(
            resolve_endpoint(Some("opencode-go")),
            "https://opencode.ai/zen/go"
        );
        // 大小写不敏感。
        assert_eq!(
            resolve_endpoint(Some("OpenCode-Go")),
            "https://opencode.ai/zen/go"
        );
        // 认不出的 provider / 没有 provider：回落身份常量，绝不编一个地址。
        assert_eq!(
            resolve_endpoint(Some("my-private-gateway")),
            DEEPSEEK_HARNESS_ENDPOINT
        );
        assert_eq!(resolve_endpoint(None), DEEPSEEK_HARNESS_ENDPOINT);
        assert_eq!(resolve_endpoint(Some("   ")), DEEPSEEK_HARNESS_ENDPOINT);
    }

    #[test]
    fn patch_override_reads_only_the_named_providers_base_url() {
        let patch = r#"
- id: agent-default-model
  name: "@deepseek-ai/dsh-agent-default-model"
  config:
    provider: opencode-go
    model: deepseek-v4.1-flash
- id: llm-pi-ai
  name: "@deepseek-ai/dsh-llm-pi-ai"
  config:
    providers:
      my-gateway:
        baseURL: https://gw.example.com/v1
        apiKeyEnv: MY_GATEWAY_KEY
      opencode-go:
        apiKeyEnv: OPENCODE_GO_API_KEY
"#;
        assert_eq!(
            provider_base_url_override(patch, "my-gateway").as_deref(),
            Some("https://gw.example.com/v1")
        );
        // 另一个 provider 只有 apiKeyEnv：取不到 baseURL，不能把别人的地址安到它头上。
        assert_eq!(provider_base_url_override(patch, "opencode-go"), None);
        // 认不出的 provider。
        assert_eq!(provider_base_url_override(patch, "nope"), None);
    }

    #[test]
    fn patch_override_handles_quotes_comments_and_stops_at_the_next_provider() {
        let quoted = r#"
      my-gateway:
        baseURL: "https://gw.example.com/v2"   # 自建网关
"#;
        assert_eq!(
            provider_base_url_override(quoted, "my-gateway").as_deref(),
            Some("https://gw.example.com/v2")
        );

        // URL 里带 `#` 的片段属于值本身，不能被当注释切掉。
        let with_fragment = r#"
      gw:
        baseURL: https://gw.example.com/v1#frag
"#;
        assert_eq!(
            provider_base_url_override(with_fragment, "gw").as_deref(),
            Some("https://gw.example.com/v1#frag")
        );

        // 块结束（缩进回到同级）之后出现的 baseURL 不属于它。
        let escaped = r#"
      gw:
        apiKeyEnv: GW_KEY
      other:
        baseURL: https://other.example.com
"#;
        assert_eq!(provider_base_url_override(escaped, "gw"), None);
    }

    #[test]
    fn patch_override_refuses_expressions_and_placeholders() {
        // `!!js` 表达式：UFO 不执行，也就猜不出结果 —— 宁可回落目录表。
        let expression = r#"
      gw:
        baseURL: !!js process.env.GW_URL
"#;
        assert_eq!(provider_base_url_override(expression, "gw"), None);
        // 模板占位符（provider 目录里那些 `{CLOUDFLARE_ACCOUNT_ID}` 形态）。
        let template = r#"
      gw:
        baseURL: https://gw.example.com/{ACCOUNT}
"#;
        assert_eq!(provider_base_url_override(template, "gw"), None);
        // 空值。
        let empty = r#"
      gw:
        baseURL:
"#;
        assert_eq!(provider_base_url_override(empty, "gw"), None);
    }

    #[test]
    fn identity_constant_survives_normalization() {
        // 身份常量本身必须是一个「归一化不会把它吃掉」的合法值。
        assert_eq!(
            normalize_base_url(DEEPSEEK_HARNESS_ENDPOINT).as_deref(),
            Some(DEEPSEEK_HARNESS_ENDPOINT)
        );
    }

    #[test]
    fn projection_dir_is_optional_rather_than_a_panic() {
        // 没装过 DSH 的机器上，这几个路径函数只能返回 None / 空，不得 panic。
        assert!(default_dir_is_optional());
        let _ = profile_dirs();
        let _ = home();
    }

    /// reason: 与 Home 同构的路径拼接，避免把分隔符写死在测试里。
    #[test]
    fn projection_dir_hangs_off_the_home_directory() {
        if let Some(home) = home() {
            assert_eq!(
                projection_dir(),
                Some(home.join("storages").join("session_projcache").join("sessions"))
            );
        }
    }

    /// 目录表里不许出现空地址或模板（那会被当成真 endpoint 显示出来）。
    #[test]
    fn catalog_entries_are_plain_https_urls() {
        for (id, url) in PROVIDER_BASE_URLS {
            assert!(url.starts_with("https://"), "{id} 的地址应当是 https");
            assert!(!url.contains('{'), "{id} 的地址不该是模板");
            assert!(!url.contains(' '), "{id} 的地址不该带空白");
            assert_eq!(catalog_base_url(id), Some(*url));
        }
    }
}
