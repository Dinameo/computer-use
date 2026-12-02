# Hướng dẫn sử dụng MCP Server & CLI (`agent-desktop`)

Tài liệu này hướng dẫn cách build binary `agent-desktop.exe`, đấu nối MCP Server (`agent-desktop mcp`) vào các AI client (Orca, Antigravity, Claude Desktop, Cursor), và chạy luồng quan sát – điều khiển – nhiều con trỏ song song trên Windows.

---

## 1. Build Release Binary

Yêu cầu: Windows 10/11 (x64) và Rust toolchain (`cargo`).

```powershell
# Tại thư mục gốc repository computer-use
cargo build --release -p agent-desktop
```

Binary sau khi build nằm tại:

```text
target\release\agent-desktop.exe
```

Kiểm tra nhanh binary:

```powershell
.\target\release\agent-desktop.exe version
```

---

## 2. Các MCP Tools Giai đoạn 1 (`cu_*`)

Khi chạy `agent-desktop.exe mcp`, server phục vụ giao thức **MCP over stdio (JSON-RPC 2.0)** và cung cấp toàn bộ lệnh `desktop_*` kèm 4 tool hiệu năng cao chạy trực tiếp in-process trên Windows UIA:

| Tool | Mô tả | Tham số chính |
|---|---|---|
| `cu_list_windows` | Liệt kê cửa sổ top-level trên Windows (`hwnd`, `title`, `app`, `pid`, `bounds`) | `app?`, `title_contains?`, `timeout_ms?` |
| `cu_structured_snapshot` | UIA `CacheRequest` walk → `StructuredSnapshot` (`regions` + `controls`) + `thin_tree` + `IncrementalDiffEngine` in-memory theo `(agent_id, window_id)` | `window` (bắt buộc), `incremental?` (`true`), `agent_id?`, `max_depth?` (`12`), `max_nodes?`, `reset_baseline?`, `timeout_ms?` |
| `cu_hybrid_act` | Thực thi thao tác qua `HybridExecutor` (Layer 1 semantic UIA / Layer 2 guarded physical) + `StaleRef` validation + Post-Action Verification + tự cập nhật `MultiCursorHub` | `window`, `action` (`invoke`/`set_value`/`toggle`/`select`/`expand`/`collapse`/`scroll`), `ref_id?` hoặc `control_name?`+`role?`, `value?`, `amount?`, `allow_physical_fallback?` (`false`), `agent_id?`, `hub_pipe?`, `timeout_ms?` |
| `cu_multicursor_hub` | Quản lý `MultiCursorHub` (Named Pipe IPC) + Win32 click-through multi-cursor overlay ngay trong tiến trình MCP | `action` (`start`/`stop`/`status`/`register_agent`), `enable_overlay?` (`true`), `pipe_name?`, `session?`, `agent_id?`, `agent_name?`, `cursor_color?` |

> **Lưu ý về `incremental` snapshot:** Lần gọi `cu_structured_snapshot` đầu tiên cho mỗi cặp `(agent_id, window_id)` trả về `update.mode = "full"`. Các lần gọi tiếp theo trả về `update.mode = "delta"` (chỉ gồm các region/control thay đổi), giúp giảm đáng kể payload JSON và token cho LLM.

---

## 3. Cấu hình MCP Server cho các AI Client

Thay `C:\\path\\to\\computer-use\\target\\release\\agent-desktop.exe` bằng đường dẫn thực tế tới file binary vừa build.

### 3.1. Orca (`orca bot tools add`)

```powershell
orca bot tools add "C:\path\to\computer-use\target\release\agent-desktop.exe mcp"
```

Kiểm tra danh sách MCP tools đã gắn:

```powershell
orca bot tools
```

### 3.2. Claude Desktop (`%APPDATA%\Claude\claude_desktop_config.json`)

```json
{
  "mcpServers": {
    "computer-use": {
      "command": "C:\\path\\to\\computer-use\\target\\release\\agent-desktop.exe",
      "args": ["mcp"]
    }
  }
}
```

### 3.3. Cursor (`.cursor/mcp.json` hoặc Global MCP Settings)

```json
{
  "mcpServers": {
    "computer-use": {
      "command": "C:\\path\\to\\computer-use\\target\\release\\agent-desktop.exe",
      "args": ["mcp"]
    }
  }
}
```

### 3.4. Antigravity (`~/.gemini/config/mcp_config.json`)

```json
{
  "mcpServers": {
    "computer-use": {
      "command": "C:\\path\\to\\computer-use\\target\\release\\agent-desktop.exe",
      "args": ["mcp"]
    }
  }
}
```

