use crate::encoder::EncoderMode;
use crate::heads::NeuroHead;
use std::io::{Read, Write};
use std::path::Path;

/// 完整模型文件格式（版本化，包含 encoder + heads + metadata）。
///
/// NEURO002:
/// - Magic: "NEURO002" (8 bytes)
/// - Schema hash (64 bytes, SHA256 hex)
/// - hidden_size (u32 LE)
/// - encoder_dim (u32 LE)
/// - input_dim (u32 LE)
/// - encoder_mode (u8) + 3 reserved bytes
/// - Encoder weights length (u32 LE) + weights
/// - TurnDecisionHead weights length (u32 LE) + weights
///
/// NEURO001 (legacy): no dim header; dims are inferred from weight lengths.
const MAGIC_V2: &[u8] = b"NEURO002";
const MAGIC_V1: &[u8] = b"NEURO001";

/// Dims and encoder mode stored in the model file header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMetadata {
    pub schema_hash: String,
    pub hidden_size: usize,
    pub encoder_dim: usize,
    pub input_dim: usize,
    pub encoder_mode: EncoderMode,
}

/// 序列化完整模型（encoder + turn_decision head）到文件。
pub fn save_complete_model(
    encoder: &crate::SharedEncoder,
    turn_decision_head: &crate::TurnDecisionHead,
    schema_hash: &str,
    path: impl AsRef<Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut buffer = Vec::new();

    buffer.write_all(MAGIC_V2)?;

    let hash_bytes = format!("{schema_hash:64}");
    buffer.write_all(&hash_bytes.as_bytes()[..64])?;

    let hidden_size = match encoder.mode() {
        EncoderMode::Identity => turn_decision_head.hidden_size() as u32,
        EncoderMode::Mlp => encoder.hidden_size() as u32,
    };
    buffer.write_all(&hidden_size.to_le_bytes())?;
    buffer.write_all(&(encoder.output_dim() as u32).to_le_bytes())?;
    buffer.write_all(&(encoder.input_dim() as u32).to_le_bytes())?;
    buffer.write_all(&[encoder.mode().as_u8(), 0, 0, 0])?;

    let encoder_weights = encoder.serialize_weights();
    buffer.write_all(&(encoder_weights.len() as u32).to_le_bytes())?;
    buffer.write_all(&encoder_weights)?;

    let head_weights = turn_decision_head.serialize_weights();
    buffer.write_all(&(head_weights.len() as u32).to_le_bytes())?;
    buffer.write_all(&head_weights)?;

    std::fs::write(path, buffer)?;
    Ok(())
}

/// Read header/metadata without constructing the networks.
pub fn inspect_model_file(
    path: impl AsRef<Path>,
) -> Result<ModelMetadata, Box<dyn std::error::Error>> {
    let data = std::fs::read(path)?;
    parse_model_bytes(&data).map(|(meta, _, _)| meta)
}

type ParsedModel = (ModelMetadata, Vec<u8>, Vec<u8>);

fn parse_model_bytes(data: &[u8]) -> Result<ParsedModel, Box<dyn std::error::Error>> {
    let mut cursor = std::io::Cursor::new(data);
    let mut magic = [0u8; 8];
    cursor.read_exact(&mut magic)?;

    let mut hash_bytes = [0u8; 64];
    cursor.read_exact(&mut hash_bytes)?;
    let schema_hash = String::from_utf8_lossy(&hash_bytes).trim().to_string();

    let (hidden_size, encoder_dim, input_dim, encoder_mode) = if magic == *MAGIC_V2 {
        let mut u32_buf = [0u8; 4];
        cursor.read_exact(&mut u32_buf)?;
        let hidden_size = u32::from_le_bytes(u32_buf) as usize;
        cursor.read_exact(&mut u32_buf)?;
        let encoder_dim = u32::from_le_bytes(u32_buf) as usize;
        cursor.read_exact(&mut u32_buf)?;
        let input_dim = u32::from_le_bytes(u32_buf) as usize;
        let mut mode_buf = [0u8; 4];
        cursor.read_exact(&mut mode_buf)?;
        let encoder_mode = EncoderMode::from_u8(mode_buf[0])
            .ok_or_else(|| format!("unknown encoder_mode {}", mode_buf[0]))?;
        (hidden_size, encoder_dim, input_dim, encoder_mode)
    } else if magic == *MAGIC_V1 {
        (0, 0, 0, EncoderMode::Mlp)
    } else {
        return Err("Invalid model file magic".into());
    };

    let mut len_buf = [0u8; 4];
    cursor.read_exact(&mut len_buf)?;
    let encoder_len = u32::from_le_bytes(len_buf) as usize;
    let mut encoder_weights = vec![0u8; encoder_len];
    cursor.read_exact(&mut encoder_weights)?;

    cursor.read_exact(&mut len_buf)?;
    let head_len = u32::from_le_bytes(len_buf) as usize;
    let mut head_weights = vec![0u8; head_len];
    cursor.read_exact(&mut head_weights)?;

    let (hidden_size, encoder_dim, input_dim, encoder_mode) = if magic == *MAGIC_V1 {
        infer_legacy_dims(&encoder_weights, &head_weights)?
    } else {
        (hidden_size, encoder_dim, input_dim, encoder_mode)
    };

    Ok((
        ModelMetadata {
            schema_hash,
            hidden_size,
            encoder_dim,
            input_dim,
            encoder_mode,
        },
        encoder_weights,
        head_weights,
    ))
}

