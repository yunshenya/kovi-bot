//! Compatibility policy for host-supplied model fallback.

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelFallbackPolicy {
    pub strong_to_intrinsic: bool,
    /// Total attempts for one turn. V3 intentionally caps this at two.
    pub max_model_attempts: u8,
}

impl Default for ModelFallbackPolicy {
    fn default() -> Self {
        Self {
            strong_to_intrinsic: true,
            max_model_attempts: 2,
        }
    }
}

impl ModelFallbackPolicy {
    pub fn validate(self) -> Result<(), &'static str> {
        if !(1..=2).contains(&self.max_model_attempts) {
            return Err("max_model_attempts must be within 1..=2");
        }
        Ok(())
    }
}
