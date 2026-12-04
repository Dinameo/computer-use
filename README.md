# computer-use

Nền tảng tự động hóa giao diện máy tính (Desktop Computer Use) viết bằng **Rust (edition 2024)** hướng tới **độ trễ thấp** và **điều khiển song song đa tác nhân (multi-agent)**, thay thế cách tiếp cận chụp màn hình / đọc ảnh (vision-first) bằng **trích xuất dữ liệu cây giao diện có cấu trúc (structured UI extraction)**.

> **Upstream Attribution:** Dự án kế thừa nền tảng mã nguồn mở từ **[vercel-labs/agent-desktop](https://github.com/vercel-labs/agent-desktop)** (`v1.4.0`, commit `43d839c`) theo giấy phép **Apache-2.0** (bảo toàn đầy đủ trong [`LICENSE`](LICENSE) và [`NOTICE`](NOTICE)), mở rộng chuyên sâu cho pipeline trích xuất UI tốc độ cao, diff gia tăng theo vùng và cơ chế điều khiển đa con trỏ song song.

---

## Bài toán cốt lõi

Các hệ thống Computer Use dựa trên thị giác (chụp ảnh toàn màn hình + suy luận VLM cho từng thao tác) thường gặp độ trễ lớn, tiêu tốn nhiều token và dễ sai lệch tọa độ khi giao diện thay đổi.

`computer-use` giải quyết bài toán này theo hướng **Accessibility-first**:
- Trích xuất trực tiếp dữ liệu UI có cấu trúc từ hệ điều hành (vai trò, tên, trạng thái, vùng hiển thị, liên kết tương tác) thay vì phụ thuộc vào ảnh chụp màn hình.
- Giảm mạnh độ trễ đọc trạng thái (`extract_ms`) và kích thước payload gửi tới LLM/agent bằng `CacheRequest`, cắt tỉa sớm (early pruning), phân tách 2 tầng `regions`/`controls` và cập nhật sai khác gia tăng (`IncrementalDiffEngine`).
- Cho phép nhiều agent tương tác song song trên các cửa sổ độc lập mà không tranh chấp con trỏ hệ thống ở tầng nền.

---

## Kiến trúc Giai đoạn 1 (Đã phê duyệt)

### Phạm vi nền tảng & Lộ trình mở rộng
- **Ưu tiên giai đoạn đầu:** Windows 10 / Windows 11 (`x86_64-pc-windows-msvc`, Rust `>= 1.89`, edition 2024).
- **Lộ trình mở rộng đa nền tảng:** Windows 10/11 → Linux (AT-SPI2) → macOS (AXUIElement).

### Bước 1 — Pipeline trích xuất UI có cấu trúc (UI Extraction Engine)
- **Windows UI Automation (UIA) + `CacheRequest`:** Đọc hàng loạt thuộc tính điều khiển theo lô để hạn chế chi phí COM round-trip (`crates/windows/src/tree/walk/`).
- **Phân tách 2 tầng (`regions` vs `controls`):**
  - Module: `crates/core/src/snapshot/structured.rs` (`StructuredSnapshot`, `UiRegion`, `UiControl`, `NodeLayer`, `extract_structured_snapshot`).
  - `regions`: Các vùng làm việc / nhóm ngữ nghĩa cấp cao (`Window`, `Pane`, `ToolBar`, `MenuBar`, `Tab`, `Document`, `Dialog`, `DataGrid`...) có `region_id` xác định và `content_hash` nhanh bằng `rustc_hash::FxHasher`.
  - `controls`: Các phần tử tương tác trực tiếp (`Button`, `Edit`/`TextField`, `ComboBox`, `CheckBox`, `RadioButton`, `MenuItem`, `TabItem`, `ListItem`, `TreeItem`, `Slider`, `Hyperlink`...) gắn `ref_id` và liên kết về `region_id` chứa nó.
- **Incremental Diff Engine:**
  - Module: `crates/core/src/snapshot/incremental_diff.rs` (`IncrementalDiffEngine`, `SnapshotUpdate`, `RegionDelta`, `DiffStats`, `FullSnapshotReason`, `payload_reduction_ratio`).
  - So sánh `region_id` và `content_hash` giữa 2 snapshot liên tiếp trên cùng một cửa sổ để trả về delta gọn nhẹ (`added`, `removed`, `changed` ở cả mức region và control).
  - Tự động chuyển về `full` snapshot khi là lần đầu, khi đổi cửa sổ (`window_id` khác), hoặc khi tỷ lệ vùng thay đổi vượt ngưỡng `40%` (`DEFAULT_FULL_FALLBACK_THRESHOLD = 0.40`).
- **Cờ chẩn đoán `thin_tree`:**
  - Module: `crates/core/src/snapshot/thin_tree.rs` (`ThinTreeDiagnostic`, `diagnose_thin_tree`, `diagnose_thin_tree_from_walk`) và cầu nối Windows `crates/windows/src/tree/chromium.rs` (`diagnose_thin_tree`).
  - Kế thừa logic `is_shell_shaped` trên Chromium/Electron (kèm quy tắc không gắn cờ sai khi walk bị giới hạn độ sâu hoặc chưa hoàn tất) và mở rộng tổng quát cho các cửa sổ cây nông không có phần tử tương tác.

### Bước 2 — Thực thi hành động song song & Multi-Cursor (Execution & Concurrency)
- **Hybrid Dual-Layer Execution (`crates/core/src/control/`, `crates/windows/src/control/`):**
  - **Lớp 1 (Semantic-first UIA Patterns):** Ưu tiên thực thi headless qua `InvokePattern`, `ValuePattern`, `TogglePattern`, `SelectionItemPattern`, `ExpandCollapsePattern`, `ScrollItemPattern` (`router.rs`, `hybrid_executor.rs`) mà không giành foreground/focus.
  - **Lớp 2 (Controlled Physical Fallback):** Chỉ fallback sang input vật lý (`SendInput`) khi phần tử không hỗ trợ pattern và được `ExecutionPolicy` cho phép (chặn ngầm nếu không bật `allow_physical_fallback`), có hiệu chuẩn tọa độ Per-Monitor DPI v2 (`dpi_calibrated_center`).
  - **Stale-Ref Validation & Post-Action Verification (`stale_ref.rs`, `verify.rs`, `uia_verifier.rs`):** Kiểm tra fingerprint đa chiều (`RuntimeId`, `hwnd`, `role`, `name`, `bounds`), tự động phát hiện stale ref trước khi tác động và xác minh trạng thái sau hành động (`DeliveredVerified` / `Uncertain` / `NoEffect`).
- **Multi-Agent Coordination & Multi-Cursor Overlay (`crates/core/src/multi_agent/`, `crates/windows/src/multi_cursor/`):**
  - **`AgentRegistry` (`registry.rs`):** Quản lý đồng thời N agent, tự cấp bảng màu tương phản cao không trùng (`#2563EB`, `#EA580C`, `#7C3AED`, `#059669`, `#DC2626`, `#0891B2`...), heartbeat/TTL auto-cleanup loại bỏ "con trỏ ma", và không gian `ref` tách biệt theo `agent_id`.
  - **`LockManager` (`lease.rs`):** Per-Window Write Lease cho phép N agent đọc/ghi song song thật trên các `HWND` khác nhau, tuần tự hóa FIFO (TTL 2–5s) và trả `WindowBusy { holder_agent_id }` khi tranh cùng 1 `HWND`; kèm Short-lived Global Physical Input Mutex bảo vệ Lớp 2 `SendInput`.
  - **Named Pipe Hub & Single-Window Win32 Click-Through Overlay (`protocol.rs`, `hub.rs`, `overlay.rs`):** Giao thức JSON framing qua `\\.\pipe\computer-use-hub` (hoặc `\\.\pipe\computer-use-hub-<session>`) hỗ trợ đa kết nối đồng thời; 1 cửa sổ overlay duy nhất (`WS_POPUP` + `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, Per-Monitor DPI v2, Virtual Screen bounds đa màn hình) vẽ đồng thời N con trỏ màu, pill badge tên agent có edge-clamping, click ripple, typing indicator, waiting-lease ring và fade-out khi idle.

---

## Phase 2A — Đấu nối MCP Server & CLI

Toàn bộ pipeline lõi Giai đoạn 1 trên Windows đã được đấu nối trực tiếp in-process vào binary **`agent-desktop`** cho cả hai giao diện **CLI (`agent-desktop cu ...`)** và **MCP Server over stdio (`agent-desktop mcp`)**.

Xem hướng dẫn cấu hình chi tiết cho Orca, Claude Desktop, Cursor, Antigravity và ví dụ luồng 2 agent song song tại **[`docs/MCP_CLI_GUIDE.md`](docs/MCP_CLI_GUIDE.md)**.

### 1. Giao diện CLI (`agent-desktop cu`)

| Lệnh CLI | Chức năng | Tham số chính |
| :--- | :--- | :--- |
| `agent-desktop cu windows` | Liệt kê cửa sổ top-level trên Windows (`hwnd`, `title`, `pid`, `bounds`) | `--title`, `--timeout-ms` |
| `agent-desktop cu snapshot` | Chụp cây UI 2 tầng (`regions` / `controls`) + `thin_tree`, lưu ref map để tái sử dụng; hỗ trợ incremental diff và CDP opt-in cho cây Chromium mỏng | `--window`, `--diff`, `--max-depth`, `--max-nodes`, `--timeout-ms`, `--allow-cdp-fallback`, `--cdp-port`, `--cdp-url` |
| `agent-desktop cu act` | Thực thi hành động qua `HybridExecutor` (Layer 1 semantic / Layer 2 guarded physical) + `StaleRef` + Post-Action Verification + đồng bộ con trỏ tới Hub | `--window`, `--ref`, `--action` (`invoke`/`set-value`/`toggle`/`select`/`expand`/`collapse`/`scroll`), `--value`, `--allow-physical-fallback`, `--agent`, `--hub-pipe` |
| `agent-desktop cu hub` | Khởi chạy `MultiCursorHub` (Named Pipe IPC) kèm Win32 click-through multi-cursor overlay | `--pipe`, `--no-overlay`, `--ttl-ms`, `--duration-ms` |

CDP chỉ được thử cho cửa sổ Chromium có `thin_tree`; bật bằng `--allow-cdp-fallback` (mặc định `localhost:9222`) hoặc chỉ định `--cdp-port` / `--cdp-url` trên loopback. Nếu CDP tắt hoặc lỗi, snapshot UIA ban đầu vẫn được trả về cùng gợi ý/lỗi chẩn đoán.

Phản hồi `cu act` thành công có `validate_ms`, `act_ms`, `verify_ms`, `total_ms` để đo thời gian xử lý nội bộ và `payload_bytes` là kích thước JSON của object `data` (đã tính trường này, không tính envelope `ok`/`data` bên ngoài).

### 2. Giao diện MCP Server (`agent-desktop mcp`)

Khi chạy `agent-desktop mcp` (JSON-RPC 2.0 over stdio), server cung cấp toàn bộ lệnh `desktop_*` kèm 4 MCP tool hiệu năng cao chạy in-process trên Windows UIA:

| MCP Tool | Chức năng | Tham số chính |
| :--- | :--- | :--- |
| `cu_list_windows` | Liệt kê cửa sổ top-level trên Windows (`window_id`, `hwnd`, `title`, `app`, `pid`, `bounds`) | `app?`, `title_contains?`, `timeout_ms?` |
| `cu_structured_snapshot` | UIA `CacheRequest` walk → `StructuredSnapshot` (`regions` + `controls`) + `thin_tree` + `IncrementalDiffEngine` in-memory theo `(agent_id, window_id)` | `window`, `incremental?` (`true`), `agent_id?`, `max_depth?`, `max_nodes?`, `reset_baseline?` |
| `cu_hybrid_act` | Thực thi thao tác qua `HybridExecutor` + `StaleRef` validation + Post-Action Verification + tự cập nhật trạng thái con trỏ trên `MultiCursorHub` | `window`, `action`, `ref_id?` hoặc `control_name?`+`role?`, `value?`, `allow_physical_fallback?` (`false`), `agent_id?`, `hub_pipe?` |
| `cu_multicursor_hub` | Quản lý vòng đời `MultiCursorHub` + Win32 click-through overlay ngay trong tiến trình MCP | `action` (`start`/`stop`/`status`/`register_agent`), `enable_overlay?`, `pipe_name?`, `session?`, `agent_id?`, `agent_name?`, `cursor_color?` |

```powershell
# Build release binary cho CLI & MCP Server
cargo build --release -p agent-desktop

# Kiểm tra nhanh qua CLI
.\target\release\agent-desktop.exe cu windows

# Khởi chạy MCP Server over stdio
.\target\release\agent-desktop.exe mcp
```

---

## Quy chuẩn chia nhánh phát triển (Feature Branch Workflow)

Mọi tính năng đều được tách thành nhánh riêng theo tên tính năng, không phát triển trực tiếp lên `main` và chỉ merge sau khi hoàn tất QA Gate và được Owner phê duyệt:
- `main`: Nhánh gốc ổn định.
- `feat/vendor-agent-desktop`: Kế thừa nền tảng `vercel-labs/agent-desktop v1.4.0` (Apache-2.0) kèm `LICENSE`, `NOTICE` và test fixtures.
- `feat/step1-ui-regions-diff`: Triển khai lõi Bước 1 (`regions`/`controls`, `IncrementalDiffEngine`, `thin_tree`, unit tests, live Windows UIA smoke test & Windows CI).
- `feat/step2-hybrid-control`: Triển khai Dual-Layer Hybrid Execution Router, Stale-Ref Validator, Post-Action UIA Verifier và `HybridExecutor` trên Windows.
- `feat/step2-multicursor-overlay`: Triển khai `AgentRegistry`, `LockManager` (Per-Window Lease & Physical Input Mutex), Windows Named Pipe Hub và Single-Window Win32 Multi-Cursor Click-Through Overlay.
- `feat/step5-demo-benchmark`: Triển khai Demo Multi-Cursor 3 agent song song trực quan, bộ Benchmark đối chiếu 6 nhóm chỉ số và Báo cáo tổng kết Giai đoạn 1.
- `feat/phase2-mcp-wiring`: Đấu nối 4 MCP tools Giai đoạn 1 (`cu_list_windows`, `cu_structured_snapshot`, `cu_hybrid_act`, `cu_multicursor_hub`) và tài liệu `docs/MCP_CLI_GUIDE.md`.
- `feat/phase2-cli-wiring`: Đấu nối 4 lệnh CLI `agent-desktop cu` (`windows`, `snapshot`, `act`, `hub`) vào binary `agent-desktop`.
- `feat/phase2-mcp-cli-integration`: Hợp nhất sạch nhánh MCP + CLI, kiểm chứng toàn diện tích hợp và cập nhật tài liệu tổng hợp.

---

## Cấu trúc thư mục chính

```text
computer-use/
├── .github/workflows/
│   └── ci-windows.yml                     # CI Windows (cargo check & cargo test cho core + windows)
├── crates/
│   ├── core/src/
│   │   ├── snapshot/
│   │   │   ├── structured.rs              # Phân tách 2 tầng regions vs controls + FxHasher per-region
│   │   │   ├── incremental_diff.rs        # Incremental Diff Engine (delta vs full fallback >40%)
│   │   │   └── thin_tree.rs               # Cờ chẩn đoán thin_tree tổng quát
│   │   ├── control/
│   │   │   ├── router.rs                  # Dual-Layer Execution Router (UIA Patterns -> Physical fallback)
│   │   │   ├── stale_ref.rs               # Fingerprint & Stale-Ref validation
│   │   │   └── verify.rs                  # Post-Action Verification Engine
│   │   └── multi_agent/
│   │       ├── registry.rs                # AgentRegistry, bảng màu tương phản cao, TTL & ref namespace
│   │       ├── lease.rs                   # Per-Window Write Lease (FIFO) & Physical Input Mutex
│   │       └── protocol.rs                # JSON framing protocol cho Named Pipe Hub
│   ├── windows/
│   │   ├── src/tree/chromium.rs           # Kế thừa is_shell_shaped & diagnose_thin_tree cho Windows
│   │   ├── src/tree/walk/                 # UIA walker + CacheRequest + early pruning
│   │   ├── src/control/
│   │   │   ├── hybrid_executor.rs         # Win32 HybridExecutor + DPI-calibrated fallback
│   │   │   └── uia_verifier.rs            # Live UIA state observer & post-action verifier
│   │   ├── src/multi_cursor/
│   │   │   ├── hub.rs                     # Multi-client Windows Named Pipe Hub & TTL reaper
│   │   │   └── overlay.rs                 # Single-window Win32 Multi-Cursor Click-Through Overlay
│   │   ├── examples/
│   │   │   └── step5_multicursor_demo.rs  # Demo trực quan 3 con trỏ màu song song + Lease FIFO
│   │   └── tests/
│   │       ├── step1_live_uia_smoke.rs    # Live Windows UIA smoke test & benchmark (Bước 1)
│   │       ├── step2_hybrid_control.rs    # Live Win32 Hybrid Control & Verification test (Bước 2A)
│   │       ├── step2_multicursor_hub.rs   # Multi-Cursor Hub, Lease, Overlay & RTT benchmark (Bước 2B)
│   │       └── step5_demo_benchmark.rs    # Benchmark tổng hợp 6 nhóm chỉ số & safety suite (Bước 5)
│   ├── linux/                             # Adapter Linux (lộ trình mở rộng)
│   ├── macos/                             # Adapter macOS (lộ trình mở rộng)
│   └── ffi/                               # C ABI / FFI layer từ upstream
├── docs/
│   ├── MCP_CLI_GUIDE.md                   # Hướng dẫn cấu hình MCP Server & CLI (Orca, Claude, Cursor, Antigravity)
│   ├── PHASE1_REPORT.md                   # Báo cáo tổng kết Giai đoạn 1 (tiếng Việt)
│   └── phase1-benchmark-results.json      # Dữ liệu Benchmark thực tế đo trên Windows 11
├── probes/                                # Upstream test fixtures cho agent-desktop-windows
├── src/                                   # CLI & MCP Server binary workspace member (`agent-desktop`)
│   ├── cli_args/cu.rs                     # Định nghĩa tham số CLI cho `agent-desktop cu windows/snapshot/act/hub`
│   ├── dispatch/cu.rs                     # Bộ điều phối in-process cho lệnh `agent-desktop cu`
│   ├── mcp/phase1_tools.rs                # 4 MCP tools in-process (`cu_list_windows`, `cu_structured_snapshot`, `cu_hybrid_act`, `cu_multicursor_hub`)
│   └── tests/
│       ├── phase2_cli_wiring.rs           # Integration tests cho 4 lệnh CLI `agent-desktop cu`
│       └── phase2_mcp_wiring.rs           # Integration tests cho 4 MCP tools `cu_*`
├── LICENSE                                # Apache-2.0
├── NOTICE                                 # Ghi nhận bản quyền upstream vercel-labs/agent-desktop v1.4.0
└── Cargo.toml                             # Rust workspace (edition 2024)
```

---

## Hướng dẫn build & kiểm thử (Windows)

### Yêu cầu môi trường
- Rust `stable` (`>= 1.89`, đã kiểm chứng trên `rustc 1.100.1` / `cargo 1.100.1`), target `x86_64-pc-windows-msvc`
- Visual Studio / Build Tools với MSVC C++ và Windows 10/11 SDK

### Lệnh chạy Demo trực quan 3 con trỏ màu song song
```powershell
# Mở 3 cửa sổ Win32 thật + 3 con trỏ ảo màu có nhãn (Agent-Alpha, Agent-Beta, Agent-Gamma)
cargo run -p agent-desktop-windows --example step5_multicursor_demo

# Tùy chọn chạy nhanh cho kiểm thử tự động
cargo run -p agent-desktop-windows --example step5_multicursor_demo -- --fast
```

### Lệnh kiểm tra và chạy kiểm thử
```powershell
cargo check -p agent-desktop-core -p agent-desktop-windows --examples --tests
cargo clippy -p agent-desktop-core -p agent-desktop-windows --lib
cargo test -p agent-desktop-core
cargo test -p agent-desktop-windows --test step1_live_uia_smoke --test step2_hybrid_control --test step2_multicursor_hub --test step5_demo_benchmark -- --nocapture
```

---

## Kết quả kiểm thử & đo đạc thực tế (Windows 11, Rust `1.100.1`)

### Bước 1 — UI Extraction & Incremental Diff
- **`cargo test -p agent-desktop-windows --test step1_live_uia_smoke -- --nocapture`:** **1 / 1 PASSED**:
  - Cửa sổ Win32 live (`3 regions`, `11 controls`, `thin_tree = false`) đi qua `walk_uia_subtree` (`CacheRequest` + early pruning) + `extract_structured_snapshot` + `IncrementalDiffEngine`.
  - Thời gian trích xuất `extract_ms` (5 lượt liên tiếp): **min `5.68 ms`**, **median `9.94–14.41 ms`**, **max `23.12 ms`**.
  - **Incremental Diff (cửa sổ không đổi):** `3,392 B` → `188 B` (**giảm `94.5%` kích thước payload JSON**).
  - **Incremental Diff (thay đổi 1/6 vùng trong unit test workspace):** giảm **> 40%** kích thước payload JSON.

### Bước 4 — Hợp nhất Hybrid Control & Multi-Cursor trên `main`
- **`cargo check -p agent-desktop-core -p agent-desktop-windows`:** **PASS** (`0 errors`).
- **`cargo test -p agent-desktop-core`:** **2,099 / 2,099 PASSED** + **2 / 2 doc-tests PASSED** (`0 failed`, bao gồm đầy đủ unit tests của `snapshot`, `control`, `multi_agent`).
- **Nhánh A — `feat/step2-hybrid-control` (`step2_hybrid_control` — 1 / 1 PASSED):**
  - Thực thi headless trực tiếp trên Win32 live controls (`Invoke`, `SetValue`, `Toggle`): **`act` ~`0.38–0.56 ms`** (`< 0.5 ms` ở `Toggle`), **`total` `4.0–6.5 ms`** (`4.21–5.60 ms` trên `main`), `probes = 1`, trạng thái **`DeliveredVerified`**.
  - Kiểm chứng đầy đủ Stale-Ref detection và Policy Guard (chặn fallback vật lý khi không bật quyền).
- **Nhánh B — `feat/step2-multicursor-overlay` (`step2_multicursor_hub` — 6 / 6 PASSED):**
  - **3 agent song song trên 3 `HWND` khác nhau:** tự động cấp 3 màu tương phản riêng biệt (`#2563EB`, `#EA580C`, `#7C3AED`), giữ đồng thời 3 Per-Window Leases qua `Barrier` và hiển thị trên 1 cửa sổ Win32 Click-Through Overlay.
  - **Tranh chấp cùng 1 `HWND` & Physical Input Mutex:** trả `WindowBusy { holder_agent_id }` và `PhysicalInputBusy { holder_agent_id }` khi quá timeout; FIFO waiter nhận lease ngay khi holder nhả (~`60.4 ms`); background TTL reaper tự dọn con trỏ ma và giải phóng lease mồ côi.
  - **Named Pipe Hub `UpdateCursor` RTT (200 vòng lặp):** **p50 `68–101 µs`** (`min 40–45 µs`, `avg 76–85 µs`, `p95 181–240 µs`).
  - **Multi-Cursor Overlay Rendering:** vẽ đồng thời 3 con trỏ màu + pill badge tên agent có edge-clamping, click ripple, typing indicator và idle fade-out vào premultiplied BGRA surface (`522x168`, `5,409` non-transparent pixels) trên dual-monitor Virtual Screen (`3840x1080` / `3456x1080`).

### Bước 5 — Benchmark tổng hợp & Đối chiếu Vision (Hoàn tất Giai đoạn 1)
Xem phân tích chi tiết tại **[`docs/PHASE1_REPORT.md`](docs/PHASE1_REPORT.md)** và dữ liệu gốc tại **[`docs/phase1-benchmark-results.json`](docs/phase1-benchmark-results.json)**.

| Nhóm chỉ số (`step5_demo_benchmark`, Windows 11 `1920x1080`) | Kết quả thực tế | Đối chiếu / Ghi chú |
| :--- | :--- | :--- |
| **Observe Latency (P50 / P95)** | UIA `CacheRequest`: **`16.82 ms` / `51.08 ms`** | Local Screenshot PNG: `260.91 ms` / `321.95 ms` (**nhanh hơn `15.51x`** cục bộ; VLM tham chiếu `500–3,000 ms`) |
| **Act + Verify Lớp 1 (P50)** | `Invoke`: **`0.47 ms`** (tot `5.24 ms`) \| `SetValue`: **`0.46 ms`** (tot `4.30 ms`) \| `Toggle`: **`0.53 ms`** (tot `5.62 ms`) | Thực thi headless không chiếm chuột/focus |
| **Parallel Speedup (3 cửa sổ)** | Tuần tự `178.11 ms` → Song song **`132.75 ms`** (**`1.34x`**) | 3 agent chạy đồng thời qua `MultiCursorHub` + Per-Window Lease |
| **Payload / Token Footprint** | Full JSON **`3,035 B`** \| Delta đổi 1 control **`934 B`** \| Delta không đổi **`190 B`** | Giảm **`93.74%`** vs Full JSON và **`99.94%`** vs Screenshot PNG (`334,932 B` / Base64 `446,576 B`) |
| **Hub IPC & Overlay Overhead** | Pipe `UpdateCursor` RTT P50 **`39.1 µs`** (P95 `40.9 µs`) \| Render 3 con trỏ P50 **`1.58 ms`** | Premultiplied BGRA `896x158` (`7,436` px) trên `3840x1080` Virtual Screen |
| **Safety & Reliability** | `DeliveredVerified`: **`135 / 135 (100.0%)`** | Chặn đúng `StaleRef` (`2/2`), `PolicyDenied` (`4/4`), `WindowBusy` (`1/1`) + FIFO handover |

---

## Phase 3 — Tối ưu Hiệu năng & Benchmark Đa luồng (`Before 117e0fb` vs `After 655f872`)

Nhánh `feat/phase3-perf-and-parallel-benchmark` hoàn tất hợp nhất tối ưu Windows UIA (`BulkUiaTreeSource`, per-HWND `WindowActionMutex`, `with_fast_hwnd_connection` `80 ms` loại bỏ spike `+2,000 ms`, `list_windows_live` PID cache), MCP Worker Pool + chuẩn hóa `SCREAMING_SNAKE_CASE` & `TIMEOUT` (`disposition = not_delivered/safe`), `S4` TTL `30,000 ms`, và `--release` LTO (`opt-level = 3`), được đo đối chiếu trên cùng **Multi-TID STA fixture** (`DistinctTIDs == N`, `20` vòng + `3` warmup) và **Windows 11 WinUI3 `Notepad.exe`** thật (`SW_SHOWNOACTIVATE`, `allow_physical_fallback = false`, `0` rò rỉ PID):

| Hạng mục Benchmark | Before (`117e0fb`) | After (`655f872`) | Mức cải thiện |
| :--- | ---: | ---: | ---: |
| **Warm MCP `set_value` (`S5`, N=1)** | 306.29 ms | **4.78 ms** | **`64.08x`** |
| **Warm MCP 5-Op Cycle (`S5`, N=4)** | 2597.90 ms (1.49 cyc/s) | **358.43 ms (10.65 cyc/s)** | **`7.25x`** |
| **Cold CLI `set_value` (`S5`, N=1 / N=8)** | 333.52 / 1257.09 ms | **73.74 / 103.86 ms** | **`4.52x` / `12.10x`** |
| **Parallel Layer-1 Act (`S2`, N=2 / N=4)** | 142.1 / 224.6 ops/s | **242.4 (2.07x) / 273.6 (2.34x) ops/s** | **`2.34x` Multi-TID** |
| **Mixed + Hub IPC (`S4`, N=4 / N=8)** | 135 / 115 msg/s | **177 / 151 msg/s (`ipc_errors = 0`, `verified = true`)** | **Zero IPC loss** |
| **Win11 Notepad 1-Tab Snapshot (MCP Full / Delta)** | 401.15 / 426.19 ms | **59.42 / 56.45 ms** | **`6.75x` / `7.55x`** |
| **Win11 Notepad `cu_hybrid_act` (`N=4`)** | 914.22 ms (4.31 ops/s) | **16.46 ms (222.35 ops/s)** | **`55.53x`** |
| **`list_windows_live` (`cu windows` N=1/4, MCP N=1)** | 148.38 / 154.74 / 148.24 ms | **47.51 / 55.60 / 8.32 ms** | **SLA `< 150/165 ms`** |
| **`SCALE-NO-HOL` (`W1` held vs `W2..W4` `< 400 ms`)** | Chặn chéo khi giữ global lock | **`3/3` MCP (max 45.30 ms), `3/3` CLI (max 183.24 ms), `3/3` Mixed (max 216.56 ms)** | **PASS 100%** |

- **Báo cáo & Dữ liệu JSON chi tiết:** [`docs/PHASE3_PARALLEL_BENCHMARK_REPORT.md`](docs/PHASE3_PARALLEL_BENCHMARK_REPORT.md) | [`docs/phase3-parallel-benchmark-results.json`](docs/phase3-parallel-benchmark-results.json)

![Phase 3 Latency Before vs After](docs/assets/phase3-latency-before-after.png)
![Phase 3 Parallel Scaling](docs/assets/phase3-parallel-scaling.png)
![Phase 3 Parallel Execution Verification](docs/assets/phase3-parallel-verification.png)

---

## Tiến độ Dự án

| Giai đoạn / Bước | Hạng mục | Trạng thái |
| :--- | :--- | :--- |
| **Giai đoạn 1 — Bước 1** | Nghiên cứu & chốt kiến trúc trích xuất UI có cấu trúc (UIA, `CacheRequest`, pruning, `regions`/`controls`, incremental diff, `thin_tree`) | Hoàn thành |
| **Giai đoạn 1 — Bước 2** | Nghiên cứu & chốt kiến trúc thực thi Hybrid Dual-Layer & Multi-Cursor song song (Named Pipe Hub, Overlay, Per-Window Lease, Short Physical Mutex) | Hoàn thành |
| **Giai đoạn 1 — Bước 3** | Kế thừa `vercel-labs/agent-desktop v1.4.0` (`feat/vendor-agent-desktop`) và triển khai lõi Bước 1 (`feat/step1-ui-regions-diff`) | Hoàn thành (đã merge vào `main`) |
| **Giai đoạn 1 — Bước 4** | Triển khai & hợp nhất tầng thực thi Bước 2 (`feat/step2-hybrid-control` & `feat/step2-multicursor-overlay`: Hybrid Dual-Layer, Named Pipe Hub, Win32 Multi-Cursor Overlay, Per-Window Lease & Short Physical Mutex) | Hoàn thành (đã merge vào `main`) |
| **Giai đoạn 1 — Bước 5** | Tích hợp end-to-end, demo đa agent song song 3 con trỏ màu, benchmark tổng hợp 6 nhóm chỉ số & Báo cáo Giai đoạn 1 (`feat/step5-demo-benchmark`) | Hoàn thành (đã merge vào `main`) |
| **Giai đoạn 2 — Phase 2A** | Đấu nối MCP Server (`cu_list_windows`, `cu_structured_snapshot`, `cu_hybrid_act`, `cu_multicursor_hub`), CLI (`agent-desktop cu windows/snapshot/act/hub`), hướng dẫn `docs/MCP_CLI_GUIDE.md` & kiểm thử tích hợp (`feat/phase2-mcp-cli-integration`) | Hoàn thành (chờ duyệt merge) |
| **Giai đoạn 3 — Optimization & Parallel Bench** | Tối ưu UIA/MCP/CLI (`BulkUiaTreeSource`, per-HWND `WindowActionMutex`, `with_fast_hwnd_connection` 80ms, PID cache, `SCREAMING_SNAKE_CASE`), đo Multi-TID Before vs After S1–S5 + Win11 `Notepad.exe` & 3 ảnh kiểm chứng (`feat/phase3-perf-and-parallel-benchmark`) | Hoàn thành (chờ Dual QA Gate Wave 4) |

---

## Giấy phép

Dự án phát hành theo giấy phép **Apache-2.0**, bảo toàn đầy đủ bản quyền và thông báo ghi nhận từ `vercel-labs/agent-desktop`.
