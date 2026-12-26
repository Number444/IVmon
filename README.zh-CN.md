# IVmon

[English](README.md) | [简体中文](README.zh-CN.md)

**IVmon** 是一款用 Rust 编写的超轻量、高频 Windows 硬件、进程与 **零侵入 ETW 帧率** 遥测黑匣子，专为 **AI Agent** 与深度性能诊断打造。

它将全分辨率 GPU、显存、内存、CPU、**通用 FPS / 帧时间（1% Low / P99 / 卡顿帧）**、降频原因与外部应用日志事件，压缩写入极小、防崩、无损的列式二进制容器（`.vmon`）——**零进程注入**、**零游戏叠加层**、**零 GC 停顿**、**零子进程拉起**。

![IVmon 多轮迭代优化与效率总览](assets/ivmon-overview.png)

## 为什么选择 IVmon？

- **近乎零观测者效应**：原生单文件静态编译（**`1.32 MB`**，Rust + 静态链接 `zstd`）。直调 `nvml.dll`、原始 `pdh.dll` 计数器（全路径零分配 UTF-16 匹配 + WDDM TDR 自动自愈）、Win32 API 与内核 ETW，由 `CreateWaitableTimerExW(HIGH_RESOLUTION)` 零漂移驱动——**22 通道全量单次采样约 `0.032–0.036 ms`**（10 Hz 稳态估算 CPU **`0.002%`**，物理内存工作集仅 **`1.9 MB`**）。
- **完全解耦的零侵入 ETW 帧率监控（`v0.2.0`）**：订阅 Windows 内核 `Microsoft-Windows-DXGI` 与 `Microsoft-Windows-D3D9` `Present` 事件（内核态 Event ID 过滤 + 12 KB 无锁 SPSC 环形缓冲 + 5.6 KB 固定多分辨率直方图），通吃 D3D9/11/12、Vulkan（DXGI Swapchain）、DLSS/XeSS/FSR 帧生成及 GPU 加速桌面应用，不注入 DLL、不触发反作弊。默认开启，若环境缺少 ETW 权限或运行期异常，会明确输出 `fps_error` 报错并仅回退关闭 `fps`，**绝不暂停或中断其他通道录制**。
- **高频无损极简存储（`.vmon` v1）**：列式分块编码（`Delta → ZigZag → LEB128 Varint → Zstd`，复用限 32 KB 窗口压缩器防内存波动），将 10 Hz 全量遥测压至 **`~3–12 B/sample`**，按块/按秒独立落盘防异常断电丢数据。
- **根因级可观测性**：同毫秒时间轴并列记录 NVIDIA 物理显存（`NVML`）、单进程 WDDM `Local`/`Shared` 显存（`PDH`）、适配器专用显存与精确帧时间（`1% Low` / `0.1% Low` / `P99` / `≥50ms` & `≥100ms` 卡顿），自动暴露隐藏驱动/录制显存差值（`hidden_gap_mb`）、降频原因占比（`throttle_pct`）与外部日志异常。
- **为 AI Agent 原生设计**：所有采集参数均可通过 CLI 精细控制（`--proc`、`--pid`、`--hz`、`--channels`、`--profile`、`--no-fps`、`--tol`、`--debounce`、`--log-match`、`--stop-file`、`--json-events`），内置 `capabilities` 自检、严格单行 NDJSON 生命周期事件及即插即用 [`SKILL.md`](SKILL.md)。

## 多轮迭代优化实测对比

| 指标 | `v0.1.0` 初版 | `v0.2.0`（接入 ETW FPS） | `v0.3.1`（当前版） | 提升幅度 |
|---|---|---|---|---|
| **全通道单次采样耗时** | `0.057 ms` | `0.047 ms` | **`0.032–0.036 ms`** | **-37%~44%** |
| **PDH 显存采集耗时（主瓶颈）** | `0.044 ms` | `0.039 ms` | **`0.024 ms`** | **-45%**（原始计数器 + 零分配 UTF-16 + TDR 自愈） |
| **ETW FPS 单次 `poll()` 耗时** | — | `0.000 ms` | **`0.000 ms`** | 无锁 SPSC 环形缓冲 + `<0.2ms` 重复帧去重 |
| **物理内存工作集（Working Set）** | `35.8 MB` | `35.8 MB` | **`1.9 MB`** | **-95%**（冷页回收 + 全流式读写） |
| **10 Hz 稳态估算 CPU 占用** | `0.004%` | `0.003%` | **`0.002%`** | **-50%** |
| **1000 样本列式块编码耗时** | `0.23 ms` | `0.23 ms` | **`0.13–0.17 ms`** | 复用 32 KB 窗口 Zstd CCtx |
| **单文件二进制体积** | `2.55 MB` | `2.60 MB` | **`1.32 MB`** | 较 `v0.2.0` **-49%** |
| **无损 `.vmon` 存储密度** | `~3–9 B/样本` | `12.5 B/样本`（6s） | **`11.98 B/样本`**（6s） | 长会话低至 `~3–6 B/样本` |

*（测试环境：NVIDIA GeForce RTX 4060 Laptop 8 GB、Windows 11、16 逻辑核心，`ivmon bench --samples 1000` 及 10 Hz 真实录制实测。纯 `fps+ram+cpu` 模式仅占 `1.0 MB` 物理工作集 / `1.1 MB` 私有内存。）*

## 安装方式

