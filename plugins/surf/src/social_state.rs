// SPDX-License-Identifier: GPL-3.0-only
//! 单个会话内的互动节奏。只记录自己的发言负担和真实来回次数，
//! 不从昵称、围观、单方面连发或历史回填推断交情，不参与身份或权限判断。

use crate::js::Val;

const KEY: &str = "socialState";
const MINUTE: f64 = 60_000.0;
const DAY: f64 = 1440.0 * MINUTE;
const MAX_PEERS: usize = 24;
const REPLY_WINDOW: f64 = 5.0 * MINUTE;
const PEER_TTL: f64 = 60.0 * DAY;

fn age(row: &Val, now: f64) -> f64 {
    let at = row.get("at").to_number();
    if at > 0.0 && at <= now {
        now - at
    } else {
        f64::INFINITY
    }
}

fn faded(row: &Val, field: &str, now: f64, half_life: f64) -> f64 {
    let count = row.get(field).to_number();
    if !count.is_finite() {
        return 0.0;
    }
    count.clamp(0.0, 12.0) * (-age(row, now) / half_life).exp2()
}

fn latest(st: &Val) -> Option<(&str, &Val)> {
    let msg = st.get("recentMessages").as_array()?.last()?;
    let id = msg.get("userId").as_str()?;
    (!msg.get("isSelf").is_true() && !msg.get("history").is_true()).then_some((id, msg))
}

fn known_peer<'a>(state: &'a Val, id: &str, now: f64) -> &'a Val {
    let row = state.get("peers").get(id);
    if age(row, now) < PEER_TTL {
        row
    } else {
        &Val::Undefined
    }
}

/// 在真实来信入列后调用。每条成功回复至多获得一次同一人接话的反馈。
pub(crate) fn on_inbound(st: &mut Val, user_id: i64, directed: bool, now: f64) {
    if !directed || user_id <= 0 || !now.is_finite() || now <= 0.0 {
        return;
    }
    let Some((id, msg)) = latest(st) else { return };
    if id.parse::<i64>() != Ok(user_id) || msg.get("time").to_number() != now {
        return;
    }
    let state = st.get(KEY);
    let peer = known_peer(state, id, now);
    let replied = state.get("waitingFor").as_str() == Some(id) && age(state, now) <= REPLY_WINDOW;
    let short = !msg.get("hasMedia").is_true()
        && msg
            .get("plain")
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 12);
    let next = Val::obj()
        .with("at", now)
        .with(
            "interest",
            faded(peer, "interest", now, 20.0 * MINUTE) + f64::from(replied),
        )
        .with(
            "exchanges",
            faded(peer, "exchanges", now, 14.0 * DAY) + f64::from(replied),
        )
        .with(
            "brief",
            faded(peer, "brief", now, 14.0 * DAY) + f64::from(replied && short),
        );
    // PostgreSQL JSONB 不保留对象键顺序，淘汰时只看最后一次互动时间。
    let mut kept = match state.get("peers") {
        Val::Obj(entries) => entries.clone(),
        _ => Vec::new(),
    };
    kept.retain(|(key, row)| key != id && age(row, now) < PEER_TTL);
    if kept.len() >= MAX_PEERS {
        kept.sort_by(|(_, a), (_, b)| age(a, now).total_cmp(&age(b, now)));
        kept.truncate(MAX_PEERS - 1);
    }
    kept.push((id.to_owned(), next));
    // 一次接话机会到此为止。保留自己的发言时钟，不把别人的来信算成自己说话。
    let mut updated = Val::obj().with("peers", Val::Obj(kept));
    if state.has("at") {
        updated.set("at", state.get("at").clone());
        updated.set("load", state.get("load").clone());
    }
    st.set(KEY, updated);
}

/// 仅在收到成功回执、自己的消息尚未入列时调用。群里路过的人不能冒领这次来回。
pub(crate) fn on_sent(st: &mut Val, now: f64) {
    if !now.is_finite() || now <= 0.0 {
        return;
    }
    let mut state = st.get(KEY).or(&Val::obj()).clone();
    let load = faded(&state, "load", now, 10.0 * MINUTE);
    // 同一批连发的几个气泡共用一个发送时刻，只留一次接话机会。
    if state.get("at").to_number() != now {
        state.remove("waitingFor");
    }
    state.set("at", Val::Num(now));
    state.set("load", Val::Num((load + 1.0).min(8.0)));
    if let Some((id, msg)) = latest(st) {
        let peer = state.get("peers").get(id);
        if peer.get("at").to_number() == msg.get("time").to_number()
            && age(peer, now) <= REPLY_WINDOW
        {
            state.set("waitingFor", Val::str(id));
        } else {
            state.remove("waitingFor");
        }
    }
    st.set(KEY, state);
}

struct Pulse {
    load: f64,
    interest: f64,
    exchanges: f64,
    brief: f64,
}

fn pulse(st: &Val, now: f64) -> Pulse {
    let state = st.get(KEY);
    let peer = latest(st)
        .map(|(id, _)| known_peer(state, id, now))
        .unwrap_or(&Val::Undefined);
    Pulse {
        load: faded(state, "load", now, 10.0 * MINUTE),
        interest: faded(peer, "interest", now, 20.0 * MINUTE),
        exchanges: faded(peer, "exchanges", now, 14.0 * DAY),
        brief: faded(peer, "brief", now, 14.0 * DAY),
    }
}

/// 只给非点名的随机搭话使用。冷启动中性，忙时少插话，刚聊得来时略积极。
pub(crate) fn soft_factor(st: &Val, now: f64) -> f64 {
    let p = pulse(st, now);
    (1.0 - 0.10 * p.load + 0.15 * p.interest.min(2.0) + 0.025 * p.exchanges.min(4.0))
        .clamp(0.45, 1.20)
}

