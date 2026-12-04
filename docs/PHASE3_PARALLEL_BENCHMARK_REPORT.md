# Phase 3 — Báo cáo Tối ưu Hiệu năng & Benchmark Đa luồng (Before vs After)

## 1. Tổng quan & Môi trường Đo kiểm

- **Mục tiêu:** Hợp nhất các nhánh tối ưu Phase 3 (`Opt-Windows` + `BulkUiaTreeSource`, `Opt-CLI-Build`, `Opt-MCP`), khắc phục các điểm nghẽn song song thực tế (`FIRST_TOUCH` / `ElementFromHandle` 2,000 ms stall, cache process theo PID trong `list_windows_live`, chuẩn hóa mã lỗi MCP sang `SCREAMING_SNAKE_CASE`, chuẩn hóa hợp đồng `TIMEOUT` + `disposition = {"delivery": "not_delivered", "retry": "safe"}` cho mutex/lease contention và pre-delivery errors, TTL lease `30,000 ms` cho workload nặng `S4 N=8`), và kiểm chứng toàn diện **Before (`117e0fb`)** vs **After (`655f872`)** trên cùng **Multi-TID STA fixture** (`DistinctTIDs == N`) lẫn **Windows 11 WinUI3 `Notepad.exe`** thật.
- **Nhánh tích hợp:** `feat/phase3-perf-and-parallel-benchmark`
- **Baseline (Before):** `117e0fb` (`117e0fb028b9c057ff01cb4f4b7a5a6a89fbdecb`; harness Multi-TID `DistinctTIDs == N` dựng trên `98a5553`)
- **Phase 3 Integrated (After):** `655f872` (`655f872de4ae2496f09a141c48fc04023ead5fb1`)
- **Hệ điều hành / CPU:** Microsoft Windows 11 Home Single Language (10.0.26300, Build 26300) | 12th Gen Intel(R) Core(TM) i5-1240P (12C/16T)
- **Ứng dụng thật:** Microsoft.WindowsNotepad 11.2609.11.0 (WinUI3 + RichEditBox)
- **Binary Release (`opt-level = 3`, LTO, strip):** Before `4,609,024` bytes -> After `6,441,472` bytes
- **Cấu hình đo:** `100% Headless` (`SW_SHOWNOACTIVATE`, `allow_physical_fallback = false`, tuần tự tránh nhiễu CPU); `S1–S5`: `20` vòng đo + `3` warmup (`N = 1, 2, 4, 8`); `Win11 Notepad`: `10` vòng đo + `2` warmup (`N = 1, 2, 4`).

### SHA-256 Artifacts Kiểm chứng

| Artifact | Kích thước (bytes) | SHA-256 |
| :--- | ---: | :--- |
| [`phase3-parallel-benchmark-results.json`](phase3-parallel-benchmark-results.json) | 399,572 | `09cb0b052efff84bdd3cffe355f2efd6712b025ddedbcd154b5d5b78dd5e9c80` |
| [`assets/phase3-latency-before-after.png`](assets/phase3-latency-before-after.png) | 351,934 | `0f92335329c0d2630c1aa2b01f81b37ae07ad650421dd60d03451dc237f36b76` |
| [`assets/phase3-parallel-scaling.png`](assets/phase3-parallel-scaling.png) | 476,194 | `798bd5d5d52197734702850afa14c0aee8e701644ef5e4bafb2f6babd39d06c6` |
| [`assets/phase3-parallel-verification.png`](assets/phase3-parallel-verification.png) | 506,978 | `ee3a216c0892343c7c6967ab300e429bfc63fa34878ba1923c3f4e6c91037aa6` |

## 2. Các Cải tiến Kiến trúc Đã Tích hợp & Vá lỗi

