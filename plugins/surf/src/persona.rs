// SPDX-License-Identifier: GPL-3.0-only
//! M24 role pack loading in surfcore's character-pack layout
//! (`character.json`, `persona.md`, `persona.tone.md`, `persona.daily.md`,
//! `persona.scenes/<scene>.md`; surfcore `src/character-persona.js:137-145`).
//!
//! The pack replaces surfcore's hard-coded 小鲸鱼 vocabulary: the `wake`
//! block of `character.json` carries self names, keyword lists and the
//! AI-mention pattern consumed by [`AddressMatcher`]. The bundled pack is 芸汐
//! (`assets/characters/yunxi`).

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::js::Val;
use crate::persona_layers::{ComposedPersona, PERSONA_SCENES, compose_persona_layers};
use crate::wake_trigger::AddressMatcher;

/// `ROLE_INJECT_MAX_CHARS_DEFAULT` — surfcore `src/bridge.js:377`.
pub const ROLE_INJECT_MAX_CHARS_DEFAULT: f64 = 6000.0;
/// `role.maxInjectChars` clamp. surfcore `src/bridge.js:376`.
pub const ROLE_INJECT_MAX_CHARS_MIN: f64 = 1000.0;
pub const ROLE_INJECT_MAX_CHARS_MAX: f64 = 20000.0;

/// Persona-specific wake vocabulary (`character.json` → `wake`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct WakeVocabulary {
    pub self_names: Vec<String>,
    pub recommended_keywords: Vec<String>,
    pub must_reply_keywords: Vec<String>,
    pub ai_mention_pattern: String,
}

/// One literal persona substitution applied to a verbatim preset
/// (`character.json` → `presetSubstitutions`). The preset asset itself stays
/// byte-identical to surfcore; only the rendered system prompt differs.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct PresetSubstitution {
    pub from: String,
    pub to: String,
}

/// Persona words of surfcore's default 小鲸鱼 character that must not survive
/// into a rendered preset for another persona.
pub const SURFCORE_PERSONA_WORDS: &[&str] = &["小鲸鱼"];

/// surfcore `dsh/agent-presets/qq-chat-v2/agent.cordis.yml`；kovi 补了
/// `qq_memory_search` 的触发说明、收尾/舞台说明约束、「群里叫某人优先
/// @ 而不是写名字」那条（真人几乎都是 @ 一下），以及「潜水是动作不是台词」
/// （想安静就直接不出声，不许发一句「我先安静看着」），其余保持原样。
pub const QQ_CHAT_V2_PRESET: &str = include_str!("../assets/presets/qq-chat-v2/agent.cordis.yml");

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
struct CharacterJson {
    id: String,
    name: String,
    wake: WakeVocabulary,
    preset_substitutions: Vec<PresetSubstitution>,
}

/// A loaded role pack.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RolePack {
    pub id: String,
    pub name: String,
    pub wake: WakeVocabulary,
    pub preset_substitutions: Vec<PresetSubstitution>,
    pub core: String,
    pub tone: String,
    pub daily: String,
    pub scenes: BTreeMap<String, String>,
}

const YUNXI_CHARACTER: &str = include_str!("../assets/characters/yunxi/character.json");
const YUNXI_PERSONA: &str = include_str!("../assets/characters/yunxi/persona.md");
const YUNXI_QQ_GROUP: &str = include_str!("../assets/characters/yunxi/persona.scenes/qq-group.md");
const YUNXI_QQ_PRIVATE: &str =
    include_str!("../assets/characters/yunxi/persona.scenes/qq-private.md");

impl RolePack {
    fn from_parts(
        character_json: &str,
        core: String,
        tone: String,
        daily: String,
        scenes: BTreeMap<String, String>,
    ) -> Result<RolePack, String> {
        let c: CharacterJson =
            serde_json::from_str(character_json).map_err(|e| format!("character.json: {e}"))?;
        Ok(RolePack {
            id: c.id,
            name: c.name,
            wake: c.wake,
            preset_substitutions: c.preset_substitutions,
            core,
            tone,
            daily,
            scenes,
        })
    }

    /// The bundled 芸汐 pack.
    pub fn yunxi() -> RolePack {
        let scenes = BTreeMap::from([
            ("qq-group".to_string(), YUNXI_QQ_GROUP.to_string()),
            ("qq-private".to_string(), YUNXI_QQ_PRIVATE.to_string()),
        ]);
        RolePack::from_parts(
            YUNXI_CHARACTER,
            YUNXI_PERSONA.to_string(),
            String::new(),
            String::new(),
            scenes,
        )
        .expect("bundled yunxi character.json is valid")
    }

