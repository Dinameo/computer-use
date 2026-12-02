#![cfg(target_os = "windows")]

use agent_desktop_core::{Deadline, Rect};
use agent_desktop_windows::ocr::{MAX_OCR_CROP_PIXELS, capture_crop};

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
