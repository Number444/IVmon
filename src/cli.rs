use crate::storage::codec::{CH_ALL, CH_CPU, CH_FPS, CH_GPU, CH_GPU_EXT, CH_RAM, CH_VRAM_PROC};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "ivmon",
    version,
    about = "IVmon — Ultra-lightweight, high-frequency Windows hardware & process telemetry black-box for AI Agents"
)]
pub struct Cli {
    /// Disable background CNB/GitHub release update check
    #[arg(long, global = true)]
    pub no_update_check: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Record hardware & process telemetry into a lossless columnar .vmon file
    Record(RecordArgs),
    /// Compute or recompute summary.json from a .vmon file (optionally windowed)
    Summary(SummaryArgs),
    /// Regenerate de-fragmented compact.csv from a .vmon file with custom tolerances
    Compact(CompactArgs),
    /// Export lossless raw CSV slice for a time window from a .vmon file
    Slice(SliceArgs),
    /// Compare two .vmon recordings (A/B diff) as JSON or Markdown
    Diff {
        /// Baseline .vmon file (A)
        a: PathBuf,
        /// Comparison .vmon file (B)
        b: PathBuf,
        /// Format output as a Markdown report instead of JSON
        #[arg(long)]
        markdown: bool,
        /// Start offset in seconds
        #[arg(long = "from", alias = "from-s")]
        from_s: Option<f64>,
        /// End offset in seconds
        #[arg(long = "to", alias = "to-s")]
        to_s: Option<f64>,
        /// Write output (JSON or Markdown) to file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Inspect .vmon file metadata, blocks, compression ratio, and recorded events
    Inspect { file: PathBuf },
    /// Report host sensor availability (NVML/PDH) and CLI capabilities as JSON
    Capabilities,
    /// Benchmark single-sample latency, memory footprint, and compression speed
    Bench {
        #[arg(long, default_value_t = 200)]
        samples: usize,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Profile {
    Full,
    Vram,
    Lite,
}

#[derive(Args, Debug)]
pub struct RecordArgs {
    /// Target process name (case-insensitive, with or without .exe). Omit for system-wide mode
    #[arg(long)]
    pub proc: Option<String>,

    /// Bind directly to a specific PID instead of searching by name
    #[arg(long)]
    pub pid: Option<u32>,

    /// Do not wait if target process is not running at startup
    #[arg(long)]
    pub no_wait: bool,

    /// Grace period (ms) before confirming target process exit
    #[arg(long, default_value_t = 3000)]
    pub exit_grace_ms: u64,

    /// Ignore short probe spawns (<5s and <100MB local VRAM) and keep waiting (default: enabled in --proc mode)
    #[allow(dead_code)] // Retained for CLI flag compatibility; probe-ignoring is enabled by default unless --no-ignore-probe is set
    #[arg(long)]
    pub ignore_probe: bool,

    /// Disable automatic short-probe ignoring in --proc mode
    #[arg(long)]
    pub no_ignore_probe: bool,

    /// Hard maximum recording duration in seconds (0 = unlimited, stop via target exit / Ctrl+C / --stop-file)
    #[arg(long, default_value_t = 21600)]
    pub duration: u64,

    /// Path to a stop-trigger file; when created, ivmon flushes and exits cleanly
    #[arg(long)]
    pub stop_file: Option<PathBuf>,

    /// Sampling rate in Hz (0.5 to 20.0). Overridden by --interval-ms if specified
    #[arg(long, default_value_t = 10.0)]
    pub hz: f64,

    /// Exact sampling interval in milliseconds (50 to 10000)
    #[arg(long)]
    pub interval_ms: Option<u32>,

    /// Slow-channel interval in ms (top_others process names & handle count)
    #[arg(long, default_value_t = 1000)]
    pub slow_ms: u32,

    /// Channel preset profile (full, vram, lite)
    #[arg(long, value_enum, default_value_t = Profile::Full)]
    pub profile: Profile,

    /// Explicit comma-separated channels: gpu,gpu_ext,vram_proc,ram,cpu,fps (overrides --profile)
    #[arg(long)]
    pub channels: Option<String>,

    /// Explicitly disable ETW FPS monitoring (zero ETW session, zero background thread)
    #[arg(long)]
    pub no_fps: bool,

    /// GPU index for NVML (default 0)
    #[arg(long, default_value_t = 0)]
    pub gpu_index: u32,

    /// Output path prefix (creates <prefix>.vmon, .summary.json, .compact.csv)
    #[arg(long, default_value = "ivmon_session")]
    pub out: PathBuf,

    /// Samples per compressed .vmon block
    #[arg(long, default_value_t = 512)]
    pub block_samples: usize,

    /// Maximum seconds between block flushes to disk (crash-safety window)
    #[arg(long, default_value_t = 10)]
    pub flush_sec: u64,

    /// Zstd compression level (1 to 19)
    #[arg(long, default_value_t = 6)]
    pub zstd_level: i32,

    /// Skip writing .vmon file (in-memory summary/compact only)
    #[arg(long)]
    pub no_vmon: bool,

    /// Skip generating <prefix>.summary.json on exit
    #[arg(long)]
    pub no_summary: bool,

    /// Skip generating <prefix>.compact.csv on exit
    #[arg(long)]
    pub no_compact: bool,

    /// Override compact deadband tolerances, e.g. vram=48,card=64,gpu=10,ram=256,fps=6
    #[arg(long)]
    pub tol: Option<String>,

    /// Consecutive out-of-band samples required to break a steady segment
    #[arg(long, default_value_t = 2)]
    pub debounce: usize,

    /// Optional external log file to tail (non-locking shared read) for timeline event tagging
    #[arg(long)]
    pub log: Option<PathBuf>,

    /// Built-in log parser preset (currently: vodka)
    #[arg(long)]
    pub log_preset: Option<String>,

    /// Custom log regex rule in tag=regex format (repeatable)
    #[arg(long = "log-match")]
    pub log_match: Vec<String>,

    /// Emit strict single-line NDJSON lifecycle events to stdout for AI Agents
    #[arg(long)]
    pub json_events: bool,
}

#[derive(Args, Debug)]
pub struct SummaryArgs {
    pub file: PathBuf,
    /// Start offset in seconds
    #[arg(long)]
    pub from: Option<f64>,
    /// End offset in seconds
    #[arg(long)]
    pub to: Option<f64>,
    /// Write JSON to file instead of stdout
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct CompactArgs {
    pub file: PathBuf,
    #[arg(long)]
    pub tol: Option<String>,
    #[arg(long, default_value_t = 2)]
    pub debounce: usize,
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct SliceArgs {
    pub file: PathBuf,
    #[arg(long)]
    pub from: Option<f64>,
    #[arg(long)]
    pub to: Option<f64>,
    /// Write CSV to file instead of stdout
    #[arg(long)]
    pub out: Option<PathBuf>,
}

pub fn resolve_channel_mask(profile: Profile, channels: &Option<String>) -> Result<u32, String> {
    if let Some(spec) = channels {
        let mut mask = 0u32;
        for part in spec.split(',').filter(|s| !s.trim().is_empty()) {
            match part.trim().to_ascii_lowercase().as_str() {
                "gpu" => mask |= CH_GPU,
                "gpu_ext" => mask |= CH_GPU_EXT,
                "vram_proc" | "vram" => mask |= CH_VRAM_PROC,
                "ram" => mask |= CH_RAM,
                "cpu" => mask |= CH_CPU,
                "fps" => mask |= CH_FPS,
                "all" => mask |= CH_ALL,
                other => return Err(format!("unknown channel '{other}'")),
            }
        }
        if mask == 0 {
            return Err("no valid channels selected".to_string());
        }
        return Ok(mask);
    }
    Ok(match profile {
        Profile::Full => CH_ALL,
        Profile::Vram => CH_GPU | CH_VRAM_PROC | CH_RAM,
        Profile::Lite => CH_GPU | CH_RAM | CH_CPU,
    })
}

pub fn channel_mask_names(mask: u32) -> Vec<&'static str> {
    let mut v = Vec::new();
    if mask & CH_GPU != 0 { v.push("gpu"); }
    if mask & CH_GPU_EXT != 0 { v.push("gpu_ext"); }
    if mask & CH_VRAM_PROC != 0 { v.push("vram_proc"); }
    if mask & CH_RAM != 0 { v.push("ram"); }
    if mask & CH_CPU != 0 { v.push("cpu"); }
    if mask & CH_FPS != 0 { v.push("fps"); }
    v
}
