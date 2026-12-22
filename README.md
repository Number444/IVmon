# IVmon

**IVmon** is an ultra-lightweight, high-frequency Windows hardware & process telemetry black-box built in Rust for **AI Agents** and deep performance diagnostics.

- **Near-zero observer effect**: Native Rust single binary (`~2 MB`), zero GC, zero child-process spawning, `< 6 MB` RAM, `< 0.02%` total CPU at **10 Hz (100 ms)** using `nvml.dll`, persistent `pdh.dll` queries, Win32 APIs, and `CreateWaitableTimerExW(HIGH_RESOLUTION)`.
- **Extreme lossless storage density (`.vmon` v1)**: Chunked columnar binary container (`Delta → ZigZag → LEB128 Varint → Zstd`), storing **10 Hz lossless 18-channel telemetry in ~70–140 KB/hour** with crash-safe block flushing.
- **Built for AI Agents**: Full CLI control over target process (`--proc` / `--pid` / system-wide), selectable metric channels (`--channels` / `--profile`), custom deduplication tolerances (`--tol`, `--debounce`), non-locking external log regex tagging (`--log`, `--log-match`, `--log-preset vodka`), `--stop-file` graceful shutdown, `--json-events` NDJSON protocol, `capabilities` self-discovery, and `summary` / `compact` / `slice` post-analysis subcommands.

## Quick Start

```powershell
# 1. Inspect host capabilities (NVML/PDH/GPU)
ivmon capabilities

# 2. Run built-in latency, RAM & compression benchmark
ivmon bench --samples 200

# 3. Record any target process at 10 Hz with NDJSON Agent events
ivmon record --proc vodka --hz 10 --profile full --out .\session --json-events

# 4. System-wide GPU/VRAM monitor for 60 seconds
ivmon record --duration 60 --hz 10 --out .\sys_60s

# 5. Extract exact 100ms-level CSV slice around a hitch (e.g., 120s to 135s)
ivmon slice .\session.vmon --from 120 --to 135 --out .\hitch_slice.csv

# 6. Recompute compact.csv with custom deadband tolerances
ivmon compact .\session.vmon --tol vram=32,card=48,gpu=8 --debounce 2
```

## Build from Source (Windows MSVC)

```powershell
cargo build --release -j 8
# Output: target\release\ivmon.exe
```

## Channels & Profiles

| Channel | Metrics |
|---|---|
| `gpu` | `card_used_mb`, `gpu_util_pct`, `mem_util_pct`, `temp_c`, `power_w`, `gpu_clock_mhz` |
| `gpu_ext` | `throttle_mask` (NVML throttle reasons), `pcie_tx_kb`, `pcie_rx_kb` |
| `vram_proc` | `adapter_ded_mb` (exposes hidden WDDM/Overlay gap), `target_local_mb`, `target_shared_mb`, `other_local_mb`, `other_shared_mb`, `top_others` |
| `ram` | `sys_ram_avail_mb`, `target_ram_ws_mb`, `target_ram_pm_mb`, `target_handles` |
| `cpu` | `target_cpu_pct` |

- `--profile full`: all 5 channels
- `--profile vram`: `gpu,vram_proc,ram`
- `--profile lite`: `gpu,ram,cpu` (zero PDH overhead)

## License

MIT — see [LICENSE](LICENSE).
