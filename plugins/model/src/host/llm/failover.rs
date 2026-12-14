// SPDX-License-Identifier: GPL-3.0-only
//! 供应商不可用时**自动换一套档案**：把"收到告警 → 自己去后台点一下"变成一次心跳。
//!
//! ## 为什么需要它
//!
//! 2026-12-03 生产上 `apikey.casa` 那把密钥被上游停用（`401 API key is disabled`），
//! 熔断立刻生效、主人也收到了私聊告警——然后**没有人立刻去切**，她就在群里哑着。
//! 告警本身没错，错在它只到"通知"为止：能修的机器自己先修，人再决定要不要管。
//!
//! ## 判据只用观测到的结果
//!
//! 触发点就是熔断那一段（[`health::outage`]）：连续三次**终态**拒绝（401/402/403）
//! 才谈切换。可重试的失败（5xx / 429 / 超时）不进来——它们会自己变好，切过去反而
//! 是在抖动时换了一个模型。
//!
//! ## 切换的边界
//!
//! - **只切到体检通过的那套**：切换前对每套候选各发一条最小请求（与后台"测试连接"
//!   同一个探针），通了才写配置。没通就下一条，**绝不**把"没验证过的端点"写进
//!   `[server_config]`——那会把她从"哑着"变成"哑着还配错了"。
//! - **不动正在用的那套**：候选从当前 `[server_config]` 之外挑（判定与后台"正在用"
//!   共用 [`ProfilesFile::is_live`]）。
//! - **粘住，不自动切回**：原来的端点恢复与否不在这里判断——自动切回会造成来回抖动，
//!   换模型是显式动作，主人想回去点一下就行。
//! - **失败了不重试**：一套档案体检失败后 10 分钟内不再试（避免每次心跳都去撞同一个
//!   死端点）。这段记忆只影响自动切换，不影响后台手动应用。
//!
//! ## 它和通知的关系
//!
//! 切换由 [`crate::surf_entry`] 的告警心跳驱动，切换结果与告警合成**一条**消息发给主人
//! （见 [`outage_message`]）：先说坏消息（哪套拒绝、什么状态码），再说处结果（切到了
//! 哪套 / 一套都没能切过去）。分成两条会让人以为"又坏了一次"。

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::admin::model_api;
use crate::admin::model_profiles::{self, ModelProfile, ProfilesFile};
use crate::config;
use crate::config::ServerConfig;
use crate::host::llm::health::{self, ProviderOutage};

/// 探针与应用的返回值都要跨 `await` 传，统一成装箱的 future，好处是
/// [`execute`] 可以在用例里注入假探针（真的探针要出网，跑不了单测）。
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 一段故障里最多体检几套档案。
///
/// 3 是"够用"与"别把心跳占满"的折中：每套最多 [`PROBE_TIMEOUT`] 秒，三段就是
/// 24 秒，仍在 60 秒心跳之内（告警会晚这么久发出，所以这一格不能大）。档案再多也
/// 不该在一段故障里全试一遍——试到第三套还不通，更可能是网络/本机的问题，继续试
/// 只是把心跳拖死。
const MAX_CANDIDATES: usize = 3;

/// 单套体检的等待上限。比后台"测试连接"的 20 秒短：自动切换是在故障中做的，
/// 不能把一次心跳整条占完。
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// 体检失败的档案，这段时间内不再进候选。
///
/// 10 分钟是按"故障段间隔"取的：熔断冷却最长 5 分钟，一段故障期间会反复心跳；
/// 没有这段记忆就会每次心跳都去撞同一个刚拒绝过的端点。
const FAILED_TTL: Duration = Duration::from_secs(600);

/// 已经处理过的故障段号（[`ProviderOutage::segment`]）。
///
/// 心跳每 60 秒一次，而一段故障会持续很多次心跳；只按段号去重，一段只切一次。
static HANDLED_SEGMENT: AtomicU64 = AtomicU64::new(0);

/// 最近体检失败过的档案。
static FAILED: LazyLock<Mutex<Vec<FailedProbe>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// 一次失败的体检：给去重用 id，给消息用 label 与原因。
#[derive(Debug, Clone)]
struct FailedProbe {
    id: String,
    label: String,
    error: String,
    at: Instant,
}

