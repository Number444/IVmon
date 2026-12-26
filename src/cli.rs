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
    /// Report host sensor availability (NVML/PDH/ETW-FPS) and CLI capabilities as JSON
    Capabilities,
    /// Benchmark single-sample latency, memory footprint, and compression speed
    Bench {
        /// Number of samples to benchmark (10 to 100000)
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

    /// Samples per compressed .vmon block (16 to 65536)
    #[arg(long, default_value_t = 512)]
    pub block_samples: usize,

    /// Maximum seconds between block flushes to disk (crash-safety window, >= 1)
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

    /// Consecutive out-of-band samples required to break a steady segment (>= 1)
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
    /// Override compact deadband tolerances, e.g. vram=48,card=64,gpu=10,ram=256,fps=6
    #[arg(long)]
    pub tol: Option<String>,
    /// Consecutive out-of-band samples required to break a steady segment (>= 1)
    #[arg(long, default_value_t = 2)]
    pub debounce: usize,
    /// Write compact CSV to file instead of <file>.compact.csv
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct SliceArgs {
    pub file: PathBuf,
    /// Start offset in seconds
    #[arg(long)]
    pub from: Option<f64>,
    /// End offset in seconds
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

pub fn validate_time_window(from: Option<f64>, to: Option<f64>) -> Result<(), String> {
    if let Some(f) = from {
        if !f.is_finite() || f < 0.0 {
            return Err(format!("invalid --from {f}: must be finite and >= 0"));
        }
    }
    if let Some(t) = to {
        if !t.is_finite() || t < 0.0 {
            return Err(format!("invalid --to {t}: must be finite and >= 0"));
        }
    }
    if let (Some(f), Some(t)) = (from, to) {
        if f > t {
            return Err(format!(
                "invalid time window: --from ({f}) must be <= --to ({t})"
            ));
        }
    }
    Ok(())
}

impl RecordArgs {
    /// Validate recording parameters up front before initializing sensors or creating files.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref p) = self.proc {
            if p.trim().is_empty() {
                return Err("--proc cannot be empty".to_string());
            }
        }
        if let Some(pid) = self.pid {
            if pid == 0 {
                return Err("--pid must be greater than 0".to_string());
            }
        }
        if self.proc.is_some() && self.pid.is_some() {
            return Err("--proc and --pid are mutually exclusive; specify only one".to_string());
        }
        if let Some(ms) = self.interval_ms {
            if !(50..=10_000).contains(&ms) {
                return Err(format!(
                    "invalid --interval-ms {ms}: must be between 50 and 10000"
                ));
            }
        } else if !self.hz.is_finite() || !(0.5..=20.0).contains(&self.hz) {
            return Err(format!(
                "invalid --hz {}: must be finite and between 0.5 and 20.0",
                self.hz
            ));
        }
        if !(1..=19).contains(&self.zstd_level) {
            return Err(format!(
                "invalid --zstd-level {}: must be between 1 and 19",
                self.zstd_level
            ));
        }
        if !(16..=65_536).contains(&self.block_samples) {
            return Err(format!(
                "invalid --block-samples {}: must be between 16 and 65536",
                self.block_samples
            ));
        }
        if self.flush_sec == 0 {
            return Err("--flush-sec must be at least 1 second".to_string());
        }
        if self.debounce == 0 {
            return Err("--debounce must be at least 1".to_string());
        }
        if self.out.as_os_str().is_empty()
            || self.out.to_string_lossy().ends_with(['\\', '/'])
            || self.out.file_name().is_none()
        {
            return Err(
                "--out must be a file prefix (e.g. .\\runs\\session), not a directory path"
                    .to_string(),
            );
        }
        if let Some(ref sf) = self.stop_file {
            if sf.as_os_str().is_empty()
                || sf.to_string_lossy().ends_with(['\\', '/'])
                || sf.is_dir()
            {
                return Err("--stop-file must be a file path, not a directory".to_string());
            }
        }
        if (self.log_preset.is_some() || !self.log_match.is_empty()) && self.log.is_none() {
            return Err("--log-preset and --log-match require --log <path>".to_string());
        }
        if let Some(ref log) = self.log {
            if log.as_os_str().is_empty()
                || log.to_string_lossy().ends_with(['\\', '/'])
                || log.is_dir()
            {
                return Err("--log must be a file path, not a directory".to_string());
            }
        }
        if let Some(ref preset) = self.log_preset {
            if !preset.eq_ignore_ascii_case("vodka") {
                return Err(format!(
                    "unknown --log-preset '{preset}' (supported: vodka)"
                ));
            }
        }
        for spec in &self.log_match {
            let (tag, pat) = spec
                .split_once('=')
                .ok_or_else(|| format!("invalid --log-match '{spec}', expected tag=regex"))?;
            if tag.trim().is_empty() || pat.is_empty() {
                return Err(format!(
                    "invalid --log-match '{spec}', tag and regex must be non-empty"
                ));
            }
        }
        Ok(())
    }
}

impl CompactArgs {
    /// Validate compact parameters.
    pub fn validate(&self) -> Result<(), String> {
        if self.debounce == 0 {
            return Err("--debounce must be at least 1".to_string());
        }
        if let Some(ref out) = self.out {
            validate_out_file(out)?;
        }
        Ok(())
    }
}