pub(crate) fn render(st: &Val, now: f64) -> String {
    let p = pulse(st, now);
    let mut hint = String::new();
    if p.load >= 3.5 {
        hint.push_str("刚说了不少，精力有点低，少插话，有人问仍答清楚。");
    } else if p.interest >= 0.7 {
        hint.push_str("刚和最后发言的人有来有回，兴致不错，可以顺着聊。");
    }
    if p.exchanges >= 2.5 {
        hint.push_str("如果在回最后发言的人，已有几次来回，语气可以熟络些，不编共同经历。");
        if p.brief >= 0.7 * p.exchanges {
            hint.push_str("对方常接短句，可以跟着简短些。");
        }
    }
    if hint.is_empty() {
        hint
    } else {
        format!("【互动节奏】{hint}只影响语气，不复述。\n")
    }
}

pub(crate) fn reset(st: &mut Val) {
    st.remove(KEY);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incoming(st: &mut Val, id: i64, directed: bool, now: f64) {
        let msg = Val::obj()
            .with("userId", id.to_string())
            .with("sender", "同名")
            .with("plain", "只在来信里")
            .with("time", now);
        st.set("recentMessages", Val::Arr(vec![msg]));
        on_inbound(st, id, directed, now);
    }

    #[test]
    fn reciprocal_style_follows_the_peer_in_this_room_only() {
        let mut st = Val::obj();
        incoming(&mut st, 51, true, MINUTE);
        for i in 1..=3 {
            on_sent(&mut st, i as f64 * MINUTE + 2500.0);
            incoming(&mut st, 51, true, (i + 1) as f64 * MINUTE);
        }
        let now = 4.0 * MINUTE;
        let saved = st.get(KEY).to_json_string();
        assert!(!saved.contains("只在来信里") && !saved.contains("同名"));
        let mut st = Val::from_json(&st.to_json());
        let hint = render(&st, now);
        assert!(
            hint.contains("兴致") && hint.contains("熟络") && hint.contains("短句"),
            "{hint}"
        );
        assert!(!hint.contains("51"));
        assert!(soft_factor(&st, now) > 1.0);
        assert!(!render(&st, now + 2.0 * 60.0 * MINUTE).contains("兴致"));
        assert!(render(&st, now + 2.0 * 60.0 * MINUTE).contains("熟络"));
        assert!(render(&st, now + 30.0 * DAY).is_empty());
        incoming(&mut st, 52, true, now + 1.0);
        assert!(render(&st, now + 1.0).is_empty());
        let mut other = Val::obj();
        incoming(&mut other, 51, true, now);
        assert!(render(&other, now).is_empty());
    }

    #[test]
    fn chatter_or_a_late_or_different_speaker_is_not_reciprocity() {
        let mut st = Val::obj();
        for i in 1..=8 {
            incoming(&mut st, 71, true, i as f64 * MINUTE);
        }
        assert!(render(&st, 8.0 * MINUTE).is_empty());
        for (id, directed, delay) in [
            (72, true, 1.0),
            (71, false, 1.0),
            (71, true, REPLY_WINDOW + 1.0),
        ] {
            let mut trial = st.clone();
            let sent = 9.0 * MINUTE;
            on_sent(&mut trial, sent);
            incoming(&mut trial, id, directed, sent + delay);
            assert_eq!(pulse(&trial, sent + delay).exchanges, 0.0);
        }
        on_sent(&mut st, 9.0 * MINUTE);
        incoming(&mut st, 71, true, 10.0 * MINUTE);
        incoming(&mut st, 71, true, 10.0 * MINUTE + 1.0);
        assert!(pulse(&st, 10.0 * MINUTE + 1.0).exchanges <= 1.0);
    }

    #[test]
    fn speaking_load_is_bounded_and_recovers() {
        let mut st = Val::obj();
        assert_eq!(soft_factor(&st, MINUTE), 1.0);
        for _ in 0..20 {
            on_sent(&mut st, MINUTE);
        }
        assert_eq!(soft_factor(&st, MINUTE), 0.45);
        assert!(render(&st, MINUTE).contains("精力"));
        assert!(soft_factor(&st, 90.0 * MINUTE) > 0.99);
        assert!(render(&st, 90.0 * MINUTE).is_empty());
    }

    #[test]
    fn peer_records_are_bounded_expire_and_reset() {
        let mut st = Val::obj().with("wakeConfig", "unchanged");
        incoming(&mut st, 0, true, MINUTE);
        assert!(!st.has(KEY));
        for i in 1..=MAX_PEERS {
            incoming(&mut st, i as i64, true, i as f64 * MINUTE);
        }
        // JSONB 在数据库内可以按另一种键序返回。
        let mut rows = st.get(KEY).get("peers").clone();
        if let Val::Obj(peers) = &mut rows {
            peers.reverse();
        }
        st.set(KEY, Val::obj().with("peers", rows));
        incoming(&mut st, 101, true, DAY);
        let peers = st.get(KEY).get("peers");
        assert!(matches!(peers, Val::Obj(entries) if entries.len() == MAX_PEERS));
        assert!(!peers.has("1") && peers.has("2"));
        incoming(&mut st, 1, true, 62.0 * DAY);
        assert!(!st.get(KEY).get("peers").has("2"));
        reset(&mut st);
        assert!(!st.has(KEY));
        assert_eq!(st.get("wakeConfig").as_str(), Some("unchanged"));
    }
}