    /// Load a pack directory. Missing optional layers are empty.
    pub fn load_dir(dir: &Path) -> Result<RolePack, String> {
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap_or_default();
        let character = std::fs::read_to_string(dir.join("character.json"))
            .map_err(|e| format!("{}: {e}", dir.join("character.json").display()))?;
        let mut scenes = BTreeMap::new();
        for scene in PERSONA_SCENES {
            let text = read(&format!("persona.scenes/{scene}.md"));
            if !text.is_empty() {
                scenes.insert(scene.to_string(), text);
            }
        }
        RolePack::from_parts(
            &character,
            read("persona.md"),
            read("persona.tone.md"),
            read("persona.daily.md"),
            scenes,
        )
    }

    /// Address matcher with this persona's vocabulary.
    pub fn address_matcher(&self) -> AddressMatcher {
        AddressMatcher::new(
            &self.wake.ai_mention_pattern,
            self.wake.must_reply_keywords.clone(),
        )
    }

    /// Render a verbatim surfcore preset for this persona: apply every
    /// `presetSubstitutions` entry (each `from` must occur at least once, so a
    /// drifted baseline fails loudly) and reject any leftover
    /// [`SURFCORE_PERSONA_WORDS`]. Mechanism text is never touched.
    pub fn render_preset(&self, preset: &str) -> Result<String, String> {
        let mut out = preset.to_string();
        for sub in &self.preset_substitutions {
            if sub.from.is_empty() || !out.contains(&sub.from) {
                return Err(format!("preset substitution not found: {:?}", sub.from));
            }
            out = out.replace(&sub.from, &sub.to);
        }
        if let Some(w) = SURFCORE_PERSONA_WORDS.iter().find(|w| out.contains(**w)) {
            return Err(format!("preset still contains surfcore persona word {w:?}"));
        }
        Ok(out)
    }

