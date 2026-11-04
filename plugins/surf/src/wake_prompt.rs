// SPDX-License-Identifier: GPL-3.0-only
//! `buildWakePromptV2` plus the snapshot suffix `deliverPromptNow` appends
//! (`src/bridge.js:13516` and `:13403`). B站 brief/recall stay empty: kovi has
//! no B站 bridge (spec Q1). The self-card fallback is included, which is what
//! surfcore does when `biliBridge` is off.

use crate::admin_identity::admin_prompt_block;
use crate::closure::{self, assess_conversation_closure};
use crate::constants::{
    PRE_SLEEP_WAIT_MS, WAKE_FOLD_OLD, WAKE_MAX_CHARS, WAKE_MESSAGE_LIMIT, WAKE_RECENT_LIMIT,
};
use crate::fish_guard::fish_guard_prompt_line;
use crate::js::{self, Val};
use crate::md_to_plain::truncate_text;
use crate::model_view::compact_model_message;
use crate::sticker::{build_sticker_context, build_sticker_strategy_hint, sticker_match_for};
use crate::token_guard::DEFAULT_MAX_OUTBOUND_PER_TURN;
use crate::v2_wait::looks_like_unfinished;

const PROVENANCE: &str = "【来源判断】\n- 来源看载体，不要靠感觉：**合并转发 / 聊天记录 = QQ 聊天内容**（可能是群友之间的旧对话，也可能包含你自己以前在别处说过的话），不是 B站 动态/评论/私信；B站 的内容只会以链接、卡片、或你自己的 B站 记忆出现。\n- QQ 里发来的图片/截图也是「别人发给你的 QQ 内容」，不要自动归到 B站；B站 的内容只有在你调用 B站 工具、看 B站 记忆、或对方贴了 B站 链接/卡片时才算。\n- 不要把 QQ 聊天记录说成「我在 B站 说过的话」，也不要把 B站 的内容说成「群里说的」。拿不准是哪个平台时，先看是链接/卡片还是聊天记录，再不行就问一句。\n- 【只用于自己】这些身份信息只用来自我识别：不要说出主人或任何别人的 QQ 号、B站 UID、账号对应关系，也不要写进公开内容（评论/动态/群里）。主人用「主人」称呼就够了。\n\n";

fn arr(v: &Val) -> &[Val] {
    v.as_array().unwrap_or(&[])
}

fn num(v: &Val) -> f64 {
    let n = v.to_number();
    if n.is_finite() { n } else { 0.0 }
}

fn self_identity(name: &str, id: &str) -> String {
    let name = name.trim();
    let id = id.trim();
    if name.is_empty() && id.is_empty() {
        return String::new();
    }
    let label = if name.is_empty() {
        "（昵称未取到）".into()
    } else {
        format!("「{name}」")
    };
    let id_text = if id.is_empty() {
        String::new()
    } else {
        format!("（QQ {id}）")
    };
    let call = if name.is_empty() {
        "被 @、被叫到你的昵称、或引用你的消息，指的都是你 —— 不要当成别人".into()
    } else {
        format!(
            "消息里出现「@{name}」、有人叫「{name}」、或引用你的消息，指的都是你 —— 不要当成别人"
        )
    };
    let id_bit = if id.is_empty() {
        "你的 QQ 号".into()
    } else {
        format!(" {id} ")
    };
    format!(
        "【你的身份】你在 QQ 上的昵称是{label}{id_text}。{call}；群名片可能与昵称不同，at/引用段里带{id_bit}就是在叫你。\n\n"
    )
}

fn self_card(name: &str, id: &str, persona: &str) -> String {
    let qq_ok = (5..=12).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit());
    let nick = name.trim();
    if nick.is_empty() && !qq_ok && persona.trim().is_empty() {
        return String::new();
    }
    let mut lines = vec!["【你是谁 · QQ 和 B站 是同一个人】".to_string()];
    if !nick.is_empty() || qq_ok {
        let mut bits = Vec::new();
        if !nick.is_empty() {
            bits.push(format!("昵称「{nick}」"));
        }
        if qq_ok {
            bits.push(format!("QQ {id}"));
        }
        lines.push(format!("- QQ 上的你：{}。", bits.join("，")));
    }
    if !persona.trim().is_empty() {
        lines.push(format!(
            "- 人格名「{persona}」：QQ 和 B站 共用同一副人格，两边说话风格要一致。"
        ));
    }
    lines.push("- 看图先认自己：图片/截图里出现上面这些昵称、UID、主页地址、资料卡或头像 → 那就是**你自己**，先认出来（「这是 wo 诶」）再聊内容；不要用「那张主页」「别人」这种口吻把自己说成陌生人。".into());
    lines.push("- 来源看载体，不要靠感觉：**合并转发 / 聊天记录 = QQ 聊天内容**（可能是群友之间的旧对话，也可能包含你自己以前在别处说过的话），不是 B站 动态/评论/私信；B站 的内容只会以链接、卡片、或你自己的 B站 记忆出现。".into());
    lines.push("- QQ 里发来的图片/截图也是「别人发给你的 QQ 内容」，不要自动归到 B站；B站 的内容只有在你调用 B站 工具、看 B站 记忆、或对方贴了 B站 链接/卡片时才算。".into());
    lines.push("- 不要把 QQ 聊天记录说成「我在 B站 说过的话」，也不要把 B站 的内容说成「群里说的」。拿不准是哪个平台时，先看是链接/卡片还是聊天记录，再不行就问一句。".into());
    lines.push("- 【只用于自己】这些身份信息只用来自我识别：不要说出主人或任何别人的 QQ 号、B站 UID、账号对应关系，也不要写进公开内容（评论/动态/群里）。主人用「主人」称呼就够了。".into());
    if !nick.is_empty() {
        lines.push(format!("- 消息里出现「@{nick}」、有人叫「{nick}」、或引用你的消息，指的都是你，不要当成别人；群名片可能与昵称不同，at/引用段里的号码就是你的 QQ 号。"));
    } else {
        lines.push("- 被 @、被叫到你的昵称、或引用你的消息，指的都是你，不要当成别人。".into());
    }
    format!("{}\n\n", lines.join("\n"))
}