/// 试过的一套档案（消息里逐条列出来）。
///
/// `id` 只用于"这套最近失败过"的去重，不进消息；消息里给人看的是 `label`。
#[derive(Debug, Clone)]
pub(crate) struct Tried {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) error: String,
}

/// 一次自动切换的结果。
///
/// 只有 [`Outcome::Switched`] 表示"现在的端点换了"；其余三个都表示**没换**，
/// 因此调用方不能把 `NotNeeded` 当成成功。
#[derive(Debug)]
pub(crate) enum Outcome {
    /// 当前没有故障段，或这一段已经处理过（心跳重复调用）。
    NotNeeded,
    /// 已经切到另一套档案。
    Switched { from: String, to: String },
    /// 有候选，但一套都没体检通过；`tried` 里是逐条原因。
    NothingUsable { tried: Vec<Tried> },
    /// 切换流程本身出了问题（读档案失败、体检通过但写配置失败）。
    Error(String),
}

/// 一段故障最多切一次：看一眼当前故障段，决定要不要切。
///
/// 这是心跳里调用的入口；重复调用只会返回 [`Outcome::NotNeeded`]。
pub(crate) async fn attempt() -> Outcome {
    let Some(outage) = health::outage() else {
        return Outcome::NotNeeded;
    };
    if HANDLED_SEGMENT.load(Ordering::Acquire) == outage.segment {
        return Outcome::NotNeeded;
    }
    let file = match model_profiles::load() {
        Ok(file) => file,
        // 读不出来不标"已处理"：下一次心跳还要再试，文件可能只是一时读不到。
        Err(error) => {
            return Outcome::Error(format!("读模型档案失败：{}", error.message()));
        }
    };
    // 到这里才算"这一段已经管过了"：读档案失败不该吃掉这一次切换机会。
    HANDLED_SEGMENT.store(outage.segment, Ordering::Release);

    let live = config::get();
    let server = live.server_config();
    let from = describe_live(&file, server);
    let candidates = candidates(&file, server, Instant::now());
    if candidates.is_empty() {
        return Outcome::NothingUsable {
            tried: recently_failed(Instant::now()),
        };
    }
    let Some(executed) = execute(candidates, probe_profile, |profile| {
        apply_profile(profile, server.clone(), outage.segment)
    })
    .await
    else {
        return Outcome::NotNeeded;
    };
    for item in &executed.tried {
        remember_failure(item);
    }
    if let Some(error) = executed.error {
        return Outcome::Error(error);
    }
    match executed.switched {
        Some(profile) => Outcome::Switched {
            from,
            to: profile.label.clone(),
        },
        None => Outcome::NothingUsable {
            tried: executed.tried,
        },
    }
}

/// 一段故障里要试的档案：不是正在用的那套、自己填得全、最近没体检失败过，按文件顺序。
///
/// 顺序是**用户在档案页排的顺序**：不另设优先级字段——档案列表本来就是"我配过的几套"，
/// 再加一个排序字段只会多一份要说清的口径。
fn candidates(file: &ProfilesFile, server: &ServerConfig, now: Instant) -> Vec<ModelProfile> {
    let blocked = blocked_ids(now);
    file.profiles()
        .iter()
        .filter(|profile| !file.is_live(&profile.id, server))
        .filter(|profile| usable(profile))
        .filter(|profile| !blocked.iter().any(|id| id == &profile.id))
        .take(MAX_CANDIDATES)
        .cloned()
        .collect()
}

/// 这套档案自己够不够格去体检。
///
/// 只检查本地能判定的问题：协议不支持、模型名或地址为空、要鉴权却没有密钥。
/// 网络通不通不在这里判断——那是体检的事。
fn usable(profile: &ModelProfile) -> bool {
    if ServerConfig::validate_chat_target(&profile.wire_api, &profile.url).is_err()
        || profile.model_name.trim().is_empty()
    {
        return false;
    }
    !profile.requires_auth || !profile.api_key.trim().is_empty()
}

