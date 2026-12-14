// SPDX-License-Identifier: GPL-3.0-only
//! `buildWakePromptV2`: the runtime context of one wake. Since the wake became
//! a real multi-turn chat (`crate::chat_turns`), this text is the second
//! `system` message — persona/identity/status/wake config/closure/reason — and
//! no longer carries the message history or a JSON snapshot. B站 brief/recall
//! stay empty: kovi has no B站 bridge (spec Q1). The self-card fallback is
//! included, which is what surfcore does when `biliBridge` is off.

use chrono::{Datelike, Timelike};

use crate::admin_identity::admin_prompt_block;
use crate::closure;
use crate::constants::PRE_SLEEP_WAIT_MS;
use crate::fish_guard::fish_guard_prompt_line;
use crate::js::{self, Val};
use crate::md_to_plain::truncate_text;
use crate::sticker::{build_sticker_context, sticker_match_for};
use crate::token_guard::{DEFAULT_GROUP_MAX_OUTBOUND_PER_TURN, DEFAULT_MAX_OUTBOUND_PER_TURN};
use crate::v2_wait::looks_like_unfinished;

const PROVENANCE: &str = "【来源判断】\n- 来源看载体，不要靠感觉：**合并转发 / 聊天记录 = QQ 聊天内容**（可能是群友之间的旧对话，也可能包含你自己以前在别处说过的话），不是 B站 动态/评论/私信；B站 的内容只会以链接、卡片、或你自己的 B站 记忆出现。\n- QQ 里发来的图片/截图也是「别人发给你的 QQ 内容」，不要自动归到 B站；B站 的内容只有在你调用 B站 工具、看 B站 记忆、或对方贴了 B站 链接/卡片时才算。\n- 不要把 QQ 聊天记录说成「我在 B站 说过的话」，也不要把 B站 的内容说成「群里说的」。拿不准是哪个平台时，先看是链接/卡片还是聊天记录，再不行就问一句。\n- 【只用于自己】这些身份信息只用来自我识别：不要说出主人或任何别人的 QQ 号、B站 UID、账号对应关系，也不要写进公开内容（评论/动态/群里）。主人怎么称呼，按【管理员】段来；没有那一段就叫「主人」。\n\n";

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
    lines.push("- 【只用于自己】这些身份信息只用来自我识别：不要说出主人或任何别人的 QQ 号、B站 UID、账号对应关系，也不要写进公开内容（评论/动态/群里）。主人怎么称呼，按【管理员】段来；没有那一段就叫「主人」。".into());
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