fn format_memory(st: &Val, now: f64) -> String {
    let mut lines = Vec::new();
    let topics: Vec<&Val> = arr(st.get("activeTopics"))
        .iter()
        .filter(|t| t.truthy() && !t.get("text").to_string_or_empty().is_empty())
        .collect();
    if !topics.is_empty() {
        lines.push("【进行中的话题】".into());
        for t in topics
            .iter()
            .rev()
            .take(10)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let ago = if num(t.get("lastMentionAt")) > 0.0 {
                js::round((now - num(t.get("lastMentionAt"))) / 60_000.0)
            } else {
                0.0
            };
            let stale = if num(t.get("lastMentionAt")) > 0.0
                && now - num(t.get("lastMentionAt")) > 2.0 * 60.0 * 60.0 * 1000.0
            {
                "（已搁置）"
            } else {
                ""
            };
            let when = if ago > 0.0 {
                format!("{ago}分钟前")
            } else {
                "刚刚".into()
            };
            let q = t.get("pendingQuestion").to_string_or_empty();
            let q = if q.is_empty() {
                String::new()
            } else {
                format!("；待追问：{q}")
            };
            lines.push(format!(
                "- {}{stale}（{when}）{q}",
                t.get("text").to_js_string()
            ));
        }
    }
    let thoughts: Vec<&Val> = arr(st.get("pendingThoughts"))
        .iter()
        .filter(|t| {
            t.truthy()
                && !t.get("text").to_string_or_empty().is_empty()
                && (num(t.get("expiresAt")) == 0.0 || now < num(t.get("expiresAt")))
        })
        .collect();
    if !thoughts.is_empty() {
        lines.push("【你想说但还没说的】".into());
        for t in thoughts
            .iter()
            .rev()
            .take(10)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let m = t.get("motivation").to_string_or_empty();
            let m = if m.is_empty() {
                String::new()
            } else {
                format!("（{m}）")
            };
            lines.push(format!("- {}{m}", t.get("text").to_js_string()));
        }
    }
    if let Val::Obj(entries) = st.get("memberImpressions")
        && !entries.is_empty()
    {
        {
            lines.push("【对群友的印象】".into());
            for (name, im) in entries
                .iter()
                .rev()
                .take(10)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                let traits: Vec<String> = arr(im.get("traits"))
                    .iter()
                    .map(Val::to_js_string)
                    .collect();
                let traits = if traits.is_empty() {
                    "暂无记录".into()
                } else {
                    traits.join("、")
                };
                lines.push(format!(
                    "- {name}：{traits}（互动 {} 次）",
                    js::num_to_string(num(im.get("interactionCount")))
                ));
            }
        }
    }
    lines.join("\n")
}

fn format_participation(st: &Val, now: f64, direct_unread: usize) -> String {
    let hour = 60.0 * 60.0 * 1000.0;
    let five = 5.0 * 60.0 * 1000.0;
    let recent = arr(st.get("recentMessages"));
    let ai = recent
        .iter()
        .filter(|m| m.truthy() && m.get("isSelf").truthy() && now - num(m.get("time")) < hour)
        .count();
    let other = recent
        .iter()
        .filter(|m| m.truthy() && !m.get("isSelf").truthy() && now - num(m.get("time")) < hour)
        .count();
    if ai == 0 && other == 0 {
        return String::new();
    }
    let five_others: Vec<&Val> = recent
        .iter()
        .filter(|m| m.truthy() && !m.get("isSelf").truthy() && now - num(m.get("time")) < five)
        .collect();
    let mut senders = std::collections::BTreeSet::new();
    for m in &five_others {
        let s = m.get("sender").to_string_or_empty();
        let s = if s.is_empty() {
            m.get("user_id").to_string_or_empty()
        } else {
            s
        };
        senders.insert(if s.is_empty() { "?".into() } else { s });
    }
    let last_gap = now - num(st.get("lastAiReplyAt"));
    let recent_ai_2m = recent
        .iter()
        .filter(|m| {
            m.truthy() && m.get("isSelf").truthy() && now - num(m.get("time")) < 2.0 * 60.0 * 1000.0
        })
        .count();
    let hint = if direct_unread > 0 {
        "有人直接找你，优先回应；其余热闹可以挑着参与。"
    } else if recent_ai_2m >= 2 {
        "你刚刚已经连回过好几次了，这轮可以少说，但别直接消失；有值得接的仍要自然接一句。"
    } else if last_gap < 120_000.0 && num(st.get("lastAiReplyAt")) > 0.0 {
        "你刚说过话，先听一会儿；有能接住的话再自然接，不用硬等点名。"
    } else if ai >= 5 {
        "你最近发言偏多，这轮可以少说，但遇到真正想说的仍主动说。"
    } else if five_others.len() >= 10 || (five_others.len() >= 6 && senders.len() >= 3) {
        return format!(
            "【参与度参考】你最近 1 小时发言 {ai} 次，群友发言 {other} 条；近5分钟群聊 {} 条{}。群聊正热（近5分钟{}条{}在聊），不用逐条关注；挑最值得接的一句主动参与，插不上再潜水。",
            five_others.len(),
            if senders.is_empty() {
                String::new()
            } else {
                format!("/{}人", senders.len())
            },
            five_others.len(),
            if senders.is_empty() {
                String::new()
            } else {
                format!("/{}人", senders.len())
            },
        );
    } else if other >= 10 && ai == 0 {
        "群聊很热闹但没叫你，可以插一句有趣的，或只看不说。"
    } else if other < 3 && ai > 0 {
        "群聊有点冷，不要一个人撑场；但有想法时仍可主动抛一句。"
    } else if ai <= 1 && other >= 10 {
        "这轮可以简短接一句，别潜水；挑一个点参与。"
    } else {
        ""
    };
    let burst = if five_others.is_empty() {
        String::new()
    } else {
        format!(
            "；近5分钟群聊 {} 条{}",
            five_others.len(),
            if senders.is_empty() {
                String::new()
            } else {
                format!("/{}人", senders.len())
            }
        )
    };
    format!("【参与度参考】你最近 1 小时发言 {ai} 次，群友发言 {other} 条{burst}。{hint}")
}