1. **`BulkUiaTreeSource` (Single-RPC Cache Walk):** Gom thu thập thuộc tính cây UIA qua `FindAllBuildCache` + fallback đệ quy có kiểm soát, giúp giảm mạnh thời gian snapshot cây UIA phức tạp trên WinUI3 `Notepad.exe`.
2. **Loại bỏ nghẽn Global Action Lock (`WindowActionMutex` + `PhysicalInputMutex`):** Chuyển từ mutex toàn cục sang khóa theo từng `HWND` (`Local\computer-use-hwnd-<hwnd>`) để các hành động semantic Layer-1 trên các cửa sổ độc lập chạy song song thực sự, chỉ tuần tự hóa khi cùng `HWND` hoặc khi thật sự fallback vật lý.
3. **`ThreadUiaContext::with_fast_hwnd_connection` (Khắc phục spike +2,000 ms trên CLI lạnh):** Thực nghiệm cô lập cho thấy khi `N >= 2` tiến trình CLI lạnh khởi chạy đồng thời, `GetRootElement()` chỉ tốn ~12 ms nhưng `IUIAutomation::ElementFromHandle` / `ElementFromHandleBuildCache` chạm ngưỡng `ConnectionTimeout = 2,000 ms` bên trong UIA Core rồi mới trả `S_OK`. Bao bọc các lệnh gọi `ElementFromHandle*` sau khi `window_is_pumping` đã xác nhận cửa sổ sống bằng RAII guard `80 ms` (khôi phục `2,000 ms` ngay khi drop) và giới hạn one-shot `FIRST_TOUCH` (`80/120 ms`), loại bỏ hoàn toàn spike +2,000 ms giúp `cli_wave` đạt `3/3 < 400 ms`.
4. **`list_windows_live` PID Process-Info Cache + `QueryFullProcessImageNameW`:** Cache thông tin process/identity theo `pid` trong mỗi lượt liệt kê cửa sổ và ưu tiên `QueryFullProcessImageNameW` thay vì lặp `ToolHelp32`, đưa `cu windows` xuống `47.51–55.60 ms` và `cu_list_windows` xuống `8.32–21.36 ms`.
5. **MCP Worker Pool, `try_connect_fast` (Named Pipe Hub) & Hợp đồng Lỗi Thống nhất:** Bất đồng bộ hóa phục vụ MCP stdio, bỏ qua kết nối hub không tồn tại dưới sub-millisecond, chuẩn hóa toàn bộ mã lỗi MCP sang `SCREAMING_SNAKE_CASE` (`TIMEOUT`, `STALE_REF`, `WINDOW_NOT_FOUND`, `FOCUS_MISMATCH`, ...), ánh xạ `LeaseError::{WindowBusy, PhysicalInputBusy}` sang `TIMEOUT` kèm `disposition = {"delivery": "not_delivered", "retry": "safe"}` đồng bộ ở cả CLI (`WindowActionMutex` / pre-delivery paths) lẫn MCP (`err_envelope` & `adapter_err_envelope`).
6. **Multi-TID STA Benchmark Fixture (`DistinctTIDs == N`) & TTL 30s cho `S4`:** Mỗi `FixtureWindow` chạy trên một STA thread riêng biệt (`COINIT_APARTMENTTHREADED` + `GetMessageW` pump), loại bỏ sai lệch đo song song khi nhiều `HWND` dùng chung 1 UI thread, và nâng `window_ttl` trong `S4` lên `30,000 ms` để không rớt lease khi bulk walk `N = 8` (`ipc_error_count = 0`, `profile_integrity_verified = true`).

## 3. Biểu đồ & Ảnh Kiểm chứng Trực quan

### Độ trễ Before vs After (Snapshots & Layer-1 Act)
![Phase 3 Latency Before vs After](assets/phase3-latency-before-after.png)

### Khả năng Mở rộng Song song N = 1, 2, 4, 8
![Phase 3 Parallel Scaling](assets/phase3-parallel-scaling.png)

### Ảnh Kiểm chứng Chạy Song song 4 Cửa sổ Cô lập (`PrintWindow`)
![Phase 3 Parallel Execution Verification](assets/phase3-parallel-verification.png)

## 4. Kết quả Đối chiếu S1–S4 (Multi-TID STA Fixture, N = 1, 2, 4, 8)

