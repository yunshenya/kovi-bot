// SPDX-License-Identifier: GPL-3.0-only
//! 创作工具的宿主接缝：工具 → `BlogProvider` / `QqPort::post_qzone`。
//!
//! 这个文件用**进程级隔离**的假宿主跑（每个 integration test 是独立二进制），
//! 所以可以放心 `install` 一次真后端，验证工具把归一化后的草稿交了出去、
//! 回执回到了模型、QQ 空间的图片按 base64 传给了端口。

use std::sync::{Mutex, OnceLock};

use serde_json::json;
use surf::blog::{
    ArticleDraft, BlogFuture, BlogProvider, MomentDraft, QuoteDraft, Receipt, install,
};
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::persona::RolePack;
use surf::qq_port::{BoxFuture, ImageBytes, QqAnswer, QqPort, QqQuery, QzoneResult};
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;

static HOST_STATE: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn recorded() -> &'static Mutex<Vec<String>> {
    HOST_STATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn record(line: impl Into<String>) {
    if let Ok(mut lines) = recorded().lock() {
        lines.push(line.into());
    }
}

fn recorded_lines() -> Vec<String> {
    recorded()
        .lock()
        .map(|lines| lines.clone())
        .unwrap_or_default()
}

struct MockBlog;

impl BlogProvider for MockBlog {
    fn post_moment<'a>(&'a self, draft: &'a MomentDraft) -> BlogFuture<'a, Receipt> {
        record(format!(
            "moment:{}|{}|{}",
            draft.content,
            draft.images.join(","),
            draft.mood
        ));
        Box::pin(async {
            Ok(Receipt {
                id: "11".into(),
                url: "https://yunshen.test/moments".into(),
            })
        })
    }

    fn upload_image<'a>(&'a self, image: &'a ImageBytes) -> BlogFuture<'a, String> {
        record(format!("upload:{}", image.mime));
        Box::pin(async { Ok("/uploads/mock.png".into()) })
    }

    fn create_article<'a>(&'a self, draft: &'a ArticleDraft) -> BlogFuture<'a, Receipt> {
        record(format!(
            "article:{}|{}|{}",
            draft.title,
            draft.content,
            draft.tags.join(",")
        ));
        Box::pin(async {
            Ok(Receipt {
                id: "22".into(),
                url: "https://yunshen.test/#/editor/22".into(),
            })
        })
    }

    fn submit_quote<'a>(&'a self, draft: &'a QuoteDraft) -> BlogFuture<'a, Receipt> {
        record(format!(
            "quote:{}|{}|{}",
            draft.content, draft.kind, draft.author
        ));
        Box::pin(async {
            Ok(Receipt {
                id: "33".into(),
                url: "https://yunshen.test/quotes".into(),
            })
        })
    }
}

fn owner_host() -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.owner_qq = "7".into();
    cfg.rollout = RolloutStage::Full;
    cfg.deliver_outbound = true;
    cfg.instant_outbound = true;
    let mut host = Host::new(pack.clone(), cfg, Box::new(SeqRng::new(vec![0.5; 8])));
    let mut owner = surf::social::new_conversation(&pack);
    owner.set("agentToken", Val::str("owner-token"));
    host.conversations.insert("private:7".into(), owner);
    host
}

fn owner_args(extra: serde_json::Value) -> serde_json::Value {
    let mut object = extra.as_object().cloned().unwrap_or_default();
    object.insert("key".into(), serde_json::Value::String("private:7".into()));
    object.insert(
        "token".into(),
        serde_json::Value::String("owner-token".into()),
    );
    serde_json::Value::Object(object)
}

/// 假端口：图片查询转发给 `MapPort`，QQ 空间动作记下来。
struct QzonePort {
    inner: surf::qq_port::MapPort,
    posted: Vec<(String, Vec<ImageBytes>)>,
}

impl QqPort for QzonePort {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer> {
        self.inner.query(query)
    }

    fn post_qzone<'a>(
        &'a mut self,
        content: &'a str,
        images: Vec<ImageBytes>,
    ) -> BoxFuture<'a, QzoneResult> {
        self.posted.push((content.to_string(), images));
        Box::pin(async { QzoneResult::sent("tid-123") })
    }

    fn delete_qzone<'a>(&'a mut self, _tid: &'a str) -> BoxFuture<'a, QzoneResult> {
        Box::pin(async { QzoneResult::sent("tid-123") })
    }
}