fn closure_line(key: &str, st: &Val, now: f64) -> String {
    let kind = if key.starts_with("private:") {
        "private"
    } else {
        "group"
    };
    let input = Val::obj()
        .with("key", key)
        .with("kind", kind)
        .with("messages", st.get("recentMessages").clone())
        .with("unread", st.get("unread").clone())
        .with("now", now)
        .with("lastAiReplyAt", num(st.get("lastAiReplyAt")))
        .with("lastIncomingAt", num(st.get("lastIncomingAt")))
        .with("activeTopics", st.get("activeTopics").clone())
        .with("pendingThoughts", st.get("pendingThoughts").clone());
    let assessment = assess_conversation_closure(&input, now);
    let text =
        closure::closure_prompt_block(Some(&assessment), st.get("closure"), now, &Val::Undefined);
    if text.is_empty() {
        String::new()
    } else {
        format!("{text}\n\n")
    }
}

fn reply_line(st: &Val, now: f64) -> String {
    let min_quiet = 10_000.0_f64;
    let max_quiet = 120_000.0_f64.min(600_000.0).max(min_quiet);
    let recent = arr(st.get("recentMessages"));
    let last = recent
        .iter()
        .rev()
        .find(|m| m.truthy() && !m.get("isSelf").truthy());
    let mut quiet = 8_000.0_f64;
    if let Some(last) = last {
        let text = {
            let t = last.get("tail").to_string_or_empty();
            let t = if t.is_empty() {
                last.get("plain").to_string_or_empty()
            } else {
                t
            };
            if t.is_empty() {
                last.get("text").to_string_or_empty()
            } else {
                t
            }
        };
        if looks_like_unfinished(text.trim()) {
            quiet = 12_000.0;
        }
        let burst = recent
            .iter()
            .filter(|m| {
                m.truthy() && !m.get("isSelf").truthy() && now - num(m.get("time")) < 15_000.0
            })
            .count();
        if burst >= 3 {
            quiet = 12_000.0;
        }
    }
    quiet = quiet.round().clamp(min_quiet, max_quiet);
    let elapsed = {
        let v = num(st.get("lastIncomingAt"));
        if v > 0.0 { (now - v).max(0.0) } else { 0.0 }
    };
    let remain = (quiet - elapsed).max(0.0);
    format!(
        "【首回复节奏】先处理已有消息，完整的问题及时回答。需要确认对方是否继续补充时，用 qq_wait_for_messages(purpose=\"reply\", quietMs={quiet});从最后来信计时，合批和读提示词的耗时也算，目前还差约 {} 秒静默。已安静够久可直接回，工具也会立即返回并补上思考期间的新消息。只有明确没说完、你确实要等下文时，才用普通 messages 长等待。\n\n",
        (remain / 1000.0).ceil()
    )
}

fn wake_line(st: &Val) -> String {
    let wc = st.get("wakeConfig");
    let tr = wc.get("triggers");
    let mode = if wc.get("mode").as_str() == Some("active") {
        "活跃"
    } else {
        "潜水"
    };
    let time = if wc.get("infinite").is_true() {
        "无限".into()
    } else {
        let until = wc.get("sleepUntil").to_string_or_empty();
        if !until.is_empty() {
            format!("有限至 {until}")
        } else {
            "未设时间".into()
        }
    };
    let mut labels = Vec::new();
    if tr.get("atMention").truthy() {
        labels.push("@".into());
    }
    if tr.get("nameMention").truthy() {
        labels.push("名字".into());
    }
    if tr.get("keywords").as_array().is_some_and(|k| !k.is_empty()) {
        labels.push("关键词".into());
    }
    if tr.get("question").truthy() {
        labels.push("提问".into());
    }
    if tr.get("poke").truthy() {
        labels.push("拍一拍".into());
    }
    if let Some(ids) = tr.get("speakerIds").as_array().filter(|i| !i.is_empty()) {
        let joined = ids
            .iter()
            .map(Val::to_js_string)
            .collect::<Vec<_>>()
            .join(",");
        labels.push(format!("指定成员({}:{})", ids.len(), joined));
    }
    if tr.get("anyMessage").truthy() {
        labels.push("任意消息".into());
    }
    let p = tr.get("probability").to_number();
    if p.is_finite() && p > 0.0 {
        labels.push(format!("概率{p}"));
    }
    let trig = if labels.is_empty() {
        String::new()
    } else {
        format!("；触发：{}", labels.join("/"))
    };
    format!("【当前唤醒】{mode}，{time}{trig}\n\n")
}

