//! cc-switch 本地代理解析器（按 cc-switch 4.x 的「live 模式」实现）。
//!
//! ## cc-switch 现在怎么工作（4.x 起）
//!
//! 旧版是「一份 db + 全局代理开关」；4.x 把它拆成了**两层**：
//!
//! 1. **模式层**（`~/.cc-switch/live-state.json`，JSON，不是库）：
//!    ```json
//!    { "version": 1, "apps": {
//!        "claude": { "mode": "proxy", "proxy_route": "<provider id>" },
//!        "codex":  { "mode": "direct" } } }
//!    ```
//!    `mode = proxy` 表示该 app 由 cc-switch 接管：它把客户端配置（Claude 的
//!    `settings.json` / Codex 的 `config.toml`）改写成 `127.0.0.1:<listen_port>`，再按
//!    `proxy_route` 指的那个 provider 转发出去。`mode = direct` 表示不接管。
//! 2. **路由层**（`cc-switch.db` 的 `providers` 表）：`proxy_route` 是 provider 的 `id`，
//!    真实上游仍藏在那一行的 `settings_config` 里（claude 是 `env.ANTHROPIC_BASE_URL`；
//!    codex 没有 `env` 块，base_url 埋在 `config` 字段那段 TOML 文本里）。
//!
//! ⚠️ **反查上游必须认 `proxy_route`，不能认 `is_current`**。这是本次改版最容易踩空的一处：
//! `is_current = 1` 现在是「**直连**供应商」（cc-switch 退出或 detach 时把客户端配置写回它的
//! 那一个），而代理实际转发到的是 `proxy_route`。实测库里两者可以指向不同 provider ——
//! 按 `is_current` 反查会把 tooltip 的 Endpoint 显示成**另一个上游**，比不显示更糟。
//! 旧版没有 live-state.json，此时回落到 `is_current`（与旧行为一致）。
//!
//! ## 「此刻是否真的走代理」
//!
//! 唯一判据是**会话 base_url 是否等于该 app 的代理监听地址**（`matches_listen_address`）。
//! cc-switch 退出时会 detach：客户端配置写回直连供应商、代理停止，**但 live-state 里的
//! `mode` 保留为 `proxy`** —— 所以「live-state 说 proxy」不等于「此刻在走代理」，
//! 那时 base_url 已是真实上游，地址匹配自然不命中。
//!
//! 也因此 `proxy_config` 的两列开关**不再作为命中条件**：
//! - `proxy_enabled`：全局代理服务器开关。代理没在跑时它是 0，但那时地址也不匹配；
//!   若把它当硬条件，遇到「开关列残留为 0、实际却在转发」的版本就会让功能整个空转
//!   （历史 bug 同款：不报错、只是永远停在 `127.0.0.1`）。
//! - `enabled`：该 app 是否被接管。这一列仍作为前置条件 —— 没被接管的 app 不该有代理端口。
//! 端口仍从 `proxy_config` 读，`listen_port` 是 `INTEGER`，**必须按整数读**。
//!
//! 只读、短连接、带 TTL 缓存；`settings_config` 整块 JSON 会进内存解析，但**只按名字取
//! base_url 一个 key**，token / api key 一律不读取、不缓存、不上报。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use rusqlite::Connection;
use serde_json::Value;

use super::{matches_listen_address, AgentApp, ProxyResolver};
use crate::modules::agent_status::status::{base_url_from_config_text, home_dir};

/// 缓存有效期：cc-switch 里切 provider / 切模式后，最迟这么久反映到悬浮窗。
/// 也让 emit 快照的热路径不必每次都开 SQLite、读 live-state.json。
const CACHE_TTL: Duration = Duration::from_secs(5);

/// live-state.json 里表示「该 app 由 cc-switch 接管」的模式值。
const MODE_PROXY: &str = "proxy";

