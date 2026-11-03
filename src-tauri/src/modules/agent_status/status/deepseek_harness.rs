//! DeepSeek Harness（DSH）的事件源：读它自己写的**会话投影缓存**，不依赖 hook。
//!
//! 为什么这一家只能走日志采集、投影里有什么字段、endpoint 怎么求值，见
//! `compat::deepseek_harness` 的模块文档。这里讲机制：
//!
//! 1. **发现**：每 3 秒扫一遍 `<DSH_HOME>/storages/session_projcache/sessions/`，把
//!    **最近 15 分钟内动过**的 `session-*.json` 登记进来（按 mtime 取最新的若干个）。
//!    会话 id 直接取文件名（`session-<uuid>` 就是 DSH 自己的 id，`workspace.json` 里也是这么写的）。
//! 2. **播种**：注册时解析一次，只为拿到身份、累计用量与「当前灯态基线」，**不为历史产出事件** ——
//!    否则 UFO 一启动就会把今天所有旧会话复读成一串灯色动画。仅两种例外会当场出灯：
//!    正在跑（绿）与正在等你回答（黄），因为那两件事此刻真实存在。
//! 3. **增量**：之后每轮只在文件 mtime 变了时重读（整份几 KB 的 JSON），把投影映射成三态
//!    `Running` / `Waiting` / `Idle`，**只在态变了时产出一条事件**；长任务期间每 30 秒补一条
//!    保活，免得被内核的「无响应超时」收掉。
//! 4. **结束**：文件连续两轮读不到（DSH 清了缓存 / 会话被删），或 mtime 老到
//!    [`STALE_END_MS`] 以上（DSH 关了、会话被晾在那儿），判会话结束。
//!
//! ⚠️ 只读、按 mtime 跳过、agent 全停时零事件。**不解析那份 `session.v4.jsonl.zstd`**：
//! 它是多帧 zstd 且正文数百 KB，为几个数字引入一个解码依赖不划算（理由见 compat 模块文档）。
//!
//! ⚠️ 已知缺口：DSH 的**授权弹窗**不进投影，所以「等审批」这一档在这家没有 ——
//! 会退化成绿灯直到超时收灯，与 Codex 同一个退化档位。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::compat::deepseek_harness as dsh;
use super::model::{
    now_ms, session_key, AgentEvent, AgentEventKind, Provider, TokenTotals, SCHEMA_VERSION,
};

/// 发现新会话的节流间隔：目录扫描不必每轮（500ms）都做。
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(3);
/// 「绿」的保活间隔：同一灯态不重复产出事件，但长任务期间要定期刷新存活时间。
const RUNNING_KEEPALIVE: i64 = 30_000;
/// 文件连续多少轮读不到就判定会话结束。
const MISSING_POLLS_BEFORE_END: u32 = 2;
/// 多久没动过的投影才值得登记：再老的就是历史会话，灯不该为它亮。
const LIVE_WINDOW_MS: i64 = 15 * 60 * 1000;
/// 一直没动就判会话结束的时长（DSH 已退出 / 会话被晾在那儿）。
const STALE_END_MS: i64 = 15 * 60 * 1000;
/// 每轮最多登记多少个会话文件（多工作区并行时兜住上限）。
const MAX_SESSIONS: usize = 40;
/// 判过「早就不活跃」的文件隔多久再看一次（毫秒）。
///
/// 这一遍 stat 的开销只随 DSH 目录里**历史会话数**增长，与此刻有没有人干活无关。
/// 一分钟复检一次足够：真被恢复的会话，一分钟内也会被下一次发现捞回来，
/// 而它恢复后第一件事就是重写投影（mtime 变新），不会漏。
const STALE_RECHECK_MS: i64 = 60_000;

/// 投影里映射出来的三态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    /// 这一步正在跑 → 绿。
    Running,
    /// 正在等你回答提问 → 黄（不闪）。
    Waiting,
    /// 空闲：一轮跑完了 → 绿闪后落黄。
    Idle,
}