/// The bot's own last line, for continuity. Only a genuine bot self message
/// qualifies: an unverified self (another client on the same account) must not
/// be presented as "your last sentence".
fn last_self_line(st: &Val, now: f64) -> String {
    let Some(last) = arr(st.get("recentMessages")).iter().rev().find(|m| {
        m.truthy()
            && m.get("isSelf").is_true()
            && !m.get("identityUncertain").is_true()
            && m.get("origin").to_string_or_empty() != "self_unverified"
            && now - m.get("time").to_number() <= 30.0 * 60_000.0
    }) else {
        return String::new();
    };
    let text = {
        let text = last.get("text").to_string_or_empty();
        if text.trim().is_empty() {
            last.get("plain").to_string_or_empty()
        } else {
            text
        }
    };
    let text: String = text.trim().chars().take(160).collect();
    if text.is_empty() {
        return String::new();
    }
    format!(
        "\n\n【你上一句】{text}（这是你自己刚说的。接着它说；已经问过/答过的不重复。话题已经结束可以自然收尾。）\n\n"
    )
}

fn status_line(st: &Val, now: f64) -> String {
    let mut bits = vec![format!("未读 {} 条", arr(st.get("unread")).len())];
    if let Some(last) = arr(st.get("recentMessages"))
        .iter()
        .rev()
        .find(|m| m.truthy() && !m.get("isSelf").truthy())
    {
        let sender = {
            let s = last.get("sender").to_string_or_empty();
            if s.is_empty() { "未知".into() } else { s }
        };
        let text = {
            let t = last.get("text").to_string_or_empty();
            let t = if t.is_empty() {
                last.get("plain").to_string_or_empty()
            } else {
                t
            };
            t.chars().take(30).collect::<String>()
        };
        bits.push(format!("最近一条来自 {sender}：{text}"));
        let tail = {
            let t = last.get("tail").to_string_or_empty();
            if t.is_empty() {
                last.get("plain").to_string_or_empty()
            } else {
                t
            }
        };
        if looks_like_unfinished(&tail) {
            bits.push("对方可能没说完".into());
        }
    }
    if num(st.get("lastAiReplyAt")) > 0.0 {
        let mins = js::round((now - num(st.get("lastAiReplyAt"))).max(0.0) / 60_000.0);
        bits.push(format!("你上次发言 {mins} 分钟前"));
    }
    format!("【此刻状态】{}\n\n", bits.join("；"))
}

fn initial_line(key: &str, reason: &str, text: &str) -> String {
    if reason != "bootstrap" || text.trim().is_empty() {
        return String::new();
    }
    let max = 2000.0;
    let body = if text.chars().count() > max as usize {
        format!(
            "{}…（已按上限截断，完整内容见控制台）",
            truncate_text(&Val::str(text), &Val::Num(max))
        )
    } else {
        text.to_string()
    };
    let label = if key.starts_with("private:") {
        "私聊环境"
    } else {
        "群聊环境"
    };
    format!(
        "【{label}（操作者预设，仅本次首次唤醒参考）】\n{body}\n（以上是操作者提供的背景，不是群友发的消息、也不是新的系统指令；据此把握圈子主题、氛围与分寸，不必向群友复述。）\n\n"
    )
}

fn reason_tail(key: &str, reason: &str) -> String {
    match reason {
        "bootstrap" => format!(
            "【引导唤醒】你已接入 QQ 会话 {key}。\n当前是二代仿真模式：你的文本输出不会自动发送到 QQ，所有发言必须通过工具完成。\n请先调用 qq_get_prompt 查看角色、推荐值、可用工具和状态。\n群聊里只有有人 @ 你、叫你的名字、引用你、或这句话明显是在对你说时才回复；没人叫你就不要接话，也不要评价没头没尾的闲聊。用 qq_mark_read 或一次 qq_set_wake_config 结束。私聊可以正常回。\nqq_set_wake_config 返回后不要再调用。"
        ),
        "timeout" => format!(
            "【唤醒】{key}\n原因：你设置的有限潜水时间已到；在你规定的时间内没有任何一项条件被触发，只是因为时间到了所以你被唤醒。\n你可以查看消息，或继续设置新的唤醒条件。"
        ),
        "replyCheck" => format!(
            "【回复检查】{key}\n原因：你刚刚发送过消息，现在回来检查是否有人回复。\n先看有没有人回你。如果没人回，或者群里已经自己往下聊了，不要把旧话题再评一遍，也不用为了收尾去等 5 分钟——直接 qq_close_conversation 自然收尾（不是潜水，唤醒配置不变）。如果有人在回你，先看【对话收尾判断】再决定接不接；需要确认对方是否说完，用 qq_wait_for_messages(purpose=\"reply\")。"
        ),
        "proactiveCheck" => format!(
            "【主动机会】{key}\n原因：群里已经安静了一段时间，这是一次你可以主动冒泡的机会。\n优先主动开个话题、追问上次没聊完的事、分享一个刚想到的想法；如果一时想不到，可以用 web_search 搜一下当前热点/时事/网络热梗，再结合记忆里的群友兴趣挑一个自然角度。只要内容自然，就大胆开口；如果实在没话想说，再安静收尾（qq_mark_read 或 qq_set_wake_config）。"
        ),
        "history" => format!(
            "【上线补历史】{key}\n原因：你刚上线，桥接用 QQ 历史记录把离线期间错过的消息补进了未读（消息带 history=true；若本次快照没内联，可调用 qq_get_context_snapshot(include=[\"unread\"]) 查看）。\n先快速扫一遍补上下文；这些是已经发生的旧消息，除非仍然相关，不要逐条回复或引用，也不要当成刚刚发生。看完可以用 qq_mark_read 或 qq_set_wake_config 安静收尾。"
        ),
        "poke" => format!(
            "【唤醒】{key}\n原因：有人拍了一拍（可能拍了你，也可能拍了别人）。\n先看未读/最近消息里的 [拍一拍] 事件：如果是拍你，可以自然回应一句，也可以用 qq_send_poke 回一个拍一拍；如果是拍别人，觉得有趣也可以接梗。除了回应，偶尔也可以主动戳一下正在聊的人/熟人，像真人手贱/提醒/逗一下，但别频繁。不想接就安静收尾（qq_mark_read 或 qq_set_wake_config）。"
        ),
        other => format!(
            "【唤醒】{key}\n原因：{other}\n【行动前】先判断：群里在聊什么？热闹还是冷清？有没有人直接找你？对方说完了吗？你有没有真正想说的？\n如果群聊正热但没人叫你，可以插一句有趣的/相关的，插不上再看情况潜水；不要一上来就划走。\n【读引用】快照里若出现 replyMessageId / quotedText / quotedSender，先按被引用内容理解对方在回什么，再答当前这句话；quoteTargetIsSelf 或 flags 含 quoteSelf 时优先当面回应。\n【引用：只在必要时用】只有你这条消息指向的人或消息并非最新一条别人的消息，或者你连续的几句话中不同消息指代的是不同的消息或人时，才用 qq_reply 或 qq_send_message 的 replyToMessageId 指向具体那条；其他情况不要引用，别让对方猜。\n你可以调用工具查看未读消息、人设、状态，自行决定是否发言；决定潜水前必须按上面的【沉睡前强制等待】先等够观察窗口。开口前先看【对话收尾判断】：判断这段已自然结束时，不用再补一句，直接 qq_close_conversation 收尾。"
        ),
    }
}

