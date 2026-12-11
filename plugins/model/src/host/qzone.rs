// SPDX-License-Identifier: GPL-3.0-only
//! QQ 空间说说：配额 + NapCat 的 `send_qzone_msg` / `delete_qzone_msg`。
//!
//! 为什么走 OneBot 扩展接口而不是自己拿 cookie 拼 Qzone 表单：NapCat 已经
//! 在登录态里，`send_qzone_msg` 负责上传相册图与拼 richval，机器人侧只需要
//! 把正文和 `base64://` 图片递过去。代价是这个能力依赖 NapCat 版本——不支持时
//! 端口回 `Unsupported`，工具会明说「没开/不支持」，不会假装发过。
//!
//! 每日额度在这里记账（`[qzone].max_per_day`）；QQ 空间自己没有这么细的限流，
//! 没有这层的话一次写坏提示词就能刷一屏。

use std::sync::Mutex;

use kovi::RuntimeBot;
use serde_json::{Value, json};
use surf::qq_port::{ImageBytes, QzoneResult};

use crate::host::blog::beijing_day_key;

/// 机器人侧支持的查看权限。16/128 需要 `target_uins` 名单，这里没有可填的地方，
/// 配了也会明确报错而不是悄悄退化成公开。
const SUPPORTED_UGC_RIGHTS: [u8; 3] = [1, 4, 64];

#[derive(Default)]
struct Quota {
    day: String,
    used: u32,
}

impl Quota {
    fn ensure(&mut self, max: u32) -> Result<(), String> {
        let today = beijing_day_key();
        if self.day != today {
            self.day = today;
            self.used = 0;
        }
        if self.used >= max {
            return Err(format!(
                "今天的 QQ 空间说说额度用完了（每天最多 {max} 条），明天再发"
            ));
        }
        Ok(())
    }

    fn record(&mut self) {
        self.used = self.used.saturating_add(1);
    }
}

static QUOTA: Mutex<Quota> = Mutex::new(Quota {
    day: String::new(),
    used: 0,
});

/// 发一条 QQ 空间说说。`images` 是已经从会话里取到的图片字节。
pub(crate) async fn post(
    bot: &RuntimeBot,
    content: String,
    images: Vec<ImageBytes>,
) -> QzoneResult {
    let config = crate::config::get();
    let qzone = config.qzone();
    if !qzone.enabled() {
        return QzoneResult::Unsupported;
    }
    let ugc_right = qzone.ugc_right();
    if !SUPPORTED_UGC_RIGHTS.contains(&ugc_right) {
        return QzoneResult::failed(format!(
            "ugc_right={ugc_right} 需要 target_uins 名单，机器人侧只支持 1/4/64（所有人/好友/仅自己）"
        ));
    }
    {
        let mut quota = match QUOTA.lock() {
            Ok(quota) => quota,
            Err(_) => return QzoneResult::failed("QQ 空间额度记账锁被毒化"),
        };
        if let Err(error) = quota.ensure(qzone.max_per_day()) {
            return QzoneResult::failed(error);
        }
    }

    let images: Vec<Value> = images
        .into_iter()
        .map(|image| Value::String(format!("base64://{}", image.base64)))
        .collect();
    let params = json!({
        "content": content,
        "images": images,
        "ugc_right": ugc_right,
    });
    match crate::surf_agent::raw_api(bot, "send_qzone_msg", params).await {
        Ok(data) => {
            let tid = data
                .get("tid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if tid.is_empty() {
                return QzoneResult::failed("QQ 空间没有返回 tid，可能没发出去");
            }
            if let Ok(mut quota) = QUOTA.lock() {
                quota.record();
            }
            QzoneResult::sent(tid)
        }
        Err(error) => QzoneResult::failed(format!("NapCat 发说说失败：{error}")),
    }
}

/// 删一条 QQ 空间说说。
pub(crate) async fn delete(bot: &RuntimeBot, tid: String) -> QzoneResult {
    if !crate::config::get().qzone().enabled() {
        return QzoneResult::Unsupported;
    }
    match crate::surf_agent::raw_api(bot, "delete_qzone_msg", json!({ "tid": tid })).await {
        Ok(_) => QzoneResult::sent(tid),
        Err(error) => QzoneResult::failed(format!("NapCat 删说说失败：{error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 变异：把 `used >= max` 改成 `>` ⇒ 这条红。
    #[test]
    fn quota_stops_at_the_daily_cap_and_resets_next_day() {
        let mut quota = Quota::default();
        assert!(quota.ensure(2).is_ok());
        quota.record();
        assert!(quota.ensure(2).is_ok());
        quota.record();
        let error = quota.ensure(2).unwrap_err();
        assert!(error.contains("额度用完了"), "{error}");
        quota.day = "2000-01-01".to_string();
        assert!(quota.ensure(2).is_ok(), "换一天应清零");
    }

    #[test]
    fn unsupported_ugc_rights_are_explicit() {
        for right in [16_u8, 128] {
            assert!(!SUPPORTED_UGC_RIGHTS.contains(&right));
        }
        for right in [1_u8, 4, 64] {
            assert!(SUPPORTED_UGC_RIGHTS.contains(&right));
        }
    }
}
