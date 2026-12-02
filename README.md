# computer-use

Nền tảng tự động hóa giao diện máy tính (Desktop Computer Use) hướng tới **độ trễ thấp** và **điều khiển song song đa tác nhân (multi-agent)**, thay thế cách tiếp cận chụp màn hình / đọc ảnh (vision-first) bằng **trích xuất dữ liệu cây giao diện có cấu trúc (structured UI extraction)**.

> **Upstream Attribution:** Dự án kế thừa nền tảng mã nguồn mở từ **[vercel-labs/agent-desktop](https://github.com/vercel-labs/agent-desktop)** theo giấy phép **Apache-2.0**, mở rộng chuyên sâu cho pipeline trích xuất UI tốc độ cao, diff gia tăng và cơ chế điều khiển đa con trỏ song song.

---

## Bài toán cốt lõi

Các hệ thống Computer Use dựa trên thị giác (chụp ảnh toàn màn hình + suy luận VLM cho từng thao tác) thường gặp độ trễ lớn, tiêu tốn nhiều token và dễ sai lệch tọa độ khi giao diện thay đổi.

`computer-use` giải quyết bài toán này theo hướng **Accessibility-first**:
- Trích xuất trực tiếp dữ liệu UI có cấu trúc từ hệ điều hành (vai trò, tên, trạng thái, vùng hiển thị, liên kết tương tác) thay vì phụ thuộc vào ảnh chụp màn hình.
- Giảm đáng kể độ trễ đọc trạng thái (`extract_ms`) và kích thước payload gửi tới LLM/agent bằng cắt tỉa sớm (early pruning) và cập nhật sai khác gia tăng (incremental diff).
- Cho phép nhiều agent tương tác song song trên các cửa sổ độc lập mà không tranh chấp con trỏ hệ thống ở tầng nền.

---

## Kiến trúc Giai đoạn 1 (Đã phê duyệt)

### Phạm vi nền tảng & Lộ trình mở rộng
- **Ưu tiên giai đoạn đầu:** Windows 10 / Windows 11 (`x86_64-pc-windows-msvc`, Rust).
- **Lộ trình mở rộng đa nền tảng:** Windows 10/11 → Linux (AT-SPI2) → macOS (AXUIElement).

### Bước 1 — Pipeline trích xuất UI có cấu trúc (UI Extraction Engine)
- **Windows UI Automation (UIA) + `CacheRequest`:** Đọc hàng loạt thuộc tính điều khiển (ControlType, Name, AutomationId, BoundingRectangle, Patterns, States) theo từng lô để hạn chế chi phí COM round-trip.
- **Early Pruning:** Loại bỏ sớm các nhánh ẩn, ngoài khung hình, không mang ngữ nghĩa hoặc vượt ngưỡng độ sâu/số phần tử.
- **Phân tách 2 tầng (`regions` vs `controls`):**
  - `regions`: Các vùng làm việc / nhóm ngữ nghĩa cấp cao (window, pane, toolbar, tab, document, navigation, dialog...).
  - `controls`: Các phần tử tương tác trực tiếp (button, edit, menu item, checkbox, link, list item...) gắn định danh tham chiếu (`ref`) ổn định để agent hành động.
- **Incremental Diff Engine:** Băm (hash) nội dung theo từng `region` để tính phần sai khác (`added`, `removed`, `changed`) giữa hai snapshot liên tiếp trên cùng một cửa sổ; tự động chuyển về full snapshot khi tỷ lệ thay đổi vượt ngưỡng cấu hình.
- **Cờ chẩn đoán `thin_tree`:** Kế thừa logic phát hiện vỏ nông (như `is_shell_shaped` trên ứng dụng Chromium/Electron) và mở rộng tổng quát để cảnh báo khi cây UIA quá nông/thiếu phần tử, giúp agent biết khi nào cần fallback hoặc kích hoạt accessibility.

### Bước 2 — Thực thi hành động song song & Multi-Cursor (Execution & Concurrency)
- **Hybrid Dual-Layer Execution:**
  - *Tầng ngữ nghĩa (Semantic / Headless):* Ưu tiên thực thi trực tiếp qua UIA Patterns (Invoke, Value, Toggle, Selection, Scroll...) không chiếm quyền focus hay con trỏ chuột vật lý.
  - *Tầng vật lý (Physical / Headed):* Fallback sang sự kiện chuột/bàn phím vật lý có kiểm soát khi ứng dụng không hỗ trợ pattern ngữ nghĩa.
- **Multi-Cursor song song cho nhiều agent:**
  - **Named Pipe Hub:** Điều phối kết nối đa agent cục bộ trên Windows với giao thức nhẹ, tách phiên theo `session` / `agent_id`.
  - **Win32 Click-Through Overlay:** Lớp phủ hiển thị đồng thời nhiều con trỏ ảo (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST`) giúp quan sát trực quan từng agent mà không cản thao tác chuột thật.
  - **Per-Window Lease:** Cấp quyền ghi độc quyền theo từng cửa sổ đích để nhiều agent thao tác song song trên các cửa sổ khác nhau nhưng tuần tự hóa các thao tác trên cùng một cửa sổ.
  - **Short Physical Mutex:** Khóa vật lý ngắn hạn chỉ khi một thao tác bắt buộc dùng input vật lý (SendInput), tránh xung đột toàn cục.

---

## Tiến độ Giai đoạn 1

| Bước | Hạng mục | Trạng thái |
| :--- | :--- | :--- |
| **Bước 1** | Nghiên cứu & chốt kiến trúc trích xuất UI có cấu trúc (UIA, `CacheRequest`, pruning, `regions`/`controls`, incremental diff, `thin_tree`) | Hoàn thành |
| **Bước 2** | Nghiên cứu & chốt kiến trúc thực thi Hybrid Dual-Layer & Multi-Cursor song song (Named Pipe Hub, Overlay, Per-Window Lease, Short Physical Mutex) | Hoàn thành |
| **Bước 3** | Cài đặt môi trường Rust, kế thừa `vercel-labs/agent-desktop` và triển khai lõi Bước 1 (UI Extraction, `regions`/`controls`, incremental diff, `thin_tree`, test & đo đạc trên Windows) | Đang triển khai |
| **Bước 4** | Triển khai tầng thực thi Bước 2 (Hybrid Dual-Layer, Named Pipe Hub, Win32 Multi-Cursor Overlay, Per-Window Lease & Short Physical Mutex) | Chưa bắt đầu |
| **Bước 5** | Tích hợp end-to-end, kiểm thử đa agent song song, tối ưu hiệu năng và hoàn thiện tài liệu phát hành | Chưa bắt đầu |

---

## Giấy phép

Dự án phát hành theo giấy phép **Apache-2.0**, bảo toàn đầy đủ bản quyền và thông báo ghi nhận từ `vercel-labs/agent-desktop`.
