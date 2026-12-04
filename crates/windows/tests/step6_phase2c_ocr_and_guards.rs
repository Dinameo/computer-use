#![cfg(target_os = "windows")]

use agent_desktop_core::{Deadline, Rect};
use agent_desktop_windows::ocr::{MAX_OCR_CROP_PIXELS, RawBgraFrame, capture_crop, recognize};

#[test]
fn targeted_crop_returns_only_requested_bgra_pixels() {
    let bounds = Rect {
        x: 0.0,
        y: 0.0,
        width: 16.0,
        height: 12.0,
    };
    let start = std::time::Instant::now();
    let frame = capture_crop(bounds, 1.0, Deadline::after(5_000).expect("deadline"))
        .expect("screen crop should capture");
    assert_eq!((frame.width, frame.height, frame.stride), (16, 12, 64));
    assert_eq!(frame.pixels.len(), 16 * 12 * 4);
    println!(
        "crop={}x{}, bytes={}, elapsed_ms={:.3}",
        frame.width,
        frame.height,
        frame.pixels.len(),
        start.elapsed().as_secs_f64() * 1000.0
    );
}

#[test]
fn crop_pixel_cap_is_enforced_before_allocation() {
    let error = capture_crop(
        Rect {
            x: 0.0,
            y: 0.0,
            width: 2049.0,
            height: 2049.0,
        },
        1.0,
        Deadline::after(1_000).expect("deadline"),
    )
    .expect_err("oversized OCR crop must be rejected");
    assert!(error.message.contains("2048x2048"));
    assert_eq!(MAX_OCR_CROP_PIXELS, 2048 * 2048);
}

#[test]
fn winrt_recognizes_text_with_an_installed_language() {
    use agent_desktop_windows::ensure_owned_process_mta_and_dpi;
    use windows::Media::Ocr::OcrEngine;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC,
        CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, FF_DONTCARE, FW_BOLD, GetDC, OPAQUE, RGBQUAD, ReleaseDC, SelectObject,
        SetBkColor, SetBkMode, SetTextColor, TextOutW,
    };

    ensure_owned_process_mta_and_dpi().expect("initialize WinRT OCR apartment");
    let languages =
        OcrEngine::AvailableRecognizerLanguages().expect("query installed Windows OCR languages");
    let language = (0..languages.Size().expect("language count"))
        .find_map(|index| languages.GetAt(index).ok())
        .expect("Windows OCR recognition requires an installed language pack");
    let language_tag = language.LanguageTag().expect("language tag").to_string();
    println!("Installed OCR language: {language_tag}");

    let width = 640u32;
    let height = 120u32;
    let text = "OCR PHASE 2C 12345";
    let wide_text: Vec<u16> = text.encode_utf16().collect();
    let screen = unsafe { GetDC(std::ptr::null_mut::<std::ffi::c_void>() as HWND) };
    assert!(!screen.is_null(), "GetDC(screen)");
    let dc = unsafe { CreateCompatibleDC(screen) };
    assert!(!dc.is_null(), "CreateCompatibleDC");
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..BITMAPINFOHEADER::default()
        },
        bmiColors: [RGBQUAD::default()],
    };
    let mut bits = std::ptr::null_mut();
    let bitmap = unsafe {
        CreateDIBSection(
            dc,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    assert!(!bitmap.is_null() && !bits.is_null(), "CreateDIBSection");
    let old_bitmap = unsafe { SelectObject(dc, bitmap) };
    let font = unsafe {
        CreateFontW(
            -48,
            0,
            0,
            0,
            FW_BOLD as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            ANTIALIASED_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            std::ptr::null(),
        )
    };
    assert!(!font.is_null(), "CreateFontW");
    let old_font = unsafe { SelectObject(dc, font) };
    let pixel_count = (width * height) as usize;
    unsafe {
        std::slice::from_raw_parts_mut(bits.cast::<u8>(), pixel_count * 4)
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|pixel| pixel.copy_from_slice(&[255, 255, 255, 255]));
        SetBkColor(dc, 0x00FF_FFFF);
        SetBkMode(dc, OPAQUE as i32);
        SetTextColor(dc, 0);
    }
    assert_ne!(
        unsafe { TextOutW(dc, 16, 24, wide_text.as_ptr(), wide_text.len() as i32,) },
        0,
        "TextOutW"
    );
    let pixels = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), pixel_count * 4) }.to_vec();
    unsafe {
        SelectObject(dc, old_font);
        SelectObject(dc, old_bitmap);
        DeleteObject(font);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(std::ptr::null_mut(), screen);
    }

    let frame = RawBgraFrame {
        width,
        height,
        stride: width as usize * 4,
        pixels,
    };
    let result = recognize(
        &frame,
        Rect {
            x: 0.0,
            y: 0.0,
            width: width as f64,
            height: height as f64,
        },
        1.0,
        Some(&language_tag),
        Deadline::after(15_000).expect("OCR deadline"),
    )
    .expect("WinRT OCR should recognize the rendered test text");
    let text = result
        .regions
        .first()
        .map(|region| region.text.trim())
        .unwrap_or_default();
    println!("OCR output: {text:?}");
    let normalized = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase();
    assert_eq!(normalized, "OCR PHASE 2C 12345");
}
