// SPDX-License-Identifier: GPL-3.0-only
//! 同一会话内，只有工具回执或任务验证能产生经历。只保存固定类别和时间，
//! 不复制搜索词、网址、聊天内容、坐标或命令输出。旧会话缺此字段时按空处理。

use serde::{Deserialize, Serialize};

use crate::{allowlist, blog, js::Val, mc, plan, search, tools::ToolOutcome};

const HISTORY: &str = "activityReceipts";
const LIMIT: usize = 24;
const WINDOW_MS: f64 = 14.0 * 86_400_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Activity {
    Search,
    Astronomy,
    Music,
    Photography,
    Programming,
    ReadPage,
    Fishing,
    Farming,
    Mining,
    Crafting,
    Building,
    Draft,
    Quote,
    BlogPost,
    QzonePost,
    Sticker,
    VerifiedTask,
}

impl Activity {
    // 来源和措辞一起由代码约束，不能把搜索当成掌握知识，把草稿说成已发布。
    fn fact(self) -> &'static str {
        match self {
            Self::Search => "检索到了网页资料",
            Self::Astronomy => "检索到了天文相关资料",
            Self::Music => "检索到了音乐相关资料",
            Self::Photography => "检索到了摄影相关资料",
            Self::Programming => "检索到了编程相关资料",
            Self::ReadPage => "读取了网页",
            Self::Fishing => "在 Minecraft 钓过鱼",
            Self::Farming => "在 Minecraft 种了作物",
            Self::Mining => "在 Minecraft 挖过方块",
            Self::Crafting => "在 Minecraft 合成了物品",
            Self::Building => "在 Minecraft 放置了方块",
            Self::Draft => "在博客建了文章草稿",
            Self::Quote => "向博客提交了摘抄待审",
            Self::BlogPost => "发过博客动态",
            Self::QzonePost => "发过 QQ 空间动态",
            Self::Sticker => "收藏了表情",
            Self::VerifiedTask => "一项安排通过了命令验证",
        }
    }

    fn interest(self) -> Option<&'static str> {
        Some(match self {
            Self::Astronomy => "天文",
            Self::Music => "音乐",
            Self::Photography => "摄影",
            Self::Programming => "编程",
            Self::Fishing => "游戏钓鱼",
            Self::Farming => "游戏种植",
            Self::Mining | Self::Building | Self::Crafting => "游戏采集和建造",
            Self::Draft | Self::Quote => "写作和摘抄",
            Self::Sticker => "收藏表情",
            _ => return None,
        })
    }
}

fn search_topic(query: &str) -> Activity {
    for (topic, words) in [
        (Activity::Astronomy, ["天文", "星空", "月相"]),
        (Activity::Music, ["音乐", "作曲", "乐理"]),
        (Activity::Photography, ["摄影", "构图", "相机"]),
        (Activity::Programming, ["编程", "Rust", "Python"]),
    ] {
        if words.iter().any(|word| query.contains(word)) {
            return topic;
        }
    }
    Activity::Search
}

// MC 的宿主已解开成功响应的 result。只认动作自己的完成字段，
// 排队的目标、计划、重复放置、没有产出的操作都不作数。
fn activity(name: &str, outcome: &ToolOutcome) -> Option<Activity> {
    let v = &outcome.value;
    if outcome.is_error
        || outcome.sent_held
        || outcome.pending_query.is_some()
        || v.get("ok").is_false()
        || v.get("held").is_true()
        || v.get("indeterminate").is_true()
    {
        return None;
    }
    let nonempty = |field| v.get(field).as_str().is_some_and(|s| !s.trim().is_empty());
    Some(match allowlist::canonical_name(name) {
        mc::MC_FISH_TOOL if v.get("fished").is_true() => Activity::Fishing,
        mc::MC_PLANT_TOOL if nonempty("planted") => Activity::Farming,
        mc::MC_MINE_TOOL
            if v.get("mined")
                .as_array()?
                .iter()
                .any(|b| b.get("name").as_str().is_some_and(|s| !s.is_empty())) =>
        {
            Activity::Mining
        }
        mc::MC_CRAFT_TOOL
            if nonempty("crafted")
                && matches!(v.get("count"), Val::Num(n) if *n > 0.0 && n.is_finite()) =>
        {
            Activity::Crafting
        }
        mc::MC_PLACE_TOOL if nonempty("placed") && !v.get("already").is_true() => {
            Activity::Building
        }
        _ if !v.get("ok").is_true() => return None,
        search::WEB_SEARCH_TOOL
            if v.get("results")
                .as_str()?
                .lines()
                .any(|line| line.starts_with("1. ")) =>
        {
            search_topic(v.get("query").as_str()?)
        }
        search::WEB_FETCH_TOOL if nonempty("content") => Activity::ReadPage,
        blog::CREATE_ARTICLE_TOOL if nonempty("id") => Activity::Draft,
        blog::SUBMIT_QUOTE_TOOL if nonempty("id") => Activity::Quote,
        blog::POST_MOMENT_TOOL if nonempty("id") => Activity::BlogPost,
        blog::QZONE_POST_TOOL if nonempty("tid") => Activity::QzonePost,
        "qq_collect_sticker" if nonempty("stickerId") && !v.get("alreadyCollected").is_true() => {
            Activity::Sticker
        }
        _ => return None,
    })
}

