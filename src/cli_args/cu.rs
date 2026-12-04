//! Arguments for the `cu` command group: the Phase 1 core/windows pipeline
//! wired into the CLI (`windows`, `snapshot`, `act`, `hub`).

use clap::{Args, Subcommand, ValueEnum};

#[derive(Args, Debug)]
pub(crate) struct CuArgs {
    #[command(subcommand)]
    pub action: CuAction,
}

#[derive(Subcommand, Debug)]
pub(crate) enum CuAction {
    #[command(about = "List top-level windows with hwnd, title, pid, and bounds")]
    Windows(CuWindowsArgs),
    #[command(about = "Capture a two-layer structured snapshot (regions/controls) of one window")]
    Snapshot(CuSnapshotArgs),
    #[command(
        about = "Execute one semantic action against a persisted @ref through the hybrid executor"
    )]
    Act(CuActArgs),
    #[command(about = "Run the multi-cursor Named Pipe hub with the Win32 click-through overlay")]
    Hub(CuHubArgs),
    #[command(about = "Run opt-in targeted OCR over a screen crop")]
    Ocr(CuOcrArgs),
}

#[derive(Args, Debug)]
pub(crate) struct CuWindowsArgs {
    #[arg(
        long,
        help = "Only list windows whose title contains this text (case-insensitive)"
    )]
    pub title: Option<String>,
    #[arg(
        long = "timeout-ms",
        default_value_t = 5000,
        help = "Window enumeration deadline in milliseconds"
    )]
    pub timeout_ms: u64,
}

#[derive(Args, Debug)]
pub(crate) struct CuSnapshotArgs {
    #[arg(
        long,
        value_name = "TITLE-OR-HWND",
        help = "Window title substring or numeric hwnd to observe"
    )]
    pub window: String,
    #[arg(
        long,
        help = "Emit an IncrementalDiffEngine update against the cached previous snapshot"
    )]
    pub diff: bool,
    #[arg(
        long = "max-depth",
        default_value_t = 10,
        help = "Maximum UI tree depth"
    )]
    pub max_depth: u8,
    #[arg(
        long = "max-nodes",
        value_name = "N",
        help = "Cap the number of controls returned in the structured snapshot"
    )]
    pub max_nodes: Option<usize>,
    #[arg(
        long = "timeout-ms",
        default_value_t = 3000,
        help = "Snapshot observation deadline in milliseconds"
    )]
    pub timeout_ms: u64,
    #[arg(
        long,
        help = "Opt in to localhost:9222 CDP fallback for thin Chromium snapshots"
    )]
    pub allow_cdp_fallback: bool,
    #[arg(
        long,
        value_name = "PORT",
        help = "Use a loopback DevTools port (also opts in to CDP fallback)"
    )]
    pub cdp_port: Option<u16>,
    #[arg(
        long,
        value_name = "URL",
        help = "Use a localhost or 127.0.0.1 DevTools URL (also opts in to CDP fallback)"
    )]
    pub cdp_url: Option<String>,
}

#[derive(Args, Debug)]
pub(crate) struct CuActArgs {
    #[arg(
        long,
        value_name = "TITLE-OR-HWND",
        help = "Window title substring or numeric hwnd the ref was captured from"
    )]
    pub window: String,
    #[arg(
        long = "ref",
        value_name = "REF",
        help = "Qualified ref from `cu snapshot` (@<snapshot_id>:eN)"
    )]
    pub ref_id: String,
    #[arg(long, value_enum, help = "Semantic action to execute")]
    pub action: CuActionKind,
    #[arg(
        long,
        help = "Value for set-value, or true/false to target a toggle state"
    )]
    pub value: Option<String>,
    #[arg(
        long,
        help = "Permit guarded physical fallback when no semantic pattern exists"
    )]
    pub allow_physical_fallback: bool,
    #[arg(
        long,
        value_name = "ID",
        help = "Agent id used for multi-cursor updates (defaults to --agent-id)"
    )]
    pub agent: Option<String>,
    #[arg(
        long = "hub-pipe",
        value_name = "NAME",
        help = "Named Pipe of a running `cu hub`; enables cursor updates"
    )]
    pub hub_pipe: Option<String>,
    #[arg(
        long,
        value_enum,
        default_value_t = CuDirection::Down,
        help = "Scroll direction for `--action scroll`"
    )]
    pub direction: CuDirection,
    #[arg(
        long,
        default_value_t = 3,
        help = "Scroll amount in wheel notches for `--action scroll`"
    )]
    pub amount: u32,
    #[arg(
        long = "timeout-ms",
        default_value_t = 5000,
        help = "Ref resolution and action deadline in milliseconds"
    )]
    pub timeout_ms: u64,
}

#[derive(Args, Debug)]
pub(crate) struct CuHubArgs {
    #[arg(
        long,
        value_name = "NAME",
        help = "Full Named Pipe name; defaults to the session-scoped pipe"
    )]
    pub pipe: Option<String>,
    #[arg(long, help = "Run the hub without the Win32 click-through overlay")]
    pub no_overlay: bool,
    #[arg(
        long = "ttl-ms",
        default_value_t = 30_000,
        help = "Idle agent TTL before cursor and lease eviction"
    )]
    pub ttl_ms: u64,
    #[arg(
        long = "duration-ms",
        default_value_t = 0,
        help = "Keep the hub alive for this long before returning (0 returns immediately)"
    )]
    pub duration_ms: u64,
}

#[derive(Args, Debug)]
pub(crate) struct CuOcrArgs {
    #[arg(long, value_name = "X,Y,W,H", help = "Physical screen crop bounds")]
    pub bounds: String,
    #[arg(long, help = "Optional OCR language tag, for example en-US")]
    pub language: Option<String>,
    #[arg(long, default_value_t = 1.0, help = "Upscale crop before OCR (>=1)")]
    pub upscale: f64,
    #[arg(
        long = "timeout-ms",
        default_value_t = 5000,
        help = "Maximum OCR execution wait in milliseconds"
    )]
    pub timeout_ms: u64,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CuActionKind {
    Invoke,
    SetValue,
    Toggle,
    Select,
    Expand,
    Collapse,
    Scroll,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CuDirection {
    Up,
    Down,
    Left,
    Right,
}

impl CuDirection {
    pub(crate) fn to_core(self) -> agent_desktop_core::Direction {
        match self {
            Self::Up => agent_desktop_core::Direction::Up,
            Self::Down => agent_desktop_core::Direction::Down,
            Self::Left => agent_desktop_core::Direction::Left,
            Self::Right => agent_desktop_core::Direction::Right,
        }
    }
}