fn infer_legacy_dims(
    encoder_weights: &[u8],
    head_weights: &[u8],
) -> Result<(usize, usize, usize, EncoderMode), Box<dyn std::error::Error>> {
    let input_dim = crate::features::FeatureSchema::current().feature_count();
    let hidden = crate::mlp::Mlp::infer_hidden_size(encoder_weights, input_dim)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    if head_weights.len() < 4 {
        return Err("legacy head weights truncated".into());
    }
    let first_len = u32::from_le_bytes([
        head_weights[0],
        head_weights[1],
        head_weights[2],
        head_weights[3],
    ]) as usize;
    if 4 + first_len > head_weights.len() {
        return Err("legacy head MLP truncated".into());
    }
    // Head MLP: floats = hidden_head * encoder_dim + 2*hidden_head + 1.
    // Trainer writes the same --hidden-size for encoder and head, so invert
    // for encoder_dim using that hidden.
    let floats = first_len / 4;
    if hidden == 0 || floats < 2 * hidden + 1 || !(floats - 2 * hidden - 1).is_multiple_of(hidden) {
        return Err("cannot infer encoder_dim from legacy NEURO001 head".into());
    }
    let encoder_dim = (floats - 2 * hidden - 1) / hidden;
    Ok((hidden, encoder_dim, input_dim, EncoderMode::Mlp))
}

/// Encoder, speak head, and the header that reconstructed them.
pub type LoadedModel = (crate::SharedEncoder, crate::TurnDecisionHead, ModelMetadata);

/// Load encoder + head, reading dims from the file header (or inferring them).
pub fn load_trained_model(
    path: impl AsRef<Path>,
    expected_schema_hash: &str,
) -> Result<LoadedModel, Box<dyn std::error::Error>> {
    let data = std::fs::read(path)?;
    let (meta, encoder_weights, head_weights) = parse_model_bytes(&data)?;
    if meta.schema_hash != expected_schema_hash {
        return Err(format!(
            "Schema hash mismatch: expected {expected_schema_hash}, got {}",
            meta.schema_hash
        )
        .into());
    }

    let encoder_config = crate::EncoderConfig {
        hidden_size: meta.hidden_size,
        output_dim: meta.encoder_dim,
    };
    let encoder = crate::SharedEncoder::from_weights_with_mode(
        meta.input_dim,
        encoder_config,
        meta.encoder_mode,
        &encoder_weights,
    )?;
    let turn_decision_head =
        crate::heads::TurnDecisionHead::deserialize_weights(&head_weights, meta.encoder_dim)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    Ok((encoder, turn_decision_head, meta))
}

/// 反序列化完整模型从文件。
///
/// Dims in `encoder_config` / `turn_decision_config` are ignored when the file
/// carries a NEURO002 header; they remain as a fallback hint for callers.
pub fn load_complete_model(
    path: impl AsRef<Path>,
    expected_schema_hash: &str,
    input_dim: usize,
    _encoder_config: crate::EncoderConfig,
    _turn_decision_config: crate::TurnDecisionConfig,
) -> Result<(crate::SharedEncoder, crate::TurnDecisionHead), Box<dyn std::error::Error>> {
    let (encoder, head, meta) = load_trained_model(path, expected_schema_hash)?;
    if meta.input_dim != 0 && meta.input_dim != input_dim {
        return Err(format!(
            "input_dim mismatch: file {} vs caller {input_dim}",
            meta.input_dim
        )
        .into());
    }
    Ok((encoder, head))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EncoderConfig, FeatureSchema, NeuroHead, SharedEncoder, TurnDecisionConfig,
        TurnDecisionHead,
    };

    fn unique_path(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "yunxi-model-{label}-{}-{nanos}.bin",
            std::process::id()
        ))
    }

    #[test]
    fn header_stores_non_default_hidden_and_encoder_dims() {
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 12,
                output_dim: 8,
            },
            7,
        );
        let head = TurnDecisionHead::new(
            8,
            TurnDecisionConfig {
                hidden_size: 12,
                speak_threshold: 0.5,
                proactive_threshold: 0.6,
            },
            8,
        );
        let path = unique_path("dims");
        save_complete_model(&encoder, &head, &schema.schema_hash, &path).expect("save");
        let meta = inspect_model_file(&path).expect("inspect");
        assert_eq!(meta.hidden_size, 12);
        assert_eq!(meta.encoder_dim, 8);
        assert_eq!(meta.input_dim, schema.feature_count());
        assert_eq!(meta.encoder_mode, EncoderMode::Mlp);

        let (loaded_enc, loaded_head, loaded_meta) =
            load_trained_model(&path, &schema.schema_hash).expect("load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded_meta.hidden_size, 12);
        assert_eq!(loaded_meta.encoder_dim, 8);
        assert_eq!(loaded_enc.output_dim(), 8);
        assert_eq!(loaded_head.input_dim(), 8);
        assert_eq!(loaded_head.hidden_size(), 12);

        let features = vec![0.1; schema.feature_count()];
        let encoded = loaded_enc.encode(&features);
        assert_eq!(encoded.len(), 8);
        let out = loaded_head.predict_structured(&encoded);
        assert!(out.speak_prob.is_finite());
    }

    #[test]
    fn identity_encoder_round_trips_through_header() {
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::identity(schema.feature_count());
        let head = TurnDecisionHead::new(
            schema.feature_count(),
            TurnDecisionConfig {
                hidden_size: 10,
                ..TurnDecisionConfig::default()
            },
            3,
        );
        let path = unique_path("identity");
        save_complete_model(&encoder, &head, &schema.schema_hash, &path).expect("save");
        let (loaded, _, meta) = load_trained_model(&path, &schema.schema_hash).expect("load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(meta.encoder_mode, EncoderMode::Identity);
        assert_eq!(loaded.output_dim(), schema.feature_count());
        let raw = vec![0.25; schema.feature_count()];
        assert_eq!(loaded.encode(&raw), raw);
    }
}