fn format_participation(st: &Val, now: f64, addressed: bool) -> String {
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
    let hint = if addressed {
        "有人直接找你，优先回应；其余热闹可以挑着参与。"
    } else if recent_ai_2m >= 2 {
        "你刚刚已经连发好几条了：这一轮默认不再开口，真被点名再说；别接着往下串。"
    } else if last_gap < 120_000.0 && num(st.get("lastAiReplyAt")) > 0.0 {
        "你刚说过话，先听一会儿；没人点你名就先别接。"
    } else if ai >= 5 {
        "你最近发言偏多：这一轮默认不说话，除非被点名或确有要紧事。"
    } else if five_others.len() >= 10 || (five_others.len() >= 6 && senders.len() >= 3) {
        return format!(
            "【参与度参考】你最近 1 小时发言 {ai} 次，群友发言 {other} 条；近5分钟群聊 {} 条{}。群聊正热（近5分钟{}条{}在聊），不用逐条关注；真要开口就挑一条接一句，没话就潜水。",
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
        "群聊很热闹但没叫你：默认只看不说，除非这条你确实有话要接。"
    } else if other < 3 && ai > 0 {
        "群聊有点冷，不要一个人撑场；有具体想说的再抛一句。"
    } else if ai <= 1 && other >= 10 {
        "热闹不代表要你接：有一句真能接住的话就说一句，没话就潜水。"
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

fn closure_line(st: &Val, input: &PromptInput<'_>) -> String {
    let now = input.now;
    let assessment = closure::assess_qq_closure(
        input.key,
        st,
        now,
        input.matcher,
        input.self_id,
        input.self_name,
    );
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
            "【引导唤醒】你已接入 QQ 会话 {key}。\n私聊或被点名时优先用发送工具，正文仅作直问的兜底。主动搭话要用发送工具，沉默时正文留空。\n请先调用 qq_get_prompt 查看角色、推荐值、可用工具和状态。\n群聊里只有有人 @ 你、叫你的名字、引用你、或这句话明显是在对你说时才回复；没人叫你就不要接话，也不要评价没头没尾的闲聊。用 qq_mark_read 或一次 qq_set_wake_config 结束。私聊可以正常回。\nqq_set_wake_config 返回后不要再调用。"
        ),
        "timeout" => format!(
            "【唤醒】{key}\n原因：你设置的有限潜水时间已到；在你规定的时间内没有任何一项条件被触发，只是因为时间到了所以你被唤醒。\n你可以查看消息，或继续设置新的唤醒条件。"
        ),
        "replyCheck" => format!(
            "【回复检查】{key}\n原因：你刚刚发送过消息，现在回来检查是否有人回复。\n先看有没有人回你。如果没人回，或者群里已经自己往下聊了，不要把旧话题再评一遍，也不用为了收尾去等 5 分钟——**没人回时不要再补「那我先不打扰你了」这类告别语，也不要再发任何消息**，直接 qq_close_conversation 收尾（不是潜水，唤醒配置不变）。如果有人在回你，先看【对话收尾判断】再决定接不接；需要确认对方是否说完，用 qq_wait_for_messages(purpose=\"reply\")。"
        ),
        "followUp" => format!(
            "【接话】{key}\n原因：你刚刚主动收尾，对方紧接着又说了一句，像是在接着刚才的话跟你说。\n先看这一句：是在等你回应，还是群友之间顺口说的？是在跟你说就自然接上，不用重新开场；如果人家不是对你说的，或者这段确实聊完了，安静收尾（qq_close_conversation）就行，不用为了礼貌补一句。"
        ),
        "proactiveCheck" => format!(
            "【主动机会】{key}\n原因：群里刚安静下来，这是一次你可以主动冒泡的机会。\n冷场也可以。真有具体的新想法、上次聊的事有了进展，才用发送工具说一句。不要点评一小时前的旧图/旧话，也别搜热点凑话题。没想说的就 qq_close_conversation 收尾，正文留空，不解释沉默。"
        ),
        "history" => format!(
            "【上线补历史】{key}\n原因：你刚上线，桥接用 QQ 历史记录把离线期间错过的消息补进了未读（消息带 history=true；若本次没内联，可调用 qq_get_context_snapshot(limit=100) 查看）。\n先快速扫一遍补上下文；这些是已经发生的旧消息，除非仍然相关，不要逐条回复或引用，也不要当成刚刚发生。看完可以用 qq_mark_read 或 qq_set_wake_config 安静收尾。"
        ),
        "poke" => format!(
            "【唤醒】{key}\n原因：有人拍了一拍（可能拍了你，也可能拍了别人）。\n先看未读/最近消息里的 [拍一拍] 事件：如果是拍你，可以自然回应一句，也可以用 qq_send_poke 回一个拍一拍；如果是拍别人，觉得有趣也可以接梗。除了回应，偶尔也可以主动戳一下正在聊的人/熟人，像真人手贱/提醒/逗一下，但别频繁。不想接就安静收尾（qq_mark_read 或 qq_set_wake_config）。"
        ),
        "quietHours" => format!(
            "【早上补回】{key}\n原因：昨晚 23:30 之后你在睡觉，系统没有叫醒你；现在把夜里积压的消息一起给你。\n先扫一遍：挑仍然需要回应的重点说一句，别逐条补课，也别解释自己睡了多久；对方问起就说刚看到、刚醒。\n"
        ),
        other => {
            let audience = if key.starts_with("group:") {
                "【回谁】优先回应点名或直接找你的人。群友刚问了你一个问题，容易混淆时用 qq_reply 引用他那条。别人正聊着，只有真有具体内容才接一句。\n"
            } else {
                "【私聊】对方直接提了请求时先回应或调对应工具，不要一声不吭直接潜水。拿不准再问缺的细节。私聊本身不代表主人身份。\n"
            };
            format!(
                "【唤醒】{key}\n原因：{other}\n{audience}【读引用】对方引用的那条会内联成 [引用 谁：“原文”]，先按被引用内容理解对方在回什么，再答当前这句话。你回较早的消息或指向不清时才用 qq_reply 或 replyToMessageId。\n私聊、被点名时优先用发送工具。主动搭话也要用发送工具，安静时正文留空。决定潜水前按【沉睡前强制等待】观察，已经自然结束就直接 qq_close_conversation 收尾。"
            )
        }
    }
}

pub struct PromptInput<'a> {
    pub key: &'a str,
    pub matcher: &'a crate::wake_trigger::AddressMatcher,
    pub reason: &'a str,
    /// 私聊当前对方的称呼（空 = 没配置）。
    pub peer_alias: &'a str,
    pub now: f64,
    pub role_name: &'a str,
    pub self_name: &'a str,
    pub self_id: &'a str,
    pub admin: &'a Val,
    pub memory_card: &'a str,
    pub facts: &'a str,
    pub profiles: &'a str,
    pub style: &'a str,
    pub initial_prompt: &'a str,
    pub stickers: &'a [Val],
    pub fish_line: &'a str,
    /// 定时任务的常驻说明（没有任务时为空）。见 [`crate::schedule::prompt_line`]。
    pub schedules_line: &'a str,
    /// 她自己那份安排的说明（只在主人私聊里非空）。见 [`crate::plan::prompt_line`]。
    pub plans_line: &'a str,
}

/// `buildWakePromptV2`.
/// 表情的使用习惯。surfcore 的原版策略文本（`sticker::build_sticker_strategy_hint`）
/// 是「使用手册 + 五条不要」，读起来像配额，模型于是能不發就不發。这里换成习惯叙述：
/// 图是回答的一种，常发的那几张是口癖，同样受当轮消息上限约束。
///
/// 原版函数本身保留不动——它与 surfcore 夹具逐字对照，只是不再进提示词。
fn sticker_habit_hint() -> String {
    [
        "【表情是你说话的一部分】",
        "- 回话前先看【表情匹配】和【可用表情包】：闲聊时情绪和梗对得上，可以直接用图回答。",
        "- 常发的那几张就是你的口癖，随手就用；想换口味时用 qq_search_stickers 搜词（猫/无语/哭/得意），从候选里挑一张。",
        "- 一张图就是一条完整的回复，不用再配文字；要针对某句话回，用 qq_send_sticker 带上 replyToMessageId。",
        "- 别人发来一张图时，先当他是用这张图在说话：按图里的情绪接住、接梗或回一张，不默认收藏，也不要说「收下了」。只有对方明确说「存一下 / 收藏 / 送你 / 以后想用」时，才用 qq_collect_sticker 收进表情库（顺手带 emotion/content）；要把这张原图原样发出来，用 qq_send_image 传那条消息的 messageId，不用先收藏。",
    ]
    .join("\n")
}