### 4.1 S1 — Multi-Window Parallel Observe (`DistinctTIDs == N`, `cleanup_verified = true`)

| Profile & Mode | N | DistinctTIDs | Before P50 (ms) | Before P95 (ms) | After P50 (ms) | After P95 (ms) | Tốc độ P50 | Before Tput (snap/s) | After Tput (snap/s) | Delta Reduction |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| Light Full (~24 ctrls) | 1 | 1 | 40.44 | 46.66 | 39.08 | 43.72 | **1.03x** | 23.9 | 25.1 | 0% (Full) |
| Light Full (~24 ctrls) | 2 | 2 | 83.11 | 97.03 | 59.69 | 69.77 | **1.39x** | 24.9 | 32.6 | 0% (Full) |
| Light Full (~24 ctrls) | 4 | 4 | 199.69 | 247.44 | 176.44 | 287.51 | **1.13x** | 19.3 | 20.9 | 0% (Full) |
| Light Full (~24 ctrls) | 8 | 8 | 339.62 | 397.56 | 288.13 | 479.74 | **1.18x** | 22.4 | 24.1 | 0% (Full) |
| Light Delta (~24 ctrls) | 1 | 1 | 40.28 | 49.92 | 37.58 | 40.59 | **1.07x** | 24.1 | 26.3 | unch=97.3%, chg=89.5% |
| Light Delta (~24 ctrls) | 2 | 2 | 94.77 | 116.82 | 69.75 | 91.82 | **1.36x** | 20.8 | 27.0 | unch=97.3%, chg=89.5% |
| Light Delta (~24 ctrls) | 4 | 4 | 187.89 | 223.96 | 137.56 | 160.68 | **1.37x** | 20.9 | 28.4 | unch=97.3%, chg=89.5% |
| Light Delta (~24 ctrls) | 8 | 8 | 333.58 | 401.38 | 309.07 | 439.63 | **1.08x** | 22.6 | 23.9 | unch=97.3%, chg=89.6% |
| Heavy Full (~304 ctrls) | 1 | 1 | 456.48 | 644.82 | 378.26 | 420.21 | **1.21x** | 2.1 | 2.6 | 0% (Full) |
| Heavy Full (~304 ctrls) | 2 | 2 | 580.77 | 639.02 | 909.94 | 961.35 | **0.64x** | 3.4 | 2.2 | 0% (Full) |
| Heavy Full (~304 ctrls) | 4 | 4 | 1107.30 | 1249.78 | 2647.02 | 3779.82 | **0.42x** | 3.5 | 1.4 | 0% (Full) |
| Heavy Full (~304 ctrls) | 8 | 8 | 3593.73 | 4728.20 | 2748.17 | 3236.61 | **1.31x** | 2.1 | 2.8 | 0% (Full) |
| Heavy Delta (~304 ctrls) | 1 | 1 | 368.63 | 417.22 | 508.82 | 591.11 | **0.72x** | 2.7 | 1.9 | unch=99.7%, chg=98.7% |
| Heavy Delta (~304 ctrls) | 2 | 2 | 586.85 | 636.63 | 923.20 | 1365.34 | **0.64x** | 3.4 | 1.9 | unch=99.7%, chg=98.7% |
| Heavy Delta (~304 ctrls) | 4 | 4 | 1181.92 | 1632.55 | 2679.68 | 3852.49 | **0.44x** | 3.1 | 1.4 | unch=99.7%, chg=98.7% |
| Heavy Delta (~304 ctrls) | 8 | 8 | 3411.72 | 4720.09 | 4109.03 | 6560.44 | **0.83x** | 2.3 | 1.8 | unch=99.7%, chg=98.7% |

