use crate::heads::NeuroHead;
use std::io::{Read, Write};
use std::path::Path;

/// 完整模型文件格式（版本化，包含 encoder + heads + metadata）。
///
/// 格式：
/// - Magic: "NEURO001" (8 bytes)
/// - Schema hash (64 bytes, SHA256 hex)
/// - Encoder weights length (u32 LE, 4 bytes)
/// - Encoder weights (variable length)
/// - TurnDecisionHead weights length (u32 LE, 4 bytes)
/// - TurnDecisionHead weights (variable length)
///
/// 未来扩展：添加更多头时，在末尾追加类似的 [length, weights] 块。
const MAGIC: &[u8] = b"NEURO001";

/// 序列化完整模型（encoder + turn_decision head）到文件。
pub fn save_complete_model(
    encoder: &crate::SharedEncoder,
    turn_decision_head: &crate::TurnDecisionHead,
    schema_hash: &str,
    path: impl AsRef<Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut buffer = Vec::new();

    // Magic
    buffer.write_all(MAGIC)?;

    // Schema hash (64 bytes hex, pad with spaces if shorter)
    let hash_bytes = format!("{:64}", schema_hash);
    buffer.write_all(&hash_bytes.as_bytes()[..64])?;

    // Encoder weights
    let encoder_weights = encoder.serialize_weights();
    buffer.write_all(&(encoder_weights.len() as u32).to_le_bytes())?;
    buffer.write_all(&encoder_weights)?;

    // TurnDecisionHead weights
    let head_weights = turn_decision_head.serialize_weights();
    buffer.write_all(&(head_weights.len() as u32).to_le_bytes())?;
    buffer.write_all(&head_weights)?;

    std::fs::write(path, buffer)?;
    Ok(())
}

/// 反序列化完整模型从文件。
pub fn load_complete_model(
    path: impl AsRef<Path>,
    expected_schema_hash: &str,
    input_dim: usize,
    encoder_config: crate::EncoderConfig,
    _turn_decision_config: crate::TurnDecisionConfig,
) -> Result<(crate::SharedEncoder, crate::TurnDecisionHead), Box<dyn std::error::Error>> {
    let data = std::fs::read(path)?;
    let mut cursor = std::io::Cursor::new(&data);

    // 验证 Magic
    let mut magic = [0u8; 8];
    cursor.read_exact(&mut magic)?;
    if magic != *MAGIC {
        return Err("Invalid model file magic".into());
    }

    // 验证 Schema hash
    let mut hash_bytes = [0u8; 64];
    cursor.read_exact(&mut hash_bytes)?;
    let file_hash = String::from_utf8_lossy(&hash_bytes).trim().to_string();
    if file_hash != expected_schema_hash {
        return Err(format!(
            "Schema hash mismatch: expected {expected_schema_hash}, got {file_hash}"
        )
        .into());
    }

    // 加载 Encoder weights
    let mut len_buf = [0u8; 4];
    cursor.read_exact(&mut len_buf)?;
    let encoder_len = u32::from_le_bytes(len_buf) as usize;
    let mut encoder_weights = vec![0u8; encoder_len];
    cursor.read_exact(&mut encoder_weights)?;

    // 加载 TurnDecisionHead weights
    cursor.read_exact(&mut len_buf)?;
    let head_len = u32::from_le_bytes(len_buf) as usize;
    let mut head_weights = vec![0u8; head_len];
    cursor.read_exact(&mut head_weights)?;

    // 反序列化
    let encoder =
        crate::SharedEncoder::from_weights(input_dim, encoder_config.clone(), &encoder_weights)?;
    let turn_decision_head = crate::heads::TurnDecisionHead::deserialize_weights(
        &head_weights,
        encoder_config.output_dim,
    )
    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    Ok((encoder, turn_decision_head))
}
