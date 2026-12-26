# IVmon

[English](README.md) | [简体中文](README.zh-CN.md)

**IVmon** is an ultra-lightweight, high-frequency Windows hardware, process, and **zero-intrusion ETW FPS** telemetry black-box built in Rust for **AI Agents** and deep performance diagnostics.

It records full-resolution GPU, VRAM, RAM, CPU, **universal FPS / frametime (1% Low / P99 / hitches)**, throttle-reason, and external log events into a tiny, crash-safe, lossless binary container (`.vmon`) — with **zero process injection**, **zero overlay**, **zero GC**, and **zero subprocess spawning**.

![IVmon Multi-Iteration Optimization & Overview](assets/ivmon-overview.png)

## Why IVmon?

- **Near-Zero Observer Effect**: Native single static binary (**`1.32 MB`**, Rust + statically linked `zstd`). Directly calls `nvml.dll`, raw `pdh.dll` counters (zero-allocation UTF-16 matching + WDDM TDR auto-recovery), Win32 APIs, and kernel ETW paced by `CreateWaitableTimerExW(HIGH_RESOLUTION)` — **`~0.032–0.036 ms` per full 22-channel sample** (`0.002%` estimated steady-state CPU at 10 Hz, **`1.9 MB`** physical working set).
- **Decoupled Zero-Intrusion ETW FPS (`v0.2.0`)**: Subscribes to Windows kernel `Microsoft-Windows-DXGI` & `Microsoft-Windows-D3D9` `Present` events (kernel-side Event-ID filtering + 12 KB lock-free SPSC ring + 5.6 KB fixed histogram) — works on any D3D9/11/12, Vulkan (DXGI swapchain), DLSS/XeSS/FSR Frame Generation, or GPU-accelerated app without DLL injection or anti-cheat triggers. Enabled by default; if ETW permission is unavailable or fails at runtime, it explicitly reports `fps_error` and falls back cleanly **without pausing or interrupting** other channels.
- **High-Frequency, Lossless Storage (`.vmon` v1)**: Columnar block encoding (`Delta → ZigZag → LEB128 Varint → Zstd` with reusable bounded-window compressor) compresses 10 Hz lossless telemetry down to **`~3–12 bytes/sample`**, flushing independent blocks every N samples or seconds for crash safety.
- **Root-Cause Observability**: Captures NVIDIA physical VRAM (`NVML`), per-process WDDM `Local`/`Shared` VRAM (`PDH`), `Adapter Dedicated` VRAM, and exact frame pacing (`1% Low` / `0.1% Low` / `P99` / `≥50ms` & `≥100ms` hitches) side-by-side — automatically exposing hidden driver/overlay VRAM gaps (`hidden_gap_mb`), NVML clock-throttle reasons (`throttle_pct`), and external app log events on the exact same millisecond timeline.
- **Built for AI Agents**: Every knob is controllable via CLI flags (`--proc`, `--pid`, `--hz`, `--channels`, `--profile`, `--no-fps`, `--tol`, `--debounce`, `--log-match`, `--stop-file`, `--json-events`). Ships with `capabilities` self-discovery, strict single-line NDJSON lifecycle events, and a drop-in [`SKILL.md`](SKILL.md).

## Multi-Iteration Optimization Benchmark

| Metric | `v0.1.0` Baseline | `v0.2.0` (+ETW FPS) | `v0.3.1` (Current) | Improvement |
|---|---|---|---|---|
| **Full sample latency** | `0.057 ms` | `0.047 ms` | **`0.032–0.036 ms`** | **-37%~44%** |
| **PDH VRAM poll latency** | `0.044 ms` | `0.039 ms` | **`0.024 ms`** | **-45%** (raw PDH + zero-alloc UTF-16 + TDR recovery) |
| **ETW FPS `poll()` latency** | — | `0.000 ms` | **`0.000 ms`** | Lock-free SPSC ring + `<0.2ms` Present dedup |
| **Physical RAM (Working Set)** | `35.8 MB` | `35.8 MB` | **`1.9 MB`** | **-95%** (post-init cold page trim + streaming) |
| **Steady-state CPU @ 10 Hz** | `0.004%` | `0.003%` | **`0.002%`** | **-50%** |
| **1000-sample columnar encode** | `0.23 ms` | `0.23 ms` | **`0.13–0.17 ms`** | Reusable 32 KB window Zstd CCtx |
| **Single static binary size** | `2.55 MB` | `2.60 MB` | **`1.32 MB`** | **-49%** vs `v0.2.0` |
| **Lossless `.vmon` density** | `~3–9 B/s` | `12.5 B/s` (6s) | **`11.98 B/s`** (6s) | `~3–6 B/s` in long sessions |

*(Measured on NVIDIA GeForce RTX 4060 Laptop GPU 8 GB, Windows 11, 16 logical CPUs via `ivmon bench --samples 1000` and 10 Hz live sessions. Pure `fps+ram+cpu` mode uses only `1.0 MB` WS / `1.1 MB` Private RAM.)*