impl Signal {
    /// 从一份投影判定此刻的三态。
    ///
    /// 顺序要紧：**「等你回答」优先于「在跑」** —— 提问栏挂着的这段时间引擎是在阻塞等，
    /// 投成绿会让用户以为它还在干活。
    fn of(projection: &dsh::Projection) -> Self {
        if projection.waiting() {
            Signal::Waiting
        } else if projection.running {
            Signal::Running
        } else {
            Signal::Idle
        }
    }
}

/// 一轮采集的产出。
#[derive(Default)]
pub(crate) struct ProjectionUpdates {
    /// 要喂给内核的事件（已按灯态去重）。
    pub events: Vec<AgentEvent>,
    /// 各会话的最新累计用量：`(session_key, totals)`。
    pub tokens: Vec<(String, TokenTotals)>,
}

/// 被跟踪的一个会话。
struct Tracked {
    /// 会话 id（内核 key 的另一半）。
    session_id: String,
    /// 投影文件路径。
    path: PathBuf,
    /// 上次读的文件修改时间：没变就整份跳过。
    mtime_ms: i64,
    /// 最近一次产出的灯态基线（播种时写一次）。
    last_signal: Option<Signal>,
    /// 最近一次见过的提问（用于判「换了新问题」）。
    last_prompt: Option<String>,
    /// 最后一次推给内核的用量：只在变了时重推。
    reported_tokens: TokenTotals,
    /// 最近一次产出事件的时间（毫秒）。
    last_emit_ms: i64,
    /// 事件序号：保证 `event_id` 唯一（内核按 `provider:session:event_id` 去重）。
    emit_seq: u64,
    /// 解析出的 endpoint（provider 变了才重新求值）。
    base_url: Option<String>,
    /// 解析出 `base_url` 时用的 provider（判缓存是否过期）。
    base_url_provider: Option<String>,
    /// 「文件不存在」的连续轮次计数。
    missing_polls: u32,
}

impl Tracked {
    /// 组装一条内核事件。
    ///
    /// 只填投影能给的字段：会话 id、灯态、提问、用量（用量另外走 `tokens`）、endpoint。
    /// `pid` / `sequence` / `transcript_path` 留空 —— 投影里没有它们，编一个只会误导内核。
    fn event(
        &self,
        kind: AgentEventKind,
        name: &str,
        event_id: String,
        prompt: Option<String>,
        received_at_ms: i64,
    ) -> AgentEvent {
        AgentEvent {
            schema_version: SCHEMA_VERSION,
            event_id: event_id.clone(),
            // 采集侧没有 inbox 文件可当贯穿 id，直接复用它自己拼的事件 id ——
            // 那已经是我们自己的串，不含任何外部可控值。
            trace_id: Some(event_id),
            provider: Provider::Deepseek,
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
            base_url: self.base_url.clone(),
            prompt,
            transcript_path: None,
            waiting_reason: None,
            agent_id: None,
        }
    }

    /// 生成下一个唯一事件 id。
    fn next_event_id(&mut self, name: &str) -> String {
        self.emit_seq = self.emit_seq.wrapping_add(1);
        format!("dsh-{name}-{}", self.emit_seq)
    }
}

/// DSH 投影采集器。
#[derive(Default)]
pub(crate) struct DeepseekHarnessWatcher {
    sessions: HashMap<String, Tracked>,
    /// 下次允许扫描会话目录的时间。
    next_discovery_ms: i64,
    /// 投影目录覆盖：`None` = 按 `$DSH_HOME` / `~/.dsh` 现算。
    ///
    /// 单测要能指向一个临时目录，否则「读哪个目录」会被本机真实的 DSH 状态左右
    /// （CI 上没有 `~/.dsh`，开发者机器上有一堆）。
    dir: Option<PathBuf>,
    /// 已判过「过了活跃窗口」的文件 → 下次允许重新 stat 的时刻。
    stale_until: HashMap<PathBuf, i64>,
}

impl DeepseekHarnessWatcher {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 指向指定的投影目录（测试与排障用）。
    #[cfg(test)]
    fn at(dir: PathBuf) -> Self {
        Self {
            dir: Some(dir),
            ..Self::default()
        }
    }

    /// 本轮该扫哪个目录。
    fn projection_root(&self) -> Option<PathBuf> {
        self.dir.clone().or_else(dsh::projection_dir)
    }

