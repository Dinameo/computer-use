# Báo Cáo Tổng Kết Giai Đoạn 1 — `computer-use`

> **Phiên bản:** Hoàn tất 5/5 bước Giai đoạn 1 (`Windows 10/11`, Rust edition 2024)  
> **Dữ liệu đo đạc gốc:** [`docs/phase1-benchmark-results.json`](phase1-benchmark-results.json)  
> **Upstream Attribution:** Kế thừa nền tảng từ `vercel-labs/agent-desktop v1.4.0` (Apache-2.0)

---

## 1. Mục tiêu & Bài toán ban đầu

Các hệ thống Computer Use truyền thống đi theo hướng **vision-first** (chụp toàn màn hình → mã hóa PNG/Base64 → gửi lên mô hình VLM suy luận tọa độ pixel → di chuyển chuột vật lý và click). Hướng tiếp cận này tồn tại 4 nút thắt lớn:

1. **Độ trễ quan sát cao:** Riêng khâu chụp màn hình + nén PNG cục bộ đã tiêu tốn hàng trăm mili-giây, chưa kể độ trễ mạng và suy luận thị giác VLM (`500–3,000 ms` cho mỗi lượt).
2. **Chi phí payload & token lớn:** Mỗi ảnh Full HD PNG thường nặng `300–500 KB` (`~446 KB` sau Base64, tương đương khoảng `1,100–1,600` image tokens trên các VLM phổ biến), ngay cả khi giao diện hầu như không thay đổi.
3. **Độ tin cậy thấp khi UI dịch chuyển:** Click mù theo tọa độ pixel dễ bấm nhầm khi cửa sổ đổi vị trí, control đổi nhãn hoặc bố cục co giãn theo DPI.
4. **Không thể chạy đa tác nhân song song:** Mọi agent đều tranh giành 1 con trỏ chuột vật lý duy nhất và liên tục cướp cửa sổ foreground của người dùng.

**Mục tiêu Giai đoạn 1 của `computer-use`:** Xây dựng hoàn chỉnh kiến trúc **Accessibility-first** bằng Rust trên Windows 10/11 nhằm thay thế cơ chế đọc ảnh mặc định bằng **trích xuất cây UI có cấu trúc tốc độ cao**, kết hợp **thực thi Hybrid Dual-Layer không chiếm chuột vật lý** và **hệ thống điều phối đa tác nhân kèm Multi-Cursor Overlay**.

---

## 2. Kiến trúc đã triển khai qua 5 bước

### Bước 1 & Bước 3 — Pipeline trích xuất UI có cấu trúc (`UI Extraction Engine`)
- **Kế thừa nền tảng (`feat/vendor-agent-desktop`):** Tích hợp `vercel-labs/agent-desktop v1.4.0` kèm đầy đủ `LICENSE`, `NOTICE`, UIA walker, `CacheRequest` và early pruning.
- **Phân tách 2 tầng `regions` vs `controls` (`crates/core/src/snapshot/structured.rs`):**
  - `regions`: Nhóm ngữ nghĩa cấp vùng (`Window`, `Pane`, `ToolBar`, `Document`, `Dialog`...) có `region_id` xác định và `content_hash` tính nhanh bằng `FxHasher`.
  - `controls`: Các phần tử tương tác trực tiếp (`Button`, `Edit`, `CheckBox`, `ComboBox`...) gắn `ref_id` và ánh xạ về `region_id` chứa nó.
- **Incremental Diff Engine (`crates/core/src/snapshot/incremental_diff.rs`):**
  - So sánh `region_id` và `content_hash` giữa hai snapshot liên tiếp trên cùng một cửa sổ để trả về `SnapshotUpdate::Delta` gọn nhẹ.
  - Tự động fallback về `SnapshotUpdate::Full` ở lần đầu, khi đổi cửa sổ, hoặc khi tỷ lệ vùng thay đổi vượt ngưỡng `40%`.
- **Chẩn đoán `thin_tree` (`crates/core/src/snapshot/thin_tree.rs`, `crates/windows/src/tree/chromium.rs`):**
  - Phát hiện chính xác cửa sổ cây nông / shell-shaped (ví dụ Chromium/Electron chưa bật accessibility) mà không gắn cờ sai khi bị cắt bởi `max_depth`.