### 方式一：PowerShell 一键安装（推荐，无需 Rust 环境）

自动下载最新预编译 `ivmon.exe`（附 SHA-256 校验）与 `SKILL.md` 至 `%LOCALAPPDATA%\Programs\IVmon`，并加入用户 `PATH`：

```powershell
irm https://cnb.cool/Number4444/IVmon/-/git/raw/main/install.ps1 | iex
```

若在 CMD、Git Bash 或受限执行策略终端中运行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://cnb.cool/Number4444/IVmon/-/git/raw/main/install.ps1 | iex"
```

### 方式二：直接下载预编译单文件

前往 [CNB Releases](https://cnb.cool/Number4444/IVmon/-/releases/latest)（或 GitHub 镜像）下载独立 `ivmon.exe`（`1.32 MB`，零外部依赖）放入任意 `PATH` 目录即可。

### 方式三：通过 Cargo 从源码安装

```powershell
cargo install --git https://cnb.cool/Number4444/IVmon.git
```

> **关于 ETW 帧率监控权限**：开启内核级 ETW 实时追踪需要管理员权限，或将当前 Windows 用户一次性加入 `Performance Log Users` 组（执行 `net localgroup "Performance Log Users" %USERNAME% /add` 后注销重登，此后普通权限即可用）。若无权限，IVmon 会明确输出 `fps_error` 提示并自动跳过 `fps`，其余通道照常录制不中断。

## 快速上手

```powershell
# 1. 自检本机 GPU、PDH LUID、ETW FPS 可用性与支持通道（JSON）
ivmon capabilities

# 2. 运行内置采样延迟、内存占用与列式压缩压测
ivmon bench --samples 1000

# 3. 10 Hz 全通道录制任意目标进程（GPU + 显存 + 内存 + CPU + ETW FPS）
ivmon record --proc Cyberpunk2077 --hz 10 --profile full --out .\session --json-events

# 4. 显式关闭 ETW FPS（零 ETW 会话、零后台线程）
ivmon record --proc Cyberpunk2077 --hz 10 --no-fps --out .\session_nofps

# 5. 全系统 60 秒监控（未指定 --proc 时自动追踪前台主渲染进程帧率）
ivmon record --duration 60 --hz 10 --out .\sys_60s

# 6. 联合共享只读外部日志正则打点 + stop-file 优雅停止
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

### 离线复盘子命令

每次录制结束自动生成 `<out>.vmon`、`<out>.summary.json`（各指标百分位、精确 `fps` / `1% Low` / `0.1% Low` / `P99` / 卡顿计数、`hidden_gap_mb`、`throttle_pct`、`session_drift`、`event_counts`）以及 `<out>.compact.csv`（去重稳态时间线）。随时可对 `.vmon` 二次查询：

```powershell
# 查看文件元数据、分块数、压缩率与时间轴事件
ivmon inspect .\session.vmon

# 无损拉取指定卡顿窗口（120s..135s）的 100ms 级原始 CSV 切片
ivmon slice .\session.vmon --from 120 --to 135 --out .\stutter_slice.csv

# 重算指定时间段的 summary.json
ivmon summary .\session.vmon --from 60 --to 300

# 离线重调去重死区容差（无需重录）
ivmon compact .\session.vmon --tol vram=32,card=48,gpu=8,fps=6 --debounce 2 --out .\tight.compact.csv
```

## 通道与预设（Profiles）

Agent 可在启动时通过 `--profile`、`--channels` 或 `--no-fps` 按需裁剪开销与数据范围：

| 通道 | 采集指标 |
|---|---|
| `gpu` | `card_used_mb`、`gpu_util_pct`、`mem_util_pct`、`temp_c`、`power_w`、`gpu_clock_mhz` |
| `gpu_ext` | `throttle_mask`（NVML 降频位掩码：功耗墙、温度墙、空闲等） |
| `vram_proc` | `adapter_ded_mb`、`target_local_mb`、`target_shared_mb`、`other_local_mb`、`other_shared_mb`、`top_others`（慢通道） |
| `ram` | `sys_ram_avail_mb`、`target_ram_ws_mb`、`target_ram_pm_mb`、`target_handles`（慢通道） |
| `cpu` | `target_cpu_pct`（归一化至整机逻辑核心数） |
| `fps` | `fps`、`frame_ms_avg`、`frame_ms_max`、`presents`，以及会话级精确 `1% Low` / `0.1% Low` / `P99` / `≥50ms` 与 `≥100ms` 卡顿统计（内核 ETW） |

- `--profile full`：`gpu,gpu_ext,vram_proc,ram,cpu,fps`（默认；`fps` 失败时报错回退不暂停）
- `--profile vram`：`gpu,vram_proc,ram`
- `--profile lite`：`gpu,ram,cpu`（完全跳过 PDH 与 ETW）

## AI Agent 接入

详见 [`SKILL.md`](SKILL.md)，提供即插即用的 Agent 技能规范：涵盖 `capabilities` 能力自检、`--json-events` NDJSON 解析、`--stop-file` 生命周期控制，以及 `summary.json` → `compact.csv` → `slice` 渐进式钻取复盘流程。

## 从源码构建

需要 Windows 环境下的 Rust（`x86_64-pc-windows-msvc`）与 Visual Studio Build Tools：

```powershell
cargo build --release -j 8
# 产物：target\release\ivmon.exe
```

## 开源协议

MIT — 详见 [LICENSE](LICENSE)。