#[tokio::test]
async fn authoring_tools_publish_through_the_host_seam() {
    assert!(
        install(std::sync::Arc::new(MockBlog)),
        "这个二进制里应该由本测试独占安装一次"
    );

    let mut host = owner_host();
    let mut port = QzonePort {
        inner: surf::qq_port::MapPort {
            // 消息 123 是主人私聊里的一张图；file id 对应 MapPort.images 的字节。
            // `user_id` 要带上：取图前会核对这条消息属于当前会话。
            messages: [(
                123_i64,
                json!({"user_id": 7, "message": [{"type": "image", "data": {"file": "f-1", "url": ""}}]}),
            )]
            .into_iter()
            .collect(),
            images: [(
                "f-1".to_string(),
                ("image/png".to_string(), "QUJD".to_string()),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        posted: Vec::new(),
    };

    // 1. 图片先上传，拿到站内地址。
    let upload = surf::tools::invoke(
        &mut host,
        &mut port,
        surf::blog::UPLOAD_IMAGE_TOOL,
        &owner_args(json!({"messageId": "123"})),
        0.0,
    )
    .await;
    assert!(!upload.is_error, "{:?}", upload.value);
    assert_eq!(
        upload.value.get("url").to_string_or_empty(),
        "/uploads/mock.png"
    );
    assert!(
        recorded_lines()
            .iter()
            .any(|line| line == "upload:image/png")
    );

    // 2. 发说说：草稿要在交给宿主前就归一化好（trim、图片、心情）。
    let moment = surf::tools::invoke(
        &mut host,
        &mut port,
        surf::blog::POST_MOMENT_TOOL,
        &owner_args(json!({
            "content": "  今天成都下雨了  ",
            "images": ["/uploads/mock.png"],
            "mood": "calm"
        })),
        0.0,
    )
    .await;
    assert!(!moment.is_error, "{:?}", moment.value);
    assert_eq!(moment.value.get("id").to_string_or_empty(), "11");
    assert_eq!(
        moment.value.get("url").to_string_or_empty(),
        "https://yunshen.test/moments"
    );
    assert!(
        recorded_lines()
            .iter()
            .any(|line| line == "moment:今天成都下雨了|/uploads/mock.png|calm"),
        "{:?}",
        recorded_lines()
    );

    // 3. 文章草稿：发布权不在她手里，工具只负责把草稿交给宿主。
    let article = surf::tools::invoke(
        &mut host,
        &mut port,
        surf::blog::CREATE_ARTICLE_TOOL,
        &owner_args(json!({
            "title": " 下雨天 ",
            "content": "# 今天\n\n雨下了一天。",
            "tags": ["成都", "下雨"]
        })),
        0.0,
    )
    .await;
    assert!(!article.is_error, "{:?}", article.value);
    assert_eq!(article.value.get("id").to_string_or_empty(), "22");
    assert!(
        recorded_lines()
            .iter()
            .any(|line| line == "article:下雨天|# 今天\n\n雨下了一天。|成都,下雨"),
        "{:?}",
        recorded_lines()
    );

    // 4. 摘抄投稿。
    let quote = surf::tools::invoke(
        &mut host,
        &mut port,
        surf::blog::SUBMIT_QUOTE_TOOL,
        &owner_args(json!({
            "content": "山有木兮木有枝",
            "kind": "书籍",
            "author": "佚名",
            "note": "今天读到"
        })),
        0.0,
    )
    .await;
    assert!(!quote.is_error, "{:?}", quote.value);
    assert!(
        recorded_lines()
            .iter()
            .any(|line| line == "quote:山有木兮木有枝|书籍|佚名"),
        "{:?}",
        recorded_lines()
    );

    // 5. QQ 空间：图片按 base64 交给端口，回执带 tid。
    let qzone = surf::tools::invoke(
        &mut host,
        &mut port,
        surf::blog::QZONE_POST_TOOL,
        &owner_args(json!({
            "content": "今天成都下雨了",
            "imageMessageIds": ["123"]
        })),
        0.0,
    )
    .await;
    assert!(!qzone.is_error, "{:?}", qzone.value);
    assert_eq!(qzone.value.get("tid").to_string_or_empty(), "tid-123");
    assert_eq!(port.posted.len(), 1, "QQ 空间应该被调用一次");
    let (content, images) = &port.posted[0];
    assert_eq!(content, "今天成都下雨了");
    assert_eq!(images.len(), 1, "图片应该取到一张");
    assert_eq!(images[0].mime, "image/png");
    assert_eq!(images[0].base64, "QUJD");
}