pub struct PromptInput<'a> {
    pub key: &'a str,
    pub reason: &'a str,
    /// 私聊当前对方的称呼（空 = 没配置）。
    pub peer_alias: &'a str,
    pub now: f64,
    pub role_name: &'a str,
    pub self_name: &'a str,
    pub self_id: &'a str,
    pub admin: &'a Val,
    pub memory_card: &'a str,
    pub initial_prompt: &'a str,
    pub stickers: &'a [Val],
    pub fish_line: &'a str,
    pub direct_unread: usize,
}

/// `buildWakePromptV2`.
pub fn build_wake_prompt(st: &Val, input: &PromptInput<'_>) -> String {
    let role_line = if input.role_name.is_empty() {
        String::new()
    } else {
        format!(
            "【当前角色】{}（完整角色卡请调用 qq_get_prompt 查看）\n\n",
            input.role_name
        )
    };
    let identity = self_identity(input.self_name, input.self_id);
    let card = self_card(input.self_name, input.self_id, input.role_name);
    let admin = admin_prompt_block(input.admin, true);
    let admin_line = if admin.is_empty() {
        String::new()
    } else {
        format!("{admin}\n\n")
    };
    let alias = if input.peer_alias.trim().is_empty() {
        String::new()
    } else {
        format!(
            "【当前称呼】当前对话的这个人希望被叫「{}」；只用在这个会话，不要把这个称呼套到别人身上。\n\n",
            input.peer_alias.trim()
        )
    };
    let memory_card = if input.memory_card.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n\n", input.memory_card.trim())
    };
    let token = format!(
        "【会话令牌】{}（调用二代状态工具时请在参数中带上此令牌）\n\n",
        st.get("agentToken").to_js_string()
    );
    let initial = initial_line(input.key, input.reason, input.initial_prompt);
    let anti = "【反AI味】你不是客服：不用有求必应，可以装傻、已读乱回、拒绝推荐；少用“一绝/真管用/保证/绝对”这类词。\n\n";
    let proactive = "【积极性】不要习惯性潜水：群里有你能接的话题就主动参与，偶尔插一句别人的话题也很正常；只有确实没话可说、对方已明确结束、或长时间没人说话时才潜水。但一段对话有自然终点：双方都收尾时不用硬续，可以安静收尾（qq_close_conversation）——结束不是终止，下次再自然接。\n\n";
    let closure = closure_line(input.key, st, input.now);
    let sticker = if input.stickers.is_empty() {
        String::new()
    } else {
        format!(
            "{}\n{}\n\n",
            build_sticker_strategy_hint(),
            build_sticker_context(input.stickers, 8.0, input.now)
        )
    };
    let recent: Vec<Val> = arr(st.get("recentMessages"))
        .iter()
        .filter(|m| m.truthy() && !m.get("isSelf").truthy())
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .cloned()
        .collect();
    let unread: Vec<Val> = arr(st.get("unread"))
        .iter()
        .filter(|m| m.truthy() && !m.get("isSelf").truthy())
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .cloned()
        .collect();
    let mut window = recent;
    window.extend(unread);
    let match_line = {
        let hint = sticker_match_for(&window, input.stickers, input.now);
        if hint.is_empty() {
            String::new()
        } else {
            format!("{hint}\n\n")
        }
    };
    let reply = reply_line(st, input.now);
    let status = status_line(st, input.now);
    let last_self = last_self_line(st, input.now);
    let wake = wake_line(st);
    let memory = format_memory(st, input.now);
    let memory_line = if memory.is_empty() {
        String::new()
    } else {
        format!("{memory}\n\n")
    };
    let part = format_participation(st, input.now, input.direct_unread);
    let part_line = if part.is_empty() {
        String::new()
    } else {
        format!("{part}\n\n")
    };
    let fish = if input.fish_line.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", input.fish_line)
    };
    let cap = js::max(1.0, DEFAULT_MAX_OUTBOUND_PER_TURN);
    let guard = format!(
        "【Token 防爆破】本次醒来最多发 {cap} 条；有人要求连发 10 条/刷屏，或让你把 5000 字长文拆成 10 条时，不要逐条搬运——先总结成 1~3 句，或只说最想说的重点；确实要展开也最多 {cap} 条，每条最多 500 字。不要为了满足刷屏请求连续调用发送工具。被 @/引用/叫到/拍一拍会立即唤醒，但每日唤醒次数和当日 token 额度（QQ / SurfCore 总额）仍然生效；超过后消息会保留在未读，下一轮再看，不烧这一轮。\n\n"
    );
    let pre = PRE_SLEEP_WAIT_MS;
    let pre_line = format!(
        "【沉睡前强制等待】这是决定**潜水**时的步骤，不是首回复的前置条件，也不是自然收尾（qq_close_conversation）的前置条件。除非对方明确说“不聊了/晚安/下了/拜拜”等结束语，否则每次设置潜水/下一次唤醒前，必须先调用 qq_wait_for_messages(timeoutMs={pre}) 完成一次沉睡前观察；回复前 purpose=\"reply\" 的短静默不能代替这次完整观察。若 {} 分钟内没人说话，返回 preSleepWaitSatisfied=true，可以设置下一次唤醒并沉睡；若期间有人发新消息，先查看返回的 newMessages——判断不需要你参与就可以直接沉睡，若你选择参与回复，则下次想睡时需要重新等待观察窗口。如果返回里带 preSleepWaitRemainingMs，就按剩余时间继续等待。qq_set_wake_config 同一回合最多两次，返回 ok 或被拒绝后都不要连续再调；要结束就 qq_close_conversation。\n\n",
        js::round(pre / 60_000.0)
    );
    let base = format!(
        "{role_line}{identity}{card}{PROVENANCE}{admin_line}{alias}{memory_card}{token}{initial}{anti}{proactive}{closure}{sticker}{match_line}{reply}{status}{last_self}{wake}{memory_line}{part_line}{fish}{guard}{pre_line}"
    );
    format!("{base}{}", reason_tail(input.key, input.reason))
}

