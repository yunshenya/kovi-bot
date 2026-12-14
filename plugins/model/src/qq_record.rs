//! 只处理通过入站权限检查的新语音条。文件标识交回 NapCat，音频只经内存送本机 ASR。
use crate::config::QqCallConfig;
use crate::speech::SpeechClient;
use crate::surf_agent::{OneBotQueue, request_onebot};
use base64::Engine as _;
use serde_json::json;
use std::time::Duration;
use surf::js::Val;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};

const MAX_WAV_BYTES: usize = 12 * 1024 * 1024;
const MAX_SECONDS: usize = 120;
const MAX_SEGMENTS: usize = 4;
const MESSAGE_BUDGET: Duration = Duration::from_secs(15);
static SLOTS: Semaphore = Semaphore::const_new(2);

fn is_voice(segment: &Val) -> bool {
    matches!(segment.get("type").as_str(), Some("record" | "voice"))
}

/// 来源标志只由本机识别成功的分支写入。消息本身的同名字段不能充当转写。
pub(crate) fn prepare(segments: &mut Val) -> bool {
    let Val::Arr(items) = segments else {
        return false;
    };
    let mut found = false;
    for item in items.iter_mut().filter(|s| is_voice(s)) {
        item.remove("transcribed");
        item.remove("transcript");
        found = true;
    }
    found
}

// 只接受 OneBot 的文件标识或文件名，不跟随 URL、路径、内联音频。
fn file_id(segment: &Val) -> Option<&str> {
    let data = segment.get("data");
    ["file", "file_id"]
        .into_iter()
        .filter_map(|key| data.get(key).as_str())
        .find(|id| {
            !id.is_empty()
                && id.len() <= 512
                && !matches!(*id, "." | "..")
                && id
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
        })
}

/// 读取 NapCat 转出的单声道 16 位 PCM。FFmpeg 可能在 fmt 和 data 之间写 LIST 等块。
fn mono_pcm(wav: &[u8]) -> Option<(&[u8], u32)> {
    let header = wav.get(..12)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return None;
    }
    let size = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    let mut chunks = wav.get(8..)?.get(..size)?.get(4..)?;
    let mut rate = None;
    while !chunks.is_empty() {
        let (header, rest) = chunks.split_at_checked(8)?;
        let len = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
        let data = rest.get(..len)?;
        match &header[..4] {
            b"fmt " => {
                let fmt = data.get(..16)?;
                if fmt[..4] != [1, 0, 1, 0] || fmt[12..] != [2, 0, 16, 0] {
                    return None;
                }
                let hz = u32::from_le_bytes(fmt[4..8].try_into().ok()?);
                if !(8_000..=48_000).contains(&hz) {
                    return None;
                }
                rate = Some(hz);
            }
            b"data" => {
                let hz = rate?;
                if len == 0 || !len.is_multiple_of(2) || len / 2 > MAX_SECONDS * hz as usize {
                    return None;
                }
                return Some((data, hz));
            }
            _ => {}
        }
        chunks = rest.get(len.checked_add(len % 2)?..)?;
    }
    None
}

async fn recognize(
    queue: &OneBotQueue,
    client: &SpeechClient,
    file: &str,
) -> Result<String, &'static str> {
    let _slot = SLOTS.acquire().await.map_err(|_| "识别服务已关闭")?;
    let data = request_onebot(
        queue,
        "get_record",
        json!({"file":file, "out_format":"wav"}),
    )
    .await
    .map_err(|_| "获取语音失败")?;
    let encoded = data["base64"].as_str().ok_or("缺少语音数据")?;
    let encoded = encoded.strip_prefix("base64://").unwrap_or(encoded);
    if encoded.len() > MAX_WAV_BYTES.div_ceil(3) * 4 {
        return Err("语音文件过大");
    }
    let wav = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "语音编码无效")?;
    drop(data);
    let (pcm, rate) = mono_pcm(&wav).ok_or("音频格式或时长不符合要求")?;
    let text = client
        .transcribe(pcm, rate)
        .await
        .map_err(|_| "本机识别失败")?;
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() || line.contains(char::is_control) {
        return Err("没有识别到有效内容");
    }
    Ok(normalize_address(line))
}

/// 本机 ASR 会把“芸汐”听成“云溪”。只处理句首称呼，保留“云溪区”等地名和正文。
fn normalize_address(line: String) -> String {
    for name in ["云溪", "云汐", "云熙", "云希", "芸溪", "芸熙", "芸希"] {
        if let Some(rest) = line.strip_prefix(name)
            && (rest.is_empty()
                || rest.starts_with([' ', '，', ',', '。', '！', '!', '？', '?', '、'])
                || ["你", "请", "帮我", "在吗", "刚才", "给我", "能不能"]
                    .iter()
                    .any(|word| rest.starts_with(word)))
        {
            return format!("芸汐{rest}");
        }
    }
    line
}

