//! Data types and geometry helpers for targeted on-screen OCR.

use crate::{AdapterError, Rect};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrRequest {
    pub bounds: Rect,
    #[serde(default = "default_upscale")]
    pub upscale_factor: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

fn default_upscale() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrWord {
    pub text: String,
    pub bounds: Rect,
    pub center: (f64, f64),
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub words: Vec<OcrWord>,
    pub bounds: Rect,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrRegionResult {
    pub bounds: Rect,
    pub text: String,
    pub lines: Vec<OcrLine>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrResult {
    pub regions: Vec<OcrRegionResult>,
    pub elapsed_ms: f64,
}

/// Maps OCR bounds in a scaled crop back to physical screen coordinates.
pub fn crop_rect_to_screen(
    crop: Rect,
    ocr_rect: Rect,
    upscale_factor: f64,
) -> Result<Rect, AdapterError> {
    crop.validate()?;
    ocr_rect.validate()?;
    if crop.width <= 0.0
        || crop.height <= 0.0
        || !upscale_factor.is_finite()
        || upscale_factor < 1.0
    {
        return Err(AdapterError::new(
            crate::ErrorCode::InvalidArgs,
            "crop dimensions must be positive and upscale_factor must be finite and at least 1",
        ));
    }
    Ok(Rect {
        x: crop.x + ocr_rect.x / upscale_factor,
        y: crop.y + ocr_rect.y / upscale_factor,
        width: ocr_rect.width / upscale_factor,
        height: ocr_rect.height / upscale_factor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_upscaled_crop_on_negative_monitor() {
        let result = crop_rect_to_screen(
            Rect {
                x: -1920.0,
                y: 0.0,
                width: 200.0,
                height: 100.0,
            },
            Rect {
                x: 20.0,
                y: 10.0,
                width: 40.0,
                height: 20.0,
            },
            2.0,
        )
        .expect("valid crop");
        assert_eq!(
            result,
            Rect {
                x: -1910.0,
                y: 5.0,
                width: 20.0,
                height: 10.0
            }
        );
    }
}
