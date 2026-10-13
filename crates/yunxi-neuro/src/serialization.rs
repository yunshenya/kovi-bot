use crate::encoder::EncoderMode;
use crate::features::FEATURE_SCHEMA_VERSION;
use crate::heads::NeuroHead;
use std::io::{Read, Write};
use std::path::Path;

/// 完整模型文件格式（版本化，包含 encoder + heads + metadata）。
///
/// NEURO003:
/// - Magic: "NEURO003" (8 bytes)
/// - Schema hash (64 bytes, SHA256 hex)
/// - hidden_size (u32 LE)
/// - encoder_dim (u32 LE)
/// - input_dim (u32 LE)
/// - encoder_mode (u8) + 3 reserved bytes
/// - feature schema version (32 bytes, padded)
/// - speak_threshold (f32 LE)
/// - Encoder weights length (u32 LE) + weights
/// - TurnDecisionHead weights length (u32 LE) + weights
///
/// NEURO002: same dim header, no version/threshold (threshold defaults to 0.5).
/// NEURO001 (legacy): no dim header; dims are inferred from weight lengths.
const MAGIC_V3: &[u8] = b"NEURO003";
const MAGIC_V2: &[u8] = b"NEURO002";
const MAGIC_V1: &[u8] = b"NEURO001";
const SCHEMA_VERSION_LEN: usize = 32;
// These CPU-local networks are small. Bound reads before trusting file lengths.
const MAX_MODEL_BYTES: u64 = 16 * 1024 * 1024;

fn read_model_bytes(path: impl AsRef<Path>) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_MODEL_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_MODEL_BYTES {
        return Err("model file exceeds 16 MiB limit".into());
    }
    Ok(data)
}

fn read_weight_block(
    cursor: &mut std::io::Cursor<&[u8]>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut len = [0u8; 4];
    cursor.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    let start = cursor.position() as usize;
    let end = start.checked_add(len).ok_or("weight length overflow")?;
    let block = cursor
        .get_ref()
        .get(start..end)
        .ok_or("truncated weight block")?
        .to_vec();
    cursor.set_position(end as u64);
    Ok(block)
}

/// Dims, encoder mode, schema version, and tuned speak threshold.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelMetadata {
    pub schema_hash: String,
    pub feature_schema_version: String,
    pub hidden_size: usize,
    pub encoder_dim: usize,
    pub input_dim: usize,
    pub encoder_mode: EncoderMode,
    pub speak_threshold: f32,
}

