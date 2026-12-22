---
name: ivmon
description: Ultra-lightweight high-frequency Windows GPU/VRAM/RAM/CPU telemetry black-box CLI for AI Agents. Use to monitor any Windows process or system-wide GPU load at 1–20 Hz with tiny lossless .vmon storage, NDJSON events, and summary/compact/slice post-analysis.
---

# IVmon Agent Usage Guide

## 0. Installation (if `ivmon` is not on PATH)
```powershell
irm https://raw.githubusercontent.com/Number444/IVmon/main/install.ps1 | iex
```

## 1. Self-Discovery
Run `ivmon capabilities` to verify NVML/PDH availability, GPU name, VRAM total, and supported channels before recording.

## 2. Launching a Recording Session
Always pass `--json-events` (clean single-line NDJSON on stdout) and `--duration` (explicit deadline). Use `--stop-file <path>` when you want to stop a background recording cleanly on demand.

```powershell
# Monitor a specific game/app at 10 Hz with VODKA log event tagging
ivmon record `
  --proc vodka `
  --hz 10 `
  --profile full `
  --duration 7200 `
  --out .\run_01 `
  --log "D:\Games\Vodka\logs\launcher.log" `
  --log-preset vodka `
  --stop-file .\run_01.stop `
  --json-events
```

To stop early cleanly, create the stop file: `New-Item .\run_01.stop -ItemType File`.

## 3. Post-Analysis Workflow
1. Read `<out>.summary.json` first (percentiles, hidden VRAM `hidden_gap_mb`, NVML `throttle_pct`, `session_drift`, `event_counts`).
2. Read `<out>.compact.csv` to spot state transitions, spikes, or drifts without flooding context.
3. Zoom into any suspicious window at full 100 ms resolution:
   ```powershell
   ivmon slice .\run_01.vmon --from 410 --to 430 --out .\spike.csv
   ```
4. Re-tune deduplication without re-recording:
   ```powershell
   ivmon compact .\run_01.vmon --tol vram=32,card=48 --debounce 2
   ```