/// 某 app 在 cc-switch 里的代理状态快照（与具体会话的 base_url 无关，可安全缓存）。
///
/// 缓存这份「代理长什么样」而非「某地址解析成什么」—— 因为同一 app 下不同会话可能连
/// 不同 base_url（有的经代理、有的直连），匹配必须每次按各自 base_url 现算，
/// 但代理监听地址与当前上游是全局唯一的，缓存它才对任意 base_url 都成立。
#[derive(Clone)]
struct AppProxyInfo {
    /// 已接管时的监听 `host:port`；未接管 / 读不到时 None（该 app 不解析）。
    listen_addr: Option<String>,
    /// 当前路由 provider 的上游 endpoint；读不到时 None。
    upstream: Option<String>,
}

struct CacheEntry {
    info: AppProxyInfo,
    fetched_at: Instant,
}

pub struct CcSwitchResolver {
    /// `~/.cc-switch` 目录；None 表示未探测到（无 db），此时恒不解析。
    root: Option<PathBuf>,
    cache: Mutex<HashMap<&'static str, CacheEntry>>,
}

impl CcSwitchResolver {
    /// home 为 `None` 时按当前进程环境探测用户主目录。
    pub fn new(home: Option<PathBuf>) -> Self {
        let root = home
            .or_else(home_dir)
            .map(|h| h.join(".cc-switch"))
            .filter(|path: &PathBuf| path.join("cc-switch.db").is_file());
        Self {
            root,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// 取该 app 的代理状态；过期 / 无缓存时读库 + 读 live-state 刷新并写回。
    fn proxy_info(&self, root: &Path, app: AgentApp) -> AppProxyInfo {
        // cc-switch 的库里只有它支持的几类 app 行；不由它接管的 agent（Qoder / WorkBuddy）
        // 没有可反查的对象，读一次库也是白读，直接放弃。
        let Some(app_type) = app_key(app) else {
            return AppProxyInfo { listen_addr: None, upstream: None };
        };
        if let Ok(cache) = self.cache.lock() {
            if let Some(entry) = cache.get(app_type) {
                if entry.fetched_at.elapsed() < CACHE_TTL {
                    return entry.info.clone();
                }
            }
        }
        let info = self.read_proxy_info(root, app, app_type);
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(
                app_type,
                CacheEntry {
                    info: info.clone(),
                    fetched_at: Instant::now(),
                },
            );
        }
        info
    }

    /// 从 SQLite + live-state.json 读取该 app 的监听地址与当前路由上游；读不到一律 None 字段。
    ///
    /// `app_type` 是调用方已解析好的库内 app 标识（见 [`app_key`]），传进来避免再判一次。
    fn read_proxy_info(&self, root: &Path, app: AgentApp, app_type: &str) -> AppProxyInfo {
        // 只读：cc-switch 应用持有该库，用 READ_ONLY 避免争写锁。
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
        let Ok(conn) = Connection::open_with_flags(root.join("cc-switch.db"), flags) else {
            return AppProxyInfo { listen_addr: None, upstream: None };
        };
        // 快速失败：库被占时不长时间阻塞热路径。
        let _ = conn.busy_timeout(Duration::from_millis(200));

        // ① 该 app 是否被接管、监听在哪个 host:port。
        // `enabled`：该 app 是否被代理接管（每 app 独立）。真正的「此刻在转发吗」由调用方
        // 用会话 base_url 与会话实际连接的地址比对得出，见模块文档。
        // ⚠️ `listen_port` 是 `INTEGER`（DEFAULT 15721），必须按整数读：rusqlite 的 String
        // 只接受 Text，读 INTEGER 列会 InvalidType 整行失败，导致功能空转（历史 bug）。
        let listen: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT listen_address, listen_port, enabled FROM proxy_config WHERE app_type = ?1",
                [app_type],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok();
        let listen_addr = listen
            .filter(|(_, _, enabled)| *enabled == 1)
            .map(|(address, port, _)| format!("{address}:{port}"));

        // 代理没接管则无需再查上游。
        if listen_addr.is_none() {
            return AppProxyInfo { listen_addr: None, upstream: None };
        }

        // ② 当前路由 provider 的上游：只按名字取 base_url 一个 key（见 upstream_from_settings）。
        let settings = self.current_settings(&conn, app_type, root);
        let upstream = settings
            .as_deref()
            .and_then(|raw| upstream_from_settings(app, raw));
        AppProxyInfo { listen_addr, upstream }
    }

    /// 取「当前路由 provider」的 `settings_config`。
    ///
    /// 优先 `live-state.json` 的 `proxy_route`（4.x 的权威来源），缺失 / 读不到 / 模式不是 proxy
    /// 时回落到 `is_current = 1`（旧版行为，也是「直连供应商」）。
    fn current_settings(&self, conn: &Connection, app_type: &str, root: &Path) -> Option<String> {
        let routed = live_route(root, app_type)
            .filter(|route| route.mode.eq_ignore_ascii_case(MODE_PROXY))
            .and_then(|route| route.provider_id);
        if let Some(provider_id) = routed {
            let settings: Option<String> = conn
                .query_row(
                    "SELECT settings_config FROM providers WHERE id = ?1 AND app_type = ?2 LIMIT 1",
                    rusqlite::params![provider_id, app_type],
                    |row| row.get(0),
                )
                .ok();
            // 路由 id 在库里查不到（provider 刚被删、库还没落盘）时不要就此放弃：
            // 回落到 is_current 至少还能显示一个真实上游。
            if settings.is_some() {
                return settings;
            }
        }
        conn.query_row(
            "SELECT settings_config FROM providers WHERE app_type = ?1 AND is_current = 1 LIMIT 1",
            [app_type],
            |row| row.get(0),
        )
        .ok()
    }
}

/// `live-state.json` 里某个 app 的路由声明。
struct LiveRoute {
    /// `"proxy"` / `"direct"`；大小写不敏感比较。
    mode: String,
    /// `proxy_route`（provider 的 id）；`direct` 模式下没有这个字段。
    provider_id: Option<String>,
}

/// 从 `~/.cc-switch/live-state.json` 读某个 app 的模式与路由 provider。
///
/// 文件缺失 / JSON 非法 / 没有该 app 一律返回 None —— 解析器必须能容忍 cc-switch 的版本差异，
/// 读不到就回落到旧行为，绝不让 tooltip 因为一个配置文件坏掉而整块失效。
fn live_route(root: &Path, app_type: &str) -> Option<LiveRoute> {
    let raw = std::fs::read_to_string(root.join("live-state.json")).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let app = value.get("apps")?.get(app_type)?;
    let mode = app.get("mode")?.as_str()?.trim().to_string();
    let provider_id = app
        .get("proxy_route")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    Some(LiveRoute { mode, provider_id })
}

/// app 在 cc-switch 库里的 `app_type` 取值 / 缓存键。
///
/// 返回 None = 这个 agent 不由 cc-switch 接管：
/// - Qoder 走自己的云网关，库里既没有它的行、也就没有「本地代理 → 上游」可反查；
/// - WorkBuddy 的 endpoint 由 `CODEBUDDY_BASE_URL` 决定，cc-switch 的 `app_type` 里没有它；
/// - DeepSeek Harness 的 endpoint 跟着会话选的 provider 走（pi-ai 目录 + profile 覆盖值），
///   cc-switch 同样不接管它 —— 它要的是「模型路由的真实地址」，不是另一个代理的转发目标。
fn app_key(app: AgentApp) -> Option<&'static str> {
    match app {
        AgentApp::Claude => Some("claude"),
        AgentApp::Codex => Some("codex"),
        AgentApp::Qoder => None,
        AgentApp::Workbuddy => None,
        AgentApp::Deepseek => None,
    }
}

