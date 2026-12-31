# Rusterm macOS System & Per-Session Agent Tree Metrics

This document specifies the architecture, measured sampling overhead, UI redraw trade-offs, and acceptance criteria for real-time host resource monitoring (CPU, GPU, Memory/Swap, Disk space & I/O) and per-session agent process-tree accounting in `rusterm`.

## 1. Motivation

When running dozens to hundreds of concurrent coding agents on one Apple Silicon Mac, users need immediate visibility into two questions without leaving the terminal or opening Activity Monitor:

1. **Is the machine saturated?** (CPU saturation, unified memory pressure/swap thrashing, GPU utilization, or low disk space from Rust/Node build artifacts.)
2. **Which session/agent tab is responsible?** (Exact process-tree CPU%, RSS memory, and descendant process count rooted at each live `rusterm` session's shell PID.)

External tools (`ps`, `top`, `iostat`, `vm_stat`) spawn processes and add millisecond-scale overhead per sample. `rusterm` instead queries macOS kernel APIs directly in-process on a single background sampler thread.

## 2. Zero-Subprocess Sampling Architecture (Apple Silicon macOS)

All sampling runs on one dedicated background thread (`rusterm-sys-metrics`) at a **2.0 second** cadence, using direct Mach, IOKit, BSD `sysctl`, `statvfs`, and `libproc` syscalls.

| Metric | macOS Kernel / Framework API | Measured Cost |
|---|---|---|
| Host CPU% (total / user / sys) | `host_statistics(HOST_CPU_LOAD_INFO)` delta ticks | ~2.4 µs (combined) |
| Host Memory, Swap & Pressure | `host_statistics64(HOST_VM_INFO64)`, `sysctl("vm.swapusage")`, `sysctl("kern.memorystatus_vm_pressure_level")` | (included above) |
| Host GPU Util % & Wired Unified VRAM | Cached `IOServiceGetMatchingServices("IOAccelerator")` `io_registry_entry_t` -> `IORegistryEntryCreateCFProperty("PerformanceStatistics")` (`"Device Utilization %"`, `"In use system memory"`) | ~2.0 µs |
| Host Disk Free / Total Space | `statvfs("/")` | ~1.4 µs |
| Host Disk Read / Write MB/s | Cached `IOBlockStorageDriver` `io_registry_entry_t` handles -> `IORegistryEntryCreateCFProperty("Statistics")` (`"Bytes (Read)"`, `"Bytes (Write)"`) delta | ~56.5 µs |
| Per-Session Agent Tree (procs, CPU%, RSS) | One `sysctl(KERN_PROC_ALL)` for the id, parent and start time of every process (the call of `claude_scan`, `claude_session::list_processes`), then `proc_pidinfo(PROC_PIDTASKINFO)` only for the processes of the tabs: their trees, and what left them and still runs | ~225 µs for 940 processes, then ~1 µs for each process of a tab |
| **Total per 2.0 s sample** | **Zero subprocess spawns** | **below 1 ms with 940 processes (#453: 2.2 ms when each process was asked twice)** |

### IOKit Handle Caching & Graceful Degradation

- Walking the IORegistry tree on every tick costs ~1.1 ms. The sampler resolves `IOAccelerator` and `IOBlockStorageDriver` `io_registry_entry_t` handles **once at startup** (releasing them cleanly on `Drop`), reducing steady-state GPU reads to ~2.0 µs and disk I/O reads to ~56.5 µs.
- If an IOKit service or property is unavailable (e.g., restricted sandbox, virtualized CI runner, or missing GPU driver), the corresponding fields degrade cleanly to `None` / `0` without failing or logging noise.
- A process that joins the processes of the tabs without being new (a tab that is added with programs that already run) shows 0 % CPU for one sample, because its time was not read before.
- Per-session CPU% is computed from delta `pti_total_user + pti_total_system` Mach time across the 2.0 s interval summed over the session's root shell PID and all live descendants (so multi-core workloads can exceed 100%, matching `top` / Activity Monitor).

## 3. UI Redraw & Two-Tier Noise Trade-Off (`surface` + `weave-desktop`)

In `surface` + `weave-desktop`, every signal update rebuilds the `MicroDom` tree and re-shapes changed `glyphon::Buffer` text runs, and **any change to node count or tree topology destroys and rebuilds `surface::LayoutEngine`'s `TaffyTree`**. To keep idle and active redraw cost negligible:

### Cadence & Deadband Coalescing

- The background sampler polls every **2.0 seconds**.
- While nobody sees the window (`src/seen.rs`) it takes the numbers (CPU, memory, totals) only every **10 seconds**, and at once when the window can be seen again or a key shows that it is in use. They are only drawn. Every 2 seconds it still reads the list of processes and follows the tree of each tab: a process is listed as having left a tab only when such a look saw it in the tab's tree before, also one that left while the window was covered. CPU % of the first sample after that is the average since the last one (#453). `claude scan` and `context usage` keep their times: what they find is saved and decides what a restart resumes.
- When the Telemetry Panel is **closed**, the sampler only wakes Weave if a quantized Top Bar value or alert state actually changed:
  - `|ΔCPU| >= 2%`
  - `|ΔGPU| >= 2%` (only when GPU segment is shown, i.e., `gpu_pct >= 20`, or crossing the 20% visibility threshold)
  - `|ΔMem| >= 0.2 GB`
  - `|ΔDisk| >= 0.2 GB` (only when Disk segment is shown, i.e., `disk_avail_gb < 60.0`, or crossing the 60 GB / 20 GB thresholds)
  - Alert severity tier changed (`Normal` / `Warning` / `Critical`)
  - Per-session active tree summary changed for the currently visible session
- When the Telemetry Panel is **open**, each 2.0 s sample pushes the full updated snapshot so live R/W MB/s, GPU, and per-session rankings stay current.
- System metrics are purely transient and **never** trigger `workspaces.json` (`Saver`) writes.

### Tier 1 — Top Bar Calm Adaptive Pill (`id="sys-capsule"`)

Placed in the Top Bar beside `rush-capsule`, clicking `sys-capsule` toggles the Telemetry Panel.

- **Fixed 1-Node Topology**: `sys-capsule` always renders **exactly one mono `Role::Text` node** inside its button container, regardless of whether optional GPU or Disk segments are present. Adding or removing segments changes only the text string, never `MicroDom` topology.
- **Adaptive Format**:
  - Base: `CPU <n>% · Mem <used>G`
  - Conditional GPU segment: append ` · GPU <n>%` **only** when `gpu_pct >= 20`.
  - Conditional Disk segment: append ` · Disk <avail>G` **only** when `disk_avail_gb < 60.0`.
- **Semantic Alert Colors** (using `src/look.rs` tokens):
  - **Normal** (`ON_SURFACE` on `SURFACE_HIGH`, or `ON_SECONDARY_CONTAINER` on `SECONDARY_CONTAINER` when panel is open): default calm state.
  - **Warning** (`WAITING` amber): `disk_avail_gb < 60.0`, or `cpu_pct >= 85`, or memory pressure warning (`mem_pct >= 85` or `pressure_level == Warn`).
  - **Critical** (`ERROR` red): `disk_avail_gb < 20.0`, or memory pressure critical (`mem_pct >= 94` or `pressure_level == Critical`).

### Tier 2 — Tab Inspector & Telemetry Panel Full Detail

- **Tab Inspector (`src/inspector.rs`)**:
  - When the current session has live process-tree activity (processes, CPU `>= 1%`, or RSS `> 0`), its Resources section shows the totals (e.g., `14 processes, 142% CPU, 1.8 GB`).
- **Telemetry Panel (`src/telemetry_view.rs`)**:
  - **Host & Agent Fleet Resources** strip (4 equal compact cards above or alongside the Rush cards):
    1. **CPU**: `<total>%` headline + `user <u%> · sys <s%>`
    2. **GPU**: `<util>%` headline (or `N/A`) + `wired <vram>G`
    3. **Memory**: `<used>/<total>G` headline + `swap <swap>G · <pressure>`
    4. **Disk**: `<avail>G free` headline + `R <r> · W <w> MB/s`
  - **Session Resource Breakdown** card using **fixed-slot topology virtualization** (`VISIBLE_SESSION_ROWS = 6`):
    - Always emits exactly 6 structurally identical row slots (`telemetry-session-row-0` .. `telemetry-session-row-5`), sorted by highest CPU% then RSS.
    - Each slot shows session label (`workspace / tab`), process count, CPU%, and RSS GB; unused trailing slots emit identical transparent placeholder nodes so `MicroDom` node count is invariant across 0, 3, 6, or 50+ live sessions.

## 4. Acceptance Criteria

1. **Zero-Subprocess Native Sampling**: `src/sys_metrics.rs` collects host CPU%, Memory/Swap/Pressure, GPU util% + wired VRAM (with cached `IOAccelerator` handle), Disk free/total + R/W MB/s (with cached `IOBlockStorageDriver` handles), and per-session process-tree metrics (`procs`, `cpu_pct`, `rss_bytes`) with zero `Command::new` subprocess spawns.
2. **Process-Tree Accounting**: Given a parent PID and child/grandchild processes, the tree walker accurately sums descendant count, RSS, and delta CPU% under the owning `SessionId`, ignoring unrelated processes.
3. **Deadband Coalescing**: Unit tests verify that sub-threshold jitter (`|ΔCPU| < 2%`, `|ΔMem| < 0.2 GB`, etc.) produces **0** UI wake notifications when the Telemetry Panel is closed, while threshold crossings (`>= 2%` CPU, GPU crossing 20%, Disk crossing 60 GB / 20 GB, or alert tier changes) wake immediately.
4. **Tier 1 Adaptive Pill & Fixed 1-Node Topology**:
   - `sys-capsule` renders `CPU <n>% · Mem <used>G` in normal conditions.
   - Appends ` · GPU <n>%` iff `gpu_pct >= 20`, and ` · Disk <avail>G` iff `disk_avail_gb < 60.0`.
   - Applies `ON_SURFACE` (Normal), `WAITING` (Warning), and `ERROR` (Critical) according to the exact thresholds above.
   - Subtree `MicroDom` node count of `sys-capsule` is **identical** across all combinations of GPU/Disk segment visibility.
   - Clicking `sys-capsule` toggles `telemetry_open`.
5. **Tier 2 Fixed-Slot Virtualization**:
   - The Tab Inspector displays the current session's process totals (`14 processes, 142% CPU, 1.8 GB`).
   - Telemetry Panel displays Host CPU, GPU, Memory, and Disk cards plus `VISIBLE_SESSION_ROWS = 6` fixed slots (`telemetry-session-row-0..5`).
   - Harness test proves `telemetry-panel` `MicroDom` node count is **100% invariant** across 0, 3, 6, and 50 sessions.
6. **No Persistence Churn & Clean `--sample`**: Updating `Rusterm.sys_metrics` never triggers `Saver` writes; `--sample` (`src/sample.rs`) populates realistic host and per-session metrics matching the historical `Rusterm Design` Claude Design artboard (https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Telemetry-Rush-telemetry; active UI design now lives in Folio project `Rusterm Design`).
7. **Verification**: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked` pass with pinned `surface`/`weave` revisions untouched (implemented in `src/sys_metrics.rs`).
