# IVmon

**IVmon** is an ultra-lightweight, high-frequency Windows hardware & process telemetry black-box built in Rust for **AI Agents** and deep performance diagnostics.

It records full-resolution GPU, VRAM, RAM, CPU, throttle-reason, and external log events into a tiny, crash-safe, lossless binary container (`.vmon`) — with **zero process injection**, **zero overlay**, **zero GC**, and **zero subprocess spawning**.

![IVmon Efficiency Overview](assets/ivmon-overview.png)

## Why IVmon?

- **Near-Zero Observer Effect**: Native single static binary (`2.55 MB`, Rust + statically linked `zstd`). Directly calls `nvml.dll`, persistent `pdh.dll` queries, and Win32 APIs (`GlobalMemoryStatusEx`, `GetProcessMemoryInfo`, `GetProcessTimes`) paced by `CreateWaitableTimerExW(HIGH_RESOLUTION)` — **0.057 ms per full 18-channel sample** (`0.004%` estimated steady-state CPU at 10 Hz on a 16-thread CPU).
- **High-Frequency, Lossless Storage (`.vmon` v1)**: Columnar block encoding (`Delta → ZigZag → LEB128 Varint → Zstd`) compresses 10 Hz lossless 18-channel telemetry down to **`~3–8 bytes/sample`** (`~70–140 KB/hour` in long sessions), flushing independent blocks every N samples or seconds for crash safety.
- **Root-Cause Observability**: Captures NVIDIA physical VRAM (`NVML`), per-process WDDM `Local`/`Shared` VRAM (`PDH`), and `Adapter Dedicated` VRAM side-by-side — automatically exposing hidden driver/overlay VRAM gaps (`hidden_gap_mb`), NVML clock-throttle reason percentages (`throttle_pct`), and target CPU% alongside external app log events on the exact same millisecond timeline.
- **Built for AI Agents**: Every recording knob is controllable from CLI flags (`--proc`, `--pid`, `--hz`, `--channels`, `--profile`, `--tol`, `--debounce`, `--log-match`, `--stop-file`, `--json-events`). Ships with `capabilities` self-discovery, strict single-line NDJSON lifecycle events, and a ready-to-use [`SKILL.md`](SKILL.md).

## Measured Efficiency

| Metric | Measured Result | Notes |
|---|---|---|
| **Full 18-channel sample latency** | **`0.057 ms`** | NVML `0.009 ms` + PDH `0.044 ms` + Win32 `0.001 ms` |
| **Sampling frequency** | **`10.0 Hz`** default (`0.5–20 Hz`) | Exact `100 ms` zero-drift kernel high-res timer |
| **Steady-state CPU @ 10 Hz** | **`0.004%`** est. | 16-thread Windows 11 host, zero child processes |
| **Zstd block encode latency** | **`0.11 ms`** | Per 200-sample columnar block (level 6) |
| **Lossless `.vmon` density** | **`8.7 B/sample`** (15s w/ header) | Drops to **`~3 B/sample`** at 512-sample blocks |
| **De-fragmented `compact.csv`** | **`93.9%`** row reduction | Core-channel anchor deadband + debounce |
| **Binary footprint** | **`2.55 MB`** | Single static `ivmon.exe`, zero external DLLs |

*(Measured on NVIDIA GeForce RTX 4060 Laptop GPU 8 GB, Windows 11, 16 logical CPUs via `ivmon bench` and 10 Hz live sessions.)*

## Installation

### Option 1: One-Line PowerShell Installer (Recommended — No Rust Required)

Downloads the latest prebuilt `ivmon.exe` (with SHA-256 verification) and `SKILL.md` into `%LOCALAPPDATA%\Programs\IVmon`, and adds it to your User `PATH`:

```powershell
irm https://raw.githubusercontent.com/Number444/IVmon/main/install.ps1 | iex
```

