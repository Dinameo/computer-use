mod crop_capture;
mod winrt_ocr;

pub use crop_capture::{MAX_OCR_CROP_PIXELS, RawBgraFrame, capture_crop};
pub use winrt_ocr::recognize;
