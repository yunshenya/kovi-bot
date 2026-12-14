// SPDX-License-Identifier: GPL-3.0-only
//! 群聊闲聊里的同音误选。整句都要能由口语白名单组成，不能只看命中的词。

const SLIPS: &[(&str, &str)] = &[
    ("还在", "还再"),
    ("好像", "好象"),
    ("觉得", "觉的"),
    ("离谱", "离普"),
    ("莫名", "莫明"),
    ("笑得", "笑的"),
];

const CHAT_WORDS: &str = "
    刚才 刚刚 有点 有些 有意思 有道理 真的 确实 其实 居然 突然 原来 难怪 感觉
    看起来 看着 想起来 反应过来 发现 发呆 这个 那个 这样 那样 怎么 这么 那么
    简直 特别 就是 还是 好笑 好玩 好看 好听 可爱 搞笑 眼熟 耳熟 奇怪 笑死
    笑疯 笑出声 有梗 上头 抽象 离奇 好家伙
";

/// 返回只错一个字的整句，以及撤回失败时可单独更正的原词。
pub(crate) fn slip(text: &str) -> Option<(String, &'static str)> {
    if !(5..=28).contains(&text.chars().count()) {
        return None;
    }
    let mut rest = text;
    let mut first = None;
    while !rest.is_empty() {
        if let Some(&(word, wrong)) = SLIPS.iter().find(|(word, _)| rest.starts_with(word)) {
            first.get_or_insert((word, wrong));
            rest = &rest[word.len()..];
        } else if let Some(tail) = CHAT_WORDS
            .split_ascii_whitespace()
            .find_map(|word| rest.strip_prefix(word))
        {
            rest = tail;
        } else {
            let ch = rest.chars().next()?;
            if !"我你这那也还又真太挺蛮是想笑的了啊呀哇呢吧嘛啦噗哈嘿欸诶哦嗯，。！？…～"
                .contains(ch)
            {
                return None;
            }
            rest = &rest[ch.len_utf8()..];
        }
    }
    let (word, wrong) = first?;
    Some((text.replacen(word, wrong, 1), word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_only_the_first_word_and_keeps_punctuation() {
        assert_eq!(
            slip("我刚才还在想呢"),
            Some(("我刚才还再想呢".into(), "还在"))
        );
        assert_eq!(
            slip("离谱，真的离谱啊！"),
            Some(("离普，真的离谱啊！".into(), "离谱"))
        );
        assert_eq!(
            slip("我觉得这也太离谱了吧"),
            Some(("我觉的这也太离谱了吧".into(), "觉得"))
        );
        for &(word, wrong) in SLIPS {
            assert_eq!(word.chars().count(), wrong.chars().count());
            assert_eq!(
                word.chars()
                    .zip(wrong.chars())
                    .filter(|(a, b)| a != b)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn rejects_non_chat_content_even_after_a_match() {
        for line in [
            "我还在",
            &"我刚才还在想呢".repeat(5),
            "这个真的好笑",
            "通知，我还在想呢",
            "我还在想呢，六点见",
            "我还在想呢，5块",
            "我还在想呢，明天转钱",
            "我还在想呢 https://example.org",
            "我还在想呢，@小明",
            "我还在想呢，#签到",
            "“我还在想呢”",
            "我还在想呢，医院",
            "我还在想呢，密码",
            "我还在想呢，我保证",
            "我还在想呢，不行",
            "张三还在笑呢",
            "我还在上海呢",
        ] {
            assert!(slip(line).is_none(), "{line}");
        }
    }
}
