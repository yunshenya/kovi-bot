//! Bounded image quotas shared by host adapters and model configuration.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_IMAGE_PIXELS: u64 = 4_000_000;
pub const DEFAULT_MAX_IMAGES_PER_TURN: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMediaLimits {
    pub max_bytes: usize,
    pub max_pixels: u64,
    pub max_images_per_turn: usize,
}

impl Default for ModelMediaLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_IMAGE_BYTES,
            max_pixels: DEFAULT_MAX_IMAGE_PIXELS,
            max_images_per_turn: DEFAULT_MAX_IMAGES_PER_TURN,
        }
    }
}

impl ModelMediaLimits {
    pub fn validate(self) -> Result<(), ModelMediaError> {
        if self.max_bytes == 0 || self.max_bytes > 64 * 1024 * 1024 {
            return Err(ModelMediaError::InvalidLimit { field: "max_bytes" });
        }
        if self.max_pixels == 0 || self.max_pixels > 64_000_000 {
            return Err(ModelMediaError::InvalidLimit {
                field: "max_pixels",
            });
        }
        if self.max_images_per_turn == 0 || self.max_images_per_turn > 4 {
            return Err(ModelMediaError::InvalidLimit {
                field: "max_images_per_turn",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ModelMediaError {
    #[error("model media limit `{field}` is invalid")]
    InvalidLimit { field: &'static str },
}