/// 从 provider 的 `settings_config` JSON 里取上游 endpoint，按 app 分流。
///
/// 各 app 在 cc-switch 里的存法不同（4.x 仍未变，实测）：
/// - `claude`：`{"env":{"ANTHROPIC_BASE_URL":"…"}}`
/// - `codex`：`{"auth":…,"config":"<TOML 文本>"}` —— 没有 `env` 块，base_url 埋在 TOML 里
fn upstream_from_settings(app: AgentApp, raw: &str) -> Option<String> {
    match app {
        AgentApp::Claude => claude_base_url_from_settings(raw),
        AgentApp::Codex => codex_base_url_from_settings(raw),
        // 走到这里说明该 app 不由 cc-switch 接管（调用方已按 [`app_key`] 挡掉），
        // 保留这一分支只为让枚举穷尽，语义上没有可读的字段。
        AgentApp::Qoder | AgentApp::Workbuddy | AgentApp::Deepseek => None,
    }
}

/// Claude：取 `env.ANTHROPIC_BASE_URL`。
///
/// 只按名字取这一个 key —— settings_config 里同时存有 token，绝不整体读取或上报。
/// 缺失 / 非字符串 / 空白一律视为未命中。
fn claude_base_url_from_settings(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    value
        .get("env")?
        .get("ANTHROPIC_BASE_URL")?
        .as_str()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(ToString::to_string)
}

