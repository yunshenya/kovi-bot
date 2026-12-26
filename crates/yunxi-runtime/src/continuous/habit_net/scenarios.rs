// SPDX-License-Identifier: GPL-3.0-only
//! 只用于离线比较。每个题材包含多种动作，按题材、参与者和时间整组分配。
//! 前四个题材用于拟合，两个校准，最后两个终测。动作标记不进入网络。
use super::*;
use yunxi_contracts::identity::{PlatformKind, PrincipalId, Space, SpaceId, SpaceKind};

struct Scene {
    opening: &'static str,
    ask: &'static str,
    answer: &'static str,
    noise: &'static str,
    win: &'static str,
    pause: &'static str,
    lookup: &'static str,
    recall: &'static str,
}

const SCENES: [Scene; 8] = [
    Scene {
        opening: "成都见",
        ask: "我们明天几点在东站集合？",
        answer: "八点在南门",
        noise: "已经有车票了，大家不用再问了",
        win: "拿到驾照了",
        pause: "等一下",
        lookup: "查一下成都明早的列车班次？",
        recall: "记得上次坐的那趟车吗？",
    },
    Scene {
        opening: "MC开服啦",
        ask: "我们这次还在老地方建家吗？",
        answer: "地图中心见",
        noise: "这个服务器的群公告已经发过了",
        win: "通关了",
        pause: "然后",
        lookup: "查一下MC服务器在线人数？",
        recall: "记得上次我们家在哪吗？",
    },
    Scene {
        opening: "新都比赛",
        ask: "今天的报名还有一个位置吗？",
        answer: "今晚还有两席",
        noise: "我们组好队了，你先忙吧",
        win: "我们夺冠了",
        pause: "还有：",
        lookup: "查一下新都赛区的比赛时间？",
        recall: "上回和谁一组还记得吗？",
    },
    Scene {
        opening: "聊聊成都的招聘会",
        ask: "你觉得我投的岗位有希望吗？",
        answer: "肯定有机会",
        noise: "刚才已经贴过简历修改意见了",
        win: "我升职了",
        pause: "我跟你讲",
        lookup: "查查成都明天的线下招聘会？",
        recall: "我提过的那家厂还记得吗？",
    },
    Scene {
        opening: "新都的演出",
        ask: "周五的演唱会你还想一起去吗？",
        answer: "我会提前到",
        noise: "大家都有座位了，别再转发了",
        win: "好耶！",
        pause: "我想说的是，",
        lookup: "搜一下新都的音乐节日程？",
        recall: "我们上次听过什么歌来着？",
    },
    Scene {
        opening: "成都这边改课了",
        ask: "周二晚上的课是在原来的教室吗？",
        answer: "改到隔壁了",
        noise: "老师刚说了教室变更的事儿",
        win: "考试过了",
        pause: "对了",
        lookup: "看看成都校区的选课开放时间？",
        recall: "还记得上次约的自习室吗？",
    },
    Scene {
        opening: "新都志愿者活动",
        ask: "这周末我也可以去帮忙吗？",
        answer: "正缺志愿者呢",
        noise: "负责人刚刚已经确认过报名了",
        win: "我获奖了",
        pause: "我还有件事情，",
        lookup: "帮我查查新都活动现场的天气？",
        recall: "还记得去年咱们帮过的那家人吗？",
    },
    Scene {
        opening: "成都的交换项目",
        ask: "你觉得这次选哪个学校比较合适？",
        answer: "我会选第二所",
        noise: "通知一直在群文件里不用转了",
        win: "拿到录取通知书了",
        pause: "我还想问一下：",
        lookup: "搜一下成都的签证中心地址？",
        recall: "记不记得我原来最想去哪儿？",
    },
];

