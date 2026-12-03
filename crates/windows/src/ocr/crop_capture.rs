use agent_desktop_core::{AdapterError, Deadline, ErrorCode, Rect};

pub const MAX_OCR_CROP_PIXELS: u64 = 2048 * 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBgraFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub pixels: Vec<u8>,
}

/// Captures only the requested screen rectangle into a zero-PNG BGRA buffer.
pub fn capture_crop(
    bounds: Rect,
    upscale_factor: f64,
    deadline: Deadline,
) -> Result<RawBgraFrame, AdapterError> {
    #[cfg(target_os = "windows")]
    {
        use crate::system::capture::capture_display::bitblt_screen_bgra;
        crate::system::runtime::dpi::ensure_per_monitor_v2()?;
        deadline.ensure_remaining()?;
        bounds.validate()?;
        if bounds.width <= 0.0
            || bounds.height <= 0.0
            || !upscale_factor.is_finite()
            || upscale_factor < 1.0
        {
            return Err(AdapterError::new(
                ErrorCode::InvalidArgs,
                "crop bounds must be positive and upscale_factor must be finite and >= 1",
            ));
        }
        let source_width = bounds.width.ceil() as u32;
        let source_height = bounds.height.ceil() as u32;
        let width = (bounds.width * upscale_factor).ceil() as u32;
        let height = (bounds.height * upscale_factor).ceil() as u32;
        let pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| AdapterError::new(ErrorCode::InvalidArgs, "crop dimensions overflow"))?;
        if pixels > MAX_OCR_CROP_PIXELS {
            return Err(AdapterError::new(
                ErrorCode::InvalidArgs,
                "OCR crop exceeds 2048x2048 pixel limit",
            ));
        }
        let raw = bitblt_screen_bgra(
            bounds.x.floor() as i32,
            bounds.y.floor() as i32,
            source_width,
            source_height,
        )?;
        if upscale_factor > 1.0 {
            let raw = resize_nearest(&raw, source_width, source_height, width, height)?;
            return Ok(RawBgraFrame {
                width,
                height,
                stride: width as usize * 4,
                pixels: raw,
            });
        }
        Ok(RawBgraFrame {
            width,
            height,
            stride: width as usize * 4,
            pixels: raw,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (bounds, upscale_factor, deadline);
        Err(AdapterError::new(
            ErrorCode::PlatformNotSupported,
            "Targeted OCR crop capture requires Windows",
        ))
    }
}

#[cfg(target_os = "windows")]
fn resize_nearest(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Result<Vec<u8>, AdapterError> {
    let len = (dw as usize)
        .checked_mul(dh as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| AdapterError::new(ErrorCode::InvalidArgs, "resized crop overflows"))?;
    let mut out = vec![0; len];
    for y in 0..dh {
        for x in 0..dw {
            let si = ((y as u64 * sh as u64 / dh as u64 * sw as u64
                + x as u64 * sw as u64 / dw as u64)
                * 4) as usize;
            let di = (y as usize * dw as usize + x as usize) * 4;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    Ok(out)
}