From CMD, Git Bash, or hosts with restricted PowerShell execution policy:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/Number444/IVmon/main/install.ps1 | iex"
```

### Option 2: Direct Prebuilt Binary

Download the standalone `ivmon.exe` (`~2.55 MB`, zero external DLLs) from [GitHub Releases](https://github.com/Number444/IVmon/releases/latest) and place it anywhere on your `PATH`.

### Option 3: Install from Source via Cargo

```powershell
cargo install --git https://github.com/Number444/IVmon
```

## Quick Start

```powershell
# 1. Self-discover host GPU, PDH LUID, and supported channels (JSON)
ivmon capabilities

# 2. Run built-in latency, memory, and compression benchmark
ivmon bench --samples 200

# 3. Record any target process at 10 Hz with NDJSON Agent lifecycle events
ivmon record --proc Cyberpunk2077 --hz 10 --profile full --out .\session --json-events

# 4. System-wide GPU/VRAM monitor for 60 seconds (no --proc required)
ivmon record --duration 60 --hz 10 --out .\sys_60s

# 5. Record with non-locking external log regex event tagging & graceful stop-file
ivmon record `
  --proc vodka `
  --hz 10 `
  --profile full `
  --log "D:\Games\Vodka\logs\launcher.log" `
  --log-preset vodka `
  --log-match "err=ERROR|FATAL" `
  --stop-file .\session.stop `
  --out .\session `
  --json-events
```

### Post-Analysis Subcommands

Every recording automatically generates `<out>.vmon`, `<out>.summary.json` (percentiles, `hidden_gap_mb`, `throttle_pct`, `session_drift`, `event_counts`), and `<out>.compact.csv` (de-fragmented state timeline). You can also query `.vmon` files anytime:

```powershell
# Inspect header metadata, block counts, compression ratio, and timeline events
ivmon inspect .\session.vmon

# Extract exact 100ms-level lossless CSV slice around a stutter window (120s..135s)
ivmon slice .\session.vmon --from 120 --to 135 --out .\stutter_slice.csv

# Recompute summary.json for a specific time window
ivmon summary .\session.vmon --from 60 --to 300

# Re-tune deduplication tolerances without re-recording
ivmon compact .\session.vmon --tol vram=32,card=48,gpu=8 --debounce 2 --out .\tight.compact.csv
```

## Channels & Profiles

Agents can trim overhead or data scope at launch using `--profile` or `--channels`:

| Channel | Metrics Recorded |
|---|---|
| `gpu` | `card_used_mb`, `gpu_util_pct`, `mem_util_pct`, `temp_c`, `power_w`, `gpu_clock_mhz` |
| `gpu_ext` | `throttle_mask` (NVML clock throttle bitmask: power cap, thermal, idle, etc.) |
| `vram_proc` | `adapter_ded_mb`, `target_local_mb`, `target_shared_mb`, `other_local_mb`, `other_shared_mb`, `top_others` (slow channel) |
| `ram` | `sys_ram_avail_mb`, `target_ram_ws_mb`, `target_ram_pm_mb`, `target_handles` (slow channel) |
| `cpu` | `target_cpu_pct` (normalized to total logical CPUs) |

- `--profile full`: `gpu,gpu_ext,vram_proc,ram,cpu` (default)
- `--profile vram`: `gpu,vram_proc,ram`
- `--profile lite`: `gpu,ram,cpu` (skips PDH completely)

## AI Agent Integration

See [`SKILL.md`](SKILL.md) for a drop-in Agent skill specification covering `capabilities` discovery, `--json-events` NDJSON parsing, `--stop-file` lifecycle control, and the `summary.json` → `compact.csv` → `slice` progressive drill-down workflow.

## Build from Source

Requires Rust (`x86_64-pc-windows-msvc`) and Visual Studio Build Tools on Windows:

```powershell
cargo build --release -j 8
# Output: target\release\ivmon.exe
```

## License

MIT — see [LICENSE](LICENSE).
