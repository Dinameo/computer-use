use std::time::Instant;

use agent_desktop_core::{
    AdapterError, Deadline, ErrorCode, OcrLine, OcrRegionResult, OcrResult, OcrWord, Rect,
    crop_rect_to_screen,
};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap,
};
use windows::Media::Ocr::OcrEngine;
use windows::Win32::System::WinRT::IMemoryBufferByteAccess;
use windows::core::Interface;
use windows_future::AsyncStatus;

use super::crop_capture::RawBgraFrame;

pub fn recognize(
    frame: &RawBgraFrame,
    crop: Rect,
    upscale_factor: f64,
    language: Option<&str>,
    deadline: Deadline,
) -> Result<OcrResult, AdapterError> {
    deadline.ensure_remaining()?;
    let started = Instant::now();
    let engine = if let Some(tag) = language {
        let lang = Language::CreateLanguage(&windows::core::HSTRING::from(tag))
            .map_err(platform_ocr_error)?;
        OcrEngine::TryCreateFromLanguage(&lang).map_err(platform_ocr_error)?
    } else {
        OcrEngine::TryCreateFromUserProfileLanguages().map_err(platform_ocr_error)?
    };
    let bitmap = SoftwareBitmap::CreateWithAlpha(
        BitmapPixelFormat::Bgra8,
        frame.width as i32,
        frame.height as i32,
        BitmapAlphaMode::Premultiplied,
    )
    .map_err(platform_ocr_error)?;
    {
        let buffer = bitmap
            .LockBuffer(BitmapBufferAccessMode::Write)
            .map_err(platform_ocr_error)?;
        let desc = buffer.GetPlaneDescription(0).map_err(platform_ocr_error)?;
        let reference = buffer.CreateReference().map_err(platform_ocr_error)?;
        let access: IMemoryBufferByteAccess = reference.cast().map_err(platform_ocr_error)?;
        let mut ptr = std::ptr::null_mut();
        let mut capacity = 0u32;
        unsafe {
            access
                .GetBuffer(&mut ptr, &mut capacity)
                .map_err(platform_ocr_error)?;
        }
        let dst_stride = usize::try_from(desc.Stride).map_err(platform_ocr_error)?;
        let row_bytes = frame.width as usize * 4;
        let required = dst_stride
            .checked_mul(frame.height as usize)
            .ok_or_else(|| {
                AdapterError::new(ErrorCode::InvalidArgs, "OCR bitmap buffer size overflow")
            })?;
        if ptr.is_null()
            || (capacity as usize) < required
            || frame.stride < row_bytes
            || frame.pixels.len() < frame.stride * frame.height as usize
        {
            return Err(AdapterError::new(
                ErrorCode::ActionFailed,
                "WinRT OCR bitmap buffer dimensions were inconsistent",
            ));
        }
        for y in 0..frame.height as usize {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    frame.pixels.as_ptr().add(y * frame.stride),
                    ptr.add(y * dst_stride),
                    row_bytes,
                );
                for x in 0..frame.width as usize {
                    *ptr.add(y * dst_stride + x * 4 + 3) = 255;
                }
            }
        }
    }
    deadline.ensure_remaining()?;
    let operation = engine.RecognizeAsync(&bitmap).map_err(platform_ocr_error)?;
    loop {
        deadline.ensure_remaining()?;
        match operation.Status().map_err(platform_ocr_error)? {
            AsyncStatus::Completed => break,
            AsyncStatus::Started => {
                std::thread::sleep(std::time::Duration::from_millis(5).min(deadline.remaining()))
            }
            status @ (AsyncStatus::Canceled | AsyncStatus::Error) => {
                let hresult = operation.ErrorCode().map_err(platform_ocr_error)?;
                return Err(AdapterError::new(
                    ErrorCode::ActionFailed,
                    format!(
                        "Windows OCR recognition did not complete successfully (status {}, HRESULT 0x{:08X})",
                        status.0, hresult.0 as u32
                    ),
                ));
            }
            _ => {
                return Err(AdapterError::new(
                    ErrorCode::ActionFailed,
                    "Windows OCR returned an unknown async status",
                ));
            }
        }
    }
    let result = operation.GetResults().map_err(platform_ocr_error)?;
    let lines_view = result.Lines().map_err(platform_ocr_error)?;
    let mut lines = Vec::new();
    for li in 0..lines_view.Size().map_err(platform_ocr_error)? {
        let line = lines_view.GetAt(li).map_err(platform_ocr_error)?;
        let line_text = line.Text().map_err(platform_ocr_error)?.to_string();
        let words_view = line.Words().map_err(platform_ocr_error)?;
        let mut words = Vec::new();
        let mut left = f64::INFINITY;
        let mut top = f64::INFINITY;
        let mut right: f64 = 0.0;
        let mut bottom: f64 = 0.0;
        for wi in 0..words_view.Size().map_err(platform_ocr_error)? {
            let word = words_view.GetAt(wi).map_err(platform_ocr_error)?;
            let b = word.BoundingRect().map_err(platform_ocr_error)?;
            let local = Rect {
                x: b.X as f64,
                y: b.Y as f64,
                width: b.Width as f64,
                height: b.Height as f64,
            };
            let bounds = crop_rect_to_screen(crop, local, upscale_factor)?;
            left = left.min(bounds.x);
            top = top.min(bounds.y);
            right = right.max(bounds.x + bounds.width);
            bottom = bottom.max(bounds.y + bounds.height);
            words.push(OcrWord {
                text: word.Text().map_err(platform_ocr_error)?.to_string(),
                center: (
                    bounds.x + bounds.width / 2.0,
                    bounds.y + bounds.height / 2.0,
                ),
                bounds,
            });
        }
        let bounds = if words.is_empty() {
            Rect {
                x: crop.x,
                y: crop.y,
                width: 0.0,
                height: 0.0,
            }
        } else {
            Rect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            }
        };
        lines.push(OcrLine {
            text: line_text,
            words,
            bounds,
        });
    }
    let text = result.Text().map_err(platform_ocr_error)?.to_string();
    Ok(OcrResult {
        regions: vec![OcrRegionResult {
            bounds: crop,
            text,
            lines,
        }],
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

fn platform_ocr_error(error: impl std::fmt::Display) -> AdapterError {
    AdapterError::new(
        ErrorCode::PlatformNotSupported,
        format!(
            "Windows OCR is unavailable; install the requested Windows language pack if needed ({error})"
        ),
    )
}