### Bước 2 & Bước 4 — Thực thi Hybrid Dual-Layer & Multi-Cursor song song
- **Dual-Layer Hybrid Control (`feat/step2-hybrid-control`):**
  - **Lớp 1 (Semantic-first UIA Patterns):** Thực thi nền (headless) trực tiếp qua `InvokePattern`, `ValuePattern`, `TogglePattern`, `SelectionItemPattern`, `ExpandCollapsePattern`, `ScrollItemPattern` (`HybridExecutor`), hoàn toàn không cướp focus hay chuột vật lý của người dùng.
  - **Lớp 2 (Controlled Physical Fallback):** Chỉ kích hoạt khi phần tử không hỗ trợ pattern và `ExecutionPolicy` cho phép; mặc định ở chế độ headless sẽ chặn nghiêm ngặt (`ErrorCode::PolicyDenied`).
  - **Stale-Ref Validation & Post-Action Verification:** Đối chiếu fingerprint đa chiều (`RuntimeId`, `hwnd`, `control_type`, `name`, `bounds`) trước khi tác động để chặn `StaleRef`/`BoundsShifted`/`AmbiguousTarget`, sau đó đọc lại trạng thái thích ứng (`adaptive_verify`) trả về `DeliveredVerified` hoặc `PostActionMismatch`.