pub(crate) fn confirmed(name: &str, outcome: &ToolOutcome) -> bool {
    activity(name, outcome).is_some()
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Receipt {
    at: f64,
    activity: Activity,
}

fn recent(st: &Val, now: f64) -> Vec<Receipt> {
    st.get(HISTORY)
        .as_array()
        .unwrap_or_default()
        .iter()
        .rev()
        .take(LIMIT)
        .filter_map(|v| serde_json::from_value::<Receipt>(v.to_json()).ok())
        .filter(|r| r.at > 0.0 && (0.0..WINDOW_MS).contains(&(now - r.at)))
        .collect()
}

pub(crate) fn record_tool(st: &mut Val, name: &str, outcome: &ToolOutcome, now: f64) {
    let Some(activity) = activity(name, outcome) else {
        return;
    };
    if !now.is_finite() || now <= 0.0 {
        return;
    }
    let mut rows = recent(st, now);
    let today = plan::local_day_start(now);
    rows.retain(|r| r.activity != activity || r.at < today);
    rows.truncate(LIMIT - 1);
    rows.reverse();
    rows.push(Receipt { at: now, activity });
    st.set(HISTORY, Val::from_json(&serde_json::json!(rows)));
}

pub(crate) fn prompt(st: &Val, key: &str, plans: &[Val], now: f64) -> String {
    let mut rows = recent(st, now);
    // 来源是后台验证成功的时间戳，不读计划书、主观完成声明或命令输出。
    if key.starts_with("private:")
        && let Some(at) = plans
            .iter()
            .filter(|p| {
                p.get("key").as_str() == Some(key)
                    && p.get("kind").as_str() == Some(plan::KIND_TASK)
            })
            .filter_map(|p| match p.get("payload").get("lastVerifiedAt") {
                Val::Num(at) if *at > 0.0 && (0.0..WINDOW_MS).contains(&(now - at)) => Some(*at),
                _ => None,
            })
            .max_by(f64::total_cmp)
    {
        rows.push(Receipt {
            at,
            activity: Activity::VerifiedTask,
        });
    }
    if rows.is_empty() {
        return String::new();
    }
    rows.sort_by(|a, b| b.at.total_cmp(&a.at));
    let mut seen = Vec::new();
    let mut facts = Vec::new();
    for row in &rows {
        if !seen.contains(&row.activity) {
            seen.push(row.activity);
            facts.push(format!(
                "{} {}",
                plan::local(row.at).format("%m-%d"),
                row.activity.fact()
            ));
            if facts.len() == 3 {
                break;
            }
        }
    }
    let mut result = format!(
        "【近期经历·本会话回执】{}。只在相关时自然接续，不编细节，不代表有权限重做或发布。",
        facts.join("，")
    );
    // 不拿同一天连点工具的次数冒充稳定兴趣，也不把别人的要求当作自己的喜好。
    for topic in rows.iter().filter_map(|r| r.activity.interest()) {
        let days: std::collections::BTreeSet<_> = rows
            .iter()
            .filter(|r| r.activity.interest() == Some(topic))
            .map(|r| plan::local(r.at).date_naive())
            .collect();
        if days.len() >= 3 {
            result.push_str(&format!(
                "近两周有 {} 天接触过{topic}，可作为兴趣线索，别认定为偏好。",
                days.len()
            ));
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_800_000_000_000.0;
    const DAY: f64 = 86_400_000.0;
    const KEY: &str = "private:7";

    fn ok(value: serde_json::Value) -> ToolOutcome {
        ToolOutcome::from_parts(Val::from_json(&value), false, false, false)
    }

    #[test]
    fn only_real_receipts_generate_experiences_and_no_raw_text_is_kept() {
        let mut st = Val::obj();
        let mut failed = ok(serde_json::json!({"fished":true}));
        failed.is_error = true;
        record_tool(&mut st, mc::MC_FISH_TOOL, &failed, NOW);
        for (name, value) in [
            (
                search::WEB_SEARCH_TOOL,
                serde_json::json!({"ok":true,"query":"星空","results":"没有找到结果。"}),
            ),
            (mc::MC_MINE_TOOL, serde_json::json!({"mined":[]})),
            (
                mc::MC_CRAFT_TOOL,
                serde_json::json!({"crafted":"stick","count":0}),
            ),
            (
                mc::MC_PLACE_TOOL,
                serde_json::json!({"placed":"dirt","already":true}),
            ),
            (
                mc::MC_GOAL_TOOL,
                serde_json::json!({"ok":true,"goal":"稍后做"}),
            ),
            (
                "qq_collect_sticker",
                serde_json::json!({"ok":true,"alreadyCollected":true,"stickerId":"foo"}),
            ),
            (
                blog::CREATE_ARTICLE_TOOL,
                serde_json::json!({"ok":true,"id":"foo","held":true}),
            ),
        ] {
            record_tool(&mut st, name, &ok(value), NOW);
        }
        assert_eq!(st, Val::obj());
        let receipt = ok(serde_json::json!({"ok":true,"id":"保密","message":"私密原文"}));
        record_tool(&mut st, blog::CREATE_ARTICLE_TOOL, &receipt, NOW);
        let restored = Val::from_json(&st.to_json());
        let p = prompt(&restored, KEY, &[], NOW);
        assert!(p.contains("文章草稿") && !p.contains("已发布"));
        assert!(!st.to_json().to_string().contains("密"));
        assert!(prompt(&restored, KEY, &[], NOW - 1.0).is_empty());
        assert!(prompt(&restored, KEY, &[], NOW + WINDOW_MS).is_empty());
    }

    #[test]
    fn repeated_interest_requires_distinct_days_and_the_history_is_bounded() {
        let mut st = Val::obj();
        let receipt = ok(serde_json::json!({"ok":true,"query":"天文 保密","results":"1. 保密"}));
        for i in 0..32 {
            record_tool(
                &mut st,
                search::WEB_SEARCH_TOOL,
                &receipt,
                NOW + f64::from(i),
            );
        }
        assert_eq!(st.get(HISTORY).as_array().unwrap().len(), 1);
        record_tool(&mut st, search::WEB_SEARCH_TOOL, &receipt, NOW + DAY);
        assert!(!prompt(&st, KEY, &[], NOW + DAY).contains("兴趣线索"));
        record_tool(&mut st, search::WEB_SEARCH_TOOL, &receipt, NOW + DAY * 2.0);
        let p = prompt(&st, KEY, &[], NOW + DAY * 2.0);
        assert!(p.contains("3 天接触过天文"), "{p}");
        assert!(!st.to_json().to_string().contains("保密"));
        assert!(prompt(&Val::obj(), "group:1", &[], NOW + DAY * 2.0).is_empty());
        for day in 3..=15 {
            let at = NOW + f64::from(day) * DAY;
            record_tool(
                &mut st,
                mc::MC_FISH_TOOL,
                &ok(serde_json::json!({"fished":true,"gained":0})),
                at,
            );
            record_tool(
                &mut st,
                mc::MC_PLANT_TOOL,
                &ok(serde_json::json!({"planted":"wheat"})),
                at,
            );
        }
        assert_eq!(st.get(HISTORY).as_array().unwrap().len(), LIMIT);
        let p = prompt(&st, KEY, &[], NOW + DAY * 15.0);
        assert!(p.contains("钓过鱼") && !p.contains("天文"));
    }

    #[test]
    fn verified_daily_task_is_recalled_only_in_its_original_conversation() {
        let args = Val::obj()
            .with("title", "私密标题")
            .with("goal", "私密目标")
            .with("verify", "私密命令")
            .with("dueAtMs", NOW + 60_000.0)
            .with("repeatKind", "daily");
        let mut row = plan::build_row(&args, KEY, NOW).unwrap();
        let st = Val::obj();
        for passed in [false, true] {
            let run = plan::mark_running(&mut row, NOW);
            assert!(plan::done(&mut row, run, NOW, "私密回执"));
            assert!(prompt(&st, KEY, std::slice::from_ref(&row), NOW).is_empty());
            plan::settle_verify(&mut row, NOW, passed, "私密输出");
            let p = prompt(&st, KEY, std::slice::from_ref(&row), NOW);
            assert_eq!(p.contains("通过了命令验证"), passed);
            assert!(!p.contains("私密"));
        }
        assert_eq!(plan::status_of(&row), plan::STATUS_PLANNED);
        assert!(prompt(&st, "private:8", std::slice::from_ref(&row), NOW).is_empty());
        assert!(prompt(&st, KEY, &[row], NOW + WINDOW_MS).is_empty());
    }
}