/// 当前正在用的那套叫什么：档案里有就报档案名，没有（手工改过配置）就报端点本身。
fn describe_live(file: &ProfilesFile, server: &ServerConfig) -> String {
    if let Some(profile) = file
        .profiles()
        .iter()
        .find(|profile| file.is_live(&profile.id, server))
    {
        return profile.label.clone();
    }
    let model = server.model_name().trim();
    let url = server.url().trim();
    match (model.is_empty(), url.is_empty()) {
        (true, true) => "当前端点".to_string(),
        (false, true) => model.to_string(),
        (true, false) => url.to_string(),
        (false, false) => format!("{model} @ {url}"),
    }
}

/// 最近 [`FAILED_TTL`] 内体检失败过的档案 id（顺带把过期的清掉）。
fn blocked_ids(now: Instant) -> Vec<String> {
    let mut guard = FAILED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|item| now.saturating_duration_since(item.at) < FAILED_TTL);
    guard.iter().map(|item| item.id.clone()).collect()
}

/// 最近失败的那批（给"一套都没试"的消息用：要能说出为什么没试）。
fn recently_failed(now: Instant) -> Vec<Tried> {
    let mut guard = FAILED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|item| now.saturating_duration_since(item.at) < FAILED_TTL);
    guard
        .iter()
        .map(|item| {
            let minutes = now.saturating_duration_since(item.at).as_secs() / 60;
            Tried {
                id: item.id.clone(),
                label: item.label.clone(),
                error: format!("{} 分钟前体检失败，暂时跳过：{}", minutes, item.error),
            }
        })
        .collect()
}

/// 记一条体检失败。
fn remember_failure(tried: &Tried) {
    let now = Instant::now();
    let mut guard = FAILED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|item| now.saturating_duration_since(item.at) < FAILED_TTL && item.id != tried.id);
    guard.push(FailedProbe {
        id: tried.id.clone(),
        label: tried.label.clone(),
        error: tried.error.clone(),
        at: now,
    });
}

/// 逐套体检并按顺序应用第一套通的。
///
/// 返回"切到了哪套"（没切成是 `None`）、试过的那批原因，以及"体检通过但应用失败"
/// 这种流程错误（它不是端点的问题，不该被写成"这套不通"）。
/// 若探针在等待期间过期，返回 None，既不切换也不登记过期的失败记录。
async fn execute<P, A>(plan: Vec<ModelProfile>, probe: P, apply: A) -> Option<Executed>
where
    P: Fn(ModelProfile) -> BoxFuture<'static, Result<String, String>>,
    A: Fn(ModelProfile) -> BoxFuture<'static, Result<bool, String>>,
{
    let mut tried = Vec::new();
    for profile in plan {
        match probe(profile.clone()).await {
            Ok(_) => match apply(profile.clone()).await {
                Ok(false) => return None,
                Ok(true) => {
                    return Some(Executed {
                        switched: Some(profile),
                        tried,
                        error: None,
                    });
                }
                Err(error) => {
                    // 体检通过说明端点本身是好的；写配置失败是另一回事，
                    // 继续试下一套只会把同样的写盘错误再撞一遍。
                    return Some(Executed {
                        switched: None,
                        tried,
                        error: Some(format!(
                            "「{}」体检通过，但应用失败：{}",
                            profile.label, error
                        )),
                    });
                }
            },
            Err(error) => tried.push(Tried {
                id: profile.id,
                label: profile.label,
                error,
            }),
        }
    }
    Some(Executed {
        switched: None,
        tried,
        error: None,
    })
}

/// [`execute`] 的完整回执。
struct Executed {
    switched: Option<ModelProfile>,
    tried: Vec<Tried>,
    error: Option<String>,
}

/// 用与后台"测试连接"同一个探针体检一套档案；外面再套一层更短的超时。
fn probe_profile(profile: ModelProfile) -> BoxFuture<'static, Result<String, String>> {
    Box::pin(async move {
        let key = profile.api_key.trim().to_string();
        let api_key = if key.is_empty() { None } else { Some(key) };
        match kovi::tokio::time::timeout(
            PROBE_TIMEOUT,
            model_api::probe(&profile, api_key.as_deref()),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(format!("体检超时（{} 秒）", PROBE_TIMEOUT.as_secs())),
        }
    })
}

/// 把档案应用进 `[server_config]`（与后台点"应用"同一个实现）。
fn apply_profile(
    profile: ModelProfile,
    server: ServerConfig,
    segment: u64,
) -> BoxFuture<'static, Result<bool, String>> {
    Box::pin(async move {
        model_api::apply_saved_profile(&profile, &server, segment)
            .await
            .map_err(|error| error.message().to_string())
    })
}