- **Multi-Agent Coordination & Win32 Click-Through Overlay (`feat/step2-multicursor-overlay`):**
  - **`AgentRegistry`:** Quản lý đồng thời N agent, tự cấp màu tương phản cao không trùng (`#2563EB`, `#EA580C`, `#7C3AED`...), không gian `ref` tách biệt và background TTL reaper tự dọn "con trỏ ma".
  - **`LockManager`:** Per-Window Write Lease cho phép nhiều agent chạy song song thật trên các `HWND` độc lập, tuần tự hóa FIFO và trả `WindowBusy { holder_agent_id }` khi tranh chấp cùng 1 `HWND`, kèm Short-lived Global Physical Input Mutex cho Lớp 2.
  - **Named Pipe Hub & Single-Window Win32 Overlay:** Giao tiếp JSON framing qua `\\.\pipe\computer-use-hub` hỗ trợ đa kết nối; 1 cửa sổ overlay duy nhất (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE`, Per-Monitor DPI v2, hỗ trợ đa màn hình Virtual Screen) vẽ đồng thời N con trỏ màu, pill badge tên agent có edge-clamping, hiệu ứng click/typing/waiting-lease và idle fade-out.

### Bước 5 — Tích hợp End-to-End, Demo trực quan & Benchmark (`feat/step5-demo-benchmark`)
- Xây dựng chương trình demo trực quan 3 agent song song trên 3 cửa sổ Win32 thật (`crates/windows/examples/step5_multicursor_demo.rs`).
- Xây dựng bộ benchmark & integration test đo 6 nhóm chỉ số thực tế (`crates/windows/tests/step5_demo_benchmark.rs`) và xuất kết quả chuẩn hóa sang [`docs/phase1-benchmark-results.json`](phase1-benchmark-results.json).

---

## 3. Bảng số liệu Benchmark thực tế (Windows 11, `x86_64`)

Tất cả số liệu dưới đây được đo trực tiếp trên Windows 11 (`3840x1080` Virtual Screen, màn hình chính `1920x1080`, profile `dev` của `cargo test`) qua lệnh:

```powershell
cargo test -p agent-desktop-windows --test step5_demo_benchmark -- --nocapture
```

### 3.1. Nhóm 1 — Độ trễ quan sát (Observe Latency)

| Phương pháp quan sát | Số lượt | Min (ms) | P50 (ms) | P95 (ms) | Avg (ms) | Ghi chú |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| **Structured UIA (`CacheRequest` + `regions`/`controls` + `thin_tree`)** | 20 | `13.78` | **`16.82`** | `51.08` | `20.03` | Cửa sổ Win32 thật (`3 regions`, `10 controls`) |
| **Local Screenshot Capture + PNG Encode (`1920x1080`)** | 10 | `183.15` | **`260.91`** | `321.95` | `255.09` | Chưa gồm mạng & suy luận VLM |
| **Cloud VLM Vision (tham chiếu ngành)** | — | — | `500–3,000` | — | — | Độ trễ mạng + image tokenization + suy luận VLM |

- **Tăng tốc cục bộ (P50):** Structured UIA nhanh hơn **`15.51x`** so với riêng bước chụp màn hình + nén PNG cục bộ (`16.82 ms` vs `260.91 ms`). Nếu tính cả vòng gọi VLM (`500–3,000 ms`), tổng độ trễ quan sát giảm từ mức hàng giây xuống còn vài chục mili-giây (**~30x–180x**).

### 3.2. Nhóm 2 — Độ trễ thực thi & xác minh Lớp 1 (Act + Verify Latency)

| Hành động (Layer 1 UIA Pattern) | Số lượt | Act P50 (ms) | Act P95 (ms) | Total (Validate+Act+Verify) P50 (ms) | Total P95 (ms) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **`Invoke`** (`InvokePattern` + status observer) | 15 | **`0.47`** | `0.75` | **`5.24`** | `7.77` |
| **`SetValue`** (`ValuePattern` + readback) | 15 | **`0.46`** | `0.93` | **`4.30`** | `6.73` |
| **`Toggle`** (`TogglePattern` + readback) | 15 | **`0.53`** | `0.73` | **`5.62`** | `8.59` |

### 3.3. Nhóm 3 — Tăng tốc song song đa tác nhân (Parallel Speedup)

| Chế độ thực thi (3 cửa sổ Win32 × [Observe + 5 hành động L1 + Re-observe], 3 vòng) | P50 Wall-clock (ms) | Hệ số tăng tốc |
| :--- | :---: | :---: |
| **Tuần tự (1 luồng)** | `178.11` | `1.00x` |
| **Song song (3 agent + MultiCursorHub + Per-Window Lease)** | **`132.75`** | **`1.34x`** |

> **Lưu ý kỹ thuật:** Trong bài test cùng tiến trình (in-process) với 3 cửa sổ Win32 nhẹ chạy rất nhanh (~45–60 ms/cửa sổ), cả 3 luồng cùng đi qua UIA COM broker trong 1 tiến trình nên overhead đồng bộ chiếm tỷ trọng đáng kể. Khi chạy với các ứng dụng thực tế nặng hơn hoặc xen kẽ thời gian suy luận của LLM giữa các bước, hệ số tăng tốc song song sẽ tiệm cận số lượng cửa sổ độc lập (`~3x` với 3 agent).

### 3.4. Nhóm 4 — Kích thước Payload & Ước lượng Token (Payload / Token Footprint)

| Loại Payload | Kích thước (Bytes) | Giảm so với Full JSON | Giảm so với Screenshot PNG | Giảm so với Screenshot Base64 | Ước lượng Token |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Screenshot Base64 (`1920x1080`)** | `446,576 B` | — | — | `0.00%` | `~1,100–1,600` (VLM tiles) |
| **Screenshot PNG (`1920x1080`)** | `334,932 B` | — | `0.00%` | — | `~1,100–1,600` (VLM tiles) |
| **Full Structured JSON (`regions`/`controls`)** | **`3,035 B`** | `0.00%` | **`-99.09%`** | `-99.32%` | `~759` |
| **Single-Change Delta JSON (đổi 1 control)** | **`934 B`** | **`-69.23%`** | **`-99.72%`** | `-99.79%` | `~234` |
| **Unchanged Delta JSON (không đổi)** | **`190 B`** | **`-93.74%`** | **`-99.94%`** | **`-99.96%`** | **`~48`** |

### 3.5. Nhóm 5 — Chi phí Hub IPC & Render Overlay Multi-Cursor

| Thành phần | Chỉ số đo được |
| :--- | :--- |
| **Named Pipe `UpdateCursor` RTT (200 lượt)** | Min `36.5 µs` \| **P50 `39.1 µs`** \| **P95 `40.9 µs`** \| Avg `38.98 µs` \| Max `73.7 µs` |
| **Render 3 con trỏ đồng thời (30 lượt, BGRA premultiplied)** | **P50 `1.58 ms`** \| **P95 `2.13 ms`** \| Avg `1.71 ms` (`896x158`, `7,436` non-transparent pixels) |

### 3.6. Nhóm 6 — An toàn & Độ tin cậy (Safety & Reliability)

| Cơ chế bảo vệ | Kết quả thực tế |
| :--- | :--- |
| **Tỷ lệ `DeliveredVerified` (tổng hành động hợp lệ Lớp 1)** | **`135 / 135 (100.0%)`** |
| **Chặn `StaleRef` (dịch chuyển tọa độ `BoundsShifted` + đổi tên control)** | **`2 / 2` chặn đúng** (`0` click nhầm) |
| **Chặn `PolicyDenied` (chế độ headless chặn `RightClick`, `Hover`, `Drag`, `Static`)** | **`4 / 4` chặn đúng** |
| **Chặn `WindowBusy` & chuyển giao FIFO khi 2 agent cùng nhắm 1 `HWND`** | **`1 / 1` chặn `WindowBusy`** + **FIFO handover xác minh `true`** |

---

## 4. Hướng dẫn tái lập & chạy Demo trực quan 3 con trỏ màu

### Yêu cầu môi trường
- Windows 10 / Windows 11 (`x86_64-pc-windows-msvc`)
- Rust `stable` (`>= 1.89`, edition 2024) và Visual Studio Build Tools (MSVC + Windows SDK)

### Chạy Demo trực quan 3 con trỏ màu song song
Lệnh sau mở **3 cửa sổ Win32 thật** đặt cạnh nhau (không cướp tiêu điểm/chuột vật lý của bạn) và hiển thị **3 con trỏ ảo màu khác nhau kèm pill badge tên** (`Agent-Alpha` `#2563EB`, `Agent-Beta` `#EA580C`, `Agent-Gamma` `#7C3AED`):
- **Pha 1:** Cả 3 agent chạy song song toàn bộ pipeline Bước 1 → Bước 2 trên 3 cửa sổ độc lập.
- **Pha 2:** `Agent-Alpha` và `Agent-Beta` cùng nhắm vào Workspace Alpha để trình diễn trực quan cơ chế **Per-Window Write Lease** (`WindowBusy` → trạng thái `WaitingLease` → FIFO handover an toàn).

```powershell
# Chế độ quan sát trực quan (mặc định ~4 giây để mắt người dễ theo dõi)
cargo run -p agent-desktop-windows --example step5_multicursor_demo

# Tùy chỉnh tốc độ hiển thị (ms) hoặc chạy nhanh để kiểm thử tự động
cargo run -p agent-desktop-windows --example step5_multicursor_demo -- --duration-ms 5000
cargo run -p agent-desktop-windows --example step5_multicursor_demo -- --fast
```

### Chạy bộ Benchmark & toàn bộ kiểm thử Giai đoạn 1

```powershell
# Kiểm tra biên dịch & clippy
cargo check -p agent-desktop-core -p agent-desktop-windows --examples --tests
cargo clippy -p agent-desktop-core -p agent-desktop-windows --lib

# Chạy bộ Benchmark Bước 5 (cập nhật docs/phase1-benchmark-results.json)
cargo test -p agent-desktop-windows --test step5_demo_benchmark -- --nocapture

# Chạy toàn bộ test tích hợp Windows (Bước 1 + Bước 2A + Bước 2B + Bước 5)
cargo test -p agent-desktop-windows --test step1_live_uia_smoke --test step2_hybrid_control --test step2_multicursor_hub --test step5_demo_benchmark -- --nocapture
```

---

## 5. Hạn chế hiện tại & Đề xuất lộ trình Giai đoạn 2

### Hạn chế hiện tại sau Giai đoạn 1
1. **Ứng dụng web / Electron chưa bật Accessibility (`thin_tree = true`):** Pipeline đã phát hiện chính xác `thin_tree`, nhưng chưa tự động chuyển sang nhánh trình duyệt để đọc DOM sâu khi UIA bị nông.
2. **Phạm vi hệ điều hành:** Các module Bước 1 & Bước 2 hiện đã hoàn thiện và kiểm chứng live trên **Windows 10/11**; adapter Linux và macOS mới ở mức khung kế thừa từ upstream.
3. **Ứng dụng đồ họa thuần (Canvas / Game / Custom Direct2D):** Không xuất UIA pattern nên cần bật `PhysicalFallbackPolicy::Allow` có kiểm soát hoặc kết hợp OCR/vision cục bộ theo từng vùng nhỏ (targeted fallback).
4. **Chưa ghép nối MCP server end-to-end với LLM agent thực tế:** Các primitive (`regions`/`controls`, `IncrementalDiffEngine`, `HybridExecutor`, `MultiCursorHub`) đã sẵn sàng ở tầng Rust library/CLI nhưng chưa expose thành bộ MCP tools thống nhất cho agent bên ngoài.

### Đề xuất lộ trình Giai đoạn 2
1. **Nhánh CDP opt-in cho Chrome / Edge / Electron:** Khi `diagnose_thin_tree` báo `thin_tree = true` trên tiến trình Chromium và người dùng cho phép opt-in, tự động đọc Accessibility/DOM tree qua Chrome DevTools Protocol (CDP) và hợp nhất vào cùng định dạng `StructuredSnapshot`.
2. **Tích hợp MCP End-to-End cho LLM Agents:** Đóng gói toàn bộ pipeline Observe (với Incremental Diff) → Act/Verify (Hybrid Layer 1/2) → Multi-Cursor Hub thành MCP server chuẩn, hỗ trợ nhiều LLM client cùng điều khiển song song trên một máy.
3. **Mở rộng đa nền tảng (Linux → macOS):** Hiện thực `HybridExecutor` và `MultiCursorOverlay` tương đương cho Linux (`AT-SPI2` + Wayland/X11 layer-shell) và macOS (`AXUIElement` + `NSWindow` click-through overlay).
4. **Tối ưu hiệu năng & Benchmark Release:** Đo đạc ở chế độ `--release` trên các ứng dụng thực tế phức tạp (VS Code, trình duyệt nhiều tab, Office/ERP) và bổ sung tự động hồi quy hiệu năng (performance regression gate) vào CI.
