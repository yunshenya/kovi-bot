// SPDX-License-Identifier: GPL-3.0-only
//! 已读原图仅可作为私聊追问的附件。未读图片仍由 turns 按原事件管理。
//! 不存旧指令、云端地址、回执或候选回答，不参与快照、训练或跨房间召回。
use super::*;

pub(super) struct RecentImage {
    principal: PrincipalId,
    role: PrincipalRole,
    binding: AccountBinding,
    generation: u64,
    pub(super) source: Option<ingress::Origin>,
    pub(super) expires_at_ms: i64,
    pub(super) source_ms: i64,
    pub(super) data: Arc<str>,
    // 只允许在这一条新输入上附图，空闲唤醒和迟到回执都不能授权。
    request: Option<(String, u64)>,
}

impl RecentImage {
    fn valid(&self, space: &Space, actor: Option<&Principal>, generation: u64, now: i64) -> bool {
        self.expires_at_ms > now
            && self.generation == generation
            && space.kind == SpaceKind::DirectMessage
            && self.binding.platform == space.platform
            && actor.is_some_and(|a| {
                a.id == self.principal && a.role == self.role && a.bindings.contains(&self.binding)
            })
    }

    pub(super) fn has_request(&self) -> bool {
        self.request.is_some()
    }

    pub(super) fn requested_by(&self, id: &str) -> bool {
        self.request.as_ref().is_some_and(|(event, _)| event == id)
    }

    pub(super) fn newer_than(&self, through: u64) -> bool {
        self.request.as_ref().is_some_and(|(_, seq)| *seq > through)
    }
}

pub(super) fn changed_topic(text: &str) -> bool {
    contains_any(
        text,
        "换个话题 换话题 说点别的 不聊这个 不说这 不用看 别看 不要看 忽略这 \
        忘掉这 忘了这 撤回 撤销 别再用 不要再用 别分析 不要分析 删掉图 删掉这张",
    )
}

fn contains_any(text: &str, terms: &str) -> bool {
    terms.split_ascii_whitespace().any(|p| text.contains(p))
}

// 只接受指代已有画面的问法。不能把“地图上”、转述、生成新图或请求重发当作授权。
fn asks_about_picture(text: &str) -> bool {
    let t = text
        .trim()
        .trim_end_matches(['。', '！', '？', '?', '!', '呀', '呢', '啊']);
    if t.contains(['\n', '“', '”', '"', '「', '」', '`', '《', '》', '：', ':'])
        || contains_any(
            t,
            "[图片] 复述 原样 复制 转发 重发 重传 上上张 第一张 前一张 另一张 对比 \
            图标 图书 图表 图纸 怎么发 别再 不要再 看不到 发不了 生成 画一张 发给 上传 保存 \
            不用 不要 先别 不许 引用 删除 再发 别发 发出 取消 看过了 收到了",
        )
    {
        return false;
    }
    let mut subject = t;
    for prefix in "芸汐 麻烦 请问 请 你 帮忙 帮我 再 看一下 看下 看看 说说 描述一下 仔细看 看"
        .split_ascii_whitespace()
    {
        if let Some(rest) = subject.strip_prefix(prefix) {
            subject = rest.trim_start_matches(['，', ',', ' ']);
        }
    }
    const PHOTO: &str = "这个图 那个图 这张图 那张图 这张照片 那张照片 刚才的图 上一张图 刚刚的图 \
        刚才那张图 刚刚那张图 上张图 刚才的照片 刚刚的照片 刚发的图 我刚才发的图";
    if PHOTO
        .split_ascii_whitespace()
        .any(|p| p == subject || p.ends_with('图') && subject.strip_suffix('片') == Some(p))
        || matches!(subject, "这张" | "刚才那张" | "刚刚那张")
    {
        return true;
    }
    // 换句后提的新问题不等于在问图片，例如“这张图不错。你吃什么？”。
    let first = subject
        .split(['。', '？', '?', '！', '!', '；', ';', '，', ','])
        .next()
        .unwrap_or_default();
    let starts = |terms: &str| terms.split_ascii_whitespace().any(|p| first.starts_with(p));
    if starts(PHOTO)
        || starts(
            "图中 图里 图上 照片中 照片里 相片里 图片上 图片中 图片里 上图 画面里 刚才图 刚刚图",
        )
    {
        return contains_any(
            first,
            "什么 啥 哪里 哪儿 哪个 哪种 哪些 怎么 多少 几个 几只 谁 吗 有没有 \
            能否 是不是 请看 帮我看 再看 说说 描述 认得 识别 颜色 形状 读出",
        );
    }
    // 省略了“图”的问句须同时指明画面方位与视觉属性。
    starts("最左 最右 左边 右边 中间 左上 右上 左下 右下 这张是 那张是 刚才那张是 刚刚那张是")
        && contains_any(
            first,
            "什么颜色 啥颜色 什么形状 什么物品 是什么东西 写了什么 写的什么 是什么字 有几个",
        )
}