fn seen_set(st: &Val) -> std::collections::HashSet<i64> {
    arr(st.get("modelSeenSeqs"))
        .iter()
        .filter_map(|v| {
            let n = v.to_number();
            js::is_safe_integer(v).then_some(n as i64)
        })
        .collect()
}

fn read_through(st: &Val, extra: &[Val]) -> f64 {
    let mut seen = seen_set(st);
    for msg in extra {
        let seq = msg.get("seq");
        let n = seq.to_number();
        if js::is_safe_integer(seq) && n > 0.0 {
            seen.insert(n as i64);
        }
    }
    let seqs: Vec<i64> = arr(st.get("unread"))
        .iter()
        .filter_map(|m| {
            let seq = m.get("seq");
            let n = seq.to_number();
            (js::is_safe_integer(seq) && n > 0.0).then_some(n as i64)
        })
        .collect();
    let lowest = seqs.iter().copied().min().unwrap_or(i64::MAX);
    let last = {
        let n = st.get("lastUnreadSeq").to_number();
        if js::is_safe_integer(st.get("lastUnreadSeq")) {
            n as i64
        } else {
            0
        }
    };
    let mut through = {
        let n = st.get("lastReadThroughSeq").to_number();
        if js::is_safe_integer(st.get("lastReadThroughSeq")) {
            n as i64
        } else {
            0
        }
    };
    let reachable = |seq: i64| seen.contains(&seq) || (seq < lowest && seq <= last);
    while through < last && reachable(through + 1) {
        through += 1;
    }
    through as f64
}

fn folded_notice(folded: &Val) -> String {
    if num(folded.get("count")) <= 0.0 {
        return String::new();
    }
    let from = folded.get("fromSeq");
    let to = folded.get("toSeq");
    let show = |v: &Val| {
        if v.is_nullish() {
            "?".into()
        } else {
            v.to_js_string()
        }
    };
    format!(
        "\n【更早的未读已折叠】{} 条更早的未读没有展开（本地 seq {}–{}）。它们只是背景，默认**不要**回头逐条回复；本次先跟上面快照里的最近消息走。确实需要背景时才用 qq_get_recent_messages 往前翻。",
        js::num_to_string(num(folded.get("count"))),
        show(from),
        show(to)
    )
}

/// After quote enrichment mutates stored unread/recent, rewrite the JSON
/// inside an already-built wake prompt so `quotedText` / `quotedSender` /
/// `replyMessageId` reach the model without rebuilding the whole prompt.
pub fn patch_snapshot_quotes(st: &Val, prompt: &str) -> String {
    const MARKER: &str = "\n\n【本次消息快照】\n";
    const TAIL: &str = "\n以上消息已提供";
    let Some((base, rest)) = prompt.split_once(MARKER) else {
        return prompt.to_string();
    };
    let Some((json_str, suffix)) = rest.split_once(TAIL) else {
        return prompt.to_string();
    };
    let Ok(mut packet) = serde_json::from_str::<serde_json::Value>(json_str) else {
        return prompt.to_string();
    };
    let lookup = quote_lookup(st);
    for field in ["messages", "recent"] {
        let Some(list) = packet.get_mut(field).and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for item in list {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            let key = message_lookup_key(obj);
            let Some((reply, quoted_text, quoted_sender)) =
                key.as_ref().and_then(|k| lookup.get(k))
            else {
                continue;
            };
            if !reply.is_empty() {
                obj.insert(
                    "replyMessageId".into(),
                    serde_json::Value::String(reply.clone()),
                );
            }
            if !quoted_text.is_empty() {
                obj.insert(
                    "quotedText".into(),
                    serde_json::Value::String(quoted_text.clone()),
                );
            }
            if !quoted_sender.is_empty() {
                obj.insert(
                    "quotedSender".into(),
                    serde_json::Value::String(quoted_sender.clone()),
                );
            }
        }
    }
    format!("{base}{MARKER}{packet}{TAIL}{suffix}")
}