---

## 4. Ví dụ luồng gọi Tool thực tế (Notepad + Calculator với 2 Agent song song)

Luồng mẫu dưới đây cho thấy 2 AI agent (`agent-notes` và `agent-calc`) cùng thao tác song song trong nền (không giành chuột thật, không cướp focus) và hiển thị 2 con trỏ màu riêng biệt trên Win32 click-through overlay:

### Bước 1: Bật Multi-Cursor Hub & đăng ký 2 Agent

```jsonc
// 1a. Khởi động Hub + Win32 click-through overlay
{ "name": "cu_multicursor_hub", "arguments": { "action": "start", "enable_overlay": true } }

// 1b. Đăng ký 2 agent với màu con trỏ riêng
{ "name": "cu_multicursor_hub", "arguments": { "action": "register_agent", "agent_id": "agent-notes", "agent_name": "Notes Agent", "cursor_color": "#00D1B2" } }
{ "name": "cu_multicursor_hub", "arguments": { "action": "register_agent", "agent_id": "agent-calc", "agent_name": "Calc Agent", "cursor_color": "#FF6B6B" } }
```

### Bước 2: Tìm cửa sổ Notepad và Calculator

```json
{ "name": "cu_list_windows", "arguments": {} }
```

Kết quả trả về danh sách `windows` gồm `window_id` (`w-<hwnd>`), `hwnd`, `title`, `app`, `pid`, `bounds`.

### Bước 3: Chụp Structured Snapshot cho từng cửa sổ

```jsonc
// Agent 1 chụp Notepad (lần 1 -> mode: "full")
{
  "name": "cu_structured_snapshot",
  "arguments": {
    "window": "Notepad",
    "agent_id": "agent-notes",
    "incremental": true,
    "max_depth": 12
  }
}

// Agent 2 chụp Calculator (lần 1 -> mode: "full")
{
  "name": "cu_structured_snapshot",
  "arguments": {
    "window": "Calculator",
    "agent_id": "agent-calc",
    "incremental": true,
    "max_depth": 12
  }
}
```

### Bước 4: Thực thi thao tác Hybrid song song (Layer 1 Semantic Background)

```jsonc
// Agent 1 nhập nội dung vào vùng soạn thảo Notepad (dùng ref_id từ snapshot)
{
  "name": "cu_hybrid_act",
  "arguments": {
    "window": "Notepad",
    "ref_id": "c1",
    "action": "set_value",
    "value": "Tong hop ket qua tinh toan tu 2 agent song song.",
    "allow_physical_fallback": false,
    "agent_id": "agent-notes"
  }
}

// Agent 2 bấm nút trên Calculator (dùng control_name + role)
{
  "name": "cu_hybrid_act",
  "arguments": {
    "window": "Calculator",
    "control_name": "Seven",
    "role": "button",
    "action": "invoke",
    "allow_physical_fallback": false,
    "agent_id": "agent-calc"
  }
}
```

Mỗi lời gọi `cu_hybrid_act` trả về:
- `verdict`: `"delivered_verified"` / `"delivered_unverified"` / `"not_delivered"` / `"post_action_mismatch"`
- `layer_used`: `"semantic_background"` hoặc `"physical_fallback"`
- `validate_ms`, `act_ms`, `verify_ms`, `total_ms`
- `cursor_updated`: `true` (đã đồng bộ vị trí + trạng thái con trỏ màu lên overlay)

Các lệnh CLI `agent-desktop cu act` cũng trả về các trường timing trên cùng `payload_bytes`. `payload_bytes` là số byte của JSON object trong trường `data`, đã tính cả trường `payload_bytes` nhưng không tính envelope ngoài cùng (`ok`/`data`); nhờ đó có thể so sánh dung lượng kết quả với thời gian xử lý nội bộ.

### Bước 5: Chụp Incremental Delta & Tắt Hub khi xong việc

```jsonc
// Lần 2 trên cùng cửa sổ -> trả về mode: "delta" nhỏ gọn
{
  "name": "cu_structured_snapshot",
  "arguments": {
    "window": "Notepad",
    "agent_id": "agent-notes",
    "incremental": true
  }
}

// Dừng Hub và gỡ Win32 overlay sạch sẽ
{ "name": "cu_multicursor_hub", "arguments": { "action": "stop" } }
```

---

## 5. Kiểm thử tích hợp MCP

```powershell
# Chạy toàn bộ test MCP có sẵn + test Phase 2A mới
cargo test -p agent-desktop --test mcp_process
cargo test -p agent-desktop --test phase2_mcp_wiring -- --nocapture
```