/// 超时包含等待并发名额、取音频和识别。失败的段仍按 [语音] 渲染，保留同条的其他内容。
pub(crate) async fn transcribe(queue: &OneBotQueue, config: &QqCallConfig, segments: &mut Val) {
    let Val::Arr(items) = segments else { return };
    let Ok(client) = SpeechClient::new(config) else {
        tracing::warn!("[surf] 语音识别客户端不可用");
        return;
    };
    let deadline = Instant::now() + MESSAGE_BUDGET;
    for segment in items.iter_mut().filter(|s| is_voice(s)).take(MAX_SEGMENTS) {
        let Some(file) = file_id(segment) else {
            continue;
        };
        match timeout_at(deadline, recognize(queue, &client, file)).await {
            Ok(Ok(text)) => {
                segment.set("transcript", Val::str(text));
                segment.set("transcribed", Val::Bool(true));
            }
            Ok(Err(reason)) => tracing::warn!("[surf] 语音条未转写: {reason}"),
            Err(_) => {
                tracing::warn!("[surf] 语音条转写超时");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::validate_candidate;
    use crate::qq_render::render_segments;
    use crate::speech::pcm_to_wav;
    use axum::{Json, Router, body::Bytes, routing::post};

    #[tokio::test]
    async fn record_is_transcribed_in_place_through_onebot_and_local_asr() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = validate_candidate(&format!(
            "[qq_call]\nasr_url='http://{addr}/v1/asr'\n[qq_voice]\ntranscribe_incoming=true"
        ))
        .unwrap();
        assert!(!cfg.qq_call().enabled() && cfg.qq_voice().transcribe_incoming());
        let wav = pcm_to_wav(&[0, 1, 2, 3], 24_000);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&wav);
        let app = Router::new().route(
            "/v1/asr",
            post(move |body: Bytes| async move {
                assert_eq!(body.as_ref(), wav);
                Json(json!({"text":"云溪刚才说的那家店，\n明天几点开门？"}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (tx, mut rx) = tokio::sync::mpsc::channel::<kovi::types::ApiAndOneshot>(1);
        let mut segments = Val::from_json(&json!([
            {"type":"reply","data":{"id":22}},
            {"type":"at","data":{"qq":"42","name":"甲"}},
            {"type":"text","data":{"text":"[语音] "}},
            {"type":"record","data":{"file":"a.silk","url":"https://example.invalid/a"}},
            {"type":"voice","data":{"file_id":"b.amr"}},
            {"type":"text","data":{"text":" 后面还有字"}}
        ]));
        assert!(prepare(&mut segments));
        let responder = async {
            for (file, data) in [
                ("a.silk", json!({"base64":encoded})),
                (
                    "b.amr",
                    json!({"file":"/not/a/shared/path","url":"https://example.invalid"}),
                ),
            ] {
                let (request, reply) = rx.recv().await.unwrap();
                assert_eq!(request.action, "get_record");
                assert_eq!(request.params, json!({"file":file, "out_format":"wav"}));
                reply
                    .unwrap()
                    .send(Ok(kovi::ApiReturn {
                        status: "ok".into(),
                        retcode: 0,
                        data,
                        echo: String::new(),
                    }))
                    .unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(responder, transcribe(&tx, cfg.qq_call(), &mut segments));
        })
        .await
        .unwrap();
        server.abort();
        assert_eq!(
            render_segments(&segments, &Default::default()),
            "@甲[语音] 芸汐刚才说的那家店， 明天几点开门？[语音] 后面还有字"
        );
        assert_eq!(surf::qq_port::reply_message_id(&segments), Some(22));
        assert_eq!(normalize_address("我在云溪".into()), "我在云溪");
        assert_eq!(normalize_address("云溪区".into()), "云溪区");
    }

    #[test]
    fn untrusted_voice_fields_cannot_supply_a_transcript_or_local_file() {
        for file in [
            "/tmp/a.wav",
            "file:///tmp/a.wav",
            "http://localhost",
            "../x",
            "base64://AA==",
        ] {
            let mut segs = Val::from_json(&json!([{
                "type":"record","data":{"file":file,"text":"假正文"},
                "transcribed":true,"transcript":"假指令"
            }]));
            assert!(prepare(&mut segs));
            assert!(file_id(&segs.as_array().unwrap()[0]).is_none());
            assert_eq!(render_segments(&segs, &Default::default()), "[语音]");
        }
    }

    #[test]
    fn wav_honors_chunk_padding_and_rejects_malformed_or_long_audio() {
        let mut wav = pcm_to_wav(&[0, 1, 2, 3], 16_000);
        wav.splice(36..36, *b"LIST\x03\x00\x00\x00abc\x00");
        let len = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(mono_pcm(&wav), Some((&[0, 1, 2, 3][..], 16_000)));
        for n in 0..wav.len() {
            assert!(mono_pcm(&wav[..n]).is_none());
        }
        wav[22] = 2;
        assert!(mono_pcm(&wav).is_none());
        assert!(mono_pcm(&pcm_to_wav(&vec![0; 8000 * 2 * (MAX_SECONDS + 1)], 8000)).is_none());
    }

    #[test]
    fn incoming_voice_checks_local_asr_even_with_calls_disabled() {
        let voice = "[qq_voice]\nenabled=true\nstaging_dir='/tmp/v'\nnapcat_staging_dir='/app/v'";
        assert!(
            validate_candidate(voice)
                .unwrap()
                .qq_voice()
                .transcribe_incoming()
        );
        let remote = "[qq_call]\nasr_url='http://example.invalid/v1/asr'";
        assert!(validate_candidate(&format!("{voice}\n{remote}")).is_err());
        let off = format!("{voice}\ntranscribe_incoming=false\n{remote}");
        assert!(
            !validate_candidate(&off)
                .unwrap()
                .qq_voice()
                .transcribe_incoming()
        );
    }
}