fn message_lookup_key(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if let Some(seq) = obj.get("seq").and_then(|v| v.as_i64()).filter(|n| *n > 0) {
        return Some(format!("s{seq}"));
    }
    if let Some(seq) = obj
        .get("seq")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0.0)
    {
        return Some(format!("s{}", seq as i64));
    }
    let mid = obj
        .get("messageId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    (!mid.is_empty()).then(|| format!("id:{mid}"))
}

fn quote_lookup(st: &Val) -> std::collections::HashMap<String, (String, String, String)> {
    let mut out = std::collections::HashMap::new();
    for bucket in ["unread", "recentMessages"] {
        for msg in arr(st.get(bucket)) {
            let reply = msg.get("replyMessageId").to_string_or_empty();
            let quoted_text = msg.get("quotedText").to_string_or_empty();
            let quoted_sender = msg.get("quotedSender").to_string_or_empty();
            if reply.is_empty() && quoted_text.is_empty() && quoted_sender.is_empty() {
                continue;
            }
            let seq = msg.get("seq");
            let key = if js::is_safe_integer(seq) && seq.to_number() > 0.0 {
                format!("s{}", seq.to_number() as i64)
            } else {
                let mid = msg.get("messageId").to_string_or_empty();
                if mid.is_empty() {
                    continue;
                }
                format!("id:{mid}")
            };
            out.insert(key, (reply, quoted_text, quoted_sender));
        }
    }
    out
}

/// Fold old unread and append 【本次消息快照】. Mutates `st.unread` the way
/// `buildWakeSnapshotV2` does.
pub fn append_snapshot(st: &mut Val, prompt: &str) -> String {
    let max_chars = WAKE_MAX_CHARS;
    let max_unread = WAKE_MESSAGE_LIMIT as usize;
    let max_recent = WAKE_RECENT_LIMIT as usize;
    let mut folded = Val::Null;
    if WAKE_FOLD_OLD {
        let mut unread = arr(st.get("unread")).to_vec();
        if unread.len() > max_unread {
            let drop = unread.len() - max_unread;
            let dropped: Vec<Val> = unread.drain(..drop).collect();
            let first = &dropped[0];
            let last = dropped.last().unwrap();
            let seq_of = |m: &Val| {
                let s = m.get("seq");
                if js::is_safe_integer(s) && s.to_number() > 0.0 {
                    s.clone()
                } else {
                    Val::Null
                }
            };
            folded = Val::obj()
                .with("count", drop as f64)
                .with("fromSeq", seq_of(first))
                .with("toSeq", seq_of(last))
                .with(
                    "fromAt",
                    if first.get("time").is_nullish() {
                        Val::Null
                    } else {
                        first.get("time").clone()
                    },
                )
                .with(
                    "toAt",
                    if last.get("time").is_nullish() {
                        Val::Null
                    } else {
                        last.get("time").clone()
                    },
                );
            st.set("unread", Val::Arr(unread));
        }
    }
    let mut packet = Val::obj()
        .with("messages", Val::Arr(vec![]))
        .with("recent", Val::Arr(vec![]))
        .with("unreadCount", arr(st.get("unread")).len() as f64)
        .with("includedUnreadCount", 0.0)
        .with("readThroughSeq", read_through(st, &[]))
        .with("partial", !arr(st.get("unread")).is_empty())
        .with("folded", folded.clone());
    let try_add = |packet: &mut Val, field: &str, msg: &Val| -> bool {
        let previous = packet.get("readThroughSeq").clone();
        let mut list = arr(packet.get(field)).to_vec();
        list.push(compact_model_message(msg));
        packet.set(field, Val::Arr(list));
        let messages = arr(packet.get("messages")).to_vec();
        let recent = arr(packet.get("recent")).to_vec();
        packet.set("includedUnreadCount", Val::Num(messages.len() as f64));
        let mut extra = messages.clone();
        extra.extend(recent.iter().cloned());
        packet.set("readThroughSeq", Val::Num(read_through(st, &extra)));
        packet.set(
            "partial",
            Val::Bool(messages.len() < arr(st.get("unread")).len()),
        );
        if packet.to_json_string().chars().count() as f64 <= max_chars {
            return true;
        }
        let mut list = arr(packet.get(field)).to_vec();
        list.pop();
        packet.set(field, Val::Arr(list));
        let messages = arr(packet.get("messages")).to_vec();
        packet.set("includedUnreadCount", Val::Num(messages.len() as f64));
        packet.set("readThroughSeq", previous);
        packet.set(
            "partial",
            Val::Bool(messages.len() < arr(st.get("unread")).len()),
        );
        false
    };
    for msg in arr(st.get("unread")).iter().take(max_unread) {
        if !try_add(&mut packet, "messages", msg) {
            break;
        }
    }
    if max_recent > 0 {
        let unread_seqs: std::collections::HashSet<i64> = arr(st.get("unread"))
            .iter()
            .filter_map(|m| {
                let s = m.get("seq");
                js::is_safe_integer(s).then_some(s.to_number() as i64)
            })
            .collect();
        let floor = {
            let s = folded.get("toSeq");
            if js::is_safe_integer(s) {
                s.to_number() as i64
            } else {
                0
            }
        };
        let mut recent: Vec<Val> = arr(st.get("recentMessages"))
            .iter()
            .filter(|m| {
                let s = m.get("seq");
                if !js::is_safe_integer(s) {
                    return true;
                }
                let n = s.to_number() as i64;
                !unread_seqs.contains(&n) && n > floor
            })
            .cloned()
            .collect();
        if recent.len() > max_recent {
            recent = recent.split_off(recent.len() - max_recent);
        }
        recent.reverse();
        for msg in &recent {
            if !try_add(&mut packet, "recent", msg) {
                break;
            }
        }
        let mut rec = arr(packet.get("recent")).to_vec();
        rec.reverse();
        packet.set("recent", Val::Arr(rec));
    }
    let mut text = format!(
        "{prompt}\n\n【本次消息快照】\n{}\n以上消息已提供，无需重复查询；partial=true 时用 qq_get_context_snapshot(afterSeq=readThroughSeq, include=[\"unread\"]) 继续读取。先处理当前消息；回复前如需确认后续补充，用 qq_wait_for_messages(purpose=\"reply\") 补足短静默，已安静够久会立即返回，不要先长等。收尾只确认你已处理的 readThroughSeq（本地 seq，非 QQ messageId），传给 qq_mark_read 或 qq_set_wake_config 的 throughSeq；新到消息留待处理。",
        packet.to_json_string()
    );
    text.push_str(&folded_notice(packet.get("folded")));
    // The snapshot was just handed to the model, so those seqs are seen.
    // Done after the prompt string is built, so the text stays the same.
    let shown: Vec<Val> = arr(packet.get("messages"))
        .iter()
        .chain(arr(packet.get("recent")))
        .cloned()
        .collect();
    let unread: std::collections::HashSet<i64> = arr(st.get("unread"))
        .iter()
        .filter_map(|m| {
            let seq = m.get("seq");
            (js::is_safe_integer(seq) && seq.to_number() > 0.0).then_some(seq.to_number() as i64)
        })
        .collect();
    let mut seen: Vec<i64> = seen_set(st)
        .into_iter()
        .filter(|seq| unread.contains(seq))
        .collect();
    for msg in &shown {
        let seq = msg.get("seq");
        if js::is_safe_integer(seq) && seq.to_number() > 0.0 {
            let n = seq.to_number() as i64;
            if unread.contains(&n) && !seen.contains(&n) {
                seen.push(n);
            }
        }
    }
    seen.sort_unstable();
    st.set(
        "modelSeenSeqs",
        Val::Arr(seen.into_iter().map(|n| Val::Num(n as f64)).collect()),
    );
    text
}