> **Ghi chú kỹ thuật S1 Heavy Win32 vs WinUI3:** Trên cây Win32 GDI truyền thống có ~304 controls mật độ cao, `BulkUiaTreeSource` cải thiện rõ ở `N=1` (456.48 -> 378.26 ms, `1.21x`) và `N=8` (3593.73 -> 2748.17 ms, `1.31x`); ở `N=2/4` heavy (`2–4` client đồng thời walk sâu 304 Win32 child HWND), `FindAllBuildCache(Subtree)` trong UIA Core nội bộ khóa provider lâu hơn walk nông ở một số điểm giữa. Ngược lại, trên UI XAML hiện đại (**WinUI3 Windows 11 Notepad**, Mục 6), `BulkUiaTreeSource` rút ngắn độ trễ tới **`6.75x`** (401.15 -> 59.42 ms).

### 4.2 S2 — Parallel Layer-1 Headless Act (`SetValue` / `Invoke` / `Toggle`, `DistinctTIDs == N`, `mouse_moved = false`)

| N | DistinctTIDs | Before Total P50 (ms) | After Total P50 (ms) | Tốc độ P50 | Before P95 (ms) | After P95 (ms) | Before Tput (ops/s) | After Tput (ops/s) | Speedup `S(N)` After | Verified (%) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 7.66 | 6.52 | **1.17x** | 17.73 | 19.81 | 115.7 (1.00x) | **117.1** | **1.00x** | 100.0% |
| 2 | 2 | 10.70 | 7.35 | **1.46x** | 32.17 | 14.67 | 142.1 (1.23x) | **242.4** | **2.07x** | 100.0% |
| 4 | 4 | 15.89 | 13.66 | **1.16x** | 26.71 | 23.82 | 224.6 (1.94x) | **273.6** | **2.34x** | 100.0% |
| 8 | 8 | 31.91 | 41.41 | **0.77x** | 54.27 | 93.29 | 234.6 (2.03x) | **160.3** | **1.37x** | 100.0% |

### 4.3 S3 — Same-Window Contention & StaleRef Safety (`HWND_1`, N = 2, 4, 8)

| N | Before Wait P50 (ms) | After Wait P50 (ms) | After Wait P95 (ms) | `WindowBusy` Blocked | `StaleRef` Caught | Panics / Corrupt / Misfire | Recovery & Cleanup |
| ---: | ---: | ---: | ---: | :--- | :--- | :--- | :--- |
| 2 | 3.81 | 3.42 | 10.37 | `1/1` | `6/6 (100.0%)` | `0 / 0 / 0` | `True / True` |
| 4 | 15.08 | 17.54 | 52.00 | `3/3` | `12/12 (100.0%)` | `0 / 0 / 0` | `True / True` |
| 8 | 62.00 | 43.93 | 110.79 | `7/7` | `24/24 (100.0%)` | `0 / 0 / 0` | `True / True` |

### 4.4 S4 — Mixed Parallel Workload + MultiCursorHub IPC Burst (`DistinctTIDs == N`, `window_ttl = 30,000 ms`)

| N | DistinctTIDs | Before IPC RTT P50 (us) | After IPC RTT P50 (us) | After UpdateCursor P50 (us) | Before Msg Rate | After Msg Rate | Before L1 Act P50 (ms) | After L1 Act P50 (ms) | IPC Errors | Profile Verified | Overwrites / Cross-Block |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| 4 | 4 | 42.4 | **34.1** | 34.2 | 135 msg/s | **177 msg/s** | 16.58 | **13.69** | `0` | `True` | `0 / False` |
| 8 | 8 | 51.5 | **40.9** | 42.9 | 115 msg/s | **151 msg/s** | 38.60 | **31.40** | `0` | `True` | `0 / False` |

## 5. Kết quả Đối chiếu S5 Across Interfaces (Direct Rust vs Warm MCP vs Cold CLI, Multi-TID N = 1, 2, 4, 8)

Mỗi chu kỳ S5 gồm 5 thao tác nối tiếp: `Snapshot Full` -> `SetValue` -> `Invoke` -> `Toggle` -> `Incremental Delta`, chạy đồng thời trên `N` cửa sổ STA độc lập (`DistinctTIDs == N`).