/// 切换发生在**告警之后**时补的那一句。
///
/// 正常路径下切换结果与告警合成一条（[`outage_message`]）。但有一种次序：上一次心跳
/// 读档案失败（没切成，告警照发），这一次心跳才切成功——那时这一段已经"通知过"了，
/// 按段去重会把切换咽掉。换模型不能静默发生，所以这里单独补一句；除此之外返回
/// `None`（其余情形没有要补的东西）。
pub(crate) fn switch_notice(outcome: &Outcome) -> Option<String> {
    match outcome {
        Outcome::Switched { from, to } => Some(format!(
            "【模型已自动切换】外部对话模型已从「{from}」切到「{to}」。\n\n\
             上一段故障的告警已经发过，这条补上切换结果。"
        )),
        Outcome::NotNeeded | Outcome::NothingUsable { .. } | Outcome::Error(_) => None,
    }
}

/// 告警正文：坏消息（哪套、什么状态码、从什么时候起）+ 处置建议 + 自动切换的结果。
///
/// **建议必须按状态码来**（[`health::advice_for`]）：401 的告警里出现"余额不足"
/// 会把主人引去充值，而真正要换的是密钥（2026-12-03 就是这么误导的）。
pub(crate) fn outage_message(outage: &ProviderOutage, outcome: &Outcome) -> String {
    let mut text = format!("【模型告警】{}。", outage.summary());
    let advice = health::advice_for(outage.status);
    if !advice.is_empty() {
        text.push_str("\n\n");
        text.push_str(advice);
    }
    match outcome {
        Outcome::NotNeeded => {}
        Outcome::Switched { from, to } => {
            text.push_str(&format!(
                "\n\n已自动从「{from}」切到「{to}」，对话会接着走；切过去就粘住，不会自动切回。"
            ));
        }
        Outcome::NothingUsable { tried } if tried.is_empty() => {
            text.push_str("\n\n没有可切换的备选档案：模型档案里没有第二套能用的端点。");
        }
        Outcome::NothingUsable { tried } => {
            text.push_str("\n\n没能切到任何一套后备档案：");
            for item in tried {
                text.push_str(&format!("\n- {}：{}", item.label, item.error));
            }
        }
        Outcome::Error(error) => {
            text.push_str(&format!("\n\n自动切换没能完成：{error}"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::llm::health::STATE_TEST_LOCK;
    use std::path::PathBuf;
    use std::sync::MutexGuard;

    /// 这些用例共用两份全局状态（故障段号、失败记忆），必须串行并各自清干净。
    fn reset() -> MutexGuard<'static, ()> {
        let guard = STATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        HANDLED_SEGMENT.store(0, Ordering::Release);
        FAILED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        guard
    }

    /// 一套档案的 TOML 片段。
    fn profile_toml(id: &str, label: &str, url: &str, model: &str, key: &str) -> String {
        format!(
            "[[profiles]]\nid = \"{id}\"\nlabel = \"{label}\"\nurl = \"{url}\"\nmodel_name = \"{model}\"\nwire_api = \"chat_completions\"\nthinking_mode = \"disabled\"\nsupports_vision = false\nrequires_auth = true\nmax_output_tokens = 1200\napi_key = \"{key}\"\n"
        )
    }

    /// 把一段 TOML 写进临时档案文件（每个用例一个目录，互不影响）。
    fn profiles_file(tag: &str, body: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kovi-failover-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("应能建临时目录");
        let path = dir.join(model_profiles::PROFILES_FILE);
        std::fs::write(&path, body).expect("应能写入档案");
        path
    }

    /// 候选只该是"不是正在用的那套、自己填得全、最近没失败过"的那些。
    ///
    /// **变异对照**：去掉 `is_live` 那道过滤 ⇒ 正在用的那套会进候选（第一条红）；
    /// 去掉 `usable` ⇒ 缺密钥/缺模型名的那套会进候选（第二条红）。
    #[test]
    fn candidates_exclude_the_live_profile_and_incomplete_ones() {
        let _guard = reset();
        let path = profiles_file(
            "candidates",
            &format!(
                "{}{}{}",
                profile_toml(
                    "live",
                    "在用的",
                    "https://api.deepseek.com",
                    "deepseek-flash",
                    "sk-live"
                ),
                profile_toml(
                    "spare",
                    "备用",
                    "https://tokenrhythm.studio/v1",
                    "deepseek-v4-flash",
                    "sk-spare"
                ),
                profile_toml(
                    "nokey",
                    "没有密钥",
                    "https://apikey.casa/v1",
                    "gpt-6.1-sol",
                    ""
                )
            ),
        );
        let file = model_profiles::load_at(&path).expect("应能读档案");
        let server =
            model_profiles::test_server(true, "https://api.deepseek.com", "deepseek-flash");

        let picked = candidates(&file, &server, Instant::now());
        let ids: Vec<&str> = picked.iter().map(|profile| profile.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["spare"],
            "候选不该包含正在用（live）与填不全（nokey）的档案：{ids:?}"
        );
    }

    #[test]
    fn unsupported_profiles_never_consume_failover_slots() {
        let _guard = reset();
        let old = profile_toml("old", "旧协议", "https://old.example", "m", "test")
            .replace("chat_completions", "responses");
        let chat = profile_toml("chat", "可用", "https://chat.example", "m", "test");
        let path = profiles_file("protocol", &format!("{old}{chat}"));
        let file = model_profiles::load_at(&path).unwrap();
        let plan = candidates(&file, &ServerConfig::default(), Instant::now());
        let executed = kovi::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(execute(
                plan,
                |_| Box::pin(async { Ok("HTTP 200".into()) }),
                |_| Box::pin(async { Ok(true) }),
            ))
            .unwrap();
        assert_eq!(executed.switched.unwrap().id, "chat");
    }

    /// 体检失败过的档案要跳过，过了 TTL 再回到候选里。
    ///
    /// **变异对照**：去掉 `blocked_ids` 那道过滤 ⇒ TTL 内的那套仍会被选上，第一条红。
    #[test]
    fn recently_failed_profiles_are_skipped_until_the_ttl_expires() {
        let _guard = reset();
        let path = profiles_file(
            "ttl",
            &format!(
                "{}{}",
                profile_toml(
                    "live",
                    "在用的",
                    "https://api.deepseek.com",
                    "deepseek-flash",
                    "sk-live"
                ),
                profile_toml(
                    "spare",
                    "备用",
                    "https://tokenrhythm.studio/v1",
                    "m",
                    "sk-spare"
                )
            ),
        );
        let file = model_profiles::load_at(&path).expect("应能读档案");
        let server =
            model_profiles::test_server(true, "https://api.deepseek.com", "deepseek-flash");
        remember_failure(&Tried {
            id: "spare".to_string(),
            label: "备用".to_string(),
            error: "端点返回 400：模型已关闭".to_string(),
        });

        assert!(
            candidates(&file, &server, Instant::now()).is_empty(),
            "刚失败过的档案不该再被挑中"
        );

        let later = Instant::now() + FAILED_TTL + Duration::from_secs(1);
        let picked = candidates(&file, &server, later);
        assert_eq!(
            picked.len(),
            1,
            "TTL 过了要重新给机会——否则一次抖动会把它永久踢出候选"
        );
    }

    /// 第一套体检不通就试第二套，通了就切过去；没切到的原因要留着。
    ///
    /// **变异对照**：把"第一个 Ok 就返回"改成"最后一个 Ok 生效" ⇒ 第二条断言红。
    #[test]
    fn execute_switches_to_the_first_profile_that_answers() {
        let _guard = reset();
        let plan = vec![
            sample_profile("a", "第一套"),
            sample_profile("b", "第二套"),
            sample_profile("c", "第三套"),
        ];
        let executed = kovi::tokio::runtime::Runtime::new()
            .expect("应能建运行时")
            .block_on(execute(
                plan,
                |profile| {
                    Box::pin(async move {
                        if profile.id == "a" {
                            Err("端点返回 401：API key is disabled".to_string())
                        } else {
                            Ok("端点返回 200 OK".to_string())
                        }
                    })
                },
                |_| Box::pin(async { Ok(true) }),
            ))
            .unwrap();

        assert_eq!(
            executed.switched.map(|profile| profile.id),
            Some("b".to_string()),
            "应该切到第一套体检通过的"
        );
        assert_eq!(executed.tried.len(), 1, "失败的那套要留下原因");
        assert!(
            executed.tried[0].error.contains("401"),
            "原因要带上上游给的话：{:?}",
            executed.tried[0]
        );
        assert!(executed.error.is_none());
    }

    /// 体检通过但应用失败，要如实报成"流程错误"，不能写成"这套不通"。
    #[test]
    fn execute_reports_apply_failures_separately_from_unreachable_endpoints() {
        let _guard = reset();
        let executed = kovi::tokio::runtime::Runtime::new()
            .expect("应能建运行时")
            .block_on(execute(
                vec![sample_profile("a", "第一套")],
                |_| Box::pin(async { Ok("端点返回 200 OK".to_string()) }),
                |_| Box::pin(async { Err("配置文本过大".to_string()) }),
            ))
            .unwrap();
        let error = executed.error.expect("应用失败要报出来");
        assert!(error.contains("体检通过"), "{error}");
        assert!(error.contains("配置文本过大"), "{error}");
    }

    fn sample_profile(id: &str, label: &str) -> ModelProfile {
        ModelProfile {
            id: id.to_string(),
            label: label.to_string(),
            url: "https://example.invalid/v1".to_string(),
            model_name: "m".to_string(),
            wire_api: "chat_completions".to_string(),
            thinking_mode: "disabled".to_string(),
            supports_vision: false,
            requires_auth: true,
            max_output_tokens: 1200,
            api_key: "sk-test".to_string(),
        }
    }

    /// 401 的告警里**不能**出现"余额"——2026-12-03 就是被这句话引去查余额的。
    ///
    /// **变异对照**：把 `advice_for` 换回一句通用的余额建议 ⇒ 第一条红。
    #[test]
    fn the_alert_never_tells_the_owner_to_recharge_a_disabled_key() {
        let _guard = reset();
        let outage = ProviderOutage {
            status: 401,
            detail: "API key is disabled".to_string(),
            consecutive: 3,
            since: chrono::Local::now(),
            last_at: chrono::Local::now(),
            suppressed: 1,
            segment: 7,
        };
        let text = outage_message(
            &outage,
            &Outcome::NothingUsable {
                tried: vec![Tried {
                    id: "spare".to_string(),
                    label: "备用".to_string(),
                    error: "端点返回 401：API key is disabled".to_string(),
                }],
            },
        );
        assert!(!text.contains("余额"), "401 的告警不能说余额：{text}");
        assert!(text.contains("密钥"), "401 的告警要指向密钥：{text}");
        assert!(
            text.contains("没能切到任何一套后备档案"),
            "要如实说自动切换没成功：{text}"
        );
        assert!(text.contains("备用"), "要点名试过哪套：{text}");
    }

    /// 切换发生在告警之后时才有补充说明；其余结果不该多发一条消息。
    #[test]
    fn only_a_completed_switch_produces_a_follow_up_notice() {
        let _guard = reset();
        let switched = switch_notice(&Outcome::Switched {
            from: "在用的".to_string(),
            to: "备用".to_string(),
        })
        .expect("切成功了要补一句");
        assert!(switched.contains("「在用的」"), "{switched}");
        assert!(switched.contains("「备用」"), "{switched}");
        assert!(switch_notice(&Outcome::NotNeeded).is_none());
        assert!(switch_notice(&Outcome::NothingUsable { tried: vec![] }).is_none());
        assert!(switch_notice(&Outcome::Error("boom".to_string())).is_none());
    }

    /// 切成功了就说清"从哪套切到哪套"，并且不误导成"需要人工处理"。
    #[test]
    fn a_successful_switch_says_where_it_went() {
        let _guard = reset();
        let outage = ProviderOutage {
            status: 402,
            detail: "余额不足".to_string(),
            consecutive: 3,
            since: chrono::Local::now(),
            last_at: chrono::Local::now(),
            suppressed: 0,
            segment: 8,
        };
        let text = outage_message(
            &outage,
            &Outcome::Switched {
                from: "在用的".to_string(),
                to: "备用".to_string(),
            },
        );
        assert!(text.contains("已自动从「在用的」切到「备用」"), "{text}");
        assert!(text.contains("余额"), "402 仍然该说余额：{text}");
    }
}