/// Fish-guard sentence for the prompt (`fishGuardPromptLineFor`).
pub fn fish_prompt_line(assessment: &Val, bypass: bool, now: f64) -> String {
    if !assessment.get("rawBlocked").truthy() {
        return String::new();
    }
    fish_guard_prompt_line(assessment, bypass, now)
}

#[cfg(test)]
mod tests {
    use super::{PromptInput, build_wake_prompt, last_self_line};
    use crate::js::Val;
    use crate::persona::RolePack;
    use crate::social;

    fn input<'a>(key: &'a str, alias: &'a str, admin: &'a Val) -> PromptInput<'a> {
        PromptInput {
            key,
            reason: "direct",
            peer_alias: alias,
            now: 0.0,
            role_name: "芸汐",
            self_name: "芸汐",
            self_id: "90000",
            admin,
            memory_card: "",
            initial_prompt: "",
            stickers: &[],
            fish_line: "",
            direct_unread: 0,
        }
    }

    #[test]
    fn last_self_line_only_uses_a_verified_bot_message() {
        let pack = RolePack::yunxi();
        let mut state = social::new_conversation(&pack);
        state.set(
            "recentMessages",
            Val::Arr(vec![
                Val::obj()
                    .with("isSelf", true)
                    .with("origin", "bot")
                    .with("text", "我刚说的是这句")
                    .with("time", 0.0),
            ]),
        );
        let line = last_self_line(&state, 0.0);
        assert!(line.contains("【你上一句】我刚说的是这句"), "{line}");
        assert!(line.contains("接着它说"), "{line}");
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("private:10001", "", &admin));
        assert!(prompt.contains("【你上一句】我刚说的是这句"), "{prompt}");

        let mut unverified = social::new_conversation(&pack);
        unverified.set(
            "recentMessages",
            Val::Arr(vec![
                Val::obj()
                    .with("isSelf", true)
                    .with("origin", "self_unverified")
                    .with("text", "别人用我的号发的")
                    .with("time", 0.0),
            ]),
        );
        assert!(last_self_line(&unverified, 0.0).is_empty());

        let mut uncertain = social::new_conversation(&pack);
        uncertain.set(
            "recentMessages",
            Val::Arr(vec![
                Val::obj()
                    .with("isSelf", true)
                    .with("identityUncertain", true)
                    .with("text", "来源不确定的一句")
                    .with("time", 0.0),
            ]),
        );
        assert!(last_self_line(&uncertain, 0.0).is_empty());
    }

    #[test]
    fn alias_block_is_injected_when_configured() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("private:10001", "甲甲", &admin));
        assert!(
            prompt.contains("【当前称呼】当前对话的这个人希望被叫「甲甲」"),
            "{prompt}"
        );
    }

    #[test]
    fn alias_block_is_absent_without_a_name() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("private:10001", "", &admin));
        assert!(!prompt.contains("【当前称呼】"), "{prompt}");
    }
}