## Installation

### Option 1: One-Line PowerShell Installer (Recommended — No Rust Required)

Downloads the latest prebuilt `ivmon.exe` (with SHA-256 verification) and `SKILL.md` into `%LOCALAPPDATA%\Programs\IVmon`, and adds it to your User `PATH`:

```powershell
irm https://cnb.cool/Number4444/IVmon/-/git/raw/main/install.ps1 | iex
```

From CMD, Git Bash, or hosts with restricted PowerShell execution policy:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://cnb.cool/Number4444/IVmon/-/git/raw/main/install.ps1 | iex"
```

### Option 2: Direct Prebuilt Binary

Download the standalone `ivmon.exe` (`1.32 MB`, zero external DLLs) from [CNB Releases](https://cnb.cool/Number4444/IVmon/-/releases/latest) (or GitHub mirror) and place it anywhere on your `PATH`.

### Option 3: Install from Source via Cargo

```powershell
cargo install --git https://cnb.cool/Number4444/IVmon.git
```

> **Note on ETW FPS Permissions**: Kernel ETW tracing requires either Administrator privileges or adding your Windows user once to the `Performance Log Users` group (`net localgroup "Performance Log Users" %USERNAME% /add`, then re-login). Without it, IVmon emits an explicit `fps_error` warning and continues recording all other channels normally.

## Quick Start

```powershell
# 1. Self-discover host GPU, PDH LUID, ETW FPS availability, and supported channels (JSON)
ivmon capabilities

# 2. Run built-in latency, memory, and columnar compression benchmark
ivmon bench --samples 1000

# 3. Record any target process at 10 Hz (GPU + VRAM + RAM + CPU + ETW FPS)
ivmon record --proc Cyberpunk2077 --hz 10 --profile full --out .\session --json-events

# 4. Disable ETW FPS explicitly (zero ETW session, zero background thread)
ivmon record --proc Cyberpunk2077 --hz 10 --no-fps --out .\session_nofps

# 5. System-wide monitor for 60 seconds (auto-tracks dominant renderer PID for FPS)
ivmon record --duration 60 --hz 10 --out .\sys_60s

# 6. Record with non-locking external log regex tagging & graceful stop-file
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

Every recording automatically generates `<out>.vmon`, `<out>.summary.json` (percentiles, exact `fps` / `1% Low` / `0.1% Low` / `P99` / hitches, `hidden_gap_mb`, `throttle_pct`, `session_drift`, `event_counts`), and `<out>.compact.csv` (de-fragmented state timeline). You can also query `.vmon` files anytime:

```powershell
# Inspect header metadata, block counts, compression ratio, and timeline events
ivmon inspect .\session.vmon

# Extract exact 100ms-level lossless CSV slice around a stutter window (120s..135s)
ivmon slice .\session.vmon --from 120 --to 135 --out .\stutter_slice.csv

# Recompute summary.json for a specific time window
ivmon summary .\session.vmon --from 60 --to 300

# Re-tune deduplication tolerances without re-recording
ivmon compact .\session.vmon --tol vram=32,card=48,gpu=8,fps=6 --debounce 2 --out .\tight.compact.csv

# Pure-CLI A/B regression comparison (Markdown or JSON, with hitch clusters & noise-filtered verdict)
ivmon diff .\baseline.vmon .\candidate.vmon
```

## Channels & Profiles

Agents can trim overhead or data scope at launch using `--profile`, `--channels`, or `--no-fps`:

| Channel | Metrics Recorded |
|---|---|
| `gpu` | `card_used_mb`, `gpu_util_pct`, `mem_util_pct`, `temp_c`, `power_w`, `gpu_clock_mhz` |
| `gpu_ext` | `throttle_mask` (NVML clock throttle bitmask: power cap, thermal, idle, etc.) |
| `vram_proc` | `adapter_ded_mb`, `target_local_mb`, `target_shared_mb`, `other_local_mb`, `other_shared_mb`, `top_others` (slow channel) |
| `ram` | `sys_ram_avail_mb`, `target_ram_ws_mb`, `target_ram_pm_mb`, `target_handles` (slow channel) |
| `cpu` | `target_cpu_pct` (normalized to total logical CPUs) |
| `fps` | `fps`, `frame_ms_avg`, `frame_ms_max`, `presents`, plus exact session `1% Low` / `0.1% Low` / `P99` / `≥50ms` & `≥100ms` hitches via kernel ETW |

- `--profile full`: `gpu,gpu_ext,vram_proc,ram,cpu,fps` (default; `fps` degrades gracefully on permission error without pausing)
- `--profile vram`: `gpu,vram_proc,ram`
- `--profile lite`: `gpu,ram,cpu` (skips PDH & ETW completely)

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