| Interface | N | DistinctTIDs | Before `SetValue` P50 (ms) | After `SetValue` P50 (ms) | Before 5-Op Cycle P50 (ms) | After 5-Op Cycle P50 (ms) | Tốc độ Cycle P50 | Before Tput (cyc/s) | After Tput (cyc/s) | Errors |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Direct Rust Executor | 1 | 1 | 3.58 | **2.71** | 109.29 | **90.65** | **1.21x** | 9.06 (1.00x) | **10.96 (1.00x)** | `0` |
| Direct Rust Executor | 2 | 2 | 7.98 | **4.95** | 298.09 | **187.19** | **1.59x** | 6.81 (0.75x) | **9.65 (0.88x)** | `0` |
| Direct Rust Executor | 4 | 4 | 15.40 | **10.37** | 596.99 | **399.16** | **1.50x** | 5.61 (0.62x) | **9.72 (0.89x)** | `0` |
| Direct Rust Executor | 8 | 8 | 54.02 | **18.55** | 1404.32 | **812.37** | **1.73x** | 5.54 (0.61x) | **9.51 (0.87x)** | `0` |
| Warm MCP (`stdio`) | 1 | 1 | 306.29 | **4.78** | 1543.22 | **142.45** | **10.83x** | 0.64 (1.00x) | **5.83 (1.00x)** | `0` |
| Warm MCP (`stdio`) | 2 | 2 | 397.78 | **4.80** | 1951.50 | **217.43** | **8.98x** | 1.03 (1.61x) | **7.75 (1.33x)** | `0` |
| Warm MCP (`stdio`) | 4 | 4 | 536.60 | **7.02** | 2597.90 | **358.43** | **7.25x** | 1.49 (2.33x) | **10.65 (1.83x)** | `0` |
| Warm MCP (`stdio`) | 8 | 8 | 986.17 | **14.35** | 4373.77 | **787.32** | **5.56x** | 1.72 (2.69x) | **10.01 (1.72x)** | `0` |
| Cold CLI (`agent-desktop cu`) | 1 | 1 | 333.52 | **73.74** | 1671.83 | **510.01** | **3.28x** | 0.61 (1.00x) | **1.91 (1.00x)** | `0` |
| Cold CLI (`agent-desktop cu`) | 2 | 2 | 470.60 | **79.66** | 2071.09 | **633.32** | **3.27x** | 0.92 (1.51x) | **2.96 (1.55x)** | `0` |
| Cold CLI (`agent-desktop cu`) | 4 | 4 | 556.30 | **101.22** | 3209.27 | **929.67** | **3.45x** | 1.00 (1.64x) | **3.12 (1.63x)** | `0` |
| Cold CLI (`agent-desktop cu`) | 8 | 8 | 1257.09 | **103.86** | 6303.56 | **1276.63** | **4.94x** | 0.99 (1.62x) | **2.10 (1.10x)** | `0` |

## 6. Kiểm chứng Ứng dụng Thật Windows 11 WinUI3 `Notepad.exe` & `SCALE-NO-HOL`

### 6.1 So sánh độ trễ Snapshot theo độ phức tạp cây UI (`N = 1`, `SW_SHOWNOACTIVATE`, Tier 1 đối chiếu `tier1_win32_fixture_sta`)