/// Validate that `--out` refers to a file path rather than an empty or directory path.
pub fn validate_out_file(out: &std::path::Path) -> Result<(), String> {
    if out.as_os_str().is_empty()
        || out.to_string_lossy().ends_with(['\\', '/'])
        || out.file_name().is_none()
        || out.is_dir()
    {
        return Err(format!(
            "--out {:?} must be a file path, not a directory",
            out
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_record(args: &[&str]) -> RecordArgs {
        let mut full = vec!["ivmon", "record"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full).unwrap().command {
            Commands::Record(r) => r,
            _ => unreachable!(),
        }
    }

    #[test]
    fn resolve_channels_profiles_and_overrides() {
        assert_eq!(resolve_channel_mask(Profile::Full, &None).unwrap(), CH_ALL);
        assert_eq!(
            resolve_channel_mask(Profile::Vram, &None).unwrap(),
            CH_GPU | CH_VRAM_PROC | CH_RAM
        );
        assert_eq!(
            resolve_channel_mask(Profile::Lite, &None).unwrap(),
            CH_GPU | CH_RAM | CH_CPU
        );
        assert_eq!(
            resolve_channel_mask(Profile::Lite, &Some("vram,fps".to_string())).unwrap(),
            CH_VRAM_PROC | CH_FPS
        );
        assert!(resolve_channel_mask(Profile::Full, &Some("bogus".to_string())).is_err());
        assert!(resolve_channel_mask(Profile::Full, &Some(" , ".to_string())).is_err());
    }

    #[test]
    fn record_args_validate_rejects_bad_inputs() {
        assert!(parse_record(&["--hz", "10"]).validate().is_ok());
        assert!(parse_record(&["--hz", "NaN"]).validate().is_err());
        assert!(parse_record(&["--hz", "0"]).validate().is_err());
        assert!(parse_record(&["--hz", "25"]).validate().is_err());
        assert!(parse_record(&["--interval-ms", "49"]).validate().is_err());
        assert!(parse_record(&["--interval-ms", "10001"]).validate().is_err());
        assert!(parse_record(&["--interval-ms", "500", "--hz", "99"]).validate().is_ok());
        assert!(parse_record(&["--pid", "0"]).validate().is_err());
        assert!(parse_record(&["--proc", "   "]).validate().is_err());
        assert!(parse_record(&["--proc", "game", "--pid", "123"]).validate().is_err());
        assert!(parse_record(&["--zstd-level", "0"]).validate().is_err());
        assert!(parse_record(&["--zstd-level", "20"]).validate().is_err());
        assert!(parse_record(&["--block-samples", "8"]).validate().is_err());
        assert!(parse_record(&["--block-samples", "100000"]).validate().is_err());
        assert!(parse_record(&["--flush-sec", "0"]).validate().is_err());
        assert!(parse_record(&["--debounce", "0"]).validate().is_err());
        assert!(Cli::try_parse_from(["ivmon", "record", "--out", ""]).is_err());
        let mut empty_out = parse_record(&[]);
        empty_out.out = PathBuf::new();
        assert!(empty_out.validate().is_err());
        assert!(parse_record(&["--out", "runs\\"]).validate().is_err());
        assert!(parse_record(&["--out", "runs/"]).validate().is_err());
        assert!(parse_record(&["--stop-file", "runs\\"]).validate().is_err());
        assert!(parse_record(&["--log", "runs\\"]).validate().is_err());
        assert!(parse_record(&["--log", "."]).validate().is_err());
        assert!(parse_record(&["--log-preset", "vodka"]).validate().is_err());
        assert!(parse_record(&["--log", "a.log", "--log-preset", "unknown"]).validate().is_err());
        assert!(parse_record(&["--log", "a.log", "--log-match", "no_equals"]).validate().is_err());
        assert!(parse_record(&["--log", "a.log", "--log-match", "=abc"]).validate().is_err());
        assert!(parse_record(&["--log", "a.log", "--log-preset", "vodka", "--log-match", "err=ERROR"])
            .validate()
            .is_ok());
    }

    #[test]
    fn validate_out_file_and_compact_args_reject_bad_paths() {
        assert!(validate_out_file(std::path::Path::new("report.json")).is_ok());
        assert!(validate_out_file(std::path::Path::new("")).is_err());
        assert!(validate_out_file(std::path::Path::new("runs\\")).is_err());
        assert!(validate_out_file(std::path::Path::new(".")).is_err());

        let compact_ok = CompactArgs {
            file: PathBuf::from("a.vmon"),
            tol: None,
            debounce: 1,
            out: Some(PathBuf::from("a.compact.csv")),
        };
        assert!(compact_ok.validate().is_ok());
        let compact_bad = CompactArgs {
            debounce: 0,
            ..compact_ok
        };
        assert!(compact_bad.validate().is_err());
    }

    #[test]
    fn validate_time_window_checks_bounds() {
        assert!(validate_time_window(None, None).is_ok());
        assert!(validate_time_window(Some(0.0), Some(10.5)).is_ok());
        assert!(validate_time_window(Some(5.0), Some(5.0)).is_ok());
        assert!(validate_time_window(Some(-1.0), None).is_err());
        assert!(validate_time_window(None, Some(f64::NAN)).is_err());
        assert!(validate_time_window(Some(10.0), Some(5.0)).is_err());
    }
}