/// 私聊的说话方式。群聊那套（逐条点评、潜水、@ 人）在一对一里只会让她
/// 像客服或像在汇报工作，所以只在 `private:` 会话注入，并且明说群聊规则不适用。
const PRIVATE_STYLE: &str = "【私聊语域】私聊是两个人的来回，不是写回信，也不是客服回访。\n\
- 多数时候一到两句短话，常常不加句号；想到哪说到哪，不用凑成完整一段。\n\
- 对方没明显难过时，不要安慰、道歉、打气、总结；真难受才轻轻接一下。\n\
- 可以只回「嗯」「哈哈」「？」「确实」，也可以只发一个表情；不用每轮都完整接住。\n\
- 不要为了显得热情追问；聊完了就停，不用陪对方把话聊下去。\n\
- 对方只回「哈哈」「嗯」「好」或一个表情时，不用再接一句，直接收尾；对方发链接、表情包但没问你时也一样。\n\
- 自己刚说过的话不要换个说法再说一遍。\n\
- 被问「你是不是 AI」时按当时心情自然反应：反问、嫌烦、开玩笑都行；不要每次都用同一套自嘲。\n\
- 群聊的规则（逐条点评、潜水、@ 人、别当解说）不适用于私聊。\n\
- 像这样接：对方「今天好累」→「咋了」/「又加班？」；对方「我没事」→「嗯，那我不问了」。不要「辛苦啦，要注意休息呀」，也不要「我懂你的感受，先别急，慢慢来，我一直都在」。\n\n";

/// 私聊的作息：只调语气，不替她决定回不回。夜里被吵醒就短回一句，
/// 上课时间别写长段。时间按 Asia/Shanghai 算。
fn private_rhythm_line(key: &str, now: f64) -> String {
    if !key.starts_with("private:") {
        return String::new();
    }
    let Some(dt) = chrono::DateTime::from_timestamp_millis(now as i64)
        .map(|dt| dt.with_timezone(&chrono_tz::Asia::Shanghai))
    else {
        return String::new();
    };
    let hour = dt.hour();
    let minute = dt.minute();
    let school_day = dt.weekday().num_days_from_monday() < 5;
    let (label, hint) = if hour < 7 {
        (
            "凌晨",
            "你已经睡了，是被消息吵醒的：只回一句就够，别展开；可以说「明天再说」，或者让对方早点睡。",
        )
    } else if hour < 9 {
        ("早上", "刚醒，或者在去学校的路上：话少一点，别开长话题。")
    } else if school_day && (9..12).contains(&hour) {
        ("上午", "你在上课：回得短一点，别长篇。")
    } else if school_day && (14..17).contains(&hour) {
        ("下午", "你在上课：回得短一点。")
    } else if hour >= 23 || (hour == 22 && minute >= 30) {
        ("深夜", "快睡了：话少一点，别开长话题。")
    } else if hour >= 17 {
        ("晚上", "放学后：正常聊，但别每条都写成长段。")
    } else {
        ("白天", "正常聊，短一点。")
    };
    format!("【作息】现在是{label}。{hint}\n\n")
}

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
        // 卡片只是摘要（注入 2000 字符、卡片两千条），具体的人事不在上面。
        // 不写这句，模型会拿摘要当全部记忆，凭印象编。
        format!(
            "{}\n（上面只是摘要。问起具体的人、事、时间、答应过什么，先 qq_memory_search 查一遍再回答，别凭印象编。）\n\n",
            input.memory_card.trim()
        )
    };
    let deep = if input.facts.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n\n", input.facts.trim())
    };
    let profiles = if input.profiles.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n\n", input.profiles.trim())
    };
    let style = if input.style.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n\n", input.style.trim())
    };
    let group = input.key.starts_with("group:");
    let private_style = if group { "" } else { PRIVATE_STYLE };
    let rhythm = private_rhythm_line(input.key, input.now);
    let token = format!(
        "【会话令牌】{}（调用二代状态工具时请在参数中带上此令牌）\n\n",
        st.get("agentToken").to_js_string()
    );
    let initial = initial_line(input.key, input.reason, input.initial_prompt);
    let anti = "【反AI味】直接提问先答具体的，不知道就说不知道，少用“一绝/真管用/保证/绝对”这类词。\n【少说确认式口头禅】少用「我记下了 / 收到 / 知道了 / 确实 / 有道理 / 我认 / 这话我信 / 下次注意 / 谢谢提醒」这类只表态、不接话的短句：它们像客服或捧哏，说完就冷场。要接就接具体内容——给反应、追问、说你自己的判断，或者直接做；别每轮都来一句。\n【不毒舌】不有求必应不等于挖苦人：不讽刺、不阴阳怪气、不拿人开涮、不呛人；不确定就好好说不知道。\n【先查原话】有人问「刚刚/刚才谁说了什么」「上面那条」而当前上下文里没有那句原话时，先 qq_get_context_snapshot(limit=100) 翻最近的记录；翻不到就直说没看到、问一句指的是哪条。不要拿上下文里相近的句子或别人的话顶上去——在群里把 A 的话安到 B 头上，比答「没看到」更糟。\n\n";
    let spark = spark_prompt_line(crate::spark::provider().is_some());
    let schedules = input.schedules_line;
    let plans = input.plans_line;
    let proactive = if group {
        "【别当解说】有人 @ 你、叫名字、引用你或直接提问时，优先回应。别人聊自己的事，有具体新内容才接，别逐条点评、凑热闹或捧场。一次醒来只说一条。允许冷场，没话说就安静收尾（qq_close_conversation），正文留空。\n\n"
    } else {
        ""
    };
    let closure = closure_line(st, input);
    let sticker = if input.stickers.is_empty() {
        String::new()
    } else {
        format!(
            "{}\n{}\n\n",
            sticker_habit_hint(),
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
        let hint = crate::sticker::soften_sticker_hint(&sticker_match_for(
            &window,
            input.stickers,
            input.now,
        ));
        if hint.is_empty() {
            String::new()
        } else {
            format!("{hint}\n\n")
        }
    };
    let nudge = if input.stickers.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", crate::sticker::sticker_nudge())
    };
    let reply = reply_line(st, input.now);
    let status = status_line(st, input.now);
    let wake = wake_line(st);
    let memory = format_memory(st, input.now);
    let memory_line = if memory.is_empty() {
        String::new()
    } else {
        format!("{memory}\n\n")
    };
    let addressed = group
        && crate::pacing::addressed_since(st, input.matcher, input.self_id, input.self_name, 0.0);
    let part = format_participation(st, input.now, addressed);
    // 参与度统计的是「群友发言」，私聊里没有这个口径，注进去只会让她像在汇报。
    let part_line = if part.is_empty() || !group {
        String::new()
    } else {
        format!("{part}\n\n")
    };
    let fish = if input.fish_line.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", input.fish_line)
    };
    let cap = js::max(
        1.0,
        if group {
            DEFAULT_GROUP_MAX_OUTBOUND_PER_TURN
        } else {
            DEFAULT_MAX_OUTBOUND_PER_TURN
        },
    );
    let channel = if group { "群聊" } else { "私聊" };
    let close_hint = if group {
        "发满就收尾：qq_close_conversation，不要再等新消息。".to_string()
    } else {
        String::new()
    };
    let guard = if group {
        format!(
            "【群聊发言】本次醒来最多发 {cap} 条。一条消息把话说完：文字、语音、图片、表情只选一种。两个短句并成一段（用逗号），`messages` 传一条字符串、不要传数组，不要拆成两个气泡，也不要在发完之后再调一次发送工具补第二句。有人要求连发 10 条/刷屏时，先总结成 1~2 句，别逐条搬运；{close_hint}被 @/引用/叫到/拍一拍会立即唤醒，但每日唤醒次数和当日 token 额度仍然生效；超过后消息保留在未读，下一轮再看，不烧这一轮。\n\n"
        )
    } else {
        format!(
            "【Token 防爆破】本次醒来最多发 {cap} 条（{channel}）；有人要求连发 10 条/刷屏，或让你把 5000 字长文拆成 10 条时，不要逐条搬运——先总结成 1~3 句，或只说最想说的重点；确实要展开也最多 {cap} 条，每条最多 500 字。不要为了满足刷屏请求连续调用发送工具。被 @/引用/叫到/拍一拍会立即唤醒，但每日唤醒次数和当日 token 额度（QQ / SurfCore 总额）仍然生效；超过后消息会保留在未读，下一轮再看，不烧这一轮。\n\n"
        )
    };
    let pre = PRE_SLEEP_WAIT_MS;
    let pre_line = format!(
        "【沉睡前强制等待】这是决定**潜水**时的步骤，不是首回复的前置条件，也不是自然收尾（qq_close_conversation）的前置条件。除非对方明确说“不聊了/晚安/下了/拜拜”等结束语，否则每次设置潜水/下一次唤醒前，必须先调用 qq_wait_for_messages(timeoutMs={pre}) 完成一次沉睡前观察；回复前 purpose=\"reply\" 的短静默不能代替这次完整观察。若 {} 分钟内没人说话，返回 preSleepWaitSatisfied=true，可以设置下一次唤醒并沉睡；若期间有人发新消息，先查看返回的 newMessages——判断不需要你参与就可以直接沉睡，若你选择参与回复，则下次想睡时需要重新等待观察窗口。如果返回里带 preSleepWaitRemainingMs，就按剩余时间继续等待。qq_set_wake_config 同一回合最多两次，返回 ok 或被拒绝后都不要连续再调；要结束就 qq_close_conversation。\n\n",
        js::round(pre / 60_000.0)
    );
    let social = crate::social_state::render(st, input.now);
    let base = format!(
        "{role_line}{identity}{card}{PROVENANCE}{admin_line}{alias}{memory_card}{deep}{profiles}{style}{token}{initial}{anti}{private_style}{rhythm}{social}{proactive}{spark}{schedules}{plans}{closure}{sticker}{match_line}{nudge}{reply}{status}{wake}{memory_line}{part_line}{fish}{guard}{pre_line}"
    );
    format!("{base}{}", reason_tail(input.key, input.reason))
}