| Tier / Ứng dụng | Nodes / Ctrls | Giao diện | Before P50 / P95 (ms) | After P50 / P95 (ms) | Tốc độ P50 | Wire Bytes Before -> After |
| :--- | :--- | :--- | ---: | ---: | ---: | :--- |
| Tier 1 — STA Win32 Fixture | 11 / 8 | MCP Full | 71.21 / 117.45 | **16.03 / 20.20** | **4.44x** | `7,361` -> `7,149` |
| Tier 1 — STA Win32 Fixture | 11 / 8 | MCP Delta | 67.68 / 97.17 | **14.39 / 17.38** | **4.70x** | `1,691` -> `1,707` |
| Tier 1 — STA Win32 Fixture | 11 / 8 | CLI Full | 216.07 / 271.57 | **127.33 / 138.76** | **1.70x** | `3,055` -> `2,941` |
| Tier 1 — STA Win32 Fixture | 11 / 8 | CLI Delta | 218.96 / 369.74 | **96.67 / 101.78** | **2.26x** | `201` -> `200` |
| Tier 2 — WinUI3 Notepad (1 Tab) | 68 / 26 | MCP Full | 401.15 / 872.18 | **59.42 / 69.35** | **6.75x** | `23,483` -> `23,457` |
| Tier 2 — WinUI3 Notepad (1 Tab) | 68 / 26 | MCP Delta | 426.19 / 875.70 | **56.45 / 79.69** | **7.55x** | `1,725` -> `1,703` |
| Tier 2 — WinUI3 Notepad (1 Tab) | 68 / 26 | CLI Full | 801.77 / 1165.98 | **166.46 / 184.17** | **4.82x** | `11,123` -> `11,102` |
| Tier 2 — WinUI3 Notepad (1 Tab) | 68 / 26 | CLI Delta | 784.75 / 1317.89 | **148.31 / 158.25** | **5.29x** | `202` -> `203` |
| Tier 3 — WinUI3 Notepad (13 Tabs + Settings) | 101 / 23 | MCP Full | 873.83 / 1078.46 | **51.07 / 64.60** | **17.11x** | `27,143` -> `27,103` |
| Tier 3 — WinUI3 Notepad (13 Tabs + Settings) | 101 / 23 | MCP Delta | 395.95 / 1084.59 | **49.96 / 60.21** | **7.93x** | `1,733` -> `1,709` |
| Tier 3 — WinUI3 Notepad (13 Tabs + Settings) | 101 / 23 | CLI Full | 1265.24 / 1535.92 | **153.37 / 187.70** | **8.25x** | `13,086` -> `13,130` |
| Tier 3 — WinUI3 Notepad (13 Tabs + Settings) | 101 / 23 | CLI Delta | 717.73 / 1287.61 | **129.82 / 149.85** | **5.53x** | `203` -> `201` |

### 6.2 Ma trận Song song Real-App `Notepad.exe` (`N = 1, 2, 4`, `DistinctTIDs == 4`) & SLA `list_windows_live`