    /// Compose the injected persona for a scene (`compose_persona_layers`).
    pub fn compose(&self, scene_id: &str, identity: &str, max_chars: f64) -> ComposedPersona {
        let opts = Val::obj()
            .with("core", self.core.as_str())
            .with("tone", self.tone.as_str())
            .with("daily", self.daily.as_str())
            .with(
                "scene",
                self.scenes.get(scene_id).map_or("", String::as_str),
            )
            .with("identity", identity)
            .with("mode", "v2")
            .with("maxChars", max_chars)
            .with("sceneId", scene_id);
        compose_persona_layers(&opts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::Val;

    #[test]
    fn yunxi_pack_loads() {
        let pack = RolePack::yunxi();
        assert_eq!(pack.name, "芸汐");
        assert!(pack.wake.must_reply_keywords.contains(&"芸汐".to_string()));
        let m = pack.address_matcher();
        assert!(m.is_direct_address(&Val::str("云汐在吗"), &Val::Undefined, "group", ""));
        assert!(!m.is_directed_at_ai(&Val::str("小鲸鱼怎么样")));
        let p = pack.compose("qq-group", "", ROLE_INJECT_MAX_CHARS_DEFAULT);
        assert!(!p.text.is_empty());
    }

    /// 判断归属不是台词：2026-12-03 线上发过
    /// 「这句是鸦鸦跟月月说的，没叫我，我就不插了。」
    /// 变异：删掉场景文件里这句话 ⇒ 红。
    #[test]
    fn group_scene_forbids_narrating_conversation_ownership() {
        assert!(YUNXI_QQ_GROUP.contains("不要报告这句话是冲谁说的"));
    }

    #[test]
    fn preset_does_not_cap_sticker_frequency() {
        assert!(
            !QQ_CHAT_V2_PRESET.contains("3~5 轮"),
            "preset still caps sticker frequency"
        );
    }

    /// 被说「AI 味好重」时不能每次同一句台词：原来写死「我说话就这样」，
    /// 对方追问第二次就像脚本。保留「不承认是 AI」，但反应要按当下心情。
    /// 变异：把预设改回写死台词 ⇒ 红。
    #[test]
    fn preset_ai_deflection_is_not_a_fixed_line() {
        assert!(
            !QQ_CHAT_V2_PRESET.contains("我说话就这样"),
            "scripted deflection is back"
        );
        assert!(
            QQ_CHAT_V2_PRESET.contains("不要每次都用同一句台词"),
            "preset lost the no-fixed-line rule"
        );
        assert!(
            QQ_CHAT_V2_PRESET.contains("不要承认自己是 AI"),
            "preset still must not admit being an AI"
        );
    }

    /// 私聊和群聊都不能自称 AI；19 岁大一女生；家在成都新都。2026-11-30 用户点名要的设定。
    /// 预设（固定 system）与人格卡（主动回合）各有一份，删掉任一处都会掉设定。
    /// 变异：删掉预设或人格卡里的「不要提自己是 AI」/「19 岁」/「成都新都」⇒ 本条红。
    #[test]
    fn persona_keeps_a_human_identity_with_home_and_age() {
        let pack = RolePack::yunxi();
        assert!(pack.core.contains("19 岁"), "{}", pack.core);
        assert!(pack.core.contains("大一"), "{}", pack.core);
        assert!(pack.core.contains("成都新都"), "{}", pack.core);
        assert!(pack.core.contains("不要提自己是 AI"), "{}", pack.core);
        assert!(QQ_CHAT_V2_PRESET.contains("19 岁"), "preset lost the age");
        assert!(
            QQ_CHAT_V2_PRESET.contains("大一"),
            "preset lost the freshman identity"
        );
        assert!(
            QQ_CHAT_V2_PRESET.contains("成都新都"),
            "preset lost the home setting"
        );
        assert!(
            QQ_CHAT_V2_PRESET.contains("不要提自己是 AI"),
            "preset lost the no-AI rule"
        );
        assert!(
            !QQ_CHAT_V2_PRESET.contains("大方玩梗承认"),
            "preset still licenses admitting AI"
        );
        let rendered = crate::agent::reserved2_system_prompt(&pack);
        assert!(
            rendered.contains("19 岁"),
            "rendered system lost the age: {rendered}"
        );
        assert!(
            !rendered.contains("DeepSeek"),
            "rendered system still names the provider: {rendered}"
        );
        for scene in ["qq-group", "qq-private"] {
            let composed = pack.compose(scene, "", ROLE_INJECT_MAX_CHARS_DEFAULT);
            assert!(
                composed.text.contains("19 岁"),
                "{scene}: {}",
                composed.text
            );
            assert!(
                composed.text.contains("成都新都"),
                "{scene}: {}",
                composed.text
            );
            assert!(
                composed.text.contains("不要提自己是 AI"),
                "{scene}: {}",
                composed.text
            );
        }
    }

    /// 人格卡写的是「不讽刺、不挖苦、不阴阳怪气、不抬杠、不怼人」，预设的
    /// 【反 AI 味：拒绝有求必应】段不能反着给毒舌发许可证——具体行为指令会
    /// 压过抽象人设，线上就是这么变毒的（2026-11-10 群里有人直接问
    /// 「为什么你家的 AI 这么毒舌」）。
    /// 变异：把「可以先反问、阴阳、装傻」或「你俩是不是串通好了」放回去 ⇒ 红。
    #[test]
    fn preset_does_not_license_snark() {
        for licensed in [
            "先反问、阴阳",
            "已读乱回",
            "怼人",
            "串通好了",
            "那你自己跳",
            "别问我",
            "离谱/没用的答案",
        ] {
            assert!(
                !QQ_CHAT_V2_PRESET.contains(licensed),
                "preset still licenses snark: {licensed}"
            );
        }
        assert!(
            QQ_CHAT_V2_PRESET.contains("“不有求必应”不等于毒舌"),
            "preset lost the anti-snark guard"
        );
    }

    #[test]
    fn preset_treats_a_bare_photo_as_expression_not_a_gift() {
        assert!(
            QQ_CHAT_V2_PRESET.contains("收藏是例外"),
            "preset missing the gate"
        );
        assert!(
            QQ_CHAT_V2_PRESET.contains("别收，也不要说「收下了」"),
            "preset still tells her to collect on every photo"
        );
        assert!(
            !QQ_CHAT_V2_PRESET.contains("确实有意思或以后想用时"),
            "preset still uses 'looks interesting' as the collect trigger"
        );
        assert!(
            !QQ_CHAT_V2_PRESET.contains("礼物"),
            "preset reopened the 'bare photo = gift' loophole"
        );
    }

    /// 私聊没有群聊那句「丢梗图……自然接一下」，所以单补一条：只发图、
    /// 没说要存时按表达接，不当礼物收。变异：删掉这句 ⇒ 本条红。
    #[test]
    fn private_scene_treats_a_bare_photo_as_expression() {
        let pack = RolePack::yunxi();
        let p = pack.compose("qq-private", "", ROLE_INJECT_MAX_CHARS_DEFAULT);
        assert!(p.text.contains("那是他在表达"), "{}", p.text);
        assert!(p.text.contains("不要当成礼物收下"), "{}", p.text);
    }

    /// 群里称呼人**只用 @**：不叫名字、不叫昵称，@ 了正文里也不重复。
    ///
    /// 2026-11-14 先要过「别念名字」；2026-12-03 收紧成「只 @」——旧文案留着
    /// 「名字只偶尔用」与「直接叫名字只留给熟人日常闲聊」两个口子，模型就会照样在
    /// 正文里把昵称叫出来。
    ///
    /// 变异：把场景或预设改回旧文案（含「名字只偶尔用」「只留给熟人日常闲聊」）
    /// ⇒ 前两条与第四条断言红。
    #[test]
    fn group_scene_addresses_people_only_by_at_mention() {
        let pack = RolePack::yunxi();
        let p = pack.compose("qq-group", "", ROLE_INJECT_MAX_CHARS_DEFAULT);
        assert!(p.text.contains("只用 @"), "{}", p.text);
        assert!(p.text.contains("atUserId"), "{}", p.text);
        for lenient in ["名字只偶尔用", "只留给熟人日常闲聊", "优先 @"] {
            assert!(
                !p.text.contains(lenient),
                "群聊场景还留着按名字/昵称称呼的口子: {lenient}"
            );
        }
        assert!(
            QQ_CHAT_V2_PRESET.contains("只 @、不叫名字也不叫昵称"),
            "预设丢了「只 @」这条"
        );
        for lenient in ["名字只偶尔用", "只留给熟人日常闲聊"] {
            assert!(
                !QQ_CHAT_V2_PRESET.contains(lenient),
                "预设还留着按名字/昵称称呼的口子: {lenient}"
            );
        }
        // 私聊不适用：一对一里没有群成员可 @。
        let private = pack.compose("qq-private", "", ROLE_INJECT_MAX_CHARS_DEFAULT);
        assert!(!private.text.contains("只用 @"), "{}", private.text);
    }

    #[test]
    fn preset_advertises_voice_sending_instead_of_claiming_it_is_off() {
        assert!(QQ_CHAT_V2_PRESET.contains("qq_send_voice"));
        for stale in ["语音功能已关闭", "工具未启用", "默认没开"] {
            assert!(
                !QQ_CHAT_V2_PRESET.contains(stale),
                "preset still says voice is unavailable: {stale}"
            );
        }
    }

    /// 主人在群里发话的那一轮，和私聊一样能用电脑/工坊工具。`4187b6fa`
    /// 把执行期判据改成了 `owner_present`（私聊，或群里主人发话的那一轮），
    /// 工具描述也改成了「需主人在场」，但固定预设还停在旧权限上——模型据此
    /// 在群里连 `computer_run` 都不会试。线上 2026-12-02 11:21 主人问
    /// 「你电脑什么配置？」，两次调用都是 `tool_calls=0`，回「我也没细看」。
    ///
    /// 变异：把预设改回「群聊/非主人私聊没有本地工具」或「仅主人私聊」⇒ 红。
    #[test]
    fn preset_lets_the_owner_use_the_computer_from_a_group() {
        let rendered = crate::agent::reserved2_system_prompt(&RolePack::yunxi());
        for stale in [
            "群聊/非主人私聊没有本地工具",
            "主人私聊是唯一例外",
            "【电脑与工坊（仅主人私聊）】",
            "群聊或其他人要求改代码/执行命令",
        ] {
            assert!(
                !rendered.contains(stale),
                "preset still denies owner-in-group tools: {stale}"
            );
        }
        assert!(
            rendered.contains("群里由主人发话触发的那一轮"),
            "preset lost the owner-in-group clause"
        );
        assert!(
            rendered.contains("主人在场、由主人本人问起这台机器时"),
            "preset lost the machine-config carve-out"
        );
    }

    #[test]
    fn qq_chat_v2_preset_renders_for_yunxi() {
        assert!(QQ_CHAT_V2_PRESET.contains("小鲸鱼"), "asset stays verbatim");
        let pack = RolePack::yunxi();
        let out = pack.render_preset(QQ_CHAT_V2_PRESET).unwrap();
        assert!(!out.contains("小鲸鱼"));
        assert!(out.contains("qq_get_self_image 可看自己的默认 Q 版形象（芸汐）。"));
        // Only the persona phrase changed: same text once it is reverted.
        assert_eq!(
            out.replace("（芸汐）", "（DeepSeek 小鲸鱼）"),
            QQ_CHAT_V2_PRESET
        );
        let bare = RolePack {
            preset_substitutions: vec![],
            ..pack
        };
        assert!(bare.render_preset(QQ_CHAT_V2_PRESET).is_err());
    }
}