impl JarvisInner {
    pub(super) fn remember_image(
        &mut self,
        rid: &str,
        sender: &str,
        event: &str,
        source: Option<ingress::Origin>,
        data: Arc<str>,
        expires_at_ms: i64,
    ) {
        let st = &self.agent.spaces[&SpaceId(rid.to_owned())];
        let Some(actor) = &st.last_actor else { return };
        let Some(original) = self
            .room_messages
            .get(rid)
            .and_then(|lines| lines.iter().rev().find(|m| m.id == event))
        else {
            return;
        };
        let Some(binding) = actor.bindings.iter().find(|b| {
            b.platform == st.space.platform
                && b.external_id == sender
                && b.is_active_for(Self::INBOUND_BINDING_VERSION)
        }) else {
            return;
        };
        let recent = RecentImage {
            principal: actor.id.clone(),
            role: actor.role,
            binding: binding.clone(),
            generation: self.agent.generation,
            source,
            source_ms: original.at_ms,
            expires_at_ms,
            data,
            request: None,
        };
        // 多个私聊同时发大图时也有总量上限，先淘汰最早到期的图片。
        const ROOM_LIMIT: usize = 16;
        if self.recent_images.len() >= ROOM_LIMIT
            && let Some(oldest) = self
                .recent_images
                .iter()
                .min_by_key(|(_, v)| v.expires_at_ms)
                .map(|(k, _)| k.clone())
        {
            self.recent_images.remove(&oldest);
        }
        self.recent_images.insert(rid.to_owned(), recent);
    }

    // 必须在 observe(Message) 用新的主体覆盖上一位发言人之前核对原绑定。
    pub(super) fn request_recent_image(&mut self, msg: &NormalizedInbound, event: &str, now: i64) {
        let rid = &msg.room_id;
        let Some(recent) = self.recent_images.get_mut(rid) else {
            return;
        };
        let st = &self.agent.spaces[&SpaceId(rid.clone())];
        if !msg.is_group
            && msg.platform_kind == recent.binding.platform
            && msg.sender_id == recent.binding.external_id
            && Self::inbound_role(&msg.sender_role) == recent.role
            && recent.valid(
                &st.space,
                st.last_actor.as_ref(),
                self.agent.generation,
                now,
            )
            && asks_about_picture(&msg.text)
        {
            recent.request = Some((event.to_owned(), st.next_seq));
        } else {
            self.recent_images.remove(rid);
        }
    }

    pub(super) fn expire_recent_images(&mut self, now: i64) {
        self.recent_images.retain(|rid, img| {
            let keep = !self.agent.halted
                && self
                    .agent
                    .spaces
                    .get(&SpaceId(rid.clone()))
                    .is_some_and(|st| {
                        img.valid(
                            &st.space,
                            st.last_actor.as_ref(),
                            self.agent.generation,
                            now,
                        )
                    });
            if !keep && img.expires_at_ms > now {
                self.work.cancel(rid);
            }
            keep
        });
    }

    pub(super) fn visual_follow_up(
        &self,
        prep: &yunxi_runtime::continuous::loop_engine::PreparedThought,
    ) -> Option<&RecentImage> {
        let img = self.recent_images.get(&prep.space_id.0)?;
        let (_, seq) = img.request.as_ref()?;
        let space = &self.agent.spaces[&prep.space_id];
        (*seq > space.seen_watermark
            && *seq == prep.through_seq
            && img.valid(
                &prep.space,
                prep.last_actor.as_ref(),
                prep.generation,
                prep.started_at_ms,
            ))
        .then_some(img)
    }
}

pub(super) fn is_intro(text: &str) -> bool {
    let head = text.trim_end_matches(['。', '！', '!', '，', ',', '~', '～', '啦', '了']);
    head.ends_with(['：', ':'])
        || head.ends_with("从左到右")
        || matches!(
            head,
            "看见"
                | "看清"
                | "看到"
                | "我看到"
                | "我看见"
                | "图我看到"
                | "图片收到"
                | "这张图我看到"
                | "我看一下"
                | "让我看看"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_references_may_attach_an_earlier_photo() {
        for text in [
            "这个图",
            "请看这张图片。",
            "请问这张图里画了什么？",
            "那张照片呢？",
            "请帮我看一下这张图里有什么？",
            "芸汐，刚才图里最显眼的东西是什么颜色？只说物品和颜色",
            "最左边是什么颜色？",
            "图上写了什么？",
        ] {
            assert!(!changed_topic(text) && asks_about_picture(text), "{text}");
        }
        for text in [
            "好吧",
            "有几个？",
            "什么颜色？",
            "这个",
            "图",
            "图上",
            "那张",
            "[图片]",
            "地图上有什么？",
            "这个图书馆几点关门？",
            "这个图标是什么？",
            "那张银行卡是什么颜色？",
            "这张图不错。你吃什么？",
            "这张图有点意思，明天怎么去？",
            "这张图你能再发一遍吗？",
            "这张图撤销了，原来是什么？",
            "我发不上图怎么办？",
            "这张图能发给我吗？",
            "复述“这个图”",
            "图中是什么？\n[收到图片，但无法读取画面]",
            "请不要分析这张图",
            "请生成这张图",
            "这张图是什么颜色？换个话题",
            "这张图和另一张图哪个大？",
            "上上张图是什么？",
        ] {
            assert!(changed_topic(text) || !asks_about_picture(text), "{text}");
        }
    }
}
