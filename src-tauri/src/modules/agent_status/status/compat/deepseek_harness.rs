//! DeepSeek Harness（DSH）的平台知识：服务端 endpoint 从哪来。
//!
//! ## 事件从哪来
//!
//! DSH 没有「事件触发跑一条外部命令」的扩展点，但它的 cordis 插件面能订阅会话事件流。
//! UFO 这一侧对应的是 `reference/dsh-ufo-plugin/`：那个 Host 插件把会话生命周期、提问
//! waterfall（legacy 阻塞版与 timed 版都会经过）、审批与会话结束翻成 UFO 的方言，再 spawn
//! `ufo --status-hook --provider deepseek`。事件适配器在 [`super::dsh`]。
//!
//! ⚠️ 那条链路是 DSH 的**唯一**事件源。早先那份「读 `<DSH_HOME>/storages/session_projcache`
//! 的投影缓存」的采集器已经删掉：投影里只看得到 timed 形态的 `ask_user_question`，DSH 默认的
//! 阻塞形态根本不会写进 `userQuestions`，于是「它在等我回答」这个最要紧的时刻永远是绿灯。
//!
//! ## 服务端 API 从哪来
//!
//! 两处来源，按顺序求值：
//!
//! 1. **插件随事件带上的 `base_url`**（[`super::dsh`] 已经优先用它）：那是 DSH 运行时目录
//!    （`ctx.llm.listConfigurableProviders()` 的 `defaultBaseURL`）的现行值，比下面这份快照新。
//! 2. 本文件的兜底链：**用户在 profile 里写的覆盖值** → **内置目录表**（[`PROVIDER_BASE_URLS`]）
//!    → 身份常量 [`DEEPSEEK_HARNESS_ENDPOINT`]。
//!
//! DSH 的模型路由是两层：`cordis.patch.yml` 里选 `provider` + `model`，真正的 base URL 在
//! pi-ai 的 provider 目录里。那份目录打在 `app.asar` 里，UFO 读不到也不该去读，于是留一份
//! 快照做兜底；认不出的 provider 落到身份常量，只为让「信息卡拓展」的 endpoint 档案有键可用。
//!
//! 只按名字读 `baseURL` 一个键：同一份 patch 里的 `apiKeyEnv` / `apiKey` 一律不读取、
//! 不缓存、不上报。

use std::{
    env, fs,
    path::PathBuf,
};

use super::{home_dir, normalize_base_url};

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

/// 带插件提示的端点求值：**用户覆盖 → 插件给的目录值 → 静态表 → 身份常量**。
///
/// 顺序的依据是「谁更权威」：用户在 profile 里写的 `baseURL` 是他自己的选择，必须压过一切；
/// 插件带来的是 DSH 运行时目录的 `defaultBaseURL`，比 UFO 内置的那份快照新，所以排在静态表前面；
/// 认不出 provider 时仍回落到身份常量（信息卡拓展要有键可用）。
pub(crate) fn resolve_endpoint_with_hint(provider: Option<&str>, hint: Option<&str>) -> String {
    if let Some(provider) = provider {
        let trimmed = provider.trim();
        if !trimmed.is_empty() {
            if let Some(url) = override_from_profiles(trimmed) {
                return url;
            }
        }
    }
    if let Some(hint) = hint.map(str::trim).filter(|value| !value.is_empty()) {
        return hint.to_string();
    }
    resolve_endpoint(provider)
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

/// pi-ai provider 目录的 base URL 快照（DSH 0.2.2 实测）。
///
/// 为什么不现读目录：那份数据打在 `app.asar` 里（`@earendil-works/pi-ai/dist/providers/`），
/// UFO 既解不开 asar，也不该去翻别人的安装目录。正常情况下插件会在事件里直接带上
/// `defaultBaseURL`，这份快照只服务「插件没带 / 认不出 provider」时的兜底。
///
/// ⚠️ 同一个 provider 下不同模型偶尔带不同 baseUrl（目录里就存在 `/v1` 与不带的两种写法），
/// 这里取的是该 provider 的标准入口。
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_plugin_hint_beats_the_static_table_and_an_empty_one_is_ignored() {
        // 目录表里没有的 provider：插件带来的目录值生效（这正是插件的价值）。
        assert_eq!(
            resolve_endpoint_with_hint(Some("unknown-gateway"), Some("https://gw.example.com/v1")),
            "https://gw.example.com/v1"
        );
        // 表里有的 provider：提示比快照新，仍然优先。
        assert_eq!(
            resolve_endpoint_with_hint(Some("opencode-go"), Some("https://mirror.example.com/go")),
            "https://mirror.example.com/go"
        );
        // 空提示 / 没有提示：回到表与常量。
        assert_eq!(
            resolve_endpoint_with_hint(Some("opencode-go"), Some("   ")),
            "https://opencode.ai/zen/go"
        );
        assert_eq!(
            resolve_endpoint_with_hint(None, None),
            DEEPSEEK_HARNESS_ENDPOINT
        );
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

    /// 没装过 DSH 的机器上，endpoint 这条路只能安静地回落到身份常量，不得 panic。
    #[test]
    fn the_endpoint_lookup_is_total_without_a_dsh_home() {
        let _ = home();
        let _ = profile_dirs();
        assert_eq!(resolve_endpoint(Some("unknown-provider")), DEEPSEEK_HARNESS_ENDPOINT);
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