    /// 每轮调用：按节流发现新会话，再巡检已登记的会话。
    pub(crate) fn poll(&mut self) -> ProjectionUpdates {
        self.poll_at(now_ms())
    }

    /// 带时间注入的巡检入口（测试用它推进「保活」与「发现节流」）。
    fn poll_at(&mut self, now: i64) -> ProjectionUpdates {
        if now >= self.next_discovery_ms {
            self.next_discovery_ms = now.saturating_add(DISCOVERY_INTERVAL.as_millis() as i64);
            self.discover(now);
        }
        self.scan(now)
    }

    /// 扫描投影目录，登记最近动过的会话。
    fn discover(&mut self, now: i64) {
        let Some(dir) = self.projection_root() else {
            return;
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        // 过期的「暂不 stat」记录顺手扔掉，否则这张表只增不减。
        self.stale_until.retain(|_, until| *until > now);
        // 按 mtime 从新到旧取前若干个：DSH 的投影缓存目录里历史会话只会越攒越多。
        let mut candidates: Vec<(i64, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            // 已经判过「早就不活跃」的文件：隔一阵再看一次，别每 3 秒 stat 一遍 ——
            // 这一遍的开销只随**历史会话数**增长，而它跟当前有没有人干活毫无关系。
            if self
                .stale_until
                .get(&path)
                .is_some_and(|until| now < *until)
            {
                continue;
            }
            let Some(mtime) = modified_ms(&path) else {
                self.stale_until.remove(&path);
                continue;
            };
            if mtime < now.saturating_sub(LIVE_WINDOW_MS) {
                self.stale_until.insert(path, now.saturating_add(STALE_RECHECK_MS));
                continue;
            }
            candidates.push((mtime, path));
        }
        candidates.sort_by(|left, right| right.0.cmp(&left.0));
        candidates.truncate(MAX_SESSIONS);

        for (mtime, path) in candidates {
            let Some(session_id) = session_id_from_path(&path) else {
                continue;
            };
            let key = session_key(Provider::Deepseek, &session_id);
            if self.sessions.contains_key(&key) {
                continue;
            }
            let Some(raw) = fs::read_to_string(&path).ok() else {
                continue;
            };
            let Some(projection) = dsh::parse_projection(&session_id, &raw) else {
                continue;
            };
            let tracked = Tracked {
                session_id,
                path,
                mtime_ms: mtime,
                // 播种：只记基线，不产事件（见模块文档第 2 条）。
                // 例外是「正在跑」与「正在等你回答」—— 那两件事此刻真实存在，值得当场出灯，
                // 所以基线留空，让紧随其后的第一轮巡检产出那一条。空闲则写死 Idle 作基线，
                // 把历史会话整个吃掉。
                last_signal: match Signal::of(&projection) {
                    Signal::Idle => Some(Signal::Idle),
                    _ => None,
                },
                last_prompt: projection.prompt.clone(),
                // 从 0 起步：这一轮就会把真实累计值推给内核（用量是状态，不是事件，
                // 播种阶段推一次才不会让 tooltip 的 token 行等到下一步才有数）。
                reported_tokens: TokenTotals::default(),
                last_emit_ms: now,
                emit_seq: 0,
                base_url: dsh::resolve_endpoint(projection.provider.as_deref()).into(),
                base_url_provider: projection.provider.clone(),
                missing_polls: 0,
            };
            self.sessions.insert(key, tracked);
        }
    }

    /// 巡检所有已登记会话，产出事件与用量。
    fn scan(&mut self, now: i64) -> ProjectionUpdates {
        let mut updates = ProjectionUpdates::default();
        // 本轮要丢弃的会话（文件没了 / 过期了），循环后再删，避免边遍历边改。
        let mut ended: Vec<String> = Vec::new();

        let mut keys: Vec<String> = self.sessions.keys().cloned().collect();
        keys.sort();

        for key in keys {
            let Some(tracked) = self.sessions.get_mut(&key) else {
                continue;
            };
            let Some(mtime) = modified_ms(&tracked.path) else {
                tracked.missing_polls = tracked.missing_polls.saturating_add(1);
                if tracked.missing_polls >= MISSING_POLLS_BEFORE_END {
                    let event_id = tracked.next_event_id("SessionEnd");
                    updates.events.push(tracked.event(
                        AgentEventKind::SessionFinished,
                        "ProjectionSessionEnd",
                        event_id,
                        None,
                        now,
                    ));
                    ended.push(key.clone());
                }
                continue;
            };
            tracked.missing_polls = 0;

            // 一直没动过：DSH 关掉 / 会话被晾着，收灯。
            // ⚠️ 这条必须排在「mtime 没变」之前：文件可能**不再变化**且同时过期，
            // 顺序反了就会一路发保活，把一盏早该收掉的灯续命到永远。
            if now.saturating_sub(mtime) >= STALE_END_MS {
                let event_id = tracked.next_event_id("SessionEnd");
                updates.events.push(tracked.event(
                    AgentEventKind::SessionFinished,
                    "ProjectionSessionEnd",
                    event_id,
                    None,
                    now,
                ));
                ended.push(key.clone());
                continue;
            }

            // 文件没动过、也没有待产出的首条事件：只可能到点该发保活了。
            //
            // `last_signal` 为 None 是「播种时发现它正在跑 / 正在等你回答」的标记，
            // 那一轮还没读进状态，所以即使 mtime 与登记时相同也要再读一次。
            let first_look = tracked.last_signal.is_none();
            if mtime == tracked.mtime_ms && !first_look {
                if tracked.last_signal == Some(Signal::Running)
                    && now.saturating_sub(tracked.last_emit_ms) >= RUNNING_KEEPALIVE
                {
                    let event_id = tracked.next_event_id("ProjectionKeepalive");
                    let event = tracked.event(
                        AgentEventKind::Running,
                        "ProjectionKeepalive",
                        event_id,
                        None,
                        now,
                    );
                    tracked.last_emit_ms = now;
                    updates.events.push(event);
                }
                continue;
            }

            let Ok(raw) = fs::read_to_string(&tracked.path) else {
                continue;
            };
            let Some(projection) = dsh::parse_projection(&tracked.session_id, &raw) else {
                // 投影结构认不出来（DSH 改了格式）：不动灯，等下一份能读懂的。
                continue;
            };
            tracked.mtime_ms = mtime;

            // endpoint：provider 变了才重新求值（读 profile patch 有文件 I/O）。
            if tracked.base_url_provider != projection.provider {
                tracked.base_url = Some(dsh::resolve_endpoint(projection.provider.as_deref()));
                tracked.base_url_provider = projection.provider.clone();
            }

            // 用量变了就补推一次（与事件分开：内核的 set_tokens 不驱灯色）。
            if projection.tokens != tracked.reported_tokens {
                tracked.reported_tokens = projection.tokens;
                updates.tokens.push((key.clone(), projection.tokens));
            }

            let signal = Signal::of(&projection);
            let prompt_changed = projection.prompt != tracked.last_prompt;
            // 首次观察（播种时标了「在跑 / 在等」的那两类）要把当前提问一起带上：
            // 基线里已经写过同一个值，光看 `prompt_changed` 会把它判成「没变」而漏掉。
            let prompt = if first_look || prompt_changed {
                projection.prompt.clone()
            } else {
                None
            };

            // 灯态真的变了：各产一条（内核据此看到「恢复执行 → 一轮结束」这样的序列）。
            if Some(signal) != tracked.last_signal {
                let (kind, name) = match signal {
                    Signal::Running => (AgentEventKind::Running, "ProjectionRunning"),
                    Signal::Waiting => (AgentEventKind::WaitingForUser, "ProjectionWaiting"),
                    Signal::Idle => (AgentEventKind::TurnFinished, "ProjectionTurnFinished"),
                };
                let event_id = tracked.next_event_id(name);
                let event = tracked.event(kind, name, event_id, prompt, now);
                tracked.last_signal = Some(signal);
                tracked.last_prompt = projection.prompt.clone();
                tracked.last_emit_ms = now;
                updates.events.push(event);
            } else if prompt_changed {
                // 灯态没变但换了问题：新提问本身就意味着又开始干活了。
                let event_id = tracked.next_event_id("Prompt");
                let event = tracked.event(
                    AgentEventKind::Running,
                    "ProjectionPromptSubmit",
                    event_id,
                    prompt,
                    now,
                );
                tracked.last_prompt = projection.prompt.clone();
                tracked.last_emit_ms = now;
                updates.events.push(event);
            } else if signal == Signal::Running
                && now.saturating_sub(tracked.last_emit_ms) >= RUNNING_KEEPALIVE
            {
                let event_id = tracked.next_event_id("Running");
                let event = tracked.event(
                    AgentEventKind::Running,
                    "ProjectionKeepalive",
                    event_id,
                    None,
                    now,
                );
                tracked.last_emit_ms = now;
                updates.events.push(event);
            }
        }

        for key in ended {
            self.sessions.remove(&key);
        }
        updates
    }

    /// 丢弃已不存在的会话（由 monitor 在清理后调用）。
    pub(crate) fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&str) -> bool,
    {
        self.sessions.retain(|key, _| keep(key));
    }
}

