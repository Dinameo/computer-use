# computer-use

Nền tảng tự động hóa giao diện máy tính (Desktop Computer Use) hướng tới **độ trễ thấp** và **điều khiển song song đa tác nhân (multi-agent)**, thay thế cách tiếp cận chụp màn hình / đọc ảnh (vision-first) bằng **trích xuất dữ liệu cây giao diện có cấu trúc (structured UI extraction)**.

> **Upstream Attribution:** Dự án kế thừa nền tảng mã nguồn mở từ **[vercel-labs/agent-desktop](https://github.com/vercel-labs/agent-desktop)** (`v1.4.0`, commit `43d839c`) theo giấy phép **Apache-2.0** (bảo toàn đầy đủ trong [`LICENSE`](LICENSE) và [`NOTICE`](NOTICE)), mở rộng chuyên sâu cho pipeline trích xuất UI tốc độ cao, diff gia tăng theo vùng và cơ chế điều khiển đa con trỏ song song.

---

## Bài toán cốt lõi

Các hệ thống Computer Use dựa trên thị giác (chụp ảnh toàn màn hình + suy luận VLM cho từng thao tác) thường gặp độ trễ lớn, tiêu tốn nhiều token và dễ sai lệch tọa độ khi giao diện thay đổi.

`computer-use` giải quyết bài toán này theo hướng **Accessibility-first**:
- Trích xuất trực tiếp dữ liệu UI có cấu trúc từ hệ điều hành (vai trò, tên, trạng thái, vùng hiển thị, liên kết tương tác) thay vì phụ thuộc vào ảnh chụp màn hình.
- Giảm đáng kể độ trễ đọc trạng thái (`extract_ms`) và kích thước payload gửi tới LLM/agent bằng phân tách `regions`/`controls`, cắt tỉa sớm (early pruning) và cập nhật sai khác gia tăng (incremental diff).
- Cho phép nhiều agent tương tác song song trên các cửa sổ độc lập mà không tranh chấp con trỏ hệ thống ở tầng nền.

---

## Kiến trúc Giai đoạn 1 (Đã phê duyệt)

### Phạm vi nền tảng & Lộ trình mở rộng
- **Ưu tiên giai đoạn đầu:** Windows 10 / Windows 11 (`x86_64-pc-windows-msvc`, Rust edition 2024).
- **Lộ trình mở rộng đa nền tảng:** Windows 10/11 → Linux (AT-SPI2) → macOS (AXUIElement).

### Bước 1 — Pipeline trích xuất UI có cấu trúc (UI Extraction Engine)
- **Windows UI Automation (UIA) + `CacheRequest`:** Đọc hàng loạt thuộc tính điều khiển theo lô để hạn chế chi phí COM round-trip (`crates/windows/src/tree/walk/`).
- **Phân tách 2 tầng (`regions` vs `controls`):**
  - Module: `crates/core/src/snapshot/structured.rs` (`StructuredSnapshot`, `UiRegion`, `UiControl`, `NodeLayer`, `extract_structured_snapshot`).
  - `regions`: Các vùng làm việc / nhóm ngữ nghĩa cấp cao (`Window`, `Pane`, `ToolBar`, `MenuBar`, `Tab`, `Document`, `Dialog`, `DataGrid`...) có `region_id` xác định và `content_hash` nhanh bằng `FxHasher`.
  - `controls`: Các phần tử tương tác trực tiếp (`Button`, `Edit`/`TextField`, `ComboBox`, `CheckBox`, `RadioButton`, `MenuItem`, `TabItem`, `ListItem`, `TreeItem`, `Slider`, `Hyperlink`...) gắn `ref_id` và liên kết về `region_id` chứa nó.
- **Incremental Diff Engine:**
  - Module: `crates/core/src/snapshot/incremental_diff.rs` (`IncrementalDiffEngine`, `SnapshotUpdate`, `RegionDelta`, `DiffStats`, `FullSnapshotReason`, `payload_reduction_ratio`).
  - So sánh `region_id` và `content_hash` giữa 2 snapshot liên tiếp trên cùng một cửa sổ để trả về delta gọn nhẹ (`added`, `removed`, `changed` ở cả mức region và control).
  - Tự động chuyển về `full` snapshot khi là lần đầu, khi đổi cửa sổ (`window_id` khác), hoặc khi tỷ lệ vùng thay đổi vượt ngưỡng `40%` (`DEFAULT_FULL_FALLBACK_THRESHOLD = 0.40`).
- **Cờ chẩn đoán `thin_tree`:**
  - Module: `crates/core/src/snapshot/thin_tree.rs` (`ThinTreeDiagnostic`, `diagnose_thin_tree`, `diagnose_thin_tree_from_walk`) và cầu nối Windows `crates/windows/src/tree/chromium.rs` (`diagnose_thin_tree`).
  - Kế thừa logic `is_shell_shaped` trên Chromium/Electron (kèm quy tắc không gắn cờ sai khi walk bị giới hạn độ sâu hoặc chưa hoàn tất) và mở rộng tổng quát cho các cửa sổ cây nông không có phần tử tương tác.

### Bước 2 — Thực thi hành động song song & Multi-Cursor (Execution & Concurrency)
- **Hybrid Dual-Layer Execution:** Ưu tiên thực thi ngữ nghĩa qua UIA Patterns (headless), chỉ fallback sang input vật lý có kiểm soát khi ứng dụng không hỗ trợ pattern.
- **Multi-Cursor song song cho nhiều agent:** Named Pipe Hub, Win32 Click-Through Overlay (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST`), Per-Window Lease và Short Physical Mutex.

---

## Cấu trúc thư mục chính

```text
computer-use/
├── .github/workflows/
│   └── ci-windows.yml                   # CI Windows (cargo check & cargo test cho core + windows)
├── crates/
│   ├── core/src/snapshot/
│   │   ├── structured.rs                # Phân tách 2 tầng regions vs controls + FxHasher per-region
│   │   ├── incremental_diff.rs          # Incremental Diff Engine (delta vs full fallback >40%)
│   │   └── thin_tree.rs                 # Cờ chẩn đoán thin_tree tổng quát
│   ├── windows/src/tree/
│   │   ├── chromium.rs                  # Kế thừa is_shell_shaped & diagnose_thin_tree cho Windows
│   │   └── walk/                        # UIA walker + CacheRequest + early pruning
│   ├── linux/                           # Adapter Linux (lộ trình mở rộng)
│   ├── macos/                           # Adapter macOS (lộ trình mở rộng)
│   └── ffi/                             # C ABI / FFI layer từ upstream
├── src/                                 # CLI binary workspace member
├── LICENSE                              # Apache-2.0
├── NOTICE                               # Ghi nhận bản quyền upstream vercel-labs/agent-desktop v1.4.0
└── Cargo.toml                           # Rust workspace (edition 2024)
```

---

## Hướng dẫn build & kiểm thử (Windows)

### Yêu cầu môi trường
- Rust `stable` (`>= 1.89`), target `x86_64-pc-windows-msvc`
- Visual Studio Build Tools / Visual Studio với MSVC C++ và Windows 10/11 SDK

### Lệnh kiểm tra và chạy unit tests
```powershell
cargo check -p agent-desktop-core -p agent-desktop-windows
cargo test -p agent-desktop-core -p agent-desktop-windows
```

> **Trạng thái kiểm chứng Bước 3 (Minh bạch):** Mã nguồn lõi Bước 1 (`structured.rs`, `incremental_diff.rs`, `thin_tree.rs`, `chromium.rs`), bộ unit tests và workflow `.github/workflows/ci-windows.yml` đã hoàn thiện. Trên máy phát triển cục bộ hiện tại, Windows Smart App Control (`VerifiedAndReputablePolicyState = 1`) đang chặn thực thi file `.exe` build script chưa ký số (`os error 4551`), nên kết quả chạy thực tế `cargo check` / `cargo test` sẽ được xác nhận qua **GitHub Actions Windows CI** (sau khi Owner duyệt push) hoặc trực tiếp trên máy local ngay sau khi tắt Smart App Control.

---

## Tiến độ Giai đoạn 1

| Bước | Hạng mục | Trạng thái |
| :--- | :--- | :--- |
| **Bước 1** | Nghiên cứu & chốt kiến trúc trích xuất UI có cấu trúc (UIA, `CacheRequest`, pruning, `regions`/`controls`, incremental diff, `thin_tree`) | Hoàn thành |
| **Bước 2** | Nghiên cứu & chốt kiến trúc thực thi Hybrid Dual-Layer & Multi-Cursor song song (Named Pipe Hub, Overlay, Per-Window Lease, Short Physical Mutex) | Hoàn thành |
| **Bước 3** | Kế thừa `vercel-labs/agent-desktop v1.4.0`, triển khai lõi Bước 1 (`regions`/`controls`, `IncrementalDiffEngine`, `thin_tree`), viết unit tests & cấu hình Windows CI | Đã triển khai mã nguồn & CI (chờ kiểm chứng build/test qua CI hoặc local sau khi gỡ SAC) |
| **Bước 4** | Triển khai tầng thực thi Bước 2 (Hybrid Dual-Layer, Named Pipe Hub, Win32 Multi-Cursor Overlay, Per-Window Lease & Short Physical Mutex) | Chưa bắt đầu |
| **Bước 5** | Tích hợp end-to-end, kiểm thử đa agent song song, tối ưu hiệu năng và hoàn thiện tài liệu phát hành | Chưa bắt đầu |

---

## Giấy phép

Dự án phát hành theo giấy phép **Apache-2.0**, bảo toàn đầy đủ bản quyền và thông báo ghi nhận từ `vercel-labs/agent-desktop`.