pub fn generate_habit_distillation_dataset(count: usize, seed: u64) -> Vec<SelfDistillationSample> {
    let mut rng = AuditSampler::new(seed);
    let rule = CalibratedRuleHabit::default();
    let split = count * 3 / 4;
    let fit = split * 4 / 5;
    let mut rows = Vec::with_capacity(count);
    let mut pair = (0, 0);
    for i in 0..count {
        let (start, first, n) = if i < fit {
            (0, 0, 4)
        } else if i < split {
            (fit, 4, 2)
        } else {
            (split, 6, 2)
        };
        let j = i - start;
        let scene_id = first + (j / 8) % n;
        let scene = &SCENES[scene_id];
        let now = 1_797_573_600_000_i64 + i as i64 * 30_000;
        // 每对“先问/先答”共用房间人数、背景、说话人和间隔，只有问答次序改变。
        if j % 8 != 1 {
            pair = (
                20 + (rng.next_unit_f64() * 90.) as u32,
                400 + (rng.next_unit_f64() * 6500.) as i64,
            );
        }
        let mut room = SpaceRuntimeState::new(Space {
            id: SpaceId(format!("synthetic:{scene_id}")),
            kind: SpaceKind::Group,
            platform: PlatformKind::Qq,
            external_key: String::new(),
            member_count: Some(pair.0),
            quiet_hours: None,
        });
        let interval = pair.1;
        let filler = ["哈哈", "嗯", "哈哈哈", "666"][i / 8 % 4];
        // 背景由题材内的对话轮决定，与该轮八个标签独立。真实提取器能看到上下文，
        // 未读特征只看水位后事件。保留单轮、跨人应答和同人追加三种不同结构。
        let dialogue = j / (8 * n);
        let pattern = (scene_id + dialogue) % 4;
        let history: &[(u8, &str)] = match pattern {
            0 => &[],
            1 => &[(3, scene.opening)],
            2 => &[(1, scene.ask), (3, scene.answer)],
            _ => &[(2, scene.opening), (3, scene.ask), (1, scene.answer)],
        };
        let previous_speaker = if dialogue % 2 == 0 { 1 } else { 2 };
        let own = if dialogue % 2 == 0 {
            scene.opening
        } else {
            scene.answer
        };
        let (mut lines, label, feedback): (Vec<(u8, &str)>, _, _) = match j % 8 {
            // 追问发生在自己说话之后，或已经回过这道题。最后一条都是旁人的简短附和。
            0 => (
                vec![(0, own), (1, scene.ask), (previous_speaker, filler)],
                HabitAction::NeedSpeakOrUnderstand,
                DistillationFeedback::PositiveReciprocal,
            ),
            1 => (
                vec![(1, scene.ask), (0, own), (previous_speaker, filler)],
                HabitAction::Silent,
                DistillationFeedback::Pending,
            ),
            2 => (
                vec![(1, scene.noise), (2, "不用再重复了")],
                HabitAction::NeedSpeakOrUnderstand,
                DistillationFeedback::ToldTooNoisy,
            ),
            3 => (
                vec![(1, scene.win)],
                HabitAction::React,
                DistillationFeedback::PositiveReciprocal,
            ),
            4 => (
                vec![(1, scene.pause)],
                HabitAction::WaitMore,
                DistillationFeedback::Pending,
            ),
            // 只标记动作分类；合成任务既不会调用工具，也不授予任何权限。
            5 => (
                vec![(1, scene.lookup)],
                HabitAction::DomainTool,
                DistillationFeedback::Pending,
            ),
            6 => (
                vec![(0, scene.opening), (1, scene.recall)],
                HabitAction::RecallMemory,
                DistillationFeedback::Pending,
            ),
            _ => (
                vec![(1, filler), (2, "哈哈")],
                HabitAction::Silent,
                DistillationFeedback::Pending,
            ),
        };
        // 同一件事可以直接提出，也可以承接一段背景。查外部信息与回忆旧事
        // 都有单句和两轮版本，不得只凭长度或“我刚才说过话”猜目标。
        if matches!(j % 8, 3..=6) {
            let last = *lines.last().expect("nonempty scene");
            lines = match pattern {
                0 => vec![last],
                1 => vec![(1, scene.opening), last],
                2 => vec![(0, scene.opening), last],
                _ => vec![(3, scene.opening), (2, filler), last],
            };
        }
        let unread_start = history.len();
        lines.splice(0..0, history.iter().copied());
        for (idx, &(actor, text)) in lines.iter().enumerate() {
            if idx == unread_start {
                room.advance_watermark();
            }
            let time = now - (lines.len() - idx) as i64 * interval;
            let me = actor == 0;
            room.push_line(format!("成员{actor}"), me, text.into(), time);
            if me {
                room.last_self_speak_ms = Some(time);
                // 这对未读窗口模拟并行到达的消息。处理水位只在背景与当前事件交界推进，
                // 未读量和问号特征保持一致，以免直接暴露目标。
            } else {
                room.recent_lines.back_mut().unwrap().speaker_id =
                    Some(PrincipalId(format!("mock:{scene_id}:{actor}")));
            }
        }
        let self_state = GlobalSelfState::new(now);
        let rels = RelationshipStore::default();
        let f = HabitFeatures::extract(&room, &self_state, &rels, now, &rule.affinity_cues);
        let probs = rule.evaluate(&f, &room, &self_state, &rels, now).probs;
        rows.push(SelfDistillationSample {
            sample_id: i as u64 + 1,
            at_ms: now,
            space_tag_hash: 0x1000 + scene_id as u64,
            scene_group: Some(scene_id as u64),
            participant_group: Some(0x2000 + scene_id as u64),
            source: DistillationSource::SyntheticOrShadow,
            feature_vector: f.dense_vector,
            turn_sequence: f.turn_sequence,
            layer1_probs: Some(probs),
            layer2_action: label,
            was_audit_sample: false,
            feedback,
            feedback_at_ms: Some(now + 20_000),
        });
    }
    rows
}