| Interface & Operation | N | Before P50 / P95 (ms) | After P50 / P95 (ms) | Tốc độ P50 | Before Ops/s | After Ops/s | Speedup | Errors |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| MCP `cu_list_windows` | 1 | 148.24 / 234.10 | **8.32 / 12.78** | **17.82x** | 7.15 | **118.25** | 1.00x | `0` |
| MCP `cu_list_windows` | 2 | 211.82 / 254.93 | **10.36 / 12.27** | **20.44x** | 9.55 | **177.73** | 1.50x | `0` |
| MCP `cu_list_windows` | 4 | 254.60 / 285.25 | **21.36 / 25.70** | **11.92x** | 15.45 | **177.51** | 1.50x | `0` |
| MCP `cu_structured_snapshot` (Full) | 1 | 561.57 / 1234.24 | **105.55 / 140.69** | **5.32x** | 1.79 | **9.76** | 1.00x | `0` |
| MCP `cu_structured_snapshot` (Full) | 2 | 701.48 / 897.33 | **100.48 / 128.00** | **6.98x** | 3.20 | **19.76** | 2.02x | `0` |
| MCP `cu_structured_snapshot` (Full) | 4 | 751.98 / 987.48 | **163.17 / 205.04** | **4.61x** | 5.30 | **24.01** | 2.46x | `0` |
| MCP `cu_structured_snapshot` (Delta) | 1 | 490.62 / 972.50 | **43.78 / 63.55** | **11.21x** | 2.35 | **24.40** | 1.00x | `0` |
| MCP `cu_structured_snapshot` (Delta) | 2 | 736.11 / 1387.08 | **91.56 / 111.92** | **8.04x** | 2.76 | **21.74** | 0.89x | `0` |
| MCP `cu_structured_snapshot` (Delta) | 4 | 672.75 / 741.87 | **167.81 / 214.41** | **4.01x** | 5.95 | **23.64** | 0.97x | `0` |
| MCP `cu_hybrid_act` (`set_value`) | 1 | 492.25 / 544.15 | **5.52 / 9.18** | **89.21x** | 2.03 | **177.09** | 1.00x | `0` |
| MCP `cu_hybrid_act` (`set_value`) | 2 | 878.49 / 1298.26 | **8.97 / 10.25** | **97.91x** | 2.77 | **200.94** | 1.14x | `0` |
| MCP `cu_hybrid_act` (`set_value`) | 4 | 914.22 / 1005.41 | **16.46 / 18.57** | **55.53x** | 4.31 | **222.35** | 1.26x | `0` |
| CLI `cu windows` | 1 | 148.38 / 194.36 | **47.51 / 66.10** | **3.12x** | 6.74 | **21.99** | 1.00x | `0` |
| CLI `cu windows` | 2 | 158.79 / 194.10 | **42.95 / 48.02** | **3.70x** | 12.75 | **44.14** | 2.01x | `0` |
| CLI `cu windows` | 4 | 154.74 / 201.79 | **55.60 / 64.08** | **2.78x** | 24.81 | **65.95** | 3.00x | `0` |
| CLI `cu snapshot` (Full) | 1 | 636.11 / 1165.03 | **153.08 / 171.76** | **4.16x** | 1.74 | **6.63** | 1.00x | `0` |
| CLI `cu snapshot` (Full) | 2 | 959.91 / 1132.46 | **210.80 / 233.93** | **4.55x** | 2.16 | **9.18** | 1.39x | `0` |
| CLI `cu snapshot` (Full) | 4 | 1175.82 / 2816.44 | **290.21 / 370.16** | **4.05x** | 1.51 | **13.51** | 2.04x | `0` |
| CLI `cu snapshot --diff` | 1 | 545.10 / 616.95 | **117.21 / 141.15** | **4.65x** | 1.84 | **8.54** | 1.00x | `0` |
| CLI `cu snapshot --diff` | 2 | 832.40 / 989.36 | **157.49 / 171.42** | **5.29x** | 2.50 | **12.63** | 1.48x | `0` |
| CLI `cu snapshot --diff` | 4 | 1134.67 / 2758.20 | **249.43 / 295.96** | **4.55x** | 3.10 | **15.53** | 1.82x | `0` |
| CLI `cu act` (`set-value`) | 1 | 716.86 / 1109.37 | **85.26 / 125.37** | **8.41x** | 1.40 | **11.74** | 1.00x | `0` |
| CLI `cu act` (`set-value`) | 2 | 685.48 / 1371.21 | **91.53 / 113.62** | **7.49x** | 2.20 | **21.72** | 1.85x | `0` |
| CLI `cu act` (`set-value`) | 4 | 1224.07 / 1759.38 | **115.69 / 204.70** | **10.58x** | 2.49 | **20.17** | 1.72x | `0` |

- **Kiểm chứng SLA `list_windows_live` (`< 150/165 ms`):** `cu windows` đạt P50 `47.51 ms` (`N=1`) và `55.60 ms` (`N=4`, max `64.63 ms`), `cu_list_windows` đạt `8.32 ms` (`N=1`) và `21.36 ms` (`N=4`) — đạt xa ngưỡng SLA.

### 6.3 Probe `SCALE-NO-HOL` (Giữ Mutex trên `W1`, Bắn Song song Lên `W2..W4` với `timeout_ms = 400`)