/// Codex：取内嵌 TOML（`config` 字段）里「当前 model_provider 的 base_url」。
///
/// ⚠️ 只读 `config` 这一个 key。同一块 JSON 里的 **`auth` 存的就是 API key**，
/// 与 `config` 是兄弟字段 —— 绝不读取、不缓存、不上报（与 Claude 侧「只取一个 key」同一约定）。
/// 解析规则复用适配器那份（`status::base_url_from_config_text`），保证 tooltip 显示的
/// endpoint 与这里反查出的上游同源。
fn codex_base_url_from_settings(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let config = value.get("config")?.as_str()?;
    base_url_from_config_text(config)
}

impl ProxyResolver for CcSwitchResolver {
    fn id(&self) -> &'static str {
        "cc-switch"
    }

    fn label(&self) -> &'static str {
        "cc-switch"
    }

    fn description(&self) -> &'static str {
        "从 cc-switch 配置反查上游"
    }

    fn resolve_upstream(&self, app: AgentApp, local_base_url: &str) -> Option<String> {
        let root = self.root.as_ref()?;
        let info = self.proxy_info(root, app);
        // 会话连的必须是该 app 代理的监听地址，否则不是经本代理转发（如直连场景）。
        let listen_addr = info.listen_addr?;
        if !matches_listen_address(local_base_url, &listen_addr) {
            return None;
        }
        info.upstream
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::agent_status::status::test_support::TempDir;
    use rusqlite::Connection;

    #[test]
    fn claude_settings_read_only_env_base_url() {
        let raw = r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"secret","ANTHROPIC_BASE_URL":"  https://api.b.ai  "}}"#;
        assert_eq!(
            claude_base_url_from_settings(raw).as_deref(),
            Some("https://api.b.ai")
        );
    }

    #[test]
    fn claude_settings_reject_missing_or_blank_or_bad_json() {
        assert_eq!(claude_base_url_from_settings("{}"), None);
        assert_eq!(claude_base_url_from_settings(r#"{"env":{}}"#), None);
        assert_eq!(
            claude_base_url_from_settings(r#"{"env":{"ANTHROPIC_BASE_URL":"   "}}"#),
            None
        );
        assert_eq!(claude_base_url_from_settings("not json"), None);
        // token 在，但没有 base_url：不能误返回任何东西。
        assert_eq!(
            claude_base_url_from_settings(r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"secret"}}"#),
            None
        );
    }

    #[test]
    fn codex_settings_read_base_url_from_embedded_toml() {
        // cc-switch 里 codex provider 的真实形态：没有 env 块，base_url 埋在 config TOML。
        let raw = r#"{"auth":{"OPENAI_API_KEY":"secret"},"config":"model_provider = \"custom\"\nmodel = \"deepseek-flash\"\n\n[model_providers.custom]\nname = \"deepseek\"\nbase_url = \"https://api.deepseek.com\"\n"}"#;
        assert_eq!(
            codex_base_url_from_settings(raw).as_deref(),
            Some("https://api.deepseek.com")
        );
    }

    #[test]
    fn codex_settings_ignore_the_auth_block() {
        // auth 里存的是 API key：只能取 config 那一个 key，绝不能误把它当上游。
        let raw = r#"{"auth":{"OPENAI_API_KEY":"https://not-an-endpoint.example"},"config":"model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://real.example\"\n"}"#;
        assert_eq!(
            codex_base_url_from_settings(raw).as_deref(),
            Some("https://real.example")
        );
        // 只有 auth、没有 config：不解析。
        assert_eq!(
            codex_base_url_from_settings(r#"{"auth":{"OPENAI_API_KEY":"sk-x"}}"#),
            None
        );
    }

    #[test]
    fn codex_settings_reject_missing_or_broken_config() {
        assert_eq!(codex_base_url_from_settings("{}"), None);
        assert_eq!(codex_base_url_from_settings("not json"), None);
        // config 存在但不是字符串（形态变了）：不解析，也不 panic。
        assert_eq!(codex_base_url_from_settings(r#"{"config":{"a":1}}"#), None);
        // TOML 里没有对应 provider 的 base_url。
        assert_eq!(
            codex_base_url_from_settings(r#"{"config":"model_provider = \"openai\""}"#),
            None
        );
    }

    // ── 夹具：造一份 4.x 形态的 cc-switch 目录 ──

    /// 在临时 `.cc-switch` 目录里造一份最小可用的 cc-switch.db（4.x schema 的相关列）。
    ///
    /// `enabled` = 该 app 是否被接管；`proxy_enabled`（全局开关）默认写 0 —— 4.x 里它只在
    /// 代理服务器运行时为 1，**不再作为命中条件**，这里刻意写 0 来锁住「不依赖它」这条语义。
    fn seed_db(
        temp: &TempDir,
        app_type: &str,
        listen_port: i64,
        enabled: bool,
        global_proxy_on: bool,
    ) -> PathBuf {
        let root = temp.path().join(".cc-switch");
        std::fs::create_dir_all(&root).expect("create root");
        let db = root.join("cc-switch.db");
        let conn = Connection::open(&db).expect("create db");
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS proxy_config (
                app_type TEXT PRIMARY KEY, listen_address TEXT, listen_port INTEGER,
                proxy_enabled INTEGER, enabled INTEGER, live_takeover_active INTEGER);
            CREATE TABLE IF NOT EXISTS providers (id TEXT, app_type TEXT, is_current INTEGER, settings_config TEXT);
            "#,
        )
        .expect("create schema");
        // 4.x 的 proxy_config 行比旧版宽：只写我们读的那几列，其余用默认值。
        // 同一临时目录可能被调用两次（造两个 app 的行），故用 REPLACE。
        conn.execute(
            "INSERT OR REPLACE INTO proxy_config (app_type, listen_address, listen_port, proxy_enabled, enabled, live_takeover_active)
             VALUES (?1,'127.0.0.1',?2,?3,?4,0)",
            rusqlite::params![app_type, listen_port, i64::from(global_proxy_on), i64::from(enabled)],
        )
        .expect("seed proxy_config");
        db
    }

    /// 往库里插一个 provider 行。
    fn seed_provider(db: &Path, id: &str, app_type: &str, is_current: bool, settings: &str) {
        let conn = Connection::open(db).expect("open db");
        conn.execute(
            "INSERT INTO providers VALUES (?1,?2,?3,?4)",
            rusqlite::params![id, app_type, i64::from(is_current), settings],
        )
        .expect("seed provider");
    }

    /// 写 live-state.json（4.x 的模式层）。
    fn seed_live_state(temp: &TempDir, entries: &[(&str, &str, Option<&str>)]) {
        let mut apps = serde_json::Map::new();
        for (app_type, mode, route) in entries {
            let mut app = serde_json::Map::new();
            app.insert("mode".to_string(), Value::String((*mode).to_string()));
            if let Some(route) = route {
                app.insert("proxy_route".to_string(), Value::String((*route).to_string()));
            }
            apps.insert((*app_type).to_string(), Value::Object(app));
        }
        let value = serde_json::json!({ "version": 1, "apps": apps });
        std::fs::write(
            temp.path().join(".cc-switch").join("live-state.json"),
            value.to_string(),
        )
        .expect("write live-state");
    }

    fn claude_settings(url: &str) -> String {
        format!(r#"{{"env":{{"ANTHROPIC_AUTH_TOKEN":"secret","ANTHROPIC_BASE_URL":"{url}"}}}}"#)
    }

    fn resolver_for(temp: &TempDir) -> CcSwitchResolver {
        // seed 之后再建解析器，root 探测到 cc-switch.db。
        CcSwitchResolver::new(Some(temp.path().to_path_buf()))
    }

    /// 4.x 现场：claude 走 proxy 模式、路由到 `route`，而 `is_current` 是**另一个**直连供应商。
    ///
    /// 这是本次改版的核心回归 —— 按 `is_current` 反查会显示成 `https://direct.example`。
    #[test]
    fn resolve_follows_the_live_route_not_is_current() {
        let temp = TempDir::new("ccswitch-route");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_provider(&db, "route-1", "claude", false, &claude_settings("https://api.b.ai"));
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));
        seed_live_state(&temp, &[("claude", "proxy", Some("route-1"))]);

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://api.b.ai")
        );
    }

    /// 没有 live-state.json（旧版 cc-switch）：回落到 `is_current`，与改版前行为一致。
    #[test]
    fn resolve_falls_back_to_is_current_without_live_state() {
        let temp = TempDir::new("ccswitch-legacy");
        let db = seed_db(&temp, "claude", 15721, true, true);
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://direct.example")
        );
    }

    /// direct 模式：客户端配置指回真实上游，`proxy_route` 不该被当成上游。
    #[test]
    fn direct_mode_ignores_the_stale_proxy_route() {
        let temp = TempDir::new("ccswitch-direct");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_provider(&db, "route-1", "claude", false, &claude_settings("https://stale.example"));
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));
        // 退出 cc-switch 时会 detach：客户端写回直连、mode 仍写着 proxy —— 这里取更极端的
        // 「mode 已改成 direct 但 proxy_route 还留着」。
        seed_live_state(&temp, &[("claude", "direct", Some("route-1"))]);

        let resolver = resolver_for(&temp);
        // 地址匹配的仍是本地端口（理论上不会出现），此时必须取直连供应商，不能取残留路由。
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://direct.example")
        );
    }

    /// 路由 id 在库里查不到（provider 刚被删）：回落到 is_current，而不是整块失效。
    #[test]
    fn missing_route_provider_falls_back_to_is_current() {
        let temp = TempDir::new("ccswitch-route-gone");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));
        seed_live_state(&temp, &[("claude", "proxy", Some("gone-id"))]);

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://direct.example")
        );
    }

    /// 全局开关 `proxy_enabled` 为 0 不影响解析（4.x 里它只在服务器运行时为 1）。
    ///
    /// 历史 bug 同款：把它当硬条件会让功能在「开关列残留为 0」时整个空转，且不报错。
    #[test]
    fn global_proxy_flag_is_not_a_gate() {
        let temp = TempDir::new("ccswitch-global-flag");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://direct.example")
        );
    }

    #[test]
    fn resolve_returns_none_when_the_app_is_not_taken_over() {
        // 该 app 未被接管（enabled=0）：端口再对也不解析。
        let temp = TempDir::new("ccswitch-off");
        let db = seed_db(&temp, "claude", 15721, false, true);
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver.resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721"),
            None
        );
    }

    #[test]
    fn resolve_returns_none_when_listen_port_mismatches() {
        // 会话连的是 9999，但 claude 代理监听 15721：不是经本代理，不解析。
        let temp = TempDir::new("ccswitch-port");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver.resolve_upstream(AgentApp::Claude, "http://127.0.0.1:9999"),
            None
        );
    }

    #[test]
    fn resolve_is_app_scoped() {
        // claude 被接管、codex 没有：同一个地址对 codex 不解析（按 app 分流）。
        let temp = TempDir::new("ccswitch-codex");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_db(&temp, "codex", 15721, false, false);
        seed_provider(&db, "claude-direct", "claude", true, &claude_settings("https://api.b.ai"));
        seed_provider(
            &db,
            "codex-direct",
            "codex",
            true,
            r#"{"auth":{},"config":"model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://api.deepseek.com\"\n"}"#,
        );
        seed_live_state(&temp, &[("claude", "proxy", None), ("codex", "direct", None)]);

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://api.b.ai")
        );
        assert_eq!(
            resolver.resolve_upstream(AgentApp::Codex, "http://127.0.0.1:15721"),
            None
        );
    }

    #[test]
    fn resolve_reads_codex_upstream_from_embedded_toml() {
        // 回归：codex 的 provider 没有 env 块，早先只读 env.ANTHROPIC_BASE_URL 会让
        // upstream 恒为 None —— 表现为 tooltip 的 Endpoint 一直停在本地代理地址。
        let temp = TempDir::new("ccswitch-codex-ok");
        let db = seed_db(&temp, "codex", 15721, true, false);
        seed_provider(
            &db,
            "codex-route",
            "codex",
            true,
            r#"{"auth":{"OPENAI_API_KEY":"secret"},"config":"model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://api.deepseek.com\"\n"}"#,
        );

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Codex, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://api.deepseek.com")
        );
    }

    #[test]
    fn resolve_returns_none_when_codex_config_has_no_base_url() {
        let temp = TempDir::new("ccswitch-codex-nourl");
        let db = seed_db(&temp, "codex", 15721, true, false);
        seed_provider(
            &db,
            "codex-route",
            "codex",
            true,
            r#"{"auth":{},"config":"model_provider = \"openai\"\n"}"#,
        );

        let resolver = resolver_for(&temp);
        // 监听地址命中但上游读不到：宁可回落本地地址（前端 displayEndpoint 会退到 base_url），
        // 也不能瞎猜一个。
        assert_eq!(
            resolver.resolve_upstream(AgentApp::Codex, "http://127.0.0.1:15721"),
            None
        );
    }

    #[test]
    fn cache_holds_stale_value_within_ttl() {
        // 命中后结果被缓存：改 live-state 的路由，TTL 内仍返回旧值（切换最多延迟 5s）。
        let temp = TempDir::new("ccswitch-cache");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_provider(&db, "route-1", "claude", false, &claude_settings("https://first.example"));
        seed_provider(&db, "route-2", "claude", true, &claude_settings("https://second.example"));
        seed_live_state(&temp, &[("claude", "proxy", Some("route-1"))]);

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://first.example")
        );
        // 模拟用户在 cc-switch 里切了路由。
        seed_live_state(&temp, &[("claude", "proxy", Some("route-2"))]);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://first.example")
        );
    }

    #[test]
    fn broken_live_state_falls_back_to_is_current() {
        // live-state.json 坏了不能整块失效：回落到 is_current（旧行为）。
        let temp = TempDir::new("ccswitch-broken-state");
        let db = seed_db(&temp, "claude", 15721, true, false);
        seed_provider(&db, "direct-1", "claude", true, &claude_settings("https://direct.example"));
        std::fs::write(
            temp.path().join(".cc-switch").join("live-state.json"),
            "{ this is not json",
        )
        .unwrap();

        let resolver = resolver_for(&temp);
        assert_eq!(
            resolver
                .resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721")
                .as_deref(),
            Some("https://direct.example")
        );
    }

    #[test]
    fn new_without_db_disables_resolution() {
        // 指向一个不存在 cc-switch.db 的目录，root 应为 None，resolve 恒 None。
        let resolver = CcSwitchResolver::new(Some(PathBuf::from("Z:/definitely-not-here")));
        assert!(resolver.root.is_none());
        assert_eq!(
            resolver.resolve_upstream(AgentApp::Claude, "http://127.0.0.1:15721"),
            None
        );
    }
}