/// 从投影文件名取会话 id：`session-<uuid>.json` → `session-<uuid>`。
fn session_id_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() || !stem.starts_with("session-") {
        return None;
    }
    Some(stem.to_string())
}

/// 文件修改时间（毫秒）；读不到返回 None。
fn modified_ms(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    system_time_ms(modified)
}

/// `SystemTime` → 毫秒时间戳。
fn system_time_ms(time: SystemTime) -> Option<i64> {
    let since_epoch = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since_epoch.as_millis()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::agent_status::status::compat::deepseek_harness::parse_projection;
    use crate::modules::agent_status::status::test_support::TempDir;

    /// 测试里统一用的会话 id。
    const SESSION: &str = "session-abc";

    /// 测试用的投影 JSON：running / waiting / prompt 都能按需拼。
    ///
    /// 用 `serde_json` 拼而不是手写字符串模板：投影的嵌套层数够多，手写模板一旦少个括号，
    /// 失败会表现成「测试里的 parse 返回 None」，排查成本比直接构造高得多。
    fn projection(running: bool, waiting: bool, prompt: &str) -> String {
        let open_step = if running {
            serde_json::json!({"turn": 1, "step": 2})
        } else {
            serde_json::Value::Null
        };
        let active = if waiting {
            serde_json::json!([{"id": "q1"}])
        } else {
            serde_json::json!([])
        };
        serde_json::json!({
            "version": 7,
            "record": {
                "identity": {"cwd": "E:\\workspace\\ufo", "createdAt": 1_793_539_633_090i64},
                "rows": {
                    "sessionStats": {"ver": 1, "seq": 10, "val": {"openStep": open_step}},
                    "userQuestions": {
                        "ver": 1,
                        "seq": 10,
                        "val": {"questions": {"active": active, "settled": []}},
                    },
                    "turnOutline": {
                        "ver": 1,
                        "seq": 10,
                        "val": {"turns": [{"turn": 1, "seq": 4, "prompt": prompt, "response": ""}]},
                    },
                    "tokenUsage": {
                        "ver": 1,
                        "seq": 10,
                        "val": {"totals": {
                            "uncachedInputTokens": 10,
                            "outputTokens": 20,
                            "cacheReadTokens": 30,
                            "cacheWriteTokens": 0,
                        }},
                    },
                    "modelSelection": {
                        "ver": 1,
                        "seq": 10,
                        "val": {"lastUsed": {"provider": "opencode-go", "model": "deepseek-v4.1-flash"}},
                    },
                },
            },
        })
        .to_string()
    }

    /// 断言三态判定：三种输入各归各位，且「等你回答」压过「在跑」。
    #[test]
    fn signal_prefers_waiting_over_running() {
        let running = parse_projection("s", &projection(true, false, "p")).unwrap();
        assert_eq!(Signal::of(&running), Signal::Running);

        let waiting = parse_projection("s", &projection(true, true, "p")).unwrap();
        assert_eq!(Signal::of(&waiting), Signal::Waiting);

        let idle = parse_projection("s", &projection(false, false, "p")).unwrap();
        assert_eq!(Signal::of(&idle), Signal::Idle);
    }

    /// 会话 id 只认 `session-` 前缀：别的 json 混进目录里不能被当会话。
    #[test]
    fn session_id_comes_from_the_file_stem_only_for_session_files() {
        assert_eq!(
            session_id_from_path(Path::new("session-abc.json")).as_deref(),
            Some("session-abc")
        );
        assert_eq!(session_id_from_path(Path::new("other.json")), None);
        assert_eq!(session_id_from_path(Path::new("session-.json")).as_deref(), Some("session-"));
    }

    /// 时间换算：纪元前的时间不该 panic（Windows 上时钟跳变是真实场景）。
    #[test]
    fn system_time_conversion_is_total() {
        assert_eq!(system_time_ms(UNIX_EPOCH), Some(0));
        assert!(system_time_ms(UNIX_EPOCH + Duration::from_millis(1500)).is_some());
    }

    /// 用临时目录搭一个「只有这一个会话」的现场。
    ///
    /// 返回的 `TempDir` 必须活着（Drop 会删目录），所以要一起带出来。
    fn watched(tag: &str, running: bool, waiting: bool, prompt: &str) -> (DeepseekHarnessWatcher, TempDir, PathBuf) {
        let temp = TempDir::new(tag);
        let path = temp.write(&format!("{SESSION}.json"), &projection(running, waiting, prompt));
        let watcher = DeepseekHarnessWatcher::at(temp.path().to_path_buf());
        (watcher, temp, path)
    }

    /// 重写投影内容。
    ///
    /// ⚠️ 先睡 5ms：采集器按 **mtime 是否变化**决定要不要重读，同一毫秒内写完两次
    /// 会让「文件没动」的判定成立 —— 那是真实存在的时序，不该让测试碰运气。
    fn rewrite(temp: &TempDir, running: bool, waiting: bool, prompt: &str) -> PathBuf {
        std::thread::sleep(Duration::from_millis(5));
        temp.write(&format!("{SESSION}.json"), &projection(running, waiting, prompt))
    }

    /// 用文件真实 mtime 当「现在」：测试不该假设进程时钟与文件系统的相对关系。
    fn now_of(path: &Path, offset: i64) -> i64 {
        modified_ms(path).expect("文件应当有 mtime") + offset
    }

    /// 历史空闲会话：登记但**不出灯**（否则 UFO 一启动就复读一串灯色动画）。
    ///
    /// 用量也不推：空转的会话在内核里根本不存在，推过去只会被 `set_tokens` 丢掉 ——
    /// 等它真的开始干活（第一次读进状态）时再一起补上。
    #[test]
    fn an_idle_session_is_only_registered_not_replayed() {
        let (mut watcher, _temp, path) = watched("dsh-idle", false, false, "旧问题");
        let updates = watcher.poll_at(now_of(&path, 1_000));
        assert!(updates.events.is_empty(), "历史空闲会话不该出灯");
        assert!(updates.tokens.is_empty(), "没有灯就没有可挂载用量的会话");
        assert_eq!(watcher.sessions.len(), 1, "但会话要被登记进跟踪表");
    }

    /// 正在跑的会话：UFO 中途启动也要当场亮绿，并带上 endpoint 与提问。
    #[test]
    fn a_running_session_lights_up_immediately_with_endpoint_and_prompt() {
        let (mut watcher, _temp, path) = watched("dsh-running", true, false, "把 DSH 接进来");
        let updates = watcher.poll_at(now_of(&path, 1_000));
        assert_eq!(updates.events.len(), 1, "在跑的会话应当产出一条事件");
        let event = &updates.events[0];
        assert_eq!(event.kind, AgentEventKind::Running);
        assert_eq!(event.provider, Provider::Deepseek);
        assert_eq!(event.session_id, SESSION);
        // endpoint 跟着投影里的 provider 走，不是身份常量。
        assert_eq!(event.base_url.as_deref(), Some("https://opencode.ai/zen/go"));
        assert_eq!(event.prompt.as_deref(), Some("把 DSH 接进来"));
        // 采集侧自己拼的 id，同时充当贯穿 id。
        assert_eq!(event.trace_id.as_deref(), Some(event.event_id.as_str()));
    }

    /// 一轮跑完（在跑 → 空闲）：绿闪落黄那一条必须产出，且只产一次。
    #[test]
    fn running_then_idle_emits_turn_finished_once() {
        let (mut watcher, temp, path) = watched("dsh-finished", true, false, "跑一轮");
        assert_eq!(watcher.poll_at(now_of(&path, 1_000)).events.len(), 1);

        rewrite(&temp, false, false, "跑一轮");
        let updates = watcher.poll_at(now_of(&path, 2_000));
        assert_eq!(updates.events.len(), 1);
        assert_eq!(updates.events[0].kind, AgentEventKind::TurnFinished);

        // 再一轮没有任何变化：一条都不该再出（否则黄灯会被自己反复点亮）。
        assert!(watcher.poll_at(now_of(&path, 3_000)).events.is_empty());
    }

    /// 引擎在等用户回答提问：黄灯，且优先于「在跑」。
    #[test]
    fn an_active_question_turns_the_light_yellow() {
        let (mut watcher, temp, path) = watched("dsh-question", true, false, "问我个事");
        assert_eq!(watcher.poll_at(now_of(&path, 1_000)).events.len(), 1);

        rewrite(&temp, true, true, "问我个事");
        let updates = watcher.poll_at(now_of(&path, 2_000));
        assert_eq!(updates.events.len(), 1);
        assert_eq!(updates.events[0].kind, AgentEventKind::WaitingForUser);
    }

    /// 长任务期间文件不再变化：每 30 秒补一条保活，否则会被「无响应超时」收灯。
    #[test]
    fn an_unchanged_running_session_gets_a_keepalive() {
        let (mut watcher, _temp, path) = watched("dsh-keepalive", true, false, "长任务");
        let start = now_of(&path, 1_000);
        assert_eq!(watcher.poll_at(start).events.len(), 1);
        // 还没到保活间隔：不出事件。
        assert!(watcher.poll_at(start + 1_000).events.is_empty());
        let updates = watcher.poll_at(start + RUNNING_KEEPALIVE + 1);
        assert_eq!(updates.events.len(), 1);
        assert_eq!(updates.events[0].kind, AgentEventKind::Running);
        // 保活事件换了新 id，否则内核按 `provider:session:event_id` 去重会把它吃掉。
        assert_eq!(updates.events[0].event_id, "dsh-ProjectionKeepalive-2");
    }

    /// 文件被删（DSH 清了缓存 / 会话被删）：连续两轮读不到才判结束。
    #[test]
    fn a_vanished_file_ends_the_session_after_two_polls() {
        let (mut watcher, temp, path) = watched("dsh-vanish", true, false, "跑着");
        let start = now_of(&path, 1_000);
        assert_eq!(watcher.poll_at(start).events.len(), 1);

        std::fs::remove_file(&path).expect("删掉投影文件");
        // 第一轮读不到：只记账，不动灯。
        assert!(watcher.poll_at(start + 1_000).events.is_empty());
        let updates = watcher.poll_at(start + 2_000);
        assert_eq!(updates.events.len(), 1);
        assert_eq!(updates.events[0].kind, AgentEventKind::SessionFinished);
        // 收掉之后不再重复产事件（会话已从跟踪表里摘掉）。
        drop(temp);
        assert!(watcher.poll_at(start + 3_000).events.is_empty());
    }

    /// 一直没动过（DSH 退出、会话被晾着）：超过阈值就收灯。
    #[test]
    fn a_stale_file_ends_the_session() {
        let (mut watcher, _temp, path) = watched("dsh-stale", true, false, "被晾着的会话");
        let start = now_of(&path, 1_000);
        assert_eq!(watcher.poll_at(start).events.len(), 1);

        let updates = watcher.poll_at(start + STALE_END_MS + 1);
        assert_eq!(updates.events.len(), 1);
        assert_eq!(updates.events[0].kind, AgentEventKind::SessionFinished);
    }

    /// 用了第二个 provider 的会话：endpoint 跟着它换（同一份表求值，不串味）。
    #[test]
    fn endpoint_follows_the_provider_recorded_in_the_projection() {
        let (mut watcher, temp, path) = watched("dsh-endpoint", true, false, "换网关");
        assert_eq!(watcher.poll_at(now_of(&path, 1_000)).events.len(), 1);

        std::thread::sleep(Duration::from_millis(5));
        let switched = projection(true, false, "换网关").replace("opencode-go", "deepseek");
        temp.write(&format!("{SESSION}.json"), &switched);
        let updates = watcher.poll_at(now_of(&path, 2_000));
        // 灯态没变 → 没有事件；endpoint 的变化要等下一次出事件才带上，这是刻意的：
        // 一条只改地址的信号不值得让灯动一下。这里验证的是不 panic 且不误发事件。
        assert!(updates.events.is_empty());
    }

    /// 认得不出结构的投影：不动灯，也不 panic（DSH 改格式时 UFO 只能等能读懂的那份）。
    #[test]
    fn an_unreadable_projection_is_skipped_without_touching_the_light() {
        let (mut watcher, temp, path) = watched("dsh-broken", true, false, "跑着");
        assert_eq!(watcher.poll_at(now_of(&path, 1_000)).events.len(), 1);

        std::thread::sleep(Duration::from_millis(5));
        temp.write(&format!("{SESSION}.json"), "{ not json");
        assert!(watcher.poll_at(now_of(&path, 2_000)).events.is_empty());
    }

    /// `retain` 只留活着的会话（monitor 清理后调用）。
    #[test]
    fn retain_drops_sessions_the_registry_no_longer_knows() {
        let (mut watcher, _temp, path) = watched("dsh-retain", true, false, "跑着");
        watcher.poll_at(now_of(&path, 1_000));
        assert_eq!(watcher.sessions.len(), 1);

        watcher.retain(|_| false);
        assert!(watcher.sessions.is_empty());
    }

    /// 采集器在**没有 DSH 目录**的机器上必须安静地什么都不做。
    ///
    /// 指向一个确定不存在的目录，而不是依赖本机有没有 `~/.dsh` ——
    /// 开发机上装过 DSH，那个断言会读到真实会话；CI 上没装，两边表现必须一致。
    #[test]
    fn poll_without_a_projection_directory_yields_nothing() {
        let temp = TempDir::new("dsh-absent");
        let mut watcher = DeepseekHarnessWatcher::at(temp.path().join("no-such-dir"));
        let updates = watcher.poll_at(now_ms());
        assert!(updates.events.is_empty());
        assert!(updates.tokens.is_empty());
        assert!(watcher.sessions.is_empty());
    }

    /// 用默认位置构造时不 panic（没装 DSH 的机器上那几个路径全是 None）。
    #[test]
    fn the_default_watcher_is_constructible_everywhere() {
        let mut watcher = DeepseekHarnessWatcher::new();
        let _ = watcher.poll();
    }

    /// 过期会话不在每次发现里重新 stat（那一遍的开销只随历史会话数增长）。
    #[test]
    fn an_old_projection_is_not_rechecked_on_every_discovery() {
        let temp = TempDir::new("dsh-stale-recheck");
        let path = temp.write("session-old.json", &projection(false, false, "很旧的会话"));
        // 把 mtime 推回一小时前：它已经过了活跃窗口。
        let file = fs::File::options().write(true).open(&path).expect("open");
        file.set_modified(SystemTime::now() - Duration::from_secs(3_600))
            .expect("set mtime");
        drop(file);

        let mut watcher = DeepseekHarnessWatcher::at(temp.path().to_path_buf());
        let now = now_ms();
        let _ = watcher.poll_at(now);
        assert!(watcher.sessions.is_empty(), "过期的会话不该被登记");
        assert_eq!(watcher.stale_until.len(), 1, "应当记下「暂不 stat」");

        // 复检窗口内：即使它已经变新，也不再 stat（这正是省下来的那一遍）。
        let file = fs::File::options().write(true).open(&path).expect("open");
        file.set_modified(SystemTime::now()).expect("set mtime");
        drop(file);
        let _ = watcher.poll_at(now + 3_100);
        assert!(watcher.sessions.is_empty(), "窗口内不该重新判定");

        // 窗口过了：重新 stat，发现它是新的 → 登记。
        let _ = watcher.poll_at(now + STALE_RECHECK_MS + 1);
        assert_eq!(watcher.sessions.len(), 1);
    }
}