| Wave / Kịch bản | Kết quả `< 400 ms` | Wall Time (ms) | Max RTT (ms) | Chi tiết từng cửa sổ & Hợp đồng `disposition` |
| :--- | :--- | ---: | ---: | :--- |
| Negative control `WindowActionMutex` trên `W1` | Bị chặn đúng (`TIMEOUT`) | - | 227.28 | MCP `TIMEOUT` (120.25 ms, `not_delivered`/`safe`), CLI `TIMEOUT` (227.28 ms, `not_delivered`/`safe`) |
| Negative control MCP in-process `WindowBusy` trên `W1` | Bị chặn đúng (`TIMEOUT`) | - | 152.72 | MCP `TIMEOUT` (`kind = window_busy`, 152.72 ms, `not_delivered`/`safe`) |
| `mcp_wave_W2_W4` (3x MCP song song) | **3/3 PASS** | 45.42 | **45.30** | W2=36.25ms (`delivered_verified`), W3=36.74ms (`delivered_verified`), W4=45.30ms (`delivered_verified`) |
| `cli_wave_W2_W4` (3x Cold CLI song song) | **3/3 PASS** | 185.33 | **183.24** | W2=175.68ms (`delivered_verified`), W3=183.24ms (`delivered_verified`), W4=174.40ms (`delivered_verified`) |
| `mixed_wave_W2_W4` (2x MCP + 1x CLI) | **3/3 PASS** | 217.26 | **216.56** | MCP=37.64ms (`delivered_verified`), CLI=216.56ms (`delivered_verified`), MCP=38.27ms (`delivered_verified`) |
| Post-release recovery trên `W1` | **PASS** | - | 156.06 | MCP `17.06 ms`, CLI `156.06 ms` |

- **`gate_scale_no_hol_passed`:** `true` (`mutex_released_cleanly = true`)

### 6.4 Tổng hợp Safety Guards (`S1 / S2 / S3`), Isolation & Mã lỗi `SCREAMING_SNAKE_CASE`

- **Headless & Isolation:** `mouse_moved = false`, `distinct_hwnds_W1_to_W4 = 4`, `distinct_tids_W1_to_W4 = 4`, `leaked_spawned_notepad_pids_after_cleanup = 0`.
- **Hub Profile Isolation:** `mcp_preserved_all_4_profiles_and_idle = true`, `cli_preserved_profile_and_idle = true`.
- **Same-Window Contention (`N=4` on `W1`):** MCP `mcp_final_value_atomic_intact = true`, CLI `cli_final_value_atomic_intact = true`.
- **StaleRef & Error Normalization:** MCP `mcp_error_codes_screaming_snake_case = true` (bogus ref -> `STALE_REF`, element gone -> `STALE_REF`, bounds shifted -> `STALE_REF`, đều mang `disposition = {"delivery": "not_delivered", "retry": "safe"}`); CLI bounds-shifted -> `STALE_REF` (`delivery = not_delivered`).

## 7. Lệnh Tái lập (Repro Commands)

```powershell
# 1. Build --release & kiểm tra clippy / tests (chạy từ <repo-root>)
cargo clippy -p agent-desktop -p agent-desktop-windows -p agent-desktop-core --all-targets -- -D warnings
cargo test -p agent-desktop
cargo test -p agent-desktop-windows --test step7_phase3_latency_and_locks
cargo build --release
cargo build --release -p agent-desktop-windows --example phase3_parallel_benchmark

# 2. Chạy S1-S4 Multi-TID STA benchmark (headless, 20 vòng + 3 warmup)
.\target\release\examples\phase3_parallel_benchmark.exe --iterations 20 --warmup 3 --json-out out\s1_s4_after.json

# 3. Chạy S5 so sánh Direct Rust / Warm MCP / Cold CLI
py -3 scripts\phase3_mcp_cli_parallel_bench.py --iterations 20 --warmup 3 --n 1,2,4,8 --json-out out\s5_after.json

# 4. Tạo lại 3 ảnh kiểm chứng PNG + capture PrintWindow 4 cửa sổ Win32
py -3 scripts\generate_phase3_visuals.py --before-s14 out\s1_s4_before.json --after-s14 out\s1_s4_after.json --before-s5 out\s5_before.json --after-s5 out\s5_after.json --before-notepad out\notepad_before.json --after-notepad out\notepad_after.json --out-dir docs\assets --capture-verification --bin target\release\agent-desktop.exe
```