/// 序列化完整模型（encoder + turn_decision head）到文件。
pub fn save_complete_model(
    encoder: &crate::SharedEncoder,
    turn_decision_head: &crate::TurnDecisionHead,
    schema_hash: &str,
    path: impl AsRef<Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut buffer = Vec::new();

    buffer.write_all(MAGIC_V3)?;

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

    let mut version = [b' '; SCHEMA_VERSION_LEN];
    let ver = FEATURE_SCHEMA_VERSION.as_bytes();
    let n = ver.len().min(SCHEMA_VERSION_LEN);
    version[..n].copy_from_slice(&ver[..n]);
    buffer.write_all(&version)?;
    buffer.write_all(&turn_decision_head.speak_threshold().to_le_bytes())?;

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
    let data = read_model_bytes(path)?;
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

    let (
        hidden_size,
        encoder_dim,
        input_dim,
        encoder_mode,
        feature_schema_version,
        speak_threshold,
    ) = if magic == *MAGIC_V3 || magic == *MAGIC_V2 {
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
        let (version, threshold) = if magic == *MAGIC_V3 {
            let mut ver = [0u8; SCHEMA_VERSION_LEN];
            cursor.read_exact(&mut ver)?;
            let version = String::from_utf8_lossy(&ver).trim().to_string();
            let mut t = [0u8; 4];
            cursor.read_exact(&mut t)?;
            (version, f32::from_le_bytes(t))
        } else {
            (String::new(), 0.5)
        };
        (
            hidden_size,
            encoder_dim,
            input_dim,
            encoder_mode,
            version,
            threshold,
        )
    } else if magic == *MAGIC_V1 {
        (0, 0, 0, EncoderMode::Mlp, String::new(), 0.5)
    } else {
        return Err("Invalid model file magic".into());
    };

    let encoder_weights = read_weight_block(&mut cursor)?;
    let head_weights = read_weight_block(&mut cursor)?;
    if cursor.position() as usize != data.len() {
        return Err("trailing model data".into());
    }

    let (hidden_size, encoder_dim, input_dim, encoder_mode) = if magic == *MAGIC_V1 {
        infer_legacy_dims(&encoder_weights, &head_weights)?
    } else {
        (hidden_size, encoder_dim, input_dim, encoder_mode)
    };

    if hidden_size == 0
        || encoder_dim == 0
        || input_dim == 0
        || !speak_threshold.is_finite()
        || !(0.0..=1.0).contains(&speak_threshold)
    {
        return Err("invalid model dimensions or speak threshold".into());
    }
    match encoder_mode {
        EncoderMode::Mlp if encoder_dim > hidden_size => {
            return Err("encoder_dim exceeds hidden_size".into());
        }
        EncoderMode::Identity if encoder_dim != input_dim || !encoder_weights.is_empty() => {
            return Err("invalid identity encoder layout".into());
        }
        _ => {}
    }

    Ok((
        ModelMetadata {
            schema_hash,
            feature_schema_version,
            hidden_size,
            encoder_dim,
            input_dim,
            encoder_mode,
            speak_threshold,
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
    let floats = first_len / 4;
    if hidden == 0 || floats < 2 * hidden + 1 || !(floats - 2 * hidden - 1).is_multiple_of(hidden) {
        return Err("cannot infer encoder_dim from legacy NEURO001 head".into());
    }
    let encoder_dim = (floats - 2 * hidden - 1) / hidden;
    Ok((hidden, encoder_dim, input_dim, EncoderMode::Mlp))
}

/// Encoder, speak head, and the header that reconstructed them.
pub type LoadedModel = (crate::SharedEncoder, crate::TurnDecisionHead, ModelMetadata);

/// Load encoder + head, reading dims and the persisted speak threshold from the header.
pub fn load_trained_model(
    path: impl AsRef<Path>,
    expected_schema_hash: &str,
) -> Result<LoadedModel, Box<dyn std::error::Error>> {
    let data = read_model_bytes(path)?;
    let (meta, encoder_weights, head_weights) = parse_model_bytes(&data)?;
    if !meta.feature_schema_version.is_empty()
        && meta.feature_schema_version != FEATURE_SCHEMA_VERSION
    {
        return Err(format!(
            "feature schema version mismatch: expected {FEATURE_SCHEMA_VERSION}, got {}",
            meta.feature_schema_version
        )
        .into());
    }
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
    let mut turn_decision_head =
        crate::heads::TurnDecisionHead::deserialize_weights(&head_weights, meta.encoder_dim)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    turn_decision_head.set_speak_threshold(meta.speak_threshold);

    Ok((encoder, turn_decision_head, meta))
}

/// 反序列化完整模型从文件，并套用调用方的 `TurnDecisionConfig`。
pub fn load_complete_model(
    path: impl AsRef<Path>,
    expected_schema_hash: &str,
    input_dim: usize,
    _encoder_config: crate::EncoderConfig,
    turn_decision_config: crate::TurnDecisionConfig,
) -> Result<(crate::SharedEncoder, crate::TurnDecisionHead), Box<dyn std::error::Error>> {
    let (encoder, mut head, meta) = load_trained_model(path, expected_schema_hash)?;
    if meta.input_dim != 0 && meta.input_dim != input_dim {
        return Err(format!(
            "input_dim mismatch: file {} vs caller {input_dim}",
            meta.input_dim
        )
        .into());
    }
    head.set_speak_threshold(turn_decision_config.speak_threshold);
    head.set_proactive_threshold(turn_decision_config.proactive_threshold);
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
    fn malformed_models_are_rejected_before_serving() {
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 8,
                output_dim: 8,
            },
            1,
        );
        let head = TurnDecisionHead::new(8, TurnDecisionConfig::default(), 2);
        let path = unique_path("malformed");
        save_complete_model(&encoder, &head, &schema.schema_hash, &path).unwrap();
        let good = std::fs::read(&path).unwrap();
        assert!(load_trained_model(&path, &schema.schema_hash).is_ok());
        let mut mutations = Vec::new();
        let mut bad = good.clone();
        bad[120..124].copy_from_slice(&f32::NAN.to_le_bytes());
        mutations.push(("NaN threshold", bad));
        let mut bad = good.clone();
        bad[128..132].copy_from_slice(&f32::NAN.to_le_bytes());
        mutations.push(("NaN weight", bad));
        let mut bad = good.clone();
        bad.push(0);
        mutations.push(("trailing bytes", bad));
        let mut bad = good.clone();
        bad[124..128].copy_from_slice(&1_000_000u32.to_le_bytes());
        mutations.push(("truncated weight block", bad));
        for (label, bad) in mutations {
            std::fs::write(&path, bad).unwrap();
            assert!(
                load_trained_model(&path, &schema.schema_hash).is_err(),
                "{label}"
            );
        }
        // Both weight blocks match their headers, but encode() can only produce
        // eight hidden values. Accepting a nine-input head would panic at serve.
        let wide_encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 8,
                output_dim: 9,
            },
            1,
        );
        let wide_head = TurnDecisionHead::new(9, TurnDecisionConfig::default(), 2);
        save_complete_model(&wide_encoder, &wide_head, &schema.schema_hash, &path).unwrap();
        assert!(load_trained_model(&path, &schema.schema_hash).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn header_stores_dims_threshold_and_schema_version() {
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 12,
                output_dim: 8,
            },
            7,
        );
        let mut head = TurnDecisionHead::new(
            8,
            TurnDecisionConfig {
                hidden_size: 12,
                speak_threshold: 0.5,
                proactive_threshold: 0.6,
            },
            8,
        );
        head.set_speak_threshold(0.37);
        let path = unique_path("dims");
        save_complete_model(&encoder, &head, &schema.schema_hash, &path).expect("save");
        let meta = inspect_model_file(&path).expect("inspect");
        assert_eq!(meta.hidden_size, 12);
        assert_eq!(meta.encoder_dim, 8);
        assert_eq!(meta.input_dim, schema.feature_count());
        assert_eq!(meta.encoder_mode, EncoderMode::Mlp);
        assert_eq!(meta.feature_schema_version, FEATURE_SCHEMA_VERSION);
        assert!((meta.speak_threshold - 0.37).abs() < 1e-6);

        let (loaded_enc, loaded_head, loaded_meta) =
            load_trained_model(&path, &schema.schema_hash).expect("load");
        assert_eq!(loaded_meta.hidden_size, 12);
        assert_eq!(loaded_meta.encoder_dim, 8);
        assert_eq!(loaded_enc.output_dim(), 8);
        assert_eq!(loaded_head.input_dim(), 8);
        assert_eq!(loaded_head.hidden_size(), 12);
        assert!((loaded_head.speak_threshold() - 0.37).abs() < 1e-6);

        let overridden = load_complete_model(
            &path,
            &schema.schema_hash,
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 12,
                output_dim: 8,
            },
            TurnDecisionConfig {
                hidden_size: 12,
                speak_threshold: 0.81,
                proactive_threshold: 0.7,
            },
        )
        .expect("load_complete");
        let _ = std::fs::remove_file(&path);
        assert!((overridden.1.speak_threshold() - 0.81).abs() < 1e-6);

        let features = vec![0.1; schema.feature_count()];
        let encoded = loaded_enc.encode(&features);
        assert_eq!(encoded.len(), 8);
        let out = loaded_head.predict_structured(&encoded);
        assert!(out.speak_prob.is_finite());
    }

    #[test]
    fn neuro002_loads_with_default_threshold() {
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 8,
                output_dim: 8,
            },
            1,
        );
        let head = TurnDecisionHead::new(8, TurnDecisionConfig::default(), 2);
        let mut buffer = Vec::new();
        buffer.extend_from_slice(MAGIC_V2);
        let hash_bytes = format!("{:64}", schema.schema_hash);
        buffer.extend_from_slice(&hash_bytes.as_bytes()[..64]);
        buffer.extend_from_slice(&8u32.to_le_bytes());
        buffer.extend_from_slice(&8u32.to_le_bytes());
        buffer.extend_from_slice(&(schema.feature_count() as u32).to_le_bytes());
        buffer.extend_from_slice(&[0, 0, 0, 0]);
        let enc = encoder.serialize_weights();
        buffer.extend_from_slice(&(enc.len() as u32).to_le_bytes());
        buffer.extend_from_slice(&enc);
        let hw = head.serialize_weights();
        buffer.extend_from_slice(&(hw.len() as u32).to_le_bytes());
        buffer.extend_from_slice(&hw);
        let path = unique_path("v2");
        std::fs::write(&path, buffer).expect("write v2");
        let meta = inspect_model_file(&path).expect("inspect v2");
        let (_, loaded, _) = load_trained_model(&path, &schema.schema_hash).expect("load v2");
        let _ = std::fs::remove_file(&path);
        assert!((meta.speak_threshold - 0.5).abs() < 1e-6);
        assert!(meta.feature_schema_version.is_empty());
        assert!((loaded.speak_threshold() - 0.5).abs() < 1e-6);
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
        assert_eq!(meta.feature_schema_version, FEATURE_SCHEMA_VERSION);
        assert_eq!(loaded.output_dim(), schema.feature_count());
        let raw = vec![0.25; schema.feature_count()];
        assert_eq!(loaded.encode(&raw), raw);
    }
}