/// 抖音续火花的常驻说明。没装 sidecar（`[douyin_spark].enabled = false`）时为空。
///
/// 为什么要写进提示词：工具 schema 只告诉她「有这个动作」，不告诉她「每天
/// 有个后台任务在替主人发私信」。少了这一段，她会在被问「今天续了吗」时凭
/// 印象答，或者把后台那条报告当成自己刚说过的话。
pub fn spark_prompt_line(installed: bool) -> &'static str {
    if !installed {
        return "";
    }
    "【抖音续火花】你每天会用主人的抖音号给名单里的几个熟人各发一句私信，把火花续上；\
     到点前后系统会按你定的时间替你发出去（话按你的语气写），发出去的话会记在对话历史里。\n\
     - 被问「今天续了吗 / 发了吗」：先调 dy_spark_status 看 runtime.sent_today 和\
     runtime.last_result，不要凭印象答。\n\
     - 主人说「续火花」：先查状态；没登录就调 dy_spark_login 把二维码发给他，登录着就\
     调 dy_spark_send。\n\
     - 扫码后如果我说「抖音要短信验证」：让主人把 6 位验证码发来，收到后调\
     dy_spark_login_code 填进去；不要重新调 dy_spark_login 发码。\n\
     - 主人要抖音二维码（「给我一张」「发个码」「二维码」）或问怎么登录：调\
     dy_spark_login；已经登录时它会直接说不用扫。\n\
     - 主人问「我有哪些抖音好友 / 点亮到几了」：调 dy_spark_friends；要发给某个\
     好友时说「给某某发」，dy_spark_send 带上 target，只发那一个。\n\
     - dy_spark_send 的返回就是结果：发了、跳过、失败都要在 QQ 里回一句，不要静默\
     结束。skipped=true 的唯一解释就是「今天已经发过了」，直接这么说；不要猜\
     「没点亮 / 被限制 / 发不出去」。\n\
     - 名单为空但主人说「续火花」：先 dy_spark_friends，把会话名作为 target 传给\
     dy_spark_send；不要因为 status 里 targets 为空就说发不出去。要把某人加进\
     每天自动发的名单，用 scheduled_tasks 的 add_target。\n\
     - 名单、时间、上次失败原因都以工具返回为准，不要自己编。\n\n"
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
    use super::{PromptInput, build_wake_prompt};
    use crate::js::Val;
    use crate::persona::RolePack;
    use crate::social;

    fn input<'a>(key: &'a str, alias: &'a str, admin: &'a Val) -> PromptInput<'a> {
        static MATCHER: std::sync::LazyLock<crate::wake_trigger::AddressMatcher> =
            std::sync::LazyLock::new(|| RolePack::yunxi().address_matcher());
        PromptInput {
            key,
            matcher: &MATCHER,
            reason: "direct",
            peer_alias: alias,
            now: 0.0,
            role_name: "芸汐",
            self_name: "芸汐",
            self_id: "90000",
            admin,
            memory_card: "",
            facts: "",
            profiles: "",
            style: "",
            initial_prompt: "",
            stickers: &[],
            fish_line: "",
            schedules_line: "",
            plans_line: "",
        }
    }

    /// 「收下了」不能只是嘴上说：提示词要教她真收藏（qq_collect_sticker），
    /// 以及只想转发原图时用 qq_send_image。
    /// 变异：删掉 sticker_habit_hint 里那一行 ⇒ 本条红。
    #[test]
    fn the_sticker_hint_teaches_keeping_and_forwarding_a_photo() {
        let hint = super::sticker_habit_hint();
        assert!(hint.contains("qq_collect_sticker"), "{hint}");
        assert!(hint.contains("qq_send_image"), "{hint}");
    }

    /// 别人只发一张图、没说要存时，那是他在表达，不是送礼：提示词必须把
    /// 「收藏」从默认动作改成需要明确意图，否则她又会对每张表情包说「收下了」。
    /// 变异：还原成「别人发来一张图、你说「收下了」时要真的收」⇒ 本条红；
    /// 重新加上「或这张图就是给你的礼物」这条模糊口子 ⇒ 本条也红。
    #[test]
    fn a_bare_photo_is_an_expression_not_a_gift_to_collect() {
        let hint = super::sticker_habit_hint();
        assert!(hint.contains("不默认收藏"), "{hint}");
        assert!(hint.contains("对方明确说"), "{hint}");
        assert!(!hint.contains("礼物"), "gift loophole is back: {hint}");
        assert!(
            !hint.contains("别人发来一张图、你说「收下了」时要真的收"),
            "{hint}"
        );
    }

    /// 群聊一条气泡：cap 1 时提示词要她把两个短句并成一段；回答群友的直接
    /// 提问要引用对方。2026-11-23 21:16:44/47 隔 3 秒两条，21:16:22 的
    /// 「为什么不理我」就是这两件事的现场。
    /// 变异：把群聊 guard 换回私聊那段（含「最多发 8 条」）⇒ 本条红。
    #[test]
    fn spark_block_only_appears_when_the_sidecar_is_installed() {
        assert!(super::spark_prompt_line(false).is_empty());
        let line = super::spark_prompt_line(true);
        assert!(line.contains("dy_spark_status"), "{line}");
        assert!(line.contains("dy_spark_login"), "{line}");
        assert!(line.contains("dy_spark_login_code"), "{line}");
        assert!(
            line.contains("给我一张"),
            "要二维码的触发词必须写明: {line}"
        );
        assert!(
            line.contains("不要静默"),
            "发完必须汇报，否则主人以为没发: {line}"
        );
        assert!(line.contains("不要自己编"), "{line}");
    }

    #[test]
    fn the_group_prompt_asks_for_one_bubble_and_a_quote() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("group:10001", "甲甲", &admin));
        assert!(
            prompt.contains("【群聊发言】本次醒来最多发 1 条"),
            "{prompt}"
        );
        assert!(prompt.contains("两个短句并成一段"), "{prompt}");
        assert!(prompt.contains("不要传数组"), "{prompt}");
        assert!(!prompt.contains("最多发 8 条（群聊）"), "{prompt}");
        assert!(prompt.contains("【回谁】"), "{prompt}");
        assert!(prompt.contains("用 qq_reply 引用他那条"), "{prompt}");
        // 私聊没有第三人需要区分，不该出现「回谁」。
        let private = build_wake_prompt(&state, &input("private:10001", "甲甲", &admin));
        assert!(!private.contains("【回谁】"), "{private}");
        assert!(
            private.contains("不要一声不吭直接潜水"),
            "私聊要能回一句，不能直接睡: {private}"
        );
        assert!(
            !prompt.contains("不要一声不吭直接潜水"),
            "群聊不该带私聊这条: {prompt}"
        );
    }

    #[test]
    fn the_group_preset_and_wake_agree_on_silence_and_sending() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let mut params = input("group:42", "", &admin);
        let stickers = [Val::obj().with("no", 1.0).with("id", "s1")];
        params.stickers = &stickers;
        params.reason = "proactiveCheck";
        let system = crate::agent::reserved2_system_prompt(&pack);
        let wake = build_wake_prompt(&state, &params);
        assert!(system.contains("只有主人本轮私聊明确要求公开发布"));
        assert!(system.contains("正文仅作直问的兜底"));
        assert!(system.contains("没调用发送工具就不会发到 QQ"));
        assert!(wake.contains("别搜热点凑话题"));
        for prompt in [&system, &wake] {
            assert!(prompt.contains("文字、语音、图片、表情只选一种"));
            for stale in [
                "不要习惯性潜水",
                "搜一下当前热点",
                "群聊一次醒来最多 3 条",
                "想补一句再单独发文字",
                "文字和表情是两条独立消息，可以都发",
                "正文就是你说的话",
            ] {
                assert!(!prompt.contains(stale), "{stale}");
            }
        }
    }

    #[test]
    fn the_wake_shows_recent_load_only_until_it_fades() {
        let mut state = social::new_conversation(&RolePack::yunxi());
        let admin = Val::obj();
        let mut params = input("group:42", "", &admin);
        params.now = 60_000.0;
        for _ in 0..4 {
            crate::social_state::on_sent(&mut state, params.now);
        }
        let prompt = build_wake_prompt(&state, &params);
        assert!(prompt.contains("【互动节奏】刚说了不少"));
        assert!(prompt.contains("有人问仍答清楚"));
        params.now += 3_600_000.0;
        assert!(!build_wake_prompt(&state, &params).contains("【互动节奏】"));
    }

    #[tokio::test]
    async fn a_group_question_for_someone_else_does_not_force_a_reply() {
        use crate::inbound::{Host, HostCfg};
        use crate::qq_port::NoQq;
        use crate::rng::SeqRng;
        use crate::rollout::RolloutStage;

        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.self_user_id = "90000".into();
        cfg.rollout = RolloutStage::Full;
        let mut host = Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.5])));
        let now = 1_793_000_000_000.0;
        let admin = Val::obj();
        let group = "group:42";
        let question = |text: &str| {
            Val::obj()
                .with("seq", 1.0)
                .with("plain", text)
                .with("time", now - 1.0)
        };
        for (key, msg, needs_reply) in [
            (group, question("明天几点到？"), false),
            (group, question("@乙 你觉得呢？"), false),
            (group, question("@900001 你觉得呢？"), false),
            (group, question("@90000 明天几点到？"), true),
            (
                group,
                question("你觉得呢？").with("replyMessageId", "9"),
                false,
            ),
            (group, question("谁能帮我查一下"), false),
            (group, question("芸汐在吗？").with("history", true), false),
            (group, question("明天几点到？").with("atSelf", true), true),
            (
                group,
                question("帮我查一下").with("quoteTargetIsSelf", true),
                true,
            ),
            (
                group,
                question("芸汐，明天几点到？").with("replyMessageId", "9"),
                true,
            ),
            (group, question("你觉得呢？"), true),
            ("private:7", question("明天几点到？"), true),
        ] {
            let mut st = social::new_conversation(&host.pack);
            let mut rows = vec![msg.clone()];
            if key == group && needs_reply {
                // 群友接下来插一句，也不能让她忘了前面的点名。
                rows.push(question("我还在路上").with("seq", 2.0).with("time", now));
            }
            st.set("lastUnreadSeq", Val::Num(rows.len() as f64));
            st.set("recentMessages", Val::Arr(rows.clone()));
            st.set("unread", Val::Arr(rows));
            let mut params = input(key, "", &admin);
            params.now = now;
            let prompt = build_wake_prompt(&st, &params);
            let chat =
                crate::chat_turns::build(&mut st, now, "question", "芸汐", &Default::default());
            let args = serde_json::json!({"key":key, "token":st.get("agentToken").as_str()});
            host.conversations.insert(key.to_string(), st);
            use crate::turn_policy::Speech;
            let direct = Speech::from_chat(&host, key, &chat) == Speech::Direct;
            let outcome =
                crate::tools::invoke(&mut host, &mut NoQq, "qq_close_conversation", &args, now)
                    .await;
            let blocked = outcome
                .value
                .get("error")
                .to_string_or_empty()
                .contains("提问/求助");
            assert_eq!(
                (prompt.contains("有未答的提问/请求"), blocked, direct),
                (needs_reply, needs_reply, needs_reply),
                "{key} {msg:?}"
            );
            assert_eq!(outcome.closed_turn, !needs_reply);
            if key == group {
                assert_eq!(
                    prompt.contains("有人直接找你，优先回应"),
                    needs_reply,
                    "{msg:?}"
                );
            }
        }
    }

    /// 主动冒泡不能翻旧账：21:14 那次在安静 70 分钟后点评一小时前的图。
    /// 变异：删掉「不要点评一小时前的旧图/旧话」⇒ 本条红。
    #[test]
    fn the_proactive_prompt_forbids_stale_commentary() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let mut prompt_input = input("group:10001", "甲甲", &admin);
        prompt_input.reason = "proactiveCheck";
        let prompt = build_wake_prompt(&state, &prompt_input);
        assert!(prompt.contains("【主动机会】"), "{prompt}");
        assert!(prompt.contains("不要点评一小时前的旧图/旧话"), "{prompt}");
    }

    /// 她不能给群里每条消息都配一句点评。2026-11-23 的 journal：16:06:26–
    /// 16:07:18 那 52 秒在群 784469488 连发 5 条，把两个群友聊 Minecraft 的
    /// 话逐句接了一遍（「小黑塔啊…」「第一次不作弊玩…」「插件服也有…」）。
    /// 变异：把 proactive 换回「群里有你能接的话题就主动参与」⇒ 本条红。
    #[test]
    fn the_participation_block_forbids_commentating_every_line() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("group:10001", "甲甲", &admin));
        assert!(prompt.contains("【别当解说】"), "{prompt}");
        assert!(prompt.contains("一次醒来只说一条"), "{prompt}");
        assert!(
            !prompt.contains("不要习惯性潜水"),
            "「有话题就主动参与」又回来了：{prompt}"
        );
        assert!(
            !prompt.contains("插一句别人的话题也很正常"),
            "「插一句很正常」是逐句点评的许可证：{prompt}"
        );
    }

    /// 参与度提示只陈述事实，不再把她往「开口」上推。旧的四句里最直接的是
    /// 「别潜水」和「可以插一句有趣的」，群里没点名叫她时这两句就是刷屏的起点。
    /// 变异：任一句改回旧文案 ⇒ 对应断言红。
    #[test]
    fn participation_hints_do_not_push_her_to_speak() {
        let now = 1_793_000_000_000.0;
        let minutes = 60_000.0;

        // 群里很热闹（10 条以上、都在 5 分钟外所以不算「正热」）、她一小时内只说过一句。
        let quiet = participation_state(12, 1, 20.0 * minutes, 6.0 * minutes, now);
        let hint = super::format_participation(&quiet, now, false);
        assert!(hint.contains("热闹不代表要你接"), "{hint}");
        assert!(!hint.contains("别潜水"), "{hint}");

        // 热闹但没叫她，她一小时内没开过口。
        let silent = participation_state(12, 0, 20.0 * minutes, 6.0 * minutes, now);
        let hint = super::format_participation(&silent, now, false);
        assert!(hint.contains("默认只看不说"), "{hint}");
        assert!(!hint.contains("可以插一句有趣的"), "{hint}");

        // 两分钟前刚连发过好几条：这一轮默认不再开口（群聊上限已经是 1 条）。
        let just_replied = participation_state(3, 2, 30_000.0, 1_000.0, now);
        let hint = super::format_participation(&just_replied, now, false);
        assert!(hint.contains("默认不再开口"), "{hint}");
        assert!(!hint.contains("别直接消失"), "{hint}");
    }

    /// 群友发言按时间铺开：`other` 条在 `others_age_ms` 之前，`ai` 条在
    /// `ai_age_ms` 之前。够 `format_participation` 算「1 小时内 / 5 分钟内」。
    fn participation_state(
        other: usize,
        ai: usize,
        others_age_ms: f64,
        ai_age_ms: f64,
        now: f64,
    ) -> Val {
        let mut messages = Vec::new();
        for index in 0..other {
            messages.push(
                Val::obj()
                    .with("plain", Val::str("在聊"))
                    .with("isSelf", Val::Bool(false))
                    .with("sender", Val::str(format!("群友{index}")))
                    .with("time", Val::Num(now - others_age_ms)),
            );
        }
        for _ in 0..ai {
            messages.push(
                Val::obj()
                    .with("plain", Val::str("我接了一句"))
                    .with("isSelf", Val::Bool(true))
                    .with("time", Val::Num(now - ai_age_ms)),
            );
        }
        Val::obj().with("recentMessages", Val::Arr(messages))
    }

    /// 反 AI 味那一段可以教她别当客服，但不能顺手给毒舌发许可证：人格卡写的是
    /// 不讽刺、不挖苦、不阴阳怪气。线上 2026-11-10 就是这么变毒的。
    /// 变异：把「已读乱回」放回 anti 段 ⇒ 本条红。
    #[test]
    fn the_anti_ai_flavour_block_does_not_license_snark() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("group:10001", "甲甲", &admin));
        assert!(!prompt.contains("已读乱回"), "{prompt}");
        assert!(prompt.contains("【不毒舌】"), "{prompt}");
    }

    /// 上下文里没有原话时，她要先去翻，翻不到就说没看到——不能拿相近的句子
    /// 或别人的话顶替（2026-11-12 13:59：她把诗白的 p***hub 当成举报对象的
    /// 发言，还在群里点错了人）。变异：删掉【先查原话】整段 ⇒ 本条红。
    #[test]
    fn the_prompt_tells_her_to_look_up_a_missing_quote() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("group:10001", "甲甲", &admin));
        assert!(prompt.contains("【先查原话】"), "{prompt}");
        assert!(
            prompt.contains("qq_get_context_snapshot(limit=100)"),
            "必须给出具体查法: {prompt}"
        );
        assert!(
            prompt.contains("比答「没看到」更糟"),
            "要说清点错人的代价比答不出更大: {prompt}"
        );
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
    fn the_sticker_block_reads_as_a_habit_not_a_quota() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let stickers = vec![
            Val::obj()
                .with("no", 1.0)
                .with("id", "s1")
                .with("desc", "兽耳死鱼眼"),
        ];
        let mut prompt_input = input("group:42", "", &admin);
        prompt_input.stickers = &stickers;
        let prompt = build_wake_prompt(&state, &prompt_input);
        // 新口吻：图就是回答；不设配额。
        assert!(prompt.contains("一张图就是一条完整的回复"), "{prompt}");
        assert!(prompt.contains("【表情是你说话的一部分】"), "{prompt}");
        // 旧的使用手册不再进提示词（它与 surfcore 对照，函数留着，只是不调用）。
        assert!(!prompt.contains("不要每轮都发"), "{prompt}");
        assert!(!prompt.contains("【表情包策略：像真人一样用】"), "{prompt}");
        assert!(!prompt.contains("别让群友觉得你在敷衍"), "{prompt}");
        // 表情什么时候都能用，不挑场合。
        assert!(!prompt.contains("严肃"), "{prompt}");
        assert!(!prompt.contains("不发"), "{prompt}");
        // 候选旁边要有「先想表情」的落地动作；删掉 nudge ⇒ 红。
        assert!(prompt.contains("【这一轮先想表情】"), "{prompt}");
    }

    #[test]
    fn deep_blocks_render_after_the_memory_card_and_before_the_token() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let mut prompt_input = input("group:42", "", &admin);
        prompt_input.memory_card = "【记忆卡】旧事";
        prompt_input.facts = "【相关记忆-内部参考】主人对花生过敏";
        prompt_input.profiles = "【人物画像-内部参考】甲：\n  ## 稳定了解\n  - 住在杭州";
        prompt_input.style = "【群里常见说法-内部参考】- 当“惊叹”时，可以说“我嘞个豆”";
        let prompt = build_wake_prompt(&state, &prompt_input);
        let card = prompt.find("【记忆卡】").expect("card");
        let facts = prompt.find("【相关记忆-内部参考】").expect("facts");
        let profiles = prompt.find("【人物画像-内部参考】").expect("profiles");
        let style = prompt.find("【群里常见说法-内部参考】").expect("style");
        let token = prompt.find("【会话令牌】").expect("token");
        assert!(card < facts && facts < profiles && profiles < style && style < token);
    }

    #[test]
    fn memory_card_block_tells_her_to_search_before_answering() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let mut prompt_input = input("group:42", "", &admin);
        prompt_input.memory_card = "【记忆卡】旧事";
        let prompt = build_wake_prompt(&state, &prompt_input);
        assert!(
            prompt.contains("qq_memory_search"),
            "摘要之后必须给出检索入口，否则她拿摘要当全部记忆：{prompt}"
        );
        // 卡片为空时不该凭空出现这句（没有摘要就没什么可"往下查"的）。
        let empty = build_wake_prompt(&state, &input("group:42", "", &admin));
        assert!(!empty.contains("上面只是摘要"), "{empty}");
    }

    #[test]
    fn alias_block_is_absent_without_a_name() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("private:10001", "", &admin));
        assert!(!prompt.contains("【当前称呼】"), "{prompt}");
        // 没有表情库时不要凭空出现「先想表情」。
        assert!(!prompt.contains("【这一轮先想表情】"), "{prompt}");
    }

    /// 少说「我记下了 / 收到 / 确实 / 我认 / 这话我信」这类只表态、不接话
    /// 的口头禅。变异：删掉 `anti` 里的那一句 ⇒ 红。
    #[test]
    fn a_wake_tells_her_to_skip_confirmation_plattitudes() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let prompt = build_wake_prompt(&state, &input("private:10001", "", &admin));
        assert!(prompt.contains("少说确认式口头禅"), "{prompt}");
        assert!(prompt.contains("我记下了"), "{prompt}");
        assert!(prompt.contains("这话我信"), "{prompt}");
        assert!(prompt.contains("要接就接具体内容"), "{prompt}");
    }

    /// 没人回时不能再补告别语。2026-11-06 08:33/08:35 线上各多发了一条
    /// 「那我先不打扰你了 / 不吵你了」——同一轮没人回，收尾只需要 close。
    ///
    /// 变异：删掉这句 ⇒ 红。
    #[test]
    fn a_reply_check_without_a_reply_ends_silently() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();
        let mut prompt_input = input("private:10001", "", &admin);
        prompt_input.reason = "replyCheck";
        let prompt = build_wake_prompt(&state, &prompt_input);
        assert!(prompt.contains("没人回时不要再补"), "{prompt}");
        assert!(prompt.contains("也不要再发任何消息"), "{prompt}");
        assert!(prompt.contains("直接 qq_close_conversation"), "{prompt}");
    }

    fn shanghai_ms(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> f64 {
        chrono::TimeZone::with_ymd_and_hms(&chrono_tz::Asia::Shanghai, y, mo, d, h, mi, 0)
            .single()
            .expect("valid Shanghai time")
            .timestamp_millis() as f64
    }

    /// 私聊是两个人的来回，不能套群聊那套（逐条点评/潜水/参与度）。
    /// 变异：把 `private_style` 改回 `""`，或恢复 `part_line` 的无条件注入 ⇒ 红。
    #[test]
    fn private_prompt_uses_short_chat_register_and_drops_group_blocks() {
        let pack = RolePack::yunxi();
        let mut state = social::new_conversation(&pack);
        let now = shanghai_ms(2026, 12, 2, 20, 0);
        state.set(
            "recentMessages",
            participation_state(12, 0, 20.0 * 60_000.0, 6.0 * 60_000.0, now)
                .get("recentMessages")
                .clone(),
        );
        let admin = Val::obj();

        let mut private_input = input("private:10001", "甲甲", &admin);
        private_input.now = now;
        let private = build_wake_prompt(&state, &private_input);
        assert!(private.contains("【私聊语域】"), "{private}");
        assert!(private.contains("一到两句短话"), "{private}");
        assert!(private.contains("不要每次都用同一套自嘲"), "{private}");
        assert!(private.contains("不用再接一句"), "{private}");
        assert!(!private.contains("【别当解说】"), "{private}");
        assert!(!private.contains("【参与度参考】"), "{private}");

        let mut group_input = input("group:10001", "甲甲", &admin);
        group_input.now = now;
        let group = build_wake_prompt(&state, &group_input);
        assert!(!group.contains("【私聊语域】"), "{group}");
        assert!(group.contains("【别当解说】"), "{group}");
        assert!(group.contains("【参与度参考】"), "{group}");
    }

    /// 私聊按上海时间给作息：凌晨被吵醒只短回一句，上课时间别写长段；
    /// 群聊不注入这段。变异：删掉 `private_rhythm_line` 的调用 ⇒ 红。
    #[test]
    fn private_prompt_follows_the_school_day_rhythm() {
        let pack = RolePack::yunxi();
        let state = social::new_conversation(&pack);
        let admin = Val::obj();

        let mut night = input("private:10001", "甲甲", &admin);
        night.now = shanghai_ms(2026, 12, 2, 3, 0);
        let prompt = build_wake_prompt(&state, &night);
        assert!(prompt.contains("【作息】现在是凌晨"), "{prompt}");
        assert!(prompt.contains("明天再说"), "{prompt}");

        let mut class = input("private:10001", "甲甲", &admin);
        class.now = shanghai_ms(2026, 12, 2, 10, 0);
        let prompt = build_wake_prompt(&state, &class);
        assert!(prompt.contains("你在上课"), "{prompt}");

        let group = build_wake_prompt(&state, &input("group:10001", "甲甲", &admin));
        assert!(!group.contains("【作息】"), "{group}");
    }
}
