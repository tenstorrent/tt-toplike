# TT-Toplike-RS Development Log

Rust implementation of tt-top (Python) for real-time Tenstorrent hardware
monitoring. Binaries: `tt-toplike` (dispatcher), `tt-toplike-tui`,
`tt-toplike-app`/`tt-toplike-egui` (egui GUI).

> **Agent guidance lives in this file.** This project uses `AGENTS.md` (no
> separate `CLAUDE.md` — the two used to be a symlink; the symlink is gone as
> of Sept 2026, `AGENTS.md` is the sole source) for project notes,
> conventions, and the development log. Log "what happened?" succinctly: the
> prompt, key decisions, and notable moments — this file was condensed
> September 2026 after growing to 5,300+ lines; keep new entries tight.

This log is condensed: each phase below is compressed to origin, root
cause/decision, and the lesson worth keeping. Full code diffs, build
transcripts, and screenshots live in git history — `git log --grep "Phase
N"` or `git show <version tag>` if you need the original detail.

---

## Build & test gotchas (current)

* A `build-deb.sh` run leaves an **untracked** `.cargo/config.toml` + partial
  `vendor/` in the tree that redirects all crate lookups to `vendor/` for
  network-free dpkg builds. That vendor set is incomplete (missing
  `all-smi-luwen-*` and most deps), so a normal `cargo build` fails with
  *"no matching package named `all-smi-luwen-core`"*. Move `.cargo/config.toml`
  aside to build/test against the real registry cache, then restore it.
* After `cargo build --release`, copy every shipped binary into `~/.local/bin`
  (`cp target/release/tt-toplike{,-tui} ~/.local/bin/`) or a stale one already
  on `$PATH` shadows it. `install.sh` handles `tt-toplike-tui`/`tt-toplike-egui`
  via `cargo install` but not the `tt-toplike` dispatcher — copy that by hand.
* `all-smi-luwen-*` crates are **optional**, gated behind the `luwen-backend`
  feature — default builds don't need them.
* Adding a field to `ServiceState` / `TickSample` / `RemoteInference` /
  `SmbusTelemetry` is a compile error at **every** struct literal, including
  test-only ones — update all enumerated sites (the test build is where a
  missing field bites). `smbus_smooth::apply_ema` enumerates `SmbusTelemetry`
  fields by hand and has silently dropped new non-string fields twice
  (Phase 25, Phase 28) — check it explicitly, the compiler won't.
* TUI convention: **left-side and bottom borders only, never right-side border
  characters** (`╔`/`║`/`╚`) — variable-width box glyphs wrap when the terminal
  is even one column narrower than expected. Panels/overlays must size to their
  widest content in real display columns (unicode-width), never clip.
* A `Paragraph` clips instead of wrapping — any fixed-width panel/sidebar row
  needs its width budget checked against a *worst-case* test fixture (one
  that actually sets the fields being measured), or a new row can silently
  overflow and clip its own headline number (bit twice: legend overlay
  Phase "July 2026", Insights GDDR row Phase 28).
* CI runs every job with `cargo … --locked`; a version bump must regenerate
  `Cargo.lock` **before** committing or all `--locked` jobs fail.
* `cargo clippy --lib --features tui -- -D warnings` (the literal CI
  invocation) differs from `cargo test --lib`: code used only under
  `#[cfg(test)] mod tests` compiles under `test` but can dangle as "unused"
  under clippy's exact flags. Run the real CI command, not just the test
  suite, before signing off (bit Phase 27).
* A relative path is meaningless without the cwd it was written against, and
  a file watcher on a nonexistent path fails **silently and permanently**
  rather than erroring — always resolve a target process's own relative
  paths via its `/proc/<pid>/cwd`, never the monitor's own cwd (bit the
  Training view's checkpoint watcher twice — once for the config path, once
  for the checkpoint path itself, Phase 32/33).
* Position-vs-identity: never index into a `Vec` of per-channel/per-device
  data by loop position — index/look up by the real id field (`.channel ==
  idx`, `device.index`). A dropped malformed entry, a sparse tt-smi snapshot,
  or an ARC-dead chip all silently misattribute state otherwise (recurred at
  least 3 times: Phase 25 device ordering, Phase 28 GDDR channels, Phase 36
  Compact-tier header).
* An "instrument" (a status row, a phase detector) that reports a confident
  reading from data it never actually received is worse than reporting
  nothing — distinguish "measured zero" from "no data" explicitly (ETH
  `0/12 live` bug, Defrag phantom `4×RUN` on idle hardware; Phase 34).
* Forwarding a target/child process's own environment (or its self-reported
  `PATH`) into a locally-spawned shell is a privilege-escalation vector on a
  shared box — allowlist specific env vars instead of copying wholesale, and
  invoke interpreters by absolute path (`/bin/sh`), never a bare-name lookup
  that resolves against an attacker-influenced `PATH` (Phase 27, Phase 31).

---

## Add a viz

A viz is a full-screen view that you add without touching shared code. The reference is
`docs/viz-plugins.md`; read it before you write anything. This is the short recipe.

**Commands in a checkout.** In a checkout of the repository, run every `tt-toplike ...` command below
as `cargo run --features tui --bin tt-toplike-tui -- ...` (for example `cargo run --features tui
--bin tt-toplike-tui -- viz list`). The plain `tt-toplike ...` form is for an installed binary. A Rust
plugin needs a rebuild, and `cargo run` does that. A YAML file needs none.

1. **Pick a tier.** A YAML file is the default: gauges, sparklines, tables, a log, a grid, a heat
   strip or text, with colours that change at thresholds. Use a Rust folder only when you need your
   own drawing, state between frames, or a `[viz.<id>]` setting.
2. **Read the signal names** in `src/bus/signals.rs`. Use a name from that file. A viz cannot add a
   signal. (`tt_fan_speed_rpm` is fan speed; `tt_tdp_w` is the chip's live power draw; `tt_asic_temperature_celsius`
   is temperature.)
3. **Run the scaffold.**
   * YAML: `tt-toplike viz new <name> --yaml` writes `viz/<name>.yaml` in a checkout (or the user
     folder `~/.config/tt-toplike/viz/` elsewhere). Edit that one file.
   * Rust: `tt-toplike viz new <name>` (in a checkout) copies `src/viz/plugins/example_pulse/` to
     `src/viz/plugins/<snake_name>/` with `mod.rs`, `tests.rs` and `README.md`. Edit those. Rebuild.
   * `<name>` is kebab-case, at most 48 characters, and not a built-in view name or an existing viz id.
     `tt-toplike viz list` shows what exists.
4. **Run it with no hardware:** `cargo run --features tui --bin tt-toplike-tui -- --mock 4 --viz <name>` (or `tt-toplike --mock 4 --viz <name>` with an installed binary). A viz that is off by default
   needs `--viz <id>` or `[viz] enable = ["<id>"]` in `config.toml`. Open the legend (`l`), explain
   (`!`) and help (`?`) panels to check their text. A YAML file reloads on save within about 2
   seconds.
5. **Test it.** `env -u COLORTERM -u TMUX TERM=dumb cargo test --lib --features tui viz::`. A Rust
   plugin keeps its tests and golden frames in its own folder (`golden/`, made with
   `UPDATE_GOLDEN=1 cargo test --lib --features tui viz::plugins::<snake_name>`; read each new frame
   before you commit it). A YAML file is loaded and drawn at three sizes by
   `src/viz/all_examples_tests.rs`, which needs no file from you.
6. **Never open real hardware in a viz or a viz test.** Read the bus through `ctx.world` (Rust) or a
   widget (YAML). Tests build a fake world with `WorldBuilder` (`src/viz/testkit.rs`). Do not
   import `ttnn` or `ttml`, and do not take a chip lease for a viz.

7. **Before you open a pull request,** run what CI runs: `cargo fmt --all --check`, then
   `cargo clippy --features tui -- -D warnings`, then
   `cargo clippy --no-default-features --features tui,json-backend -- -D warnings`, then the test
   command from step 5.

**What a pull request may touch:** only its own folder `src/viz/plugins/<name>/` (Rust) or its own
file `viz/<name>.yaml` (YAML). It edits no shared file: that rules out `Cargo.toml`, `build.rs`,
`src/cli.rs`, `src/ui`, `src/bus`, the docs and another viz's files. If the viz seems to need a shared change, ask for it
in its own pull request.

**Limits:** full screen only, no keys of its own, no arcade panels, no new signals, no custom
drawing in YAML. The `Viz` trait has no key method. The examples to
copy are `src/viz/plugins/example_pulse/` (reads and draws), `src/viz/plugins/game_of_life/` (keeps state between frames, steps on `ctx.now_mono_ns`, reacts to chip power; use a seeded generator, not `rand` or the system clock) and `viz/examples/thermal-board.yaml`. A test,
`agents_md_recipe_names_real_commands` in `src/viz/docs_tests.rs`, fails when a command named here
is renamed or removed.

---

## Phase 0–1: Planning & Foundation (Jan 11, 2026)

Prompt: "I want to see what this app would be like written in Rust." Research
surfaced **luwen** (official TT Rust hardware-access lib) and **all-smi**
(third-party monitor built on it) — decided on a hybrid backend: Luwen
(direct hardware) primary, JSON (tt-smi subprocess) fallback, user-selectable.
Foundation: `thiserror`-based error types, `Architecture` enum (Grayskull/
Wormhole/Blackhole with per-arch DDR-channel counts and Tensix grid
dimensions), all telemetry fields `Option<T>` for graceful degradation.
Gotcha: `chrono`'s `serde` feature must be enabled explicitly for `DateTime`
serialization.

## Phase 2–4: JSONBackend, CLI, TUI (Jan 11, 2026)

JSONBackend spawns tt-smi as a subprocess with a threaded reader; parser
tries wrapper-format before single-device format (order matters — a wrapper
object can false-match as a single device). CLI via clap: `--backend
[auto|mock|json|luwen]`, `--mock`/`--json` shortcuts, `--devices` filter,
auto-detect tries JSON then falls back to Mock. TUI via Ratatui/Crossterm:
color-coded telemetry table, `q`/`r`/Esc controls, alternate-screen terminal
management.

## Phase 5: Hardware-responsive visualizations (Jan 11, 2026)

Introduced `AdaptiveBaseline`: learns each device's idle power/current/temp
over the first ~20 samples, then shows all activity as *relative change from
baseline* rather than an absolute threshold. This is the load-bearing design
decision behind every later visualization — it makes them universally
sensitive regardless of a given box's absolute power range (a 10% bump reads
the same on a 20W idle chip as a 200W one), and its absence is exactly what
caused the Phase 34 Defrag bug decades later. Starfield: star position = real
Tensix grid topology, color = temperature, brightness = power, twinkle rate =
current; memory "planets" for L1/L2/DDR.

## Phase 6: Luwen backend (Jan 11, 2026)

`detect_chips_silent()` for device discovery, full SMBUS telemetry mapping.
Added `IsTerminal` TTY check before TUI init (clear error instead of a
confusing crash over SSH/pipes).

## Phase 7: Dark mode (Jan 12, 2026)

User: "stay dark mode we're in the terminal too." Removed all background
colors (use terminal default), brightened every foreground color 30-50%,
rounded borders throughout. Lesson: web-app color palettes do not transfer to
terminal UIs — terminal users expect dark backgrounds and bright,
high-contrast foregrounds.

## Phase 8–9: Psychedelic TRON Grid → real DDR/memory hierarchy (Jan 2026)

First TRON Grid cut used static color schemes ("The TRON mode just looks
red. What's the point?") — fixed with full HSV rainbow cycling (position +
time + temperature driven hue) and multi-layer sine-wave interference.
Second round of feedback ("still offers little value") pushed it from
decorative to informational: parsed the real SMBUS `DDR_STATUS` bitmask
(4 bits/channel: trained/training/untrained/error, animated while training)
plus L2 wave activity and a compressed L1 Tensix grid, replacing abstract
colored nodes with actual hardware state. Border-alignment lesson from this
era, later reaffirmed in Phase 16: precise unicode-width math is fragile
(emoji like ⛩ are 2 columns) — a fixed-length separator with consistent
padding often looks just as good and breaks less.

## Phase 10–12: GUI Dashboard, Luwen panics, Sysfs backend (Jan 15, 2026)

Dashboard became the GUI's default view (DDR channels + memory hierarchy +
animated gauges). Testing surfaced that `all-smi-ttkmd-if` **panics** (not
`Result::Err`) when BAR0 PCI mapping fails without permissions or while
active workloads hold the hardware — this crashed the whole app before
JSON/Mock fallback could run. Fixed with `std::panic::catch_unwind` around
Luwen init so the fallback chain actually works. Even with `noc_safe` mode,
Luwen still can't get a BAR0 mapping while an LLM/training job holds the
hardware — so a **SysfsBackend** was added, reading `/sys/class/hwmon/`
directly (kernel-mediated, zero PCI access, safe under concurrent readers,
works while hardware is busy). Trade-off: no SMBUS/firmware/DDR-training
detail, only what hwmon exposes.

## Phase 13: JSON backend redesign + live backend switching (Jan 15, 2026)

Original JSONBackend assumed tt-smi streams JSON line-by-line; in reality
`tt-smi -s` emits one complete snapshot and exits. Redesigned from
persistent-subprocess-with-threading to run-once-per-tick, matching the real
nested schema (`device_info[]` → `board_info`/`telemetry`/`smbus_telem`).
Also added a backend factory + `b` key to cycle backends live (Sysfs → JSON
→ Luwen → Mock) without restarting, requiring the TUI to own
`Box<dyn TelemetryBackend>` instead of borrowing it.

## Phase 14: Safe mode by default (Feb 26, 2026)

User: "Luwen should only be by explicit command." Auto-detect order changed
from Luwen→JSON→Sysfs→Mock to Sysfs→JSON→Mock; Luwen removed from default
Cargo features entirely and made reachable only via explicit `--backend
luwen`. This safety posture has held ever since (reaffirmed permanently in
Phase 25 for a driver-level reason, see below).

## Phase 15–16: Border/warning/scaling cleanup, Memory Dungeon overhaul (Mar 2026)

Fixed hardcoded pixel-width border math that broke on 2-column-wide emoji
(use `chars().count()`, not `len()`); zeroed out compiler warnings; GUI
switched from fixed pixel layouts to percentage-based so it scales with
window size. Memory Dungeon ("still not great" feedback) went from 200 to
600 particles across 4 distinct types (Read/Write/CacheHit/CacheMiss) with
trails, unified single-canvas rendering, and higher saturation — and, per
user insight, ditched precise per-line width calculations for the legend in
favor of a simple fixed-length separator ("choose an approach that gets a
similar result without the calculations... something that looks good
whether it's right, wrong, inside out or void").

## Phase 17–19: Arcade Mode, perf, multi-chip Memory Castle (Mar 19–20, 2026)

Arcade Mode composites Starfield + Memory Castle + Memory Flow into one
screen with a roguelike hero (`@`) whose position/color/pulse are driven by
power (Y), current (X), temperature (color), and heartbeat (pulse) — a
five-telemetry-dimension aggregator including its fading trail. Arcade was
then found sluggish vs. three separate terminals (it renders ~5,000
particle/glyph calcs per frame); fixed with density-reduced constructors
(50% fewer particles) used only in Arcade, while standalone modes kept full
density — and the vibrant color treatment Arcade had was extended to every
standalone mode too, since they'd been left on the old muted palette.
Separately, Memory Castle was found to only ever visualize `device[0]` on a
4-chip box — added per-particle `source_device` tracking, side-by-side
per-device columns, and an HSV hue shift per device for visual separation.

## Phase 20–21: Debian packaging, hardware plurality (Apr 2026)

Two .deb packages (`tt-toplike` TUI, `tt-toplike-egui` GUI) with safe default
features, offline vendored builds (`cargo vendor` + `--frozen`, required for
network-free Debian build daemons), and `Recommends: tt-smi,
tenstorrent-dkms`. Then: topology code hardcoded `chips_per_board = 2`, so
single-chip PCIe cards (p150a etc.) were mislabeled "Board 0/Board 1" instead
of standalone cards — fixed with `is_single_chip_card()`/
`has_multi_chip_boards()`, plus a fleet-grid mode that auto-scales for 32+
chips. Also shipped a noble/jammy .deb build matrix after discovering a
24.04-built binary requires `libc6 >= 2.39`, which 22.04 doesn't have.

## July 2026 — legend truncation, media-server metrics (v0.7.31–33)

Overlay panels hardcoded a 42-column width while content ran 50-66 columns —
`Paragraph` clips rather than wraps, so long lines silently lost their tail.
Fixed by measuring the widest real content line via `unicode-width` and
sizing the panel to fit. Separately, diffusion/video servers
(tt-media-inference-server: SkyReels, SDXL, z-image) showed a blank
inference panel because the metrics parser only recognized the `vllm:`
namespace; they expose `tt_media_server_*` on the same `/metrics` endpoint.
First cut used doc-derived metric names that don't exist on the real server
(`tt-media-inference-server:0.15.0`) — corrected against a live `curl
:8000/metrics`: real signals are `tt_media_server_requests_base_total`,
`tt_media_server_jobs_in_progress` (the missing "in-flight" signal),
`_duration_seconds_total`. Also found: that server's Prometheus
multiprocess mode emits every series **twice, byte-identical** — the
summing parser doubled everything until deduped by `name{labels}` identity.
Lesson: don't trust doc-derived metric names — curl the real endpoint.
⚠️ Metric shape is version-specific; re-curl when the server image changes.

## Phase 22 (design only, not built as its own phase) — Inference Server Monitor

Origin: watching Z-Image-Turbo sit silent for 90+ minutes during first-run
kernel compilation with no progress signal. Design established the
discriminating principle later implemented: CPU% alone can't tell "stuck"
from "compiling" (a tight loop and a real compile both peg CPU); the real
signals are independent progress probes — `.o` file count growth (compiling),
RSS growth (weight loading), open `.safetensors` fds (load cross-check). All
three flat simultaneously = the alarm condition. This shaped the Phase 26+
inference-monitoring work below.

## Phase 23–24: HivemindSweeper (Jul 14–16, 2026, v0.7.34–0.7.40)

New opt-in, read-only `~` mode correlating driver messages (`/dev/kmsg`),
tt-metal compile-cache churn, host/docker log tails, `/proc` device-fd
activity, and the tt-metal Inspector log into one `source × device/host`
decaying heat board plus a filterable live event feed. Built from a 12-task
spec-driven plan: bounded ring buffer of classified events, a
panic-isolated `Collector` trait (each source runs on its own thread behind
`catch_unwind` so one bad collector can't take the engine down), five
auto-spawned collectors, and a user-triggerable `wrap` collector (tail a
file / watch a pid's device-fds / spawn a command — no shell, no env
injection). `/watch` and `/wrap` commands, `hjkl` cursor nav, severity
filter. Hardening pass afterward fixed: a key-binding collision (`l` bound
to cursor-right, shadowing the global legend key); `procfs` classifying
almost everything as "unknown" (fixed by classifying on cmdline/loaded
libraries, not just process `comm`, plus a pid→source cache so closes match
their opens); a fan-RPM display bug (firmware's all-ones sentinel
`0xFFFF`/`0xFFFFFFFF` means "not reported," not literally 65535 RPM); added
a KITT-style activity scanner bar and `--mode hivemind` CLI alias.

## Phase 25: Telemetry expansion (Aug 2026, v0.8.0)

Ten-task effort closing gaps in both safe (sysfs) and Luwen telemetry paths:

- **Sysfs**: switched from fixed sensor indices to label-matched hwmon
  attributes (`*_label`); real per-board limits from `*_max` files instead of
  hardcoded constants. Discovered a *second* tt-kmd sysfs surface,
  `/sys/class/tenstorrent/tenstorrent!N/`, exposing static attrs
  (`tt_card_type` — replaces a ~1.2s `tt-smi` startup probe entirely) and
  dynamic ones (`tt_aiclk`, `tt_heartbeat`) that sysfs mode previously
  hardcoded to `None`.
- **Live PCIe bandwidth**: reads tt-kmd's `pcie_perf_counters/`, exposed as a
  new backend trait method that defaults to `None` so only sysfs/hybrid
  need implement it.
- **tt-smi schema drift**: tolerant parsing for `board_info` (PCIe
  speed/width sometimes numeric, sometimes string), a real fan-telemetry bug
  (`FAN_SPEED` and `FAN_RPM` are *both* present on Blackhole but only one is
  real — the other is a `0x0` sentinel, so `.or()` silently picks the wrong
  one; needed an explicit sentinel-aware preference), tt-smi 6.x's new
  `processes[]` array, and inconsistent vLLM KV-cache metric names across
  builds (`gpu_cache_usage_perc` vs `kv_cache_usage_perc`).
- **Luwen crate migration**: moved off a 13-months-stale third-party fork
  (`all-smi-luwen-*`) onto the official `luwen-api`/`luwen-pci`/`luwen-def`
  crates — gained Blackhole GDDR temps/ECC, harvesting masks, thermal trips.
  `luwen-api`'s own `detect_chips_silent` has **no hardware transport** (that
  lives in `luwen-pci`) and a different argument contract than the old
  fork's — the first migration attempt called it with an empty root-chip
  list and silently detected nothing.
  Hardware-verified live on 4× idle Blackhole; **not** verified on Wormhole/
  Grayskull or under load. Verification itself found real bugs: Blackhole
  never assigns per-ARC health registers (only a shared heartbeat), so a
  hardcoded `Some(0)` there made the stall detector flag every healthy card
  as `Stalled`; `thm_limits` was a raw, undecoded register used directly as
  a °C trip point; ETH numerator (`eth_live_status`) was left unpopulated
  while the denominator was, producing `0/12 live` on healthy links.
- **Device-index ordering bug** (safe path): `SysfsBackend` assigned device
  indices in raw `readdir` order — not stable across boots — while
  `HybridBackend` joins tt-smi metadata to it *by index*, so every card
  could silently display another card's telemetry. Fixed by sorting by bus
  ID before assigning indices.
- **Why Luwen stays launch-only forever**: beyond the original "can disrupt
  workloads" reasoning (Phase 14), holding `/dev/tenstorrent/N` open on
  modern tt-kmd participates in driver-managed power-state aggregation
  across *all* openers and can block `O_EXCL` openers like `tt-flash` — an
  idle monitor has no business being a silent party to another tool's
  exclusive-access contract.

## Phase 27: Direct (non-Docker) vLLM detection (Aug 27, 2026, v0.9.0)

The `[i]` Inference Server panel only detected Docker-launched servers.
Added `Source::Host { pid }` alongside `Source::Docker { container }`, and
`parse_direct_vllm` to recognize a bare `vllm serve <model>` or
`server_example_tt.py` launch — gated on `MESH_DEVICE`/`TT_METAL_HOME` being
present in *that process's own* environment (no `/dev/tenstorrent` cmdline
analogue for a bare host process). `SystemProbe` scopes CPU/RSS to the whole
process tree the launch spawned (compile children, device workers), since a
bare process has no cgroup boundary the way a container does. Review caught
two defects invisible to any single task: a liveness heuristic calibrated
for `python3` entrypoints misread a pip console-script's process name and
would have reported `Down` for the entire silent compile/load window this
feature exists to illuminate; and `host_exec` forwarded the target's full,
self-reported environment (a `LD_PRELOAD`-class risk) instead of an
allowlist. **Not hardware-verified** — no real `tt-model serve` launch was
available while building this.

## Phase 28: Per-GDDR-channel telemetry (Aug 28, 2026, v0.10.0)

tt-smi ≥ 6.3.0 exposes real per-channel GDDR data (training/BIST/harvested/
enabled/dual-location temp/directional ECC), replacing the old packed
4-bit-per-channel register. Wired into five visualization consumers (chip
portrait, Memory Flow, Memory Castle, Starfield, Insights sidebar), all
falling back to the old packed-register decode when the new block is
absent. The whole-branch review (after each of 9 tasks already passed its
own scoped review) still found: the new Insights row overflowed the
sidebar's column budget because the test fixture measuring it never set the
new field; Starfield rendered 8 real channels next to 4 fallback ones
inconsistently on Blackhole because the loop bound came from
`memory_channels()` (12) instead of the real channel list length; and a
spec requirement (ECC row should source from real per-channel data) was
simply dropped during plan-writing and the task reviewer verified the
*omission* as correct. **Not hardware-verified** — no tt-smi ≥ 6.3.0 box was
available at ship time.

## Phase 29: Defrag real data + idle-EVICT bug (Aug 28, 2026, v0.10.1)

Once a real tt-smi 6.3.0 box was available, wired Defrag's channel state to
it (new `bist_fail`/`uncorr_flash` visual states). User then reported
eviction happening "even on idle" — rather than assume the new change was
the cause, built the previous commit's binary in an isolated worktree and
A/B-tested both live: **both** evicted repeatedly, proving the bug
pre-existed. Root cause: `idle_power` (the eviction baseline) was captured
from a single unsmoothed raw power sample at the Idle→Running transition
instead of the smoothed `power_ema` used at the other two capture sites —
one noisy low sample could set an artificially low baseline and trigger a
false evict cycle on a chip that never actually loaded anything.

## Phase 30: Inference roster dedup (Aug 28, 2026, v0.10.2)

A real multi-chip `tt-model serve` launch showed "26 devices, +18 more" in
the roster. Root cause: `fork()` preserves the parent's full cmdline and
environment, so every vLLM worker/engine-core child process independently
matched the Phase 27 detection heuristic and was counted as its own
service (keyed per-pid). Fixed with `is_match_root`, which walks a matching
process's ancestry and drops any match whose ancestor also matches — keeps
only the root of each family. Found from a live screenshot; the fix itself
was not re-observed live before release.

## Phase 31: `/code-review` findings (Aug 28, 2026, v0.10.3)

Six findings from a full-branch review, all resolved:
1. **PATH injection (Critical)** — `host_exec` forwarded the target
   process's self-reported `PATH` onto a bare `Command::new("sh")` lookup;
   empirically verified exploitable with a throwaway test harness before
   fixing. Fixed with an absolute `/bin/sh` path and a fixed conservative
   `PATH`. First regression-test draft was vacuous (faked the wrong binary,
   passed against both vulnerable and fixed code) — rewritten to fake `sh`
   itself and confirmed genuinely red/green.
2. **Four GDDR correctness gaps** — a leftover 8-channel index cap
   discarding Blackhole's channels 8-11; Starfield checking `harvested` but
   not `enabled`; two rows falling back to old data only on `None`/empty,
   not on "present but yields nothing usable"; ECC counters as plain `u64`
   conflating "missing" with "zero" (widened to `Option<u64>` across ~5
   files — a bigger refactor, explicitly confirmed with the user first).
3. **Redundant per-tick I/O (Minor)** — one probe cycle re-read
   `/proc/<pid>/environ` up to 4× and re-walked the process tree twice,
   spawning two `ps` subprocesses; fixed with a 500ms per-pid memoization
   cache (asked the user before doing this one too, given it touched the
   same code as the security fix).

## Phase 32–33: Training view (Aug 29–30, 2026, v0.11.0–0.11.1)

New view watching live tt-train (a compiled C++ binary with no dashboard of
its own — every line shape verified against the real source, not docs).
Auto-attaches via `readlink /proc/<pid>/fd/1`: a regular file (stdout
redirected to a log) is tailed live; a pipe or tty is honestly reported as
un-recoverable rather than faking a curve. Nine independent color channels
encode loss magnitude, forward/backward pass sweep direction, run history,
loss delta direction, chip temp/power, kernel-cache compile state, and
checkpoint saves (detected via mtime polling, the same technique
HivemindSweeper uses for compile-cache churn). Four plan defects were
caught during task review, not by faithful transcription: a false
auto-attach claim in the explain overlay, legend colors that didn't match
the real renderer, a `v`-cycle refactor brief that silently dropped
pre-existing side effects, and a `CheckpointWatch` that swallowed the very
first save of a fresh run (fixed with an `existed_at_start` flag, TDD'd to
fail before the fix landed). Recording a demo of the view (`tt-demo verify`
contact-sheet check) found two more real bugs: the animation was running at
the 10fps *data* rate instead of the 60fps *animation* rate (missing from
`is_anim_mode`); and the checkpoint comet never fired at all, because
`model_path` was resolved against the monitor's own cwd instead of the
trainer's (via `resolve_for_pid`, which already existed for the config path
and simply wasn't called for this one). **Not hardware-verified** against a
real tt-train run when shipped (later verified live in Phase 34's window —
see v0.13.2 in git log).

## Phase 34: Review findings — launch coverage + two silent-instrument bugs (Sep 1, 2026)

Independent hardware review of PR #26 on 4× p300c found three non-blocking
issues:
1. `parse_direct_vllm` only recognized 1 of 4 real vLLM launch shapes in use
   across TT tooling (missed the bare `python -m vllm.entrypoints...` module
   form and tt-inference-server's `run_vllm_api_server.py` wrapper, which
   also spells its port flag `--service-port`). Widening the match made a
   dedup contract load-bearing: a container match found via image/cmdline
   inspection could now double-count against the same server found via the
   host-process scan, so host-path detection now explicitly drops any pid
   inside a Docker cgroup segment.
2. ETH row printed a confident `0/12 live` when liveness data was simply
   absent rather than measured zero — reproduced with a real doctored
   tt-smi snapshot; fixed to show `?/12` (no dots) when there's nothing to
   draw from.
3. Defrag showed a permanent `4×RUN` on a genuinely idle box because its
   gate (`aiclk >= 200 && power > 8W`) is permanently true for idle
   Blackhole. Fixed to use `AdaptiveBaseline`-relative signals — which
   surfaced two more adjacent bugs: the idle-baseline capture arm had no
   guard so it never stabilized, and the Running-transition capture was
   overwriting a correctly-learned rest baseline with the loaded reading
   (undoing the actual Phase 29 fix). The regression test guarding that
   Phase 29 fix had itself encoded the bug as a setup assumption (asserted
   `Running` for a 9W sample — exactly the defect being repaired here) and
   had to be moved off that phase-gate onto a dedicated test. Lesson:
   changing a state machine's transitions can silently orphan an existing
   regression guard that only reached its subject through that transition.

## Phase 35–36: Docker vLLM detection fix, Arcade cleanup (Sep 2, 2026, v0.13.3–0.13.4)

`DockerProbe` hard-gated on container image-name substrings before ever
calling `docker inspect`, so tt-model-manager's `tt-model/<name>:<hash>`
image tags (a real live container, confirmed via `docker inspect`) were
filtered out regardless of what was running inside. Fixed by accepting a
container when its image matches a known TT pattern **or** its
Entrypoint+Cmd is vLLM-shaped **and** its `HostConfig` actually maps
`/dev/tenstorrent` — hardware-verified live and user-confirmed in the TUI.
Separately: Memory Castle's standalone-mode legend footer was the one
element in that file never gated behind the `chrome` flag Arcade uses to
suppress duplicate/embedded UI text, so it leaked into the composited
Arcade view — fixed. A labeling audit found six different device-naming
conventions in concurrent use across views (`BH0`, `Dev0`, `D{n}`, `Device
N: BH`, bare numerals); added `Device::short_label()` (`"BH0"`) and adopted
it wherever there was width budget for it (Arcade's telemetry strip, Memory
Castle headers, the fleet-grid row label, the standalone title bar) —
deliberately left the TRON/32+-chip fleet-grid bare numeral and
HivemindSweeper's `D{d}` columns alone, since both are purpose-built for a
minimal per-cell width budget. Also caught in passing: Memory Castle's
Compact-tier header was still labeling by loop position instead of
`device.index` — the same sparse-index bug class documented elsewhere.

## v0.13.5 (Sep 9, 2026)

Inference detection missed a tt-model-manager-launched diffusion (SkyReels)
container, since it isn't vLLM-shaped and its `tt-model/` image tag matched
no known pattern — recognized as its own signal, gated on the container's
real `/dev/tenstorrent` mapping (never trusted on image tag alone, since
`tt-model/` is a broad namespace). Even once detected, the panel showed only
CPU/RSS: the kernel/weight-load progress probes never searched
`$TT_METAL_CACHE/tt-metal-cache` or `$TT_DIT_CACHE_DIR` — the actual roots
tt-metal and every diffusion/DiT model family use — so they always reported
zero hits. Both env vars added to `host_exec`'s forwarded-variable
allowlist.

## Reset takeover animations (Sep 28, 2026)

Prompt: "when we detect a `tt-smi -r` has been run... show a full screen
takeover animation" — a BBS sysop interrupt, a 1024-Blackholes swarm, a Lost
hatch countdown, Missile Command, a classic Trek reset screen, or (weighted
toward subset resets) a quiet notification, chosen at random and scoped by
whether the reset targets all chips or a subset. It began as an opt-in
flag (`--reset-takeover`), since replaced by `--tt-smi-reset-behavior` (see
the entry below). HivemindSweeper gets a distinct
treatment instead of a takeover: the reset is injected as a real feed event
(`EventKind::Reset`) rather than an interruption of the one view whose whole
purpose is watching real signals.

Detection reuses the TUI's existing per-tick process scan (no new polling
thread) and tracks the real `tt-smi -r` process's actual lifetime — "in
progress"/"done" are never a fixed fake timer, only real pid liveness.
Animation variants are six concrete structs behind a plain enum (matching
this codebase's `DisplayMode`/`EventKind` convention over `dyn Trait`), each
embedding a shared `TakeoverClock` for lifecycle bookkeeping.

Independent task review (13-task subagent-driven build) caught two real bugs
before merge: `is_full`'s boundary check was a length comparison, so a
duplicated target (`tt-smi -r 0 0` on a 2-chip box) falsely read as a full
reset — fixed with a `HashSet`-based coverage check. Separately,
`ResetDetector::clear()` was called while the real process was often still
alive (by design, right after a HivemindSweeper injection, and on any
skip-key dismissal), so the same reset kept getting re-detected every scan —
fixed by remembering the last-handled pid across `clear()`.

The final whole-branch review then found three more, all fixed: `sysinfo`'s
`ProcessRefreshKind::everything()` enumerates threads alongside processes,
so the detector's naive first-match scan could latch onto a worker thread's
tid instead of the real process (reproduced without hardware — a fake
multithreaded stand-in plus a probe using this crate's exact sysinfo calls —
fixed by filtering `thread_kind().is_none()`); the BBS variant labeled chips
by loop position instead of the real targeted indices and claimed "reset ack
received" while still in progress, violating the "never claim a specific
chip completed when unknown" rule from the design spec; and HivemindSweeper's
feed never got the spec-mandated distinct visual treatment for a reset event
(no renderer anywhere matched on `EventKind::Reset`) — added a sticky
`is_reset` flag threaded from `SniffEvent` through `FeedAgg` into a
magenta-accented feed row, additive to the existing severity coloring.

Hardware-verified live on 4× Blackhole (p300c): the real `tt-smi -r`
invocation is a python-shebang script run via its venv interpreter
(`<venv>/bin/python <path>/tt-smi -r <targets>`), not a bare binary — the
parser's process-`comm`-based matching handles this correctly without
needing its argv[0] fallback path. Real single-chip and full-box resets both
took ~41-43 seconds, comfortably clearing the 2-second detection-scan
cadence (an earlier un-timed spot check had wrongly suggested resets might
complete in under a second). End-to-end runs of `tt-toplike-tui
--reset-takeover` through both a real single-chip and a real full-box reset
produced no panic. The rendered animation content itself (which variant
appeared, glyph layout) could not be visually confirmed — ratatui's raw-mode
full-screen rendering isn't inspectable through a non-interactive shell, a
known limitation of this kind of automated verification, not a defect.

The design spec's optional kmsg log-line enrichment (real per-chip tt-kmd
text when `/dev/kmsg` is readable) was deliberately not built — every
variant uses only the honest generic-fallback pacing described as the
spec's fallback path. Flagged explicitly rather than silently dropped; a
candidate follow-up, not a gap.

### Follow-up polish pass (Sep 29, 2026)

Live feedback after using the feature: Missile Command's original blinking
bracket-strip had no real motion and a flat red tint that read as harsh —
rebuilt as a per-lane missile that actually descends over real elapsed
time toward each targeted chip, blooms into a fading burst ring on impact,
staggered per lane, over a deep steel-blue night-sky wash instead of red.
Trek's single sensor-scan row became the real "Super Star Trek" (1971
BASIC) screen: a status sidebar (STARDATE/CONDITION/KLINGONS REMAINING
tied to real reset state) plus a fixed 8x8 sensor grid, so it reads as
walking in on a game already in progress rather than a title card.
Separately: takeovers now reveal the real screen beneath them through a
55%-blend color filter (a `TintOverlay` widget replacing the old `Clear`)
instead of blacking it out — Block/Paragraph only patch the style fields
they explicitly set, so untouched cells keep showing (tinted) real content.

BBS's rainbow hue-cycling turned out to be too much — toned down to a
fixed classic-BBS palette, an ANSI box border, modem-connect flavor lines,
and a real typewriter reveal per chip line, with the "psychedelic"
treatment kept specific to BBS rather than spreading everywhere. Quiet
Notice, Blackhole Swarm, and Hatch Countdown were brought up to the same
bar: Quiet Notice got a shaded ANSI block backdrop (this app's own
`BLOCK_CHARS`/`hsv_to_grayskull` vocabulary, plus a 4x4 Bayer ordered
dither so nearby cells actually spread across the full glyph ramp instead
of clustering on one shade) that shimmers gently; Blackhole Swarm — never
read the clock at all before this — now has each glyph twinkling
independently; Hatch Countdown gained a real seven-segment LED digit
display and the show's own numbers as an easter egg.

Added a 7th variant, Fail Whale: a flock of birds (count scales with the
real chip count) carries the whale on ropes, hovering and wing-flapping
while the real reset is still in progress — never faking a landing time —
then gliding into a soft touchdown once it's actually finished, birds
flying off happily. Caught during its own build: a sub-one-row bob
amplitude computed a technically-changing position that rendered as a
frozen scene, since terminal cells only have integer rows (fixed by
widening the amplitude and testing the position calculation directly
rather than a rendered snapshot); and a "landed" ground-row position
computed from the bottom of the screen alone pushed the whale's own lower
body and the ground line clean off the bottom of the terminal (fixed by
reserving room for the scene's real height below that point).

### Takeover box (Oct 1, 2026)

Prompt: "for the overlays on tt-smi -r takeovers. let's make them all the same
'size' centered in the screen. We show the filtered overlay behind this box,
but the box itself is always the default terminal background color, and we
show our focused art for tt-smi -r right there."

All seven variants now draw in one box from `takeover_box(area)` in
`src/animation/takeover/mod.rs`: 72 columns by 24 rows, centered, shrinking to
keep at least 2 columns and 1 row of margin on a smaller terminal. The color
wash still covers the whole screen. The box is cleared first, so inside it the
background is the terminal default. Border is left and bottom only. The usable
interior (`takeover_interior`) is 71x22 at full size, because ratatui gives
the title its own row. Quiet Notice, Blackhole Swarm, Missile Command and Fail
Whale size their art from the interior. BBS shows only the newest chip lines
once the list would pass 22 rows. Trek (36x20) and Hatch (17x9) already fit.

### `--tt-smi-reset-behavior` (Oct 1, 2026)

Prompt: "I feel like the --command for the tt-smi reset isn't obvious. can we
get a --tt-smi-reset-behavior setting instead. `ignore` or `inform` or
`dazzle`. inform incorporates it into the status bar of each view. inform is
default. dazzle is what we've now made more or less. and then there's also
`demo`..."

`--reset-takeover` and its config key are gone (never released). The setting
is `--tt-smi-reset-behavior <ignore|inform|dazzle|demo>` (config key
`tt_smi_reset_behavior`, flag wins, default `inform`; `ResetBehavior` and
`resolve_reset_behavior` in `src/cli.rs`). `ignore` never runs the detector.
`inform` and up show a status-bar segment in every view: `⟳ tt-smi -r ·
{scope} · resetting`, then `✓ tt-smi -r done` for 10 seconds. `dazzle` adds
the takeover. `demo` plays all seven takeovers in a fixed order (Quiet
Notice, Blackhole Swarm, Hatch Countdown, BBS, Trek, Fail Whale, Missile
Command) at boot and again on every real reset (Oct 1, 2026, Task 2).
`Takeover::Demo(DemoSequence)` is in `src/animation/takeover/demo.rs`. Each
animation gets an 8 s slot (`SLOT_LEN`) and is told its reset finished at
5 s (`RESOLVE_AT`). The real reset's finish is ignored on purpose, so the
sequence always runs to the end. That is a deliberate exception to
the "follow the real reset lifecycle" rule, and the box title carries
`DEMO - {title}` (boot) or `DEMO (real reset) - {title}` so a staged
animation is never mistaken for a real one. The tag goes through
`render_takeover_frame`'s `tag` argument. Esc and q/Q end a demo; any other
key skips one animation; non-demo takeovers still treat every key as a skip.
Key routing, boot gating and takeover choice are the pure functions in
`reset_status.rs` (`demo_key_action`, `should_start_boot_demo`,
`boot_takeover`, `takeover_for_event`, `replace_takeover`). The boot demo
uses a synthetic full reset over the real device count and is skipped in
HivemindSweeper.
State and per-scan decisions live in `src/ui/tui/reset_status.rs`. The
segment follows the real process itself, so a skipped takeover does not
stop it reaching "done" (see the fix-wave entry below). The status bar now
drops whole hotkey groups (then hint groups) from the right to fit beside
the chip telemetry. The old bar was one clipped paragraph, so on a narrow
terminal it cut off the chip telemetry at the right edge; now the
telemetry stays and hotkeys go first.

### Reset-behavior fix wave (Oct 1, 2026)

Review minors from the two tasks above, fixed in one pass.
- `ResetStatus` now follows every live `tt-smi -r` process by itself (pid
  and cmdline together, pruned each scan). Before, it was replaced only when
  the single-slot `ResetDetector` reported a new reset. Two overlapping
  resets made the segment flip between them every 2 s and sent a
  HivemindSweeper feed event every 2 s. A reset during a 56 s demo got no
  segment at all. Now each distinct reset is reported once, the segment
  shows the newest live reset's scope, and `done` starts when the last one
  ends. `ResetDetector` only holds the reset a takeover is for
  (`begin`/`is_finished`/`clear`), so a second reset still gets no second
  takeover.
- `scan_resets` takes the process snapshot as a closure and calls it only
  when the behavior detects resets, so the loop has one tested gate.
- `boot_takeover` does not start the boot demo on a terminal under 8x4
  (`takeover_fits`). Before, the demo played unseen there and swallowed
  keys for up to 56 s.
- `--help` lists each value once, from the `ResetBehavior` doc comments.
- A demo test renders the Missile Command slot for chips 1 and 3 of 4 and
  checks which lanes are lit. The Task 2 report said this was covered by
  Missile's own tests. It was not: those only check that rendering does
  not panic.

## Phase 37: Training tapestry (Oct 1, 2026, v0.13.6)

Prompt: the Training View's top-left block-head scanner was "not the right
usage of space or signal"; asked for three alternatives rooted in hardware
and training performance data. Chosen: all of them together, with the old
grid kept as a backdrop.

Finding that drove the design: the grid's sweep was driven by the frame
counter and every node took the same loss hue, so none of it was data, and
tt-train logs no per-block or per-head signal. Any per-node mapping would
have been invented.

Decisions: per-step history only from trainer-reported times (derived
cadence is an average and would fake resolution); "chip" in gauges and the
verdict means the busiest chip because the trainer's chips are not
identified; MockBackend left alone (its telemetry feeds the Insights
sidebar tests), so --mock has no PCIe gauge; slope is per 100 logged
losses; pulse capped at 5 passes/s so it stays visible.

Finding that drove the bar-timing work: the first real run showed `no
per-step times reported`, because tt-tnt prints only a tqdm bar per
3195-step chunk. Step times are now observed from progress-bar updates
(gap between polls that saw consecutive steps, only when exactly one step
was seen, never across a bar restart or from an unparsed step 0). The
title reads `STEP ANATOMY (from bar)`. The same run exposed a bug: derived
step rate and tokens/sec froze after a bar restart; fixed. The monitor's
per-run anchors reset at attach and detach. Narrow widths show whole
clauses only.

Follow-up: the tt-tnt harness change on branch `dazzle-me/tt-train` in the
tt-tnt repo now prints one `Step: N, Loss: L, Time: T ms` line per step.
tt-toplike reads it as a trainer-reported time (`StepAndMs`) with unknown
cache growth. The LIVE cache row shows only when a cache count was reported.

### Resumed runs: `step x / y` with y below x (Oct 2, 2026)

The user's log holds two runs in one file. Run 2's header says `steps=25560`
(the steps that process runs) while its val lines carry absolute steps
(38340 and up), so the header drew `step 38,340 / 25,560`. Three changes:
`parse.rs` reads `resumed from ... at step S ...; running M more steps to
step E` as `TrainEvent::Resumed` (E, or S + M when `to step` is missing, and
`None` when neither is readable); the state takes E as the absolute budget and
records `resume_start`. A run header that follows run data calls
`TrainState::begin_new_run`, and `poll` clears the monitor's step anchor and
reported-time flag at the same point. `draw_header` and the convergence strip
treat a step past its budget like a chunk-local step. Version not bumped here.

Process: brainstorming -> spec (docs/superpowers/specs/2026-10-01-
training-tapestry-design.md) -> plan (docs/superpowers/plans/2026-10-01-
training-tapestry.md).

### Starfield over a signal weave (Oct 2, 2026, v0.13.7)

Prompt: "the pulse doesn't make efficient use of the space the way the old
knots / stars did. rethink that area of the viz again". Chosen: "Starfield
over a signal weave".

The step bars, the pulse row, the node-grid backdrop and the four gauge rows
are gone. The band now draws a braille starfield (one star per step, two
steps per column, up to 6 rows, `◆` compile, `✺` checkpoint, a dotted median
horizon, the newest three stars swelling once per measured step) over weave
rows on the same columns: chip power, the busiest chip's aiclk, PCIe and host
CPU, each ending in its current value. Pure geometry lives in
`train_canvas.rs`; `plan_band` grants star, chip, aux, verdict and strip rows.

Decisions: the value column (10 wide) appears only when 20 data columns
remain, and a value that does not fit is left out whole; a weave reading of
zero draws `▁` so a sampled column is never blank; with no step samples the
aux rows keep their label and value and get no cells; the tokens/sec best was
removed with its gauge (tok/s stays in LIVE); `--mock` gained a closed-form
host CPU and RSS so the host row shows in screenshots, and still has no PCIe
row. The band stays capped at 13 rows, so with three chips and all aux rows
the starfield gets 4 rows with a verdict (5 without); it reaches 6 with fewer
weave rows.

Row order, decided after review: `plan_band` grants one star row, the
verdict, chip rows, star rows up to 3, aux rows, the strip, then star rows up
to 6. The first order put the aux rows and the strip ahead of the second star
row, so a 30-row terminal (a 10-row band) with three chips and two aux rows
left the starfield 2 rows. It now keeps 3 and drops the strip. Raising the
13-row cap was not done, because it would take rows from the river. Star
rows are granted only when a shown step has a time the canvas can place, so
a history of zero times leaves no blank star rows; its chip rows still draw.

Notable: a deliberate break that drew a PCIe row with no counters passed the
first weave test, because it only checked the rows it expected. The test now
asserts that a row with no signal is absent.

### Step jump timed from the attach baseline (Oct 2, 2026)

Bug: the Training view showed 630,111 tok/s against a true rate near 110k.
The tt-tnt harness prints no per-step times and its bars reach the log only
when a chunk ends, so the only step signal is the validation line every 3195
steps. `note_step_progress` timed the first jump from the attach poll. The
viewer had attached 166 s into the chunk, so 3195 steps over 166 s gave 52
ms/step. A per-step trainer had the same flaw on a smaller scale: its first
step after attach was timed from the attach poll.

Fix: `TrainMonitor.anchor_is_baseline` marks the anchor set by the first step
seen after attach or a new-run reset. The first increase after a baseline
re-anchors as an observed change and records no `step_ms` and no observed
sample. A measurement needs two observed changes. A bar restart (the
regression arm) anchors as an observed change, because the restart is an
event with a known time; the old test's intent (timing resumes at once)
stays. `reset_run_anchors` and the new-run header clear the flag.

Consequences: a per-step trainer loses one step of cadence after attach. A
chunk-jump trainer gets its first `step_ms` at the second chunk end after
attach, and that value spans train, checkpoint and validation time, so it is
an effective throughput a little below pure training speed. Until then
`step_ms` is 0, `tokens_per_sec()` is `None` and the LIVE panel shows no
tok/s. That is the true state: nothing has been measured yet.

Tests: `baseline_anchor_tests` in `monitor.rs` (the reported 60711 to 63906
case, a per-step trainer, bar restart, new run, reported time, and a sweep
of jump sizes and gaps, and a `poll` test for the new-header branch).
Eight existing tests that measured from the attach baseline gained one more
step before their first measurement: the cadence derivation test, the
one-step sample, the several-steps poll, the bar restart (two copies), the
implausible gap, the fresh run after a previous one, the unparsed step zero
and the resume start step. Version not bumped.

Follow-up (Oct 2, 2026): the monitor is polled only while the Training view
is on screen, so a stale anchor could still time a chunk jump after the user
returned (a 13 minute chunk seen 6 s after the return would show about 17M
tok/s). `note_step_progress` now remembers `last_note_at`. A gap over
`POLL_GAP_REBASE` (5 s) makes that call a re-baseline: it anchors at the
current step, measures nothing and records no sample. Returning to the view
therefore costs one more observed change before a rate appears. The monitor
still does not poll in other views. The backlog test and the two reported-time
tests had become vacuous under the baseline rule and each gained an anchoring
step so they fail again when the lower bound or the early return is removed.
Tests that jump minutes of injected time use `keep_polling`, so they do not
look like a pause.

### Process scan off the render thread (Oct 2, 2026, v0.13.8)

Report: "this branch seems to have a systematic lag again. where you can
really see the polling shift every 2 seconds or so". The user ran
`--tt-smi-reset-behavior demo`, where smooth animation makes a stall easy to
see.

Measurement (548 processes, 2,909 threads, release build): the 2 s block in
`run_app` cost about 135 ms on the render and input thread. Most of it was
`HostProcessMonitor::update` (30 ms, sysinfo with every process field) and
`ProcessMonitor::update` (82 ms, the `/proc` fd and hugepage scan). Building
rows and lists added about 22 ms. `InferenceServerProbe::update` makes
network probes with a 150 ms timeout each. That is about eight dropped frames
at 60 fps. Rendering the Training view costs 0.4 ms, so rendering was not the
cause. The block is the same on `origin/main`.

Design: `src/ui/tui/proc_scan.rs`. `Scanner` owns the three monitors and does
what the block did, in the same order, with the same `cfg` variants.
`ScannerHandle` runs it on a worker thread named `tt-toplike-proc-scan`.
`request` and `try_result` never block. At most one request is outstanding,
so a slow scan never queues a second one. The worker catches a panic in a
scan, logs it and keeps serving. The TUI panic hook returns early on that
thread, so a caught panic leaves the terminal in the alternate screen. Drop
waits up to 250 ms for the worker and then detaches it.

Loop: setup runs one synchronous scan so the first frame has rows. Every
iteration checks `try_result` and, when a result is ready,
`apply_scan_result` swaps in `proc_rows` and `serving_metrics`. The loop then
runs the reset scan over the result's process list, submits runtimes and
inference servers, checks the Defrag unload edge and runs the `/serve`
publisher step. The 2 s cadence block only sends a request, then refreshes
host CPU and memory as before. `ScanRequest.want_processes` comes from
`reset_behavior.detects()`, so `ignore` still never takes the process
snapshot.

After (release, same box, 274 processes at the time): `request` about 5 us,
`try_result` about 1 us, apply plus reset scan about 45 us. Before, measured
in the same run: 131 to 135 ms per refresh. The cost of the move is one scan
of latency: results appear about 0.15 s after the request.

Tests: `proc_scan::tests`, with a fake scanner that sleeps and can panic, the
apply step as a pure function, the real scanner on this machine, and a source
guard that `run_app` reaches the monitors only through the handle. Each
wiring test was seen to fail under a deliberate break: a blocking `request`,
a blocking `try_result`, no outstanding gate, an unbounded join on drop, no
panic catch, an unnamed thread, an apply that keeps old rows or drops the
process list, an inline scan in the loop, and `want_processes: true`.

### Inference view shows port and chips (Oct 5, 2026, v0.13.10)

Request: "The inference server view should show which port and which chips a
model is running on". Classified as a bounded change and approved in chat before
any code.

The port was already parsed (`InferenceServer.port`) and used for probing, then
dropped. `ServiceState` now carries `port: Option<u16>` and `chips: Vec<usize>`.
`rebuild_snapshot` sets both on the monitor thread, so nothing runs on the render
path.

Chip source, in order: the `/dev/tenstorrent/N` fds held by the server's host
PIDs (`docker top` for a container, the process tree for a host launch), then
the explicit nodes in `docker inspect .HostConfig.Devices`. A whole-directory
mapping with no readable fds gives no chips, and the view shows the port alone.
Reading another user's `/proc/<pid>/fd` needs privilege, so the Docker fallback
matters on an unprivileged box. A model still compiling may have opened no chip
yet.

Display: each `[i]` roster row shows `:8000 · chips 0,1` after the label (dropped
first on narrow terminals). A single service has no roster, so it gets a one-line
header with the same text. `RemoteInference` gained `port` and `chips`, both
`#[serde(default)]`, so older peers still decode.

Tests: `placement_text`, the path and `Devices` JSON parsers, roster and
single-service rendering, `rebuild_snapshot` carrying the probe's chips, and the
older-peer decode. The wiring test was seen to fail with `state.chips` set empty.
Not verified: a live run against a real container on this box.

### tt-tnt progress bars read live, global step rebuilt (Oct 2, 2026, v0.13.9)

Report: "i have training going on right now but don't see as much evidence in
the training viz as usual". The run was a resumed tt-tnt run (`--resume latest
--steps 31951 --save-every 6391 --val-every 6391`). The real monitor, run
read-only against its log, showed only the resume point at attach (`step=31955
max=63906 loss=None step_ms=0`). 52 s later the first chunk ended and the
harness printed `step=  38346 train_loss=2.906 ...`, giving one loss sample and
still no step time. Nothing changed for the next 28 minutes, the length of a
6391-step chunk at about 3.5 steps/s.

Cause: `Tailer::read_new` already hands every tqdm frame to the parser live.
The bar branch of `parse_train_line` accepted only a standalone `loss=`
postfix. tt-tnt's bar is `61/6391 [00:19<30:41,  3.43it/s, train_loss=3.1016,
val_loss=3.0977]`, so none of its frames parsed. No existing test pinned the
refusal; only the comment stated it.

Fix, three parts:

- Parser: a bar frame's loss is a standalone `loss=` when present (SFTTrainer),
  else `train_loss=`, which must be a finite number. `val_loss=` is never used;
  in tt-tnt's bar it is ttml's placeholder copy of the train loss. A frame with
  no loss (`0/6391 [00:00<?, ?it/s]`) still gives `None`.
- Global step: tt-tnt's bar counts the current chunk (1 to 6391, restarting
  every chunk). `TrainState.abs_base` holds the run's absolute step at the
  start of the chunk. A run header sets it to 0, a resume line to its start
  step, and any absolute step line (`step=` validation, `Step:`) to the printed
  step. The bar's step is `abs_base + local`. A bar restart with no absolute
  line before it adds the finished chunk's length, because tt-tnt also ends a
  chunk at a checkpoint-only boundary (see `_chunk_size` in tt-tnt's
  `train/run.py`). `step_is_chunk_local` is false whenever a base exists, so
  the header shows `step 32,155 / 63,906  50.3%`, the ETA applies and the
  strip shows the schedule position. The bar's total no longer replaces the
  stated budget for such a run. A trainer with no header and no absolute line
  (SFTTrainer) has no base and behaves as before.
- Cadence at the chunk boundary: the step no longer goes backwards at a
  restart, so the regression arm no longer sees the boundary, and the first
  step after it would have been timed across checkpoint, validation and
  warm-up (about a minute). An absolute step line beside a bar, or a restart
  that moved the base, now sets `TrainState.cadence_rebase`, and
  `note_step_progress` re-baselines as it does after a pause. The brief asked
  for every absolute line to do this. That breaks the per-step `Step:`
  trainer and the validation-only cadence (two existing cadence tests and the
  new per-step test went red), so the re-baseline applies only once a bar has
  been seen.

Downstream, with no further code: one loss entry per frame, observed step
samples (`(from bar)`), the starfield and weave, tokens/s (about 109k for
batch 64 x seq 512 at 300 ms) and the ETA all work live. `poll`'s line loop
moved into `ingest_lines` so tests replay a log through the same path with
injected times.

Side effect worth knowing: `loss_history` (512 entries) now fills at about 3.5
entries/s and covers about 2.5 minutes of per-step training loss. The header's
delta arrow, the strip's slope, noise and `best N logs ago` clauses now change
on almost every frame, and the mountains show batch-to-batch noise over that
window. Not redesigned here.

Tests: parser (the three verbatim frames, precedence, `nan`/`inf`/text,
no-loss frame), `abs_base_tests` in `monitor.rs` (each base rule, global step
for fresh and resumed runs, budget kept, chunk-local rule unchanged without a
base, a disagreeing absolute line wins, the boundary with and without a
validation line, a per-step trainer still timed), and three end-to-end
replays in `train_view.rs` (resumed tt-tnt, fresh tt-tnt, SFTTrainer) that
check step, budget, header text, `step_ms`, tokens/s, samples and loss entries
at every poll. Each new wiring test was seen to fail under a deliberate break.
Changed tests: two `step_and_ms_tests` and the view test
`a_chunk_local_step_is_shown_without_the_run_budget` used a run header to
state the budget and pinned the chunk-local display; they now state it with
`Max steps` (no base) so the old rule stays covered. The view tests
`a_chunk_local_step_is_shown_without_the_run_budget` and
`once_the_bar_is_known_to_be_chunked_the_strip_makes_no_schedule_claim` now
start from `attached_state`, because `live_state` folds in a `Step:` line,
which gives the bar a base.

### Five takeovers, a cetacean sky and a chatbot sysop (Oct 5, 2026)

Prompt: "let's take out missile command and the hatch animations (and from the
recorded demo). change USS Enterprise to the TT-TREKLIKE. Rename FAIL WHALE to
'SILLY CETACEAN' and let's add a little background to that one to liven it up.
The SysOp chat should have some kind of throwback to the AI harnesses of the
past. Like Eliza or Dr. Spaitso. or War Games"

- Missile Command and Hatch Countdown are removed from the enum, the picker,
  the demo and the docs. Five variants remain, so `demo` plays five
  animations (40 s). New roll weights, full reset: Bbs 25, BlackholeSwarm 25,
  TrekReset 20, SillyCetacean 20, QuietNotice 10. Subset reset: QuietNotice 40,
  SillyCetacean 25, TrekReset 15, Bbs 13, BlackholeSwarm 7. Missile Command
  used to carry the subset case because it lit only the targeted lanes; no
  remaining variant does, so a subset reset now says which chips only through
  Quiet Notice, BBS and Trek.
- `TrekResetTakeover` keeps its name; its box title is `TT-TREKLIKE`
  (was `USS ENTERPRISE — NCC-1701`).
- `FailWhaleTakeover` is now `SillyCetaceanTakeover` (`silly_cetacean.rs`),
  titled `SILLY CETACEAN`, and `SILLY CETACEAN - TOUCHDOWN` once landed. It
  composes a character canvas the size of the box interior: a sun with two ray
  shapes, three clouds drifting at 1.2, 2.4 and 3.6 cells/s, and a two-row
  shimmering sea, then the whale, ropes and birds over that. Everything is a
  function of the takeover's own elapsed time. The whale's body rows are
  opaque between the outline's edges so clouds do not show through it.
- BBS gains a chat window of 5 rows between the header and the chip lines
  (fewer on a short box, never fewer than one chip row). The sysop is a
  period chatbot: the WarGames greeting and the "strange game" ending
  (changed to "not to reset"), ELIZA-style questions that turn each answer
  back ("WHY ARE YOU RESETTING THE CHIPS?"), and Dr. Sbaitso's "I am here to
  help". Lines start 1 s apart and type at 60 characters a second; the
  speaker tag appears at once. The chat holds on its last line instead of
  looping, and "GOODBYE, PROFESSOR." shows only after the real reset finishes,
  like the closing line. The chip lines remain the real status.

Caught while testing: the first whale-opacity test passed with the opacity
removed, because the belly row has no interior spaces. It now fills the canvas
with a marker and checks the eye row, and it was seen to fail with the change
reverted. The typewriter first counted the `SYSOP> ` tag as typed text, so the
speaker name appeared a letter at a time; the tag now shows at once.

### Review fixes for reset detection (Oct 5, 2026)

Copilot's review of the reset PR found three real problems in
`src/workload/reset_detect.rs`:

- **Device ids are `usize`, not `u8`.** `ResetEvent.device_indices` is now
  `Vec<usize>`. With exactly 256 devices `total_devices as u8` was 0, the
  coverage check passed vacuously and `tt-smi -r 0` was classed as a full
  reset; ids above 255 were dropped. Full coverage is now judged against the
  ids the backend actually reports, not `0..total_devices`, so a sparse set
  such as devices 1 and 2 works (an omitted target lists those two ids).
  HivemindSweeper keys its grid by `u8`, so `inject_reset` still gets only the
  chips that fit; the status segment and takeovers name all of them.
- **`python /path/to/tt-smi -r` is recognized.** A plain `tt-smi -r` has process
  name `tt-smi` (checked on this box with a shebang script), which already
  matched. The explicit interpreter form has name `python`, which did not. The
  matcher now also accepts a `python*` argv0 whose first non-flag argument is
  `tt-smi`. `vim tt-smi -r`, `grep -r tt-smi .` and `python train.py tt-smi -r`
  stay unmatched.
- **A reused pid no longer holds a takeover open.** `ResetDetector` records the
  cmdline with the reset and `is_finished` needs pid and cmdline to match, the
  same identity `ResetStatus` uses. `begin` takes the cmdline.

Each fix was seen to fail its test with the change reverted. The review's
Missile Command lane comment is moot: that variant was removed.

### Review fixes for port and chips, and bar loss (Oct 5, 2026)

Copilot's review of the stacked PR found three real problems:

- **The displayed and probed port ignored the parsed one for known models.**
  `rebuild_snapshot` took the port from the SERVERS table whenever the model
  matched, so a server published on 8002 showed `:8000` and the monitor probed
  8000 (it also meant the health probe polled the wrong endpoint, which this
  PR's port display made visible). The table now supplies the key, label and
  health path, and the port comes from the parsed `--publish`/`--port`/docker
  inspect value, falling back to the table's only when none was parsed.
- **The single-service header overflowed a narrow terminal.** The label was
  forced to at least 4 characters, so below 23 columns for the longest
  placement the line ran past the width and was clipped. It now returns no
  line when four label characters do not fit.
- **A standalone `loss=nan` / `loss=inf` in a progress-bar frame reached the
  loss history.** Only the `train_loss=` fallback was guarded. A non-finite
  standalone loss now drops the frame (it does not fall back to `train_loss=`).

Each has a test that was seen to fail with the fix reverted. The version
consistency findings in the same review were fixed in the CI pass.

### Second review pass on the reset PR (Oct 5, 2026)

Copilot's second pass on the reset branch found four more things:

- **Trek assumed dense device ids.** A cell was a chip only when
  `index < total_devices`, so with devices 1 and 2 the targeted chip 2 fell
  through to the ship branch. Targeted chips are now drawn first, wherever their
  id falls; the ship moves to the first free cell past the chip cells.
- **`chip_count` on a full reset counted duplicates.** `tt-smi -r 0 1 1` on two
  devices said 3 chips. A full reset now reports `total_devices`; a subset keeps
  the raw target count.
- **The BBS box had right-side borders** (`┐ │ ┘`), against the project rule
  (they wrap or clip on a narrow terminal). It now has a left edge and a bottom
  only. The recorded demo clip shows the old box and has to be re-recorded.
- **The PR title and description still said seven takeovers.** Rewritten to the
  five that ship.

The three code fixes each have a test that was seen to fail with the fix
reverted. One of my tests passed vacuously the first time: the mutation script
could not find the code after `cargo fmt` reflowed it, so no mutation was
applied. Re-run against the reflowed code, it fails as it should.

### Step times must be finite and positive (Oct 5, 2026)

Copilot's second pass on the stacked PR: the `Step: N, Loss: L, Time: T ms`
line parsed any `f32`, so `nan`, `inf`, zero and negative times became
`StepAndMs` / `StepAndTime` events and reached `step_ms` and the step history
(infinite or negative tokens/s, a false sample in the tapestry). A time that is
not finite and positive is now dropped, and the line is read as a plain `Step`
with its step and loss. The test covers both timed shapes and was seen to fail
with the filter removed.

The reset demo clip was re-recorded because the BBS box lost its right border
(see the second review pass above).

### Legends and explain text brought up to date (Oct 6, 2026)

Prompt: "are our legends and explain modes all up to date with changes to viz
for training and others?" They were not. Found by comparing each view's `l`
and `!` text with the code it describes, with git history to see which text had
not moved since the view last changed.

- **Training `l` and `!`** were last edited Sep 1; the view was redesigned Oct 1
  and 2. They still described the transformer node grid with forward and
  gradient sweeps. Rewritten from the channel table in `train_view.rs`: the
  step starfield (`⠂ ◆ ✺`, star height = step time, `┈` median, `(from bar)`),
  chip power rows, aiclk/PCIe/host rows, the verdict line and its thresholds,
  the convergence strip, loss mountains, aurora and comet.
- **Inference `l` and `!`** gain the roster, the `▸` featured marker, the
  `:8000 · chips 0,1` text, media servers' "N in flight · M done", and host-vLLM
  detection (the `!` text said docker only).
- **HivemindSweeper** gains the magenta `⚡` reset row.
- **Help panel** gains a "Status bar" block for `⟳ tt-smi -r`, `✓ tt-smi -r`
  and `--tt-smi-reset-behavior`.
- **Insights** gains the GDDR `n/m trn·hv·flt` row (trained, harvested,
  BIST-fault). **Defrag** and **Memory Castle** `!` text gain the bad-sector
  and DDR-gate markers their legends already had.
- The Help `row!` macro padded labels to 12 columns, so a longer label such as
  `/serve [bind:port]` ran into its description. It now pads to label + 1.

Guards. The old Training test (`train_legend_documents_every_colour_channel`)
only compared the overlay with its own earlier wording, so it stayed green on
stale text. `train_view::legend_channels` now holds the glyph list the view's
own legend row uses, and `train_legend_documents_every_glyph_the_view_draws`
requires the overlay to show each glyph and to omit the removed terms.
`legend_and_explain_text_names_what_the_views_draw` ties the Inference text to
`placement_text` and the Hivemind text to `RESET_GLYPH`. Each was seen to fail
with its text removed. Views not touched (Grid, Starfield, Memory Flow, Arcade's
hero) were read against their code and still match.

### Third review pass on the reset PR (Oct 6, 2026)

- **A duplicated reset target bumped one Hivemind cell twice.** `reset_detect`
  keeps duplicates on a subset reset (`tt-smi -r 0 0` is two raw targets), and
  `inject_reset` bumped the grid once per entry, so one chip looked twice as
  active. The contract says one bump per affected chip, so `inject_reset` now
  dedupes the ids itself (first-seen order), which protects every caller. The
  test compares `[1, 1]` with `[1]` and `[1, 3]` with `[1]`, so it is not
  vacuous, and was seen to fail without the dedupe.
- **Open thread "align PR metadata with five takeovers".** The title and
  description were already rewritten; the description now drops the sentence
  that recounted the removed variants, which read as the old claim.

### Roster width, and a version audit before the stacked PR lands (Oct 6, 2026)

- **Roster rows could run past the terminal.** `inference_roster_lines` forced a
  4-character label with `.max(4)` even when fewer than 4 columns were left, so
  a row at 12 to 14 columns was wider than the terminal and ratatui clipped the
  placement. It now drops the placement first, then the live stat, and skips a
  row that still cannot fit; the roster needs at least 15 columns, and its
  header is clipped to the width. `roster_lines_never_exceed_the_width` checks
  every width from 0 to 120. It does not fail when only the `.max(4)` is
  restored (the new 15-column guard already covers that case); it fails when
  the old 12-column guard and the forced label are both restored, which is the
  original bug.
- **Version audit for 0.13.10.** Every displayed version derives from
  `CARGO_PKG_VERSION` (`--version`, the GUI title, the app), so `Cargo.toml` is
  the single source. The four files CI compares agree on 0.13.10 (`Cargo.toml`,
  `QUICK_START.md`, the site hero, the first `debian/changelog` line), and
  `Cargo.lock` carries 0.13.10 (`--locked` builds fail otherwise). `main` is
  0.13.5. `install.sh`, `build-deb.sh` and `debian/control` pin no version.
  The macOS and Windows artifacts take their version from the git tag (see
  `release.yml`), so the release must be tagged `v0.13.10` from `main` after
  #32 merges; nothing checks that the tag matches `Cargo.toml`. Fixed here: the
  `CHANGELOG.md` summary stopped at 0.11.0 and now has 0.13.10 and a note that
  0.11.1 to 0.13.9 live in `debian/changelog` only; `QUICK_START.md` said
  "Last Updated: August 30, 2026" and now says October 6, 2026.

### Audit-log flood from denied /proc opens (Oct 16, 2026, v0.13.11)

Request: issue 35 from Eugene Valkov reported that tt-toplike filled a 20 GB
`/var/log/audit` volume in about three hours on a STIG host and stopped
`auditd`. Taylor asked for a fix "for the dev and devs who haven't even noticed
yet", then agreed to cherry-pick the reporter's commit and extend it, with
continued attribution.

Cause: the process scans open `/proc/<pid>/{environ,io,fd,maps}` for every
process and thread. Cross-uid those opens fail with `EACCES`, every caller
already returned an empty value, and the STIG rule `-F exit=-EACCES` writes a
1.2 KB event for each. Nothing was lost by not asking, and the asking was the cost.

What landed:
- The reporter's commit, cherry-picked with its authorship intact:
  `proc_access::owned_by_us` (a `stat` of `/proc/<pid>`, not audited, true for
  root), `refresh_kind()` without `environ` and `disk_usage` (`tasks` stays on
  because `processes_snapshot` filters thread entries), and guards in
  `process_monitor`, `probe` and `host_processes`.
- A per-pid negative cache (`may_read`, `note_denied`, `note_io_error`, 60 s
  TTL, pruned at 4096 entries). Ownership is necessary but not sufficient: the
  kernel's ptrace-style access check can refuse a pid we own, which was the
  residual ~24 denials per 14 s the reporter measured.
- The same guard on the readers the reporter's patch did not reach:
  `serving.rs` (`read_proc_env`, `pid_socket_inodes`, `find_log_path`),
  `train/logsrc.rs` (`discover_log`) and `train/monitor.rs` (`maps_ttml`,
  `expand_env_for_pid` and the two `cwd` reads), `liveness_probe.rs`
  (`listening_port_for_pid`) and `hivemind/collectors/procfs.rs`
  (`classify_open`). The last four turned up in a second sweep after the first
  commit: `grep -rnE 'format!\("/proc/\{[a-z_.]*\}/(environ|fd|maps|io|cwd|exe)'`.
  `process_monitor` also skips `maps` once `fd` is refused.
- `backend/host.rs` remembers a RAPL `energy_uj` path that returned `EACCES`
  and stops retrying it.
- A rule in `CONTRIBUTING.md` for any new `/proc/<pid>` reader.

Tests: one wiring test per module (seven in all), run against pid 1 as a non-root user. A
caller that attempts the read gets `EACCES` and records a denial, so the test
asserts the pid is absent from the cache. That checks the call site and not the
arithmetic in `owned_by_us`. Each test skips itself when pid 1 is readable (root
or a rootless container). All seven went red when `may_read` was made to ignore
ownership, and green when it was restored.

Not verified here: a count of denied opens on a host running the STIG ruleset.
The 19,716 to 72 figures are the reporter's. A same-box strace count is in the
PR description if it was available.

Version and merge order: this fix is 0.13.11 and merges first (PR 36). PR 34 was
renumbered from 0.13.11-0.13.16 to 0.13.12-0.13.17 and is rebased onto this
branch, so the two merge in order without conflicts.

### Model labels from weights paths (Oct 14, 2026)

Report: "a model is loading right now and it shows in inference view but it
lists it as `model-dir` and I think we can do better." The launch was a direct
host vLLM with `--model /home/ttuser/orchard-runs/thakicloud--rag-gate-27b/stages/2/model-dir`,
and the label was `model_basename`'s last path segment.

`services::friendly_model_label(model, served_name)` replaces it for servers not
in the SERVERS table: the `--served-model-name` if the launch gave one (read on
all three detection paths into `InferenceServer.served_name`, `=` form and first
of several names); else, for a weights path, the nearest segment that is not
generic (`model-dir`, `final`, `checkpoint-N`, `snapshots`, revision hashes, bare
numbers, `stages`), with `org--name` and `models--org--name` stripped to `name`;
else the last segment as before. That launch is now `rag-gate-27b`. Checked in the
real app on this box while the model loaded: the Inference header read
`rag-gate-27b  :8100 · chips 0,1`.

Built test-first: five tests failed with the old label (the monitor test failed
with `left: "model-dir"`) before the implementation, two guard unchanged cases.

### Arcade activity lanes (Oct 14, 2026, `updates/reality`)

Prompt: "making arcade mode more actionable -- or any mode -- when a time or goal
oriented viz is active is important: training and inference server viz both have
no representation in arcade view, but they could have some kind of takeover of the
starfield perhaps when active." Spec and plan: `docs/superpowers/specs/` and
`docs/superpowers/plans/2026-10-14-arcade-activity-lanes*`. Decisions: Arcade only;
a status strip plus a starfield that reacts; no status-bar chip.

What exists now:

- `animation/activity.rs` turns `TrainState` and the inference roster into
  `Activity` values (pure). `ActivityTracker` keeps a load clock per service and
  a completed-request pulse count. A chunk-local training step has no `%` or ETA;
  a load with no real progress has no `%`.
- `animation/activity_lanes.rs` draws at most two one-row lanes. A narrow width
  drops the `[t]`/`[i]` hint first, then fields from the last, and skips a lane
  whose tag and name do not fit. No right-side border.
- Arcade lays the lanes over the first starfield rows after the hero is drawn,
  keeps the hero below them, and reserves nothing when idle or when the starfield
  has fewer than 6 rows.
- `HardwareStarfield` takes an `ActivityTint` (strength capped at 0.45) and
  `pulse()` flares (at most 6 live). Arcade tints by the most urgent activity and
  flares on a rising pulse count; the first sight of a count and a drop are not
  bursts.
- Training is followed with `TrainWatch`: a trainer is picked out of the process
  list the background scan already collects (`find_trainer`, which reads
  `/proc/<pid>/maps` only for Python processes, cached by pid), then followed with
  `TrainMonitor::attach` and `poll_attached`. Following a run costs about 35 us
  per tick; the scan request asks for the process list when Arcade is on screen.
  A source tripwire keeps `.poll()` and `TrainMonitor` out of the Arcade arm.
- `--mock` uses the synthetic run and roster; `--remote` shows no lanes.

Differences from the plan, found while building:

- Arcade's render is not deterministic (three runs gave three frames), so the
  "byte-identical when idle" test is structural.
- The hero is clamped only in `hero_y`; clamping its lerp target too was
  redundant, and a test on the target let the real clamp be removed unnoticed.
- Star colours come from `colors::rgb`, which is indexed without truecolour, so
  the tint blend falls back to the target colour and the cap is tested through
  `effective_tint_strength`.
- The cost test takes the best of fifteen batches: it failed once under the full
  parallel suite with a single batch.

Checked on this box: Arcade showed `▎● SERVE stable-diffusion-v1-4 · :20077 · chip 0  [i]`
for the real server, and under `--mock` two lanes (`◐ LOAD`, `▶ TRAIN … +1 more`).

### Inference atmosphere, and what building it turned up (Oct 14, 2026)

Prompt: "inference server is boring to watch. there's more we could do to show all
the other info about what's happening behind the snake. like the clouds from
training mode but let's imagine some ways to add the feeling of something...
thinking.. generating... something being made", then "finish the plan, do this and
just keep working through all of it to show off to me later". Spec and plan:
`docs/superpowers/specs/2026-10-14-inference-atmosphere-design.md` and the plan of
the same name. Written and built without a review gate, as asked; the decisions are
in the spec so each can be reversed.

What it is: `animation/atmosphere.rs`. A backdrop of optional cells drawn *behind*
whichever `Snake` renderer is active, filling blank cells only (`composite`), so
the snake, dashboards and roster always win. The featured service picks a scene:
forge (compiling or loading), storm (requests in, no token out yet), aurora (tokens
flowing), dream (ready, idle), forming (a diffusion job in flight), stalled. Every
effect is tied to a signal in `ServiceState`; the spec has the table. Nothing is
drawn with no featured service.

Things found while building, each now covered by a test that was seen to fail:

- **A bug in my own Arcade lanes.** The monitor snapshot repeats for several
  seconds while the render loop reads it every frame. The Arcade tracker summed
  `completed_delta` per update, so a pulse count was overcounted about sixty to
  one. Both features now use the cumulative counters (`requests_succeeded_total`,
  `requests_errored_total`, `preemptions_total`, `kernel_count`, `loaded_count`)
  and treat a *rise* as an event: the first sight of a counter is a baseline and
  a drop is a reset.
- **The density cap caught a real problem.** At full signal the first aurora and
  tide lit 49% of an 80 by 24 view; a test written to be vacuous at first showed
  it once it had something to measure. Aurora cells under 0.20 are dropped and the
  tide is limited to a tenth of the height.
- **Forge beams looked like frames.** They were drawn with `│` and `┼`, the same
  glyphs as the load box's borders. They are ASCII `|` and `+` now.
- **A second model label bug, on the same box.** After `model-dir` was fixed, a
  launch under `.../stages/7/verify/bundle/model-dir` showed as `bundle`. The
  generic-directory list now has the packaging names (`bundle`, `verify`,
  `release`, `export`, `merged`, ...). A label is a guess about naming, so expect
  more of these; the list is one constant.
- **A guard that could not fail.** The sentinel test passed with the sentinel
  check removed, because only a real count followed by the sentinel produces the
  leap. A test for exactly that was added. In practice published rows never carry
  the sentinel (a snapshot is always folded first), so the check is defensive.
- **Dead code in my first `composite`.** The placeholder column for a wide
  character was filtered out of the output, so the mutation that removed it
  survived. The real alignment is `x += width`; the placeholder was deleted.

Checked on screen under `--mock` at 80 and 150 columns and on this box: the
serving scene shows aurora, comets, rain and the tide; the forge shows beams
growing behind the compile box. The compile box fills much of the view with its own
pattern, and the backdrop shows only where the foreground is blank, by design.
Not verified: colours on a real terminal (the capture is plain text), and a live
diffusion job in the forming scene.

The synthetic `--mock` server now pauses to read a prompt early in each 24 s beat
(requests running, no tokens out), so the storm scene shows under `--mock`. A
loading service is always featured over a serving one, and the mock's two services
are usually in different phases, so the serving and storm scenes only show in the
window before the second model starts compiling (the first ~9 seconds). Recordings
of Arcade and the Inference view under `--mock` are in `demo/assets/arcade-atmosphere.{mp4,gif}`
(gitignored); they were made with a tmux session driven by `tmux send-keys` under
`asciinema rec`, because `tt-demo`'s manifest has no way to send keys.

## 2026-10-15: do not narrow chips by TT_METAL_VISIBLE_DEVICES

I added a filter that narrowed a container's chips to its `TT_METAL_VISIBLE_DEVICES`
list (v0.13.14, v0.13.15) and removed it in v0.13.16. The music server sets the
variable to `0` and holds `/dev/tenstorrent/0` and `/1` open, but while it
generated, only chip 1 drew power (about 125 W; chip 0 stayed at 40 W, read from
hwmon, which maps to `/dev/tenstorrent/N` in the same order). The list indexes the
runtime's own device order, so applying it to host device numbers shows the wrong
chip. The unit tests passed because they encoded the same assumption. The check
that caught it was power draw on the live box, which does not share the assumption.
The view shows the chips the server holds open.

## 2026-10-15: review findings on the lanes and atmosphere (PR 34)

Copilot's review found six real faults in my own Arcade and atmosphere code. All
six were checked against the code, fixed with a test that fails without the fix,
and recorded here.

- **A missing total was a measured zero.** `pulse_total` returned 0 for a row
  with no stats, so stats that dropped out for one scrape and came back at the
  same total read as that many new events. Totals are `Option` now, and `None`
  keeps the baseline.
- **Baselines were keyed by lane position.** Lanes reorder when a load finishes,
  so a different activity's count was compared with the old baseline. `Activity`
  carries an `id` (`train:<pid>`, `svc:<key>`) and baselines follow it.
- **The load clock never stopped.** It started at first sight, for any phase, so
  a server that served for an hour and reloaded showed an hour of loading. It
  now runs only while compiling, loading or stalled.
- **The forge carried across models.** The scene stays Forge when one loading
  model is replaced by another, so the scene-based reset never fired. The reset
  is keyed on the featured service.
- **I claimed "no render-thread /proc work" and reused a list, but the maps reads
  still ran on the render thread.** `find_trainer` reads `/proc/<pid>/maps` for
  each uncached Python process. It now runs in the scan worker
  (`TrainerFinder`), and the loop only passes the result to `TrainWatch`. A
  tripwire test bans `TrainerFinder`, `find_trainer` and `maps_ttml` from
  `run_app`.
- **A negative maps probe was cached for the pid's life.** A script scanned
  before it imports `ttml` was never found. Negatives are retried every five
  scans.

The common cause for three of them: I tested the new state against a fixed
snapshot and never against the transition into it (stats gone and back, lanes
reordered, one model replaced by the next).

### Copilot review of PR 34: pid reuse and gauge carry-over (Oct 16, 2026, v0.13.17)

Copilot's second pass on PR 34 left eleven comments. One was wrong (`shown` in
`render_lanes` is read by `Vec::with_capacity`; clippy `-D warnings` passed on
that commit). Five were on older commits and the current code already covers
them, each with a test: pulse counts follow activity identity, a missing stats
total is `None` and not zero, the load clock runs only during a load, a new
featured service clears the forge, and a negative `ttml` probe is retried.
The release instruction in the PR body still said `v0.13.16` after the
renumbering; the body now says `v0.13.17`.

Three were right and are fixed here:
- `Atmosphere::observe` reset the event counters when the featured service
  changed but not the smoothed `energy`, `reading` and `kv` gauges, so an idle
  model briefly inherited a busy one's tide. They now restart before they are fed.
- The `ttml` probe cache and the attached run were keyed by pid alone. A pid
  reused by an unrelated Python process could take the cached `true`, or keep the
  old run's state attached. `proc_access::start_time` reads field 22 of
  `/proc/<pid>/stat` (world-readable, so no audited denial), `TrainerFinder` stores
  it per entry and puts it on `TrainProcess::start_time`, and `TrainWatch`
  re-attaches when it differs. Unknown on either side counts as the same process,
  so one failed read does not drop a run. The read happens in the scan worker.
- A stale doc comment on `Arcade::last_pulse` still said "per shown lane".

Tests: `a_new_featured_service_restarts_the_smoothed_gauges`,
`a_reused_pid_is_probed_afresh_not_taken_from_the_cache`,
`a_reused_pid_reattaches_instead_of_keeping_the_old_run` and two for
`start_time`. The first three were seen to fail with the fix disabled (a leftover
tide of 0.76; the replacement process taken for the trainer; the old run kept).
No version bump: these are fixes inside an unmerged PR.

### PCIe counter units and direction (Oct 29, 2026, v0.13.18)

Prompt: "what could we learn from dtsunami/tt-baremetal's bhtop and apply to our
tt-toplike?" Reading bhtop showed that tt-kmd's `pcie_perf_counters` files are the PCIe
tile's NIU counters (same indices as `NIU_*` in tt-isa-documentation), where a data word is
a 64-byte flit. We had assumed 4 bytes per word since #23.

Calibrated on chip 2 of a p300c under a gozer lease: ttnn host-to-device and device-to-host
copies of 256 MiB and 1 GiB, with the sysfs counters read around each. Words moved were
1/64 of the bytes (0.015625). Host-to-device raised `slv_rd_data_word_sent0` and
device-to-host raised `slv_nonposted_wr_data_word_received0`, the reverse of what the module
comments said. Fixed the unit, the direction, and the wrap (the files were summed as u64, so
a wrapping counter dropped that sample).

The `mst_*` directions are inferred and marked so in the code, docs and tests. ttnn never used
the BAR path, so a calibration through an MMIO write and read would settle them.

Decisions: the snapshot keeps the 12 raw u32 values so the wrap is handled per counter. A step
over half the counter range reads as a device reset (a wrap of nearly the full range is
indistinguishable from a small step backwards). More than one wrap between samples cannot be
detected; at 1 Hz it would need over 275 GB/s.

### Copilot review of PR 37 and CI (Oct 30 2026, v0.14.3 and v0.14.4)

The first push to the PR found three CI failures the local runs had hidden. Lesson: run tests
as CI does (`env -u COLORTERM -u TMUX TERM=dumb`), and `cargo check --target
x86_64-pc-windows-gnu` / `aarch64-apple-darwin` (installed) for anything behind
`cfg(target_os)`. 0.14.3: Windows did not compile (the inference peek used Linux-only values); a
literal truecolor black went to terminals without truecolor; one test pinned hashes taken with
`COLORTERM=truecolor` (it failed from the commit that added it; `colors::with_truecolor` pins the
mode per thread now). `Test (macOS)` fails in one second with no steps: a GitHub brownout of the
macos-14 image (retired 2 Nov 2026), not the code. The workflow needs a newer image.

Copilot's review, each claim checked against the code before acting:
- Fixed: a `Down` service counted as running (`inference_rows_active`); the training probe walked
  `/proc` on the render thread, against `proc_scan.rs`'s own guard (the rotation now asks the
  scan worker, `scan_wants_trainer` and `RotationActivity::note_trainer`); a cut during a
  transition started from the earlier cut's destination (`Director::shown_camera`); one glitch
  reading set a chip's idle for a day (floor at 1 W, per-minute 10th percentile).
- Not a bug, replied with evidence: "`chip_line` omits chip power" (it starts with `chip_label`,
  which has it, and `each_chip_gets_one_line` asserts it); "canvases still paint black" (four
  files hold a *foreground* colour for space cells and never call `.bg(`; comments reworded);
  "the Die 3D opaque path bypasses the capability check" (its scene pixels are truecolor by design).
- Docs: the PR title said 0.14.2 while the code said 0.14.3 (release metadata is the version).
- Tests that used 0 W as a chip's idle now use 37 W: no powered chip reads under a watt.

### Copy pass and the Wafer Waffler name (Nov 2 2026, on 0.15.2, no version bump)

Prompt: "review all our explainer, help, and legend copy and make sure it's short and direct and to
the point (and still fun!)", plus renaming Die 3D to a fun name the user liked, "Wafer Waffler".
- Every overlay now fits without scrolling at 80 columns: Help in 24 rows, Legend and Explain in 30.
  `every_overlay_fits_its_row_target_at_80_columns` holds every mode to it (a line count against
  `overlay_row_target`, then a real render). `overlay_inventory` (ignored) prints the table;
  `OVERLAY_TEXT=1` prints the text too.
- Help packs keys three to a line and commands two to a line. In the Waffler, Help lists its own
  keys and all twelve commands (shortened `CommandInfo::help`) and two rows of global keys.
- The Insights explain text was cut off at 44 rows and lost the ECC paragraph; it fits in 28 now.
- The Waffler's explain text is a summary; the legend keeps every per-symbol phrase the old tests
  required of both. The text tests now ask the legend for the detail and the explain text for the
  summary (what is measured, estimated or decoration).
- Review fix wave: the Starfield text said orbit radius tracks bandwidth (the radius is fixed; speed
  and brightness follow activity); the Insights ECC sentence moved up so 80 x 24 shows it, with a
  test; the Waffler explain text's numbers (15 s, idle + 25 W, 10 minutes, chaos vs dissolve) are
  tested against `IDLE_ROTATE_SECS`, `MIN_SPAN_W`, `WINDOW_SAMPLES` and `camera::rotate_kind`; the
  name is a macro (`crate::die3d_display_name!`) so `--help` and constant strings follow it, and
  `docs_name_the_view_by_its_current_name` fails until README, docs/bus.md and the site follow a
  rename; `host_cpu_and_rss_are_sampled_from_a_real_process` freezes its child with SIGSTOP and
  passes its own timestamps, so load cannot change the 25% it expects.
- The name is `animation::die3d::DIE3D_DISPLAY_NAME` (provisional), from that macro. Code identifiers
  stay `die3d`. `--mode die3d|waffler`, `/mode die3d|waffler`, `/die3d` and `/waffler` open it
  (none of these existed before). `no_user_facing_text_uses_the_old_die3d_name` scans source
  strings, the clap `--help` text, README, QUICK_START, docs/*.md and the site.
- Stale text fixed: the hero `%` threshold (Blackhole 0.65 V while busy), the rotation now visits
  the Waffler (README, `--rotate` help), Esc quits only from the `v`-cycle views, Memory Flow's
  speed and density drivers, docs/bus.md's "the other views read what they read before", README's
  "the arcade hero duel reads the local monitor".

### The roaming hero removed (Nov 3 2026, branch `arcade-no-hero`, 0.16.5)

Prompt (Taylor): "The hero in arcade mode that moves between tiles is just too distracting now.
let's go ahead and say goodbye to it." Decisions:

* Removed: the `@` that moved over the whole arcade, its trail, its expression glyphs and colours
  (`!` throttled or faulted, `?` ARC stalled, `%` undervolt, `( )` harvested), `is_undervolt`
  and the Blackhole 0.65 V rule, the lane clamp, the layout-switch carry-over and
  `Layout::bands`, which only the hero used. Entries above that describe the hero are history.
* Two bus effects were drawn on the hero and went with it: the `✦` ring per request completed
  and the heartbeat from tokens per second (`ArcadeFx::hits`, `tokens_per_s`,
  `heartbeat_frames`). They had no place to go without the hero; re-anchoring them would have
  been a new design. The per-chip hits (Memory Castle, Defrag) and `new_requests` (the duel's
  snake) stay.
* Kept: the Row 1 hero vs snake duel. Its hero lunges against the power baseline, which the
  hero's block used to feed. `update` feeds the baseline itself with the same readings; a
  400-tick scripted power trace gives the same duel state and Row 1 before and after.
* Signals the arcade no longer shows anywhere: the faults register, an ARC heartbeat of 0,
  undervolt and `harvesting_state`. Throttling still desaturates the starfield; harvested
  Tensix columns and GDDR temperatures still show in Insights.
* No config key or flag toggled the hero, so `--check-config` has nothing new to report.
* Re-pinning: every arcade hash pin moved (GOLDEN, LAYOUT_GOLDEN, BUSY_GOLDEN, the arcade
  backdrop pins, the base grid). The new values came from 0.16.4 with only the hero overlay and
  the hit ring switched off (an env-var toggle in a throwaway build), and the new code draws
  exactly those frames, including styled dumps of 26 frames. The same audit first reproduced the
  old pins, so the instrument was checked before it was trusted.
* Guard: `the_roaming_hero_is_gone` compares a classic 140x40 frame over 40 busy mock ticks with
  its parts (title, Row 1, rules, `panel_lines`); the only `@` allowed is the duel's. Seen red
  against 0.16.4 (an `@` over the Castle panel) and against one stray trail cell.

### Saga as an arcade panel (Nov 3 2026, branch `saga-panel`, 0.16.4)

Prompt (Taylor): "add the Saga to 'now serving' arcade view instead of defrag". Decisions:

* `View::Saga` (`saga`, rule label `Ψ SAGA`, at least 20x6, the view's own `MAP_MIN`). The brief
  suggested `⚔`; it has an emoji form that some terminals draw two columns wide, so the label uses
  the map's sage glyph, which is one column everywhere.
* `now-serving` is inference over the Wafer Waffler and Saga at the old weights. Other presets keep
  defrag; `deck` says "every view but saga".
* The seam: `saga_view::render_saga_panel(&PanelFeed, &SagaMemory, area, frame)` builds the panel
  from the view's own `map_rows`, its status row (now `status_after`, so the HUD can put the label
  mark first) and `chronicle_rows` (a new `hint` flag; the arcade has no `y`). The full view calls
  the same three, and its eight golden frames did not move. A combined "map plus HUD" function was
  not added: the full view puts the status row at the bottom and the chronicle between, so the
  shared unit is the renderers themselves.
* Data: the TUI feeds `ArcadeVisualization::set_saga` once per update with the driver's
  `Published` state (an `Arc`) and the `SagaMemory` of the lead's floor (`PartyMemory::lead`). The
  arcade copies the memory into its own
  buffers with `SagaMemory::copy_from` (`clone_from` keeps capacity) and observes the fed state,
  so the fog matches the state whatever order the loop runs in. `relayout` keeps both, so the
  frame after `{` `}` shows the map.
* The panel takes no backdrop (`backdrop::accepts("saga")` is empty, asserted in
  `only_the_inference_training_and_waffler_views_take_a_backdrop`).
* Overlays: the arcade's help, legend and explain text name none of the Die 3D, Training or
  inference panels, so they do not name Saga either.
* The first tmux capture at 80x24 showed the 39-column HUD cut inside the vitality bar, with no
  quest. `hud_row` now has a short form (label, name or its first word, percentage, quest) for a
  panel too narrow for the status row up to the end of its quest. Three of the four panel goldens
  moved with it, and the commit says which.
* Tests: the panel's four golden frames (70x16 and 20x6 at two cut points) are new; the wiring
  test compares the arcade's Saga rectangle cell for cell with `render_saga_panel`. Mutations seen
  red: `set_saga` dropping the feed (three arcade tests and the golden), the strip showing the `y`
  hint (the size test and the golden), the HUD printing the quest's raw target (the panel's
  generated-names test and the golden).

### Version history: 0.16.1 (Nov 3 2026)

0.16.1 restyles the Saga view; the core and its digests are unchanged. Prompt (Taylor): "saga mode
right now could be better. it seems very random right now. the colors aren't quite right. we could
be more creative with our symbology and character choice for ASCII art." Decisions:

* Walls autotile from an N/E/S/W arm mask into box-drawing tiles (`Glyphs::wall_tile`, four tables
  in `pack.rs`); a wall face joins a neighbour only when the pair borders open space, so a wall two
  cells thick draws two parallel lines and no ladder. Doors, vaults, portals and the gate count as
  set in the wall, so lines run up to them. Rock is blank.
* Fog lives view-side in `saga_view::SagaMemory`, keyed by world id, seed and floor, fed by the TUI
  loop on every update in every view (one `published()` clone per update). Gaps between
  observations are filled with the core's `astar`. A memory for another floor draws as empty.
  Since party Task A.6 the loop keeps a `PartyMemory`, one `SagaMemory` per floor, each lit by
  every hero standing on it with one trail per hero, and each floor's heat comes from its own chip
  (`floor_chip`, `PartyMemory::set_heats`). Since party Task A.7 the view draws a tile per floor
  (`saga_party.rs`), each from `PartyMemory::floor(i)`; the arcade panel draws the lead's floor.
* The right-border rule is kept by never drawing in the map pane's last column (the tiles include
  `┐ ┤ ╗`). `the_map_keeps_its_last_column_blank` and the extended `no_row_ends_in_a_right_side_border`
  (every cell seen, hero at each corner) fail if the inset goes.
* The floor's heat comes from the backend's temperature for the hero's chip, matched by
  `EntityKey::chip(bus_id)`; no match means the biome's own colour.
* The eight view goldens were re-pinned; the three digest goldens in
  `crates/tt-toplike-saga/tests/determinism.rs` did not move.

### Version history: 0.16.0 (Nov 2 2026)

0.16.0 adds Saga, phase 1: the `tt-toplike-saga` crate, its driver thread, the view (`S`) and
`--bus-inspect DIR --saga-digest`. See "Saga" at the end of this file and `docs/saga.md`.

### Version history: 0.15.5 (Nov 2 2026)

0.15.5 limits the shared backdrop to the Inference view, the Training view and the Wafer Waffler
(`backdrop::accepts`); the arcade carries none.

### The backdrop only where a view carries one (Nov 2 2026, branch `preview`)

Prompt: "disable the cloud layer behind the arcade mode. only apply it to modules that already
carry clouds."
- The shared backdrop applies to the three views with a background of their own: the Inference
  view (scene), the Training view (sky) and the Wafer Waffler (clouds). Each still takes every
  kind. Every other view (Insights, Grid, Starfield, Castle, Flow, Arcade, Defrag, `~`) takes
  none. `backdrop::accepts` is the single table for this; adding a view is one arm. `refusal`,
  `BackdropConfig::choice`, `BackdropSettings::set`, `command` and `key_message` all read it.
- The arcade has no backdrop: its `Backdrop`, signals and load scales are gone, and so are the
  `c` key, `toggled_backdrop`, `apply_backdrop`, `NamedLayout::backdrop` and
  `ArcadeConfig::cloudfield`. `now-serving` no longer sets clouds. The Die 3D panel in a layout
  still draws its own clouds.
- `[arcade] cloudfield` (any value), a layout's `backdrop` or `cloudfield`, `/arcade
  cloudfield`, `[backdrop.views]` entries for a view that takes none and a `default` other than
  off are read and ignored with a note, never a problem. `w` and `/backdrop` in a view that
  takes none say "no backdrop on this view". The legend of such a view has no backdrop line.
- The 12 `arcade ... cloudfield true` pins went with the arcade's backdrop; the 12 cloudfield-off
  pins kept their values under new names, and the base grid and every other pin are unchanged.
  The arcade-only cost measurements (`backdrop_cost`, `backdrop_layer_cost`) went too.
- Tests: each refusing view draws a byte-identical frame with any setting, after `w` and
  `/backdrop`, and reads no signal; the three views still draw theirs. Letting the arcade
  accept in the table turns six tests red.

### Version history: 0.15.4 (Nov 2 2026)

0.15.4 adds the shared backdrop (`src/animation/backdrop.rs`, `docs/backdrop.md`) and the arcade layout
presets with `{` and `}` (`src/animation/arcade_presets.rs`). The built-in layout order lives in one table in
`arcade_presets.rs`.

### Version history: 0.15.3 (Nov 2 2026)

0.15.3 adds the arcade layout engine (`src/animation/arcade_layout.rs`, `docs/arcade-layout.md`), the Wafer
Waffler name (`crate::die3d_display_name!`), and the overlay row targets (Help 24, Legend and Explain 30
rows at 80 columns, held by `every_overlay_fits_its_row_target_at_80_columns`). The config loader
(`src/config.rs`) reads one regular file and reports every problem.

### Version history: 0.15.2 (Nov 2 2026)

0.15.2 puts the remaining views on the signal bus (`src/animation/{starfield,memory_flow,castle,defrag,train}_bus.rs`,
`bus_intake.rs`, `src/ui/tui/grid_bus.rs`), adds Die 3D to the unattended rotation (`ROTATION`, gated on a
Blackhole chip by `rotation_visits`), and replaces the arcade hero's 0.75 V undervolt floor with
`is_undervolt` (Blackhole 0.65 V and a busy clock). `WorldRead::entities(kind)` is new in the bus crate.

### Configurable arcade layout (Nov 2 2026, branch `arcade-layout`)

Prompt: "add the 3d view to arcade if you want. make defrag the big double wide. or triple wide."
The user asked for one shared `config.toml`, a Die 3D panel at arcade quality, Training and the
inference server as panels, a cloudfield switch, and no change with no config.
- `src/animation/arcade_layout.rs` is the layout engine: rows of weighted panels to rectangles,
  cut at `floor(total * running / sum)` in integer arithmetic. The default rows (4, 3, 3 high;
  castle 11 to defrag 9) give the old fixed layout exactly; tests compare them with the old f32
  arithmetic at every size up to 2000. A panel under its view's minimum leaves its row and is
  named on the rule.
- `config::load_from` reads `~/.config/tt-toplike/config.toml` through `toml_edit` spans, so
  every problem has a file and line. (A `./.toplikerc` override was built and then removed in
  the fix wave: a repo you check out must not change tt-toplike, and a symlinked `.toplikerc`
  to `/dev/zero` or a FIFO hung the TUI. `config::read_config_file` now reads only a regular
  file of at most 256 KiB, before raw mode.) `--check-config`
  prints them and exits 1. The old loader dropped parse errors (`.ok()`); it now reports them.
- The arcade builds one view per shown panel. The Die 3D panel is the full `Die3dView` at the
  panel's size; `Die3dView::render_at` takes the bus clock so the arcade can draw it in
  `render` without the world. Training reuses `TrainView`, inference reuses the `Snake`.
- Pinning the old frames found two things the old render did that the engine must copy: the
  bottom panel (the flow) pushes every line it returns, including a legend line in the footer
  row and, at 40x12, two rows past the terminal; and the castle and flow rules run one column
  wide because `bbs_rule` cuts by characters and the labels hold a wide emoji. Both stay, pinned.
- The arcade never had a backdrop. `cloudfield` lays `atmosphere.rs` behind the whole view,
  off by default (`c`, `/arcade cloudfield on|off`). It is separate from the black fill:
  measured at 200x60, the black fill repaints the same cells and costs about 4.4 KB a frame
  (15%) more on the wire than the terminal's own background.
- Docs: `docs/arcade-layout.md`; the gauge rule is in `docs/bus.md`.
- Fix wave after review. The review found the default layout differed from the old arcade at
  heights 3 to 8 and widths 1 and 2 (a row given no content rows hid its 1x1 panel and wrote
  `needs 1x1` on the rule). `View::fits` now lets an empty panel of a 1x1 view stay and draw
  nothing. `src/animation/fixtures/arcade_base_grid.txt` holds the old arcade's frame hashes
  over 4440 sizes, captured on 89bf8d05 in a git worktree outside the repo, and a test compares
  every one. Rule labels and the hero's bands are made with the layout, so a frame builds
  neither. User-facing Die 3D strings take the display name (`◆ WAFER WAFFLER`).

### Shared backdrop (Nov 2 2026, branch `backdrop`)

Prompt: "there's a cloud-like background from signals in Training view and Inference view both.
And now also 3d/waffler view too. I want that to be a shared feature. Not necessarily needing a
black out bg, can just layer on top transparently too."
- `src/animation/backdrop.rs` puts the three painters behind one `Backdrop`: scene (the Inference
  atmosphere), sky (the Training aurora and stars), clouds (the Waffler cloud field, one band per
  cell). `layer` (lines) and `layer_buffer` (a drawn ratatui buffer) fill blank cells only.
  `BackdropSignals::gather` reads PCIe, power and the training step time from the world for this
  TUI's chips, with the backend as the fallback, and marks estimates.
- Defaults are byte-identical: the snake, the Training view and the Waffler keep their own
  painters for their own kind and turn them off for another. Pins taken at d6560a27 before any
  change (`backdrop_pins.rs`, `die3d/backdrop_pins.rs`) hold.
- Settings: `[backdrop] default` and `[backdrop.views]` in config.toml, `/backdrop`, and `w` in
  every view (`c` stays the arcade's scene switch; `arcade.cloudfield` is an alias with a note).
  The Starfield refuses scene and sky (its stars are cores).
- The sky and the clouds move on the clouds' 4 Hz step clock; the shared sky's aurora is coloured
  in flat bands, which cut its cost on the arcade at 200x60 from 137 to 18 changed cells a frame.
- Docs: `docs/backdrop.md`; the bus section is in `docs/bus.md`.

### Backdrop and arcade presets together (Nov 2 2026, branch `preview`)

The two branches above, cherry-picked onto one branch and made one whole, then one fix wave from
both reviews.
- A layout's `cloudfield` became `backdrop = "off"|"scene"|"sky"|"clouds"`, applied to the
  arcade's backdrop setting when the layout is selected; `cloudfield = true` in a layout is an
  alias of `backdrop = "scene"` with a note. `now-serving` sets `clouds` and is second in the
  cycle, after `classic` (the user's order "for now"; it lives in `arcade_presets::presets`).
- `c` turns the arcade's backdrop off, or on as the layout's kind; `w` cycles the kind. Help packs
  the global keys four to a line to fit both. Status messages from these keys go with their view
  and after 4 s of animation time.
- `{` `}` and `/arcade` share `arcade_switch` (mod.rs), which updates the new arcade before it is
  drawn. The status line is at most 78 characters.
- The shared scene steps 4 times a second with banded colours (about 74 KB/s on a blank 200x60
  view while serving, from 1.17 MB/s); the shared clouds use the Waffler's `LoadScale`; a
  default a view refuses leaves it off with a note; dialogs and the command bar keep the
  backdrop out.
- No arcade row ends in a right-side border at any width. The guard (`clear_right_edge`) puts a
  space for a glyph of `RIGHT_EDGE_GLYPHS` in the last column: every box-drawing piece with a
  vertical stroke and no stroke to the right (verticals, right corners, right-edge joints),
  `▐`, `▕` and ASCII `|`. Nothing else changes. The first pass had no corners and no `|`, and the
  sweep read the same list, so it could not see them (re-review SF1); the guard, the sweeps and
  a test that the list holds every glyph AGENTS.md names now share a single constant. 418
  base-grid sizes differ from 0.15.3, only in their last column; one backdrop pin was retaken.

### Arcade layout presets and `{` `}` (Nov 2 2026, branch `arcade-presets`)

Prompt: "can we add a variety of alternative arcade layouts to switch between. with `{` and `}`
alternating between layouts?" Later: "now serving: top: 3 wide inference server, big bottom:
left: 3d cube, right: defrag", then "this is not the default" (no starfield) and "clouds should
go behind the whole arcade".
- `src/animation/arcade_presets.rs`: eight built-in layouts (`classic` is the default rows and
  is pinned by the base grid), `LayoutCycle` (config, then `[[arcade.layouts]]` in file order,
  then the presets; wraps both ways), `/arcade layout next|prev|<name>|list`, the `{` `}` keys.
- `ArcadeVisualization::relayout` builds the arcade again at a size from new rows and moves over
  the hero (scaled), the cloudfield setting, the baseline, the duel, the lanes and the bus
  state. The TUI calls it on the keypress, so the next draw is the new layout. That draw comes
  before any update, which found a divide by zero in `MemoryFlowVis` drawn before its first
  update (fixed: no heat map until the grid is known).
- Config: `[[arcade.layouts]]` (with an `s`: TOML cannot have `[arcade] layout = "name"` and
  `[[arcade.layout]]` in one file), `[arcade] layout`, `--arcade-layout`. A problem in one
  layout drops only that layout; the old all-or-nothing rule stays for the rest of `[arcade]`.
- A layout may carry `cloudfield = true|false`, applied when it is selected (`now-serving`
  sets it). It is a thin setter over `set_cloudfield`, for the shared backdrop to take over.
- The arcade's title and Row 1 are cut at the terminal's width (they ran past it below about
  30 columns), and the hero is not drawn past the right edge (a 0-column arcade).

### Version history: 0.15.1 (Nov 2 2026)

0.15.1 puts arcade (`src/animation/arcade_bus.rs`) and the `~` view (`src/ui/tui/hivemind_bus.rs`) on
the signal bus, in the two-step shape Die 3D uses (a data-rate reader, then frame-rate arithmetic).
It also fixes the in-memory window after a late log lock (`crates/tt-toplike-bus/src/log.rs`: the
window is cleared at the jump and reads behind it are refused). Tests that compare colours read a
global theme; the arcade ones take `colors::with_theme` under a shared lock, the Die 3D, `i` and `~`
hash tests do not yet.

### Version history: 0.15.0 (Nov 2 2026)

0.15.0 adds the signal bus (`crates/tt-toplike-bus`, `src/bus/`, `docs/bus.md`). The root package
goes from 0.14.5 to 0.15.0 (minor: a new subsystem). The bus crate stays at 0.1.0. The lessons
are in the "Signal bus" section below. CI now runs `cargo test --locked --test tui_panic_hook`,
because the `--lib` job does not run integration tests.

### Open items closed before the human review (Oct 31 2026, v0.14.5)

Prompt: "hit all these open issues before we ask for a human review" (the PR body's list).
- Panning: arrow keys in the Die 3D view (`Die3dKey::Pan*`, `die3d_pan_for` in the TUI).
  `Die3dView::panned` shifts the clipped fit's origin and records how far the window can move
  (`RenderCache::pan_room`), so a key at an edge is a no-op and the key back moves at once. The
  origin shift is the only change: the whole scene is still drawn and the buffer is the window.
  The test compares the window to a crop of the whole picture at the panned offset.
- Footer: a tier of state words plus action keys sits between the full form and the bare words.
- The explain text said a process event dissolves; `pick_kind` gives it chaos. Text fixed.
- `die3d/mod.rs` tests moved to `tests.rs` (a mechanical move; `mod tests;`).
- CI and release use `macos-15`.
- Not changed: the process-event trigger reads `Backend::device_processes`, which only the
  tt-smi 6.0+ JSON backend fills. A `/proc` fallback needs the scan worker to report which
  device each process holds; the help text names the requirement for now. The 12 Hz wave step
  still needs a look by eye in Konsole or GNOME Terminal.

### Rotation skips idle workload views (Oct 30 2026, v0.14.2)

Prompt: "is 3d mode setup in the 'rotate' system? (can we take training and llms out of rotation
unless a model is starting, running, and/or training?)". Die 3D is not in `ROTATION` and is not
meant to be: a test pins it (`die3d_is_not_in_the_v_rotation`), it is entered with `3`. Asked
whether to add it; not done without an answer.

- `rotation_visits` / `next_rotation_mode_for`: Training and the Inference Monitor are stops only
  while `RotationActivity` says something is going. Insights is always a stop, so a lap ends.
- The old flags (`train_active`, `inference_active`) are only kept while their own view is on
  screen, and are reset to true on every arrival, so they cannot say whether to go there. The
  rotation now looks every `ROTATE_PROBE_EVERY` (3 s): inference from the background monitor's
  snapshot (a cheap read; the remote box's rows under `--remote`; the mock roster under
  `--mock`), training from `TrainMonitor::poll()` (a rate-limited `/proc` walk), created on first
  use. Mock training counts as going, so `--mock --rotate` still demos it.
- A run that ends while its view is on screen still gets `ROTATE_LINGER_IDLE`.
- "Starting" is covered by the inference side: a loading container is a row in the snapshot.

### Die 3D: commands, theme, reasoned cuts, cell styles (Oct 30 2026, v0.14.0)

Prompt: "we've added too many hotkeys. let's make those slash commands and have help help with
them. 1) make braille versus blocks a HW-derived selection, not too frequent, and what you start
with first won't necessarily be the same as the last. are there only block forms we could switch
between too? 2) /theme could do both greyskull and rainbow for this view too. 3) the cut style
shouldn't be shuffled so much as reasoned by something happening. the default should be to
rotate. the other types should happen because something happened on a chip or the memory or the
board or a related process". Then, answering the questions I asked: "our hot keys should all be
global ... `[` and `]` ... space ... in this view it would cut ... the slash commands can be local
to the current view or global". Rotate = the spin (chosen), Die 3D follows /theme (chosen).

Decisions:
- Keys: `[` `]` (board) and Space (cut) only; `die3d_key_for` still gates them to the view.
  Every setting is `commands::COMMANDS` (one table: the parser, `/help` and the footer read it;
  a test runs every entry). `/help` lists them in full inside Die 3D and as one line elsewhere.
  `execute_command` has no view, so the Enter handler dispatches them (`is_command`).
- Theme: `Die3dView` carries a `Theme` (default Grayskull so tests and library users are
  stable); the app sets it from `colors::current_theme()` at creation and each tick, and
  `set_theme` bumps the revision so the frame cache cannot serve old colours. The palette rides
  in `DrawCtx`; `RAINBOW` is new. Only the scene changes; footer and flag text stay lavender.
- Cuts: `Trigger` gained `ThermalRise`, `MemoryHeat`, `EthLink`, `Process`, each with a `Reason`.
  `observe` (load, PCIe) is unchanged; `observe_extras` and `observe_processes` are new. Rotate
  maps Chip and Process to chaos, Memory and Board to dissolve, and no reason to a spin (a
  dissolve if the scene changes). Forced modes override. The mapping of process to chaos is my
  choice. Idle turn: `IDLE_ROTATE_SECS` 45, `Director::on_idle`, off-switchable for tests.
- Cell styles: `CellStyle` Braille, Quadrant, HalfBlock. Quadrant uses the braille 2 x 4 pixel
  buffer and merges row pairs, because a 2 x 2 grid makes pixels twice as tall as wide. So the
  answer to "only block forms?" is yes: quarter and half blocks, and `/cells blocks` moves between
  just those. `cellmode.rs` is the pure logic: `hardware_seed` (FNV of every chip's power,
  temperature, memory heat and links) picks the start; an event cut after `MIN_DWELL_SECS` (120)
  schedules the next style at the cut's swap. Auto leaves half blocks out under 100 x 30 (their
  pixels are half as wide). The app makes the full view Auto; the inset stays braille.
- Pinned frames: the golden hashes now cover the rows above the footer. The same code at the
  previous commit hashes those rows identically, so the picture did not change.
- Checked in a truecolor terminal through tmux, asciinema and agg: both palettes, all three
  styles and the commands.
- 0.14.1, after trying it ("i never see rotate happen on its own ... i'd like to see the faster
  version. /cells block or /cells blocks should just map to something easy. /blocks and /braille
  local to viz would work too"): `IDLE_ROTATE_SECS` 45 -> 15 (above the 8 s cooldown and the 1.6 s
  spin). Checked on the real box by watching the footer caption: a cut at 18.5 s, then a 1.6 s
  spin at 33.4 s. An event cut restarts the wait, so on a box that keeps having events the spin
  is rare; that is by design. `/blocks` and `/braille` are `COMMANDS` entries that call
  `/cells`; `block` parses as `blocks`.
- Not done: panning a clipped scene, a `/theme` row in Die 3D's own footer, and process events
  for the inset's board choice beyond the busiest board.

### Background: transparent tried, black kept (Oct 30 2026, v0.13.25)

Prompt: "take away the dimmed background by default too both in full screen and the home
screen". There was no screenshot of it, so "dimmed background" was my reading of it. A pty run
with `COLORTERM=truecolor` (what Konsole sets) showed the app emitting `48;2;0;0;0` (solid
black) 23,000 times on the home screen and 50,000 to 190,000 times on the full-screen modes. Under
tmux it emitted none, because `colors::rgb(0, 0, 0)` returns `Color::Reset` when
`supports_true_color()` is false, and that is false in tmux. I made every screen use the
terminal's own background (a 0.13.24 build, never installed). The user tried it: "i don't like
the haze at all. old black back for everything please."

What stayed:
- `colors::canvas_bg()` is the one place the background is chosen: black through `colors::rgb`
  by default and `Color::Reset` with `TT_TOPLIKE_TRANSPARENT=1`. (0.14.3 corrects this entry:
  0.13.25 first wrote a literal `Color::Rgb(0, 0, 0)`, which sent truecolor black to terminals
  without truecolor. Through `rgb` black is the terminal's own background there, as it always
  was, because truecolor fills show as grey under tmux and in macOS Terminal.app over SSH.)
- All 68 literal black fills use it, and `no_view_paints_a_literal_black_background` scans
  `src/` so a view cannot go back to the literal.
- The Die 3D view defaulted to a transparent background (`T` flips it), which is the likeliest
  source of the haze: scene cells showed the terminal's colour. The app now sets it from the
  canvas setting where it makes the full view and the inset (`new_die3d_view`, `new_inset_view`).
  The view's own default is still transparent so its pinned test frames do not change; the test
  `the_die3d_views_the_app_makes_follow_the_canvas_background` fails if a creation site skips
  the helper (seen red by removing it).
- The status bar (`10,14,22`) and the overlay panel (`8,14,22`) keep their dark backgrounds.
  The `DIM` text attribute is untouched.
- Open: what the user first meant by "dimmed" is not settled. If something still looks dimmed on
  black, it is the status bar, the `DIM` attribute, or the dim colours in a view.

### Die 3D narrow windows (Oct 30 2026, v0.13.23)

Prompt: a slim Konsole window (about 50 x 54) showed only the text summary where the cube
should be ("the cube goes blank at 80x40 or 80x25 ... this is slimmer"). Then, after the options
(smaller tile, a message, or clipping): "1 plus 3, but I think we still can do 'clip' where you
show the whole display 'virtually' and the smaller window can only reveal what it has room for".

Findings, measured on the real box (two p300c boards) with `tmux capture-pane`: the scene drew
from 51 columns up and was blank at 50 and below, at every height. It drew at 80 x 25 and 80 x 40
(also with 3 to 32 mock chips, where it falls back to one board), so those two sizes were not the
cause. Cause: `fit_pixels` stops at a 4 pixel tile, and a two-die board at that tile is just
over 100 pixels (50 columns of braille) wide at its widest camera angle.

Decisions:
- `fit_pixels` keeps its four pixel floor, because the choice between every board and one board
  rests on it (the existing fallback tests). Only one board's scene goes lower:
  `fit_last_resort` tries a 2 pixel tile (`SMALL_MIN_TW`), and if that is still too big, draws the
  whole scene at 2 pixels with a centred origin. `PixelBuf::put` ignores out-of-range pixels, so
  the crop is only a negative origin and nothing else in the drawing changed.
  The two-die scene is 50 x 30 pixels at that tile, so it fits whole from 25 x 8 cells.
- `SceneFit.virtual_px` is `Some` when it is clipped. `Shown::Clipped(board, cols, rows)` carries
  the size that shows all of it; the footer leads with `clipped, needs 25x8`, and a view with no
  footer (under 60 x 16) puts the same text over the scene's last row.
- Insets are never clipped. Flags are off while clipped (clipping only happens below the flags'
  size anyway). The text summary now starts below `SCENE_MIN_CELLS` (16 x 6).
- Not built: panning with keys. The crop is always the middle. Keys are routed by character in
  `ui/tui/mod.rs` (`die3d_key_for`), so pan keys need a binding that does not collide with the
  global ones.
- The test that the clipped window is a crop compares it with the whole picture drawn
  independently (`fit_last_resort` for a buffer of the picture's own size). A first version
  derived the whole picture by shifting the clipped fit, which passed for any offset; a mutation
  (dropping the centring) showed that, and the final tests fail under both axes' mutations.
- The spec's call "shrink to fit, and crop only in step 6" is reversed by this change.

### Die 3D small sizes and the Insights inset (Oct 30 2026, v0.13.22)

Prompts: "what will i expect to see in a smaller terminal? how much extra CPU activity would it
add to have a smaller version of this on the main info screen?" The user chose mock B (the
inset beside the process table), then: "yes, and let's make the viz shrinkable so below 100 x 30
we provide the best version we can, whether that's clipped, or smaller, or without flags, etc".

Decisions:
- The scene shrinks so the whole board stays visible.
- The ladder is in `die3d/tiers.rs`: clouds off below 100 x 30 (`CLOUDS_MIN`), footer two rows
  at 100 x 30 (`FOOTER_TWO`), one row from 60 x 16 (`FOOTER_ONE`), flags from 60 x 16
  (`FLAGS_MIN`), history panel from 120 x 37. The scene shrinks down to about 40 x 12
  (superseded in 0.13.23: see "Die 3D narrow windows").
- The text summary comes last, only where no scene fits. One line per chip.
- The inset is `Die3dView::inset(cols, rows)`: one caption row, no keys, no clouds, no panel, and
  its scene never changes on a trigger. When every board does not fit, it draws the busiest
  board. Busiest is by the mean load of its chips, and a new board must stay busiest for 10 s
  (`BUSIEST_HOLD_SECS`) before the inset changes to it.
- The inset appears when the process area is at least 122 x 16 (`TABLE_MIN_W` 70 + `INSET_W` 52, `INSET_MIN_H` 16).
  The width was chosen so a two-die board draws a scene: it needs at least 51 x 16.
  It does not appear on the mock at 150 x 42: several rows of chip cards leave the process area
  too short. This is a limit, listed in the README.
- `every_size_draws_without_overflow` and `flags_never_cover_a_drawn_cell_at_any_size` sweep
  sizes around each threshold. The sweep is a coarse grid plus a window around each threshold,
  kept under 30 s in a debug build.
- An inset board change redraws at once with no cut transition.

Costs (release build, `inset_render_cost_report`) at the 52 x 16 inset: 0.058 ms a frame for one
p150 board, 0.058 ms for eight p150 boards (the busiest board's scene), 0.110 ms for one two-die
board (p300 x 2 in the fake). At 52 x 22: 0.060 ms and 0.061 ms. The spec's budget was 0.3 ms.
About 27 cells change per frame for a p150 board (1578 in two seconds; the test ceiling is 1973)
and 53 for a two-die board (3128; ceiling 3910, 1.25 times the measurement). A full Insights
frame at 200 x 50 went from 0.18 ms to 0.27 ms with the earlier 42-column inset, and from 0.13 ms
to 0.21 ms at 150 x 42; those were not re-measured at 52 columns.
The fake's "p300" is one chip, so a p300 board is two of them. A two-die board needs an inset at
least 51 x 16 (measured with `fit_pixels` over `board_grid(2)`: 50 x 16 and 51 x 15 do not fit),
so the 52 x 16 inset draws its scene. The 40 x 12 threshold for the text summary in the full
view is unchanged. The inset first shipped 42 wide, where p300 boards got the text summary; Task 9
widened it (ledger Ruling 10).

### Die 3D traffic fronts (Oct 30 2026, v0.13.21)

Prompt: "the braille view is almost uninterpretable as it stands right now... What else can we
try to make it feel as dimensional as the other view?" The user named height and a sense of
purpose to the movement as what was missing, and chose to tie the movement to the direction of
traffic. This version does the movement only. The face shading, edge and shadow ideas for
height are not built. `tile_heat_flow` in `die3d/scene.rs` sends a front from the PCIe edge
(the highest die row) inward for inbound traffic and the other way for outbound, half a period
apart when both flow. With no traffic it is the old `tile_heat` sweep. The redraw tests had
measured the old sweep in a window where it sits at the die's edge and is cheapest, so they now
hold the sweep fixed (`SidewaysSweep`), and `traffic_fronts_cost_little_more_than_the_sideways_sweep`
prices the fronts over the whole cycle. Fronts 4 tiles wide each side cost 1.7 times the sweep
and failed that test; 2 tiles each side costs 1.23 times. Data for real DRAM-to-core paths
needs the per-tile counters (separate plan).

### Die 3D flags (Oct 30 2026, v0.13.20)

Prompt: "let's avoid overlaying labels directly over the chip displays in the 3d viz. can we
pin and flag instead?" The label at each die's centre became a flag: a pin on the die's top
or bottom corner, a one-cell pole, and the text on open space. `die3d/flags.rs` holds the
placement. The slab fills the whole board grid, so the text is kept outside the convex hull
of the grid's corner blocks. Per-die outlines were too small and the first test run showed it. A pole may cross a board to reach open
space. The test `flags_never_cover_a_drawn_cell_but_the_pin` compares a frame with flags on and
off and fails if any text lands on a drawn cell. The changed-cell budgets rose a little
(super scene 0.51 of the old count, up from 0.49).

### Die 3D view (Oct 29 2026, v0.13.19)

Prompt: "what could we learn from dtsunami/tt-baremetal's bhtop and apply to our
tt-toplike?" The answer became a new view on the `3` key: an isometric picture of each
Blackhole board, drawn with braille or half-block cells. The design is in
`docs/superpowers/specs/2026-10-29-die-3d-view-design.md`, the plan in
`docs/superpowers/plans/2026-10-29-die-3d-view.md` (Tasks 1 to 19), and the later per-tile
counter idea in `docs/superpowers/plans/2026-10-29-die-3d-tier1-counters.md`.

What we learned from bhtop. It was read and not run. Its code showed that the tt-kmd
`pcie_perf_counters` files are the PCIe tile's NIU counters, and that a counter word is a
64-byte flit. That led to the v0.13.18 fix: we had counted 4 bytes per word, had the
directions swapped, and dropped a sample when a 32-bit counter wrapped.

Findings from hardware (Blackhole p300c, leased through gozer):
- A 62-word burst read of the NIU counter array returns one register's value repeated across
  chunks, so posted equals non-posted. Single-word reads work. exalens 0.4.2 still has it. By
  its code, bhtop's poller uses the burst.
- A second process can read tile counters while a workload runs. Polling 156 tiles x 2 NoCs
  x 6 counters, at up to 161 sweeps a second, changed nothing in the workload's throughput
  (one synthetic matmul loop, 60 s). It was not tested against a real model server. This is
  why tier 1 is a separate, experimental plan and not part of this release.
- The braille dots are small in a real terminal font. Half-block is crisper. Taylor chose to
  keep both and switch with `B`.
- Idle chips already draw 0.30 of the 125 W limit, so a load trigger on power over the limit
  could never arm. Activity must be relative to each chip's own idle over ten minutes.
  Measured during token serving (8 clients, 213 tokens a second, 96 requests): the busy chips
  drew a mean of 54 and 45 W, peak 68 W; PCIe into the chip averaged 23 MB/s (maximum
  131 MB/s). The PCIe burst threshold is 50 MB/s, re-arm 10 MB/s, where the first guess was
  2 GB/s.

Recording lessons. Recording the TUI inside tmux made it look cheaper than it is: tmux adds
its own green status bar and re-encodes colours and cell updates. VHS (browser-based terminal
capture) gave mostly stale frames at this redraw rate (about 0.5 MB/s of terminal output), so
its clip was discarded. What worked: a small Python harness that runs the app on its own
150 x 42 pty and injects keystrokes on a timer, recorded with asciinema (the cast header's
size patched to 150 x 42), rendered with agg on a black theme, and converted to MP4 and a
smaller GIF with ffmpeg. Hold each state about 12 seconds so a viewer can take the view in.

Audience. People who will see this use Konsole and GNOME Terminal. Their fonts, and their
translucent or tinted backgrounds, shaped the palette, the transparent default and the
half-block option.

Product owner feedback that shaped it, in order: a more Grayskull palette (purples, pinks,
greys) and a little transparency; both display types, switchable ("we might have a few
switches for this view"); a black background; shuffled transitions with an attempt at an
animated rotate; a caption saying which side the camera looks at, and labels, because four
dies read as one field; a faster view, clouds moving behind it and a small panel of the
monitored data over time; and traffic sent to the coder model to see whether the camera
fires (it did not, which found the relative-load problem above). The purple background in
one shared clip was the terminal colour used in the recording simulation. The app does not
paint it.

Decisions worth keeping:
- Every moving thing is real data, a labelled estimate, or named decoration. The per-tile
  glow carries "per-tile glow: estimate from chip load". The clouds are decoration (drift from
  PCIe traffic, brightness from chip load). The history panel is measured data.
- The footer is built from one table of switches. A new switch is one entry and one key.
- The caption names the nearest corner, because on a square board two edges tie at every
  quarter turn.
- The view area minimum is 100 x 30. The TUI's status bar takes a row, so the terminal
  minimum is 100 x 31. The history panel needs 120 x 37.
- Speed: at most 20 redraws a second at rest and 30 in a cut; the tile wave steps 12 times a
  second; changed cells per frame fell by more than half (release benchmark, 150 x 42
  braille: 347 to 157 for one board, 358 to 174 for four).
- Not built: the tier 1 per-tile counters, triggers for a reset, a model load and a GDDR ECC
  event, a close-view preset, and an automatic half-block switch on wide terminals.

Process. Subagent-driven: one implementer per task, a separate review per task, and a ledger
of decisions, kept outside the repo, for every gap between the plan and the code. Tasks 12 to 19 were added after the plan, one per round of Taylor's feedback. The
12 Hz wave step has been judged in recordings only; Taylor is to look at it in Konsole.

---

## Signal bus (Nov 1-2 2026, branch `what-if`, 0.15.0)

Prompt (Taylor, in the Die 3D session): "the viz is still too static ... we need to integrate
the same signals other viz use". The answer was one recorded stream every source writes and
every view reads. Design: `docs/superpowers/specs/2026-11-01-signal-bus-design.md`. Plan:
`docs/superpowers/plans/2026-11-01-signal-bus.md`. User and consumer documentation:
`docs/bus.md`. Built subagent-driven with a ledger outside the repo; each task had a separate
review, and most tasks needed one to three fix rounds.

### Layout

* `crates/tt-toplike-bus/` (library, 0.2.0): record types (`record.rs`), entity keys,
  the log and its writer thread (`log.rs`, `segment.rs`), the `World` reducer (`world.rs`),
  `Replay` and `inspect`, the Unix socket server and client (`socket.rs`, `client.rs`), the
  serialisable `WorldSummary` (`summary.rs`) and the `WorldRead` trait views use (`read.rs`).
  It never touches hardware.
* `src/bus/`: the adapters in the main crate. `source.rs` (`BackendSource`),
  `workload_sources.rs` (inference, training, hivemind, processes, remote), `gozer.rs`
  (lease source and `Governor`), `identity.rs` (index-to-key map), `redact.rs`, `host.rs`
  (`BusHost`: owns the bus and every source, ticks them), `headless.rs`, `tui_bus.rs` (the
  TUI's host-or-attach logic), `view.rs` (what views read), `compat.rs` (tt-station frames).
* Signal names are part of the log format. Add names. Never rename one.

### Rules for code that touches the bus

* **Every sample carries provenance** (`Measured`, `Derived`, `Estimated`, `Decoration`).
  A simulated backend (`--mock`) marks everything `Estimated`
  (`BusHost::set_synthetic`). A source with nothing to say emits nothing. It never emits
  zero.
* **Views do not animate on `ModelLoading` or `ModelReady` events.** The host re-announces
  every loading or ready model every 5 minutes (`RESEND_EVERY`), so retention cannot delete
  the only copy. A repeated announcement with an unchanged phase must change nothing on
  screen. React to a phase change and to progress. Die 3D compares against the phase it saw
  last (`OverlayState`). A model already `Ready` at first sight gets no settle effect.
* **Chip identity is the PCI address** (`EntityKey::chip(&device.bus_id)`). Never key
  per-device data by loop position or by `/dev/tenstorrent/N` index. A source that only knows
  an index (processes, training, hivemind, a model's chip list) goes through `IdentityMap`,
  and the host calls `IdentityMap::refresh` BEFORE it feeds any index-only source on a tick.
  A test that swaps two chips' indexes must use non-contiguous indexes, or it passes under the
  bug.
* **Redaction.** Any new free-text field a source writes (a name, label, command line, `who`,
  service key) goes through `redact_cmdline` and is clipped (`MAX_TEXT` 512). The raw text
  never reaches a record, a log line or the socket. `redact.rs` lists the known false
  positives and residual leaks. The hardening pass closed the nested-object leak and salted the key
  hash (per process, so a log that spans a host restart has two keys for one redacted service).
  Check `docs/bus.md` section 9 for what is still open.
* **Governor.** A source that opens a chip on its own account must call
  `Governor::permit(chip)` first and emit nothing for the tick when it is denied. The existing
  sources (hwmon, sysfs, `tt-smi -s`, `/proc`, metrics scrapes) open no chip and need no
  lease. Nothing in the first release opens a chip. The `gozer` source runs only
  `gozer status --json` and `gozer env <lease> --json`. `TT_VISIBLE_DEVICES` holds PCI
  addresses (not indexes). The governor's 60 second tolerance is not the sidecar's "exit on
  the first failed re-check" rule.
* **The `/telemetry` frame comes from the raw tt-smi record on the bus**
  (`compat::telemetry_frame`). A `--remote` relay uses `relay_frame` (the origin's bytes) and
  never adds its own `tt_toplike` extension.
* **Build the TUI's panic hook before the `BusHost`.** The host installs a quiet reducer-panic
  hook behind a `Once`. A later `set_hook` replaces it. `tests/tui_panic_hook.rs` guards this,
  and CI's `--lib` command does not run it. Run `cargo test --test tui_panic_hook`.
* Hosts tick on the data tick, never per render frame.

### Hardware-testing rules learned (sidecar tests, 2 rounds on a QuietBox 2)

* A live reader on a chip makes `gozer reset` and `gozer release` refuse ("chips still open
  by [pid]"). Detach the reader first. With `--force` the reset worked.
* A server restart without a chip reset can fail on an Ethernet core timeout, with or without
  a reader attached (2 of 2 trials). Reset between restarts.
* Take a lease before anything that opens `/dev/tenstorrent/*`. Never `tt-smi -r` by hand.
* The sidecar is not in the release. Its rules and measurements are in `docs/bus.md`
  section 12.

### Testing lessons from this work

* **A test that cannot fail is a claim.** Several first drafts had tests that passed under the
  bug: a swap test with contiguous indexes, a `Source::poll` that did nothing while its test
  checked the arithmetic beneath it, a backend-switch test that survived the gate being
  removed, a progress test that passed with progress ignored. Reintroduce the bug, watch the
  test go red, restore.
* **Apply each mutation alone, in a copy of the tree.** An implementer stacked several
  mutations in one tree and three of its red results were unreliable (a later mutation made an
  earlier test fail for the wrong reason). A verification pass in a `git archive` copy, one
  mutation per run, confirmed them. A leftover mutation in the working tree is also a risk;
  check the diff before committing.
* **Assert at the layer that fails.** The per-frame cost of the bus is guarded by a tick
  counter test. A render-cost timing test cannot catch a tick per frame.
* **Round-trip floats bit for bit.** `serde_json` needs `float_roundtrip` or a replayed world
  differs from the recorded one in the last bit. The workspace feature also changes how the
  main crate parses tt-smi floats.
* **A fixture of constructed extremes proves little.** The redaction property test runs about
  25 secret shapes with random quoting, because hand-picked cases missed an unbalanced quote
  that disabled all redaction after it.
* A redaction leak class found in a review round is fixed in that round, even when it is
  outside the review's scope.

## Saga (Nov 2 2026, branch `saga`, 0.16.0)

Prompt (Taylor): a view where the machine's activity becomes a story, "worlds are created and
destroyed and created again. mazes always coming out new. monsters. NPCs. treasure.
storytelling! but all kind of derived from tt-toplike's signal set." Spec:
`docs/superpowers/specs/2026-11-02-saga-design.md`. Plan: `docs/superpowers/plans/2026-11-02-saga.md`.
User documentation: `docs/saga.md`. Built subagent-driven, one review per task, with a ledger of
rulings (R1 to R28) that amended the plan, then a final whole-branch review and one fix wave
(`.superpowers/sdd/2026-11-02-saga/final-review.md` and `final-fix-report.md`).

### What exists (phase 1)

* 0.16.4: Saga is also an arcade panel (`view = "saga"`; `now-serving` shows it). See "Saga as an
  arcade panel" in the version history above and `docs/saga.md`, "The arcade panel".

* `crates/tt-toplike-saga/` (library, 0.3.0 since crossing, 0.2.0 with the party, 0.1.0 in phase 1): the pure core. `Saga::feed(&Record)` in order,
  `Saga::state()`, `Saga::drain_events()`, `Saga::digest()`. Modules: `observe` (records to
  observations, the pacemaker tick), `seed`, `stats`, `topology`, `maze`, `world` (lifecycle),
  `hero`, `quest`, `chronicle`, `pack` (lexicon, glyphs, palette), `event`, `saga` (front door).
* `src/saga/`: `config.rs` (`[saga]` to `SagaConfig`), `driver.rs` (the background thread, local
  or attached), `digest.rs` (`--saga-digest`). `src/ui/tui/saga_view.rs`: the view.
* Phase 2 (monsters, treasure, combat, death, `saga.*` bus events, the headless host running the
  core), phase 3 (steering, rotation stop, arcade panel) and phase 4 (packs, narrator) are not
  built.

### The party and crossing (Nov 3 and 4 2026, branch `saga-party`, 0.17.0 and 0.18.0)

Prompt (Taylor), asked how the hero travels between floors: "i'd prefer a view that mixed the chips
together for saga. or showed you the sagas happening on each chip at the same time". Offered the
choice, Taylor picked "both: party plus portal crossing", in two stages (ruling R29). Phase A, the
party, is 0.17.0. Phase B, crossing through Ethernet portals, is 0.18.0 (saga crate 0.3.0, bus
crate 0.2.0). Addendum:
`docs/superpowers/specs/2026-11-03-saga-party-design.md`. Plan:
`docs/superpowers/plans/2026-11-03-saga-party.md`. Ledger:
`.superpowers/sdd/2026-11-03-saga-party/progress.md` (rulings R29 to R44, a task report and a
review per task).

What it does:

* **One member per floor.** `SagaState::party: Vec<Member>` replaced `hero` and `quest`;
  `lead()` is member 0. Member `i` is born on floor `i` with its own hooks and its own plan
  generator (`plan_stream(i)`: stream 1 for member 0, `16 + i` for the rest), so one member's
  draws never change another's walk. The chronicle's generator is shared. Names are unique: up to
  8 draws, then a Roman numeral.
* **A model's dungeon spans every kept chip** (at most 32), with its sage only on the floors of the
  chips it names. `world.sage_chips` lists those floors. Named chip keys that are not kept chips
  share one set capped at 64 (R31).
* **The merged chronicle.** Every beat and every `QuestStarted`/`QuestDone` carries its floor.
  A party's birth writes one `PartyBorn` line. Routine lines share one 10-tick window per floor
  (`ROUTINE_WINDOW_TICKS`); a member silent for `OVERDUE_TICKS` (300) gets the next open window
  first (R32); a world's birth opens the window again (Task A.8). A line not written still raises
  its event, and `Member::unwritten` counts it. On the 32-chip test log every floor is heard within
  a minute (worst silence 533 ticks, measured again in Task A.8) and the longest stretch with no line is 26 ticks
  (`the_chronicle_is_never_silent_for_long_with_32_chips`, bound 32). `Quest::target_label` is the
  name the beat writes, aliased in generated mode; a real name over 32 characters is cut to 32.
* **Digest version 2 (0.17.0), version 3 (0.18.0).** A version item first, a floor on quest events,
  beats and lines, and one (floor, x, y) per member in the end item. Version 3 adds the tags
  `0x07` `HeroCrossed` and `0x08` `CrossingFailed` and verb code 7, and marks a member in transit
  with bit `0x80` of its floor byte in the end item (R41: no extra byte, so no existing digest
  moved beyond the version byte and the portal binding; the addendum's 8.6 was amended). `SagaState::chips_seen` (the roster's count) is not in
  the digest.
* **Bounds at 32 chips.** At most 32 members, `World::floors` is an `Arc<[Floor]>` (a snapshot
  shares it), and a record costs under a million work units: the worst on the 32-chip log is a
  birth at 64,520, the mean per tick 391. A walk step is not a work unit, so the 32 steps a tick
  are not in those figures. The saga holds at most 256 entity keys (64 kept chips, 64 ready
  models, 64 named keys that are not kept chips, and from B.3 the link table's own 64 chip
  keys; a world's chips are kept chips), 288 entities with the 32 heroes, under the spec's 500.
* **The view** (`src/ui/tui/saga_party.rs`). A world of two or more floors draws a grid of
  tiles that follow their heroes (`party_grid`; smallest tile 24 x 7), a roster row when the floors need more
  than one page or chips have no floor (R34), floor tags in eight brand hues, and the focused
  hero's status row. `[` `]` move the focus and the page follows; `z` zooms to the focused floor.
  One floor draws exactly as before (the solo frames pinned in Task A.1 never moved). `PartyMemory`
  keeps one `SagaMemory` per floor. Focus and zoom are view state;
  `view_state_never_reaches_the_saga_driver` pins by source that they never reach the driver.

What to know before changing it:

* `solo_story_print_is_unchanged` and `solo_frames_are_the_pre_party_frames` pin one chip as it was
  in 0.16. They must not move.
* Grid sizes are pinned in `party_grid_gives_the_addendum_table` (the addendum's 5.2 table was
  corrected to these values in Task A.8): 80 x 23 gives 2 chips 39 x 16 and 4 chips 2 x 2 of
  39 x 8; 200 x 59 gives 2 chips 54 x 39 and 4 chips 2 x 2 of 54 x 28.
* Terminal traffic (Task A.9). Measure it with `python3 tools/party_traffic.py <binary> --runs 3
  -- --mock 32 --mode saga`: a 140 x 40 pty, `TERM=xterm-256color COLORTERM=truecolor`, the bytes
  the TUI writes from 20 s to 40 s of a 40 s run, runs one after another. Set `XDG_CONFIG_HOME` to
  an empty directory. The final 0.17.0 binary: `--mock 32` 19.6, 19.1 and 17.4 KB/s (mean 18.7),
  inside the 20 KB/s budget; `--mock 1` 16.0, 16.8 and 13.8 (mean 15.6). With the ring's portals
  bound (B.3 to B.5; no hero crossed on a plain `--mock` run until B.7 made the mock flap a link)
  single `--mock 32` runs reached 22.3 KB/s (B.4: 19.0, 20.9, 19.5; B.5: 16.8, 21.3, 20.5 and
  19.1, 18.4, 19.3; B.5 with an empty floor keeping its window: 18.6, 17.7, 22.3, 17.5). Task
  B.5's fix round set `CALM_EVERY` to 5: 17.5, 18.1, 18.7, 17.7 and 19.6 (mean 18.3). The first
  runs with heroes crossing are B.7's: 15.6, 18.4 and 14.7 (mean 16.3). The A.8 binary, by the
  same tool on the same box: `--mock 32` 193.2, 192.0 and 168.5 (mean 184.6); `--mock 1` 13.8,
  19.0 and 16.6 (mean 16.4). One chip's view did not change (its frames are pinned).
* Where the bytes went, by `print_party_traffic` (an ignored lib test that renders consecutive
  frames, diffs ratatui buffers and writes each source's changed cells through crossterm; set
  `SAGA_TRAFFIC_LOG` to a `bus-N.jsonl` from `--record DIR` to run it on a real session). On the
  32-chip log at 140 x 39 the old code sent 14,110 bytes a frame: tile windows scrolling 9,972,
  the light's falloff moving 2,188, the glow ring 877, the chronicle 593, the trail 348. On a real
  `--mock 32` run the chips' heat was a further large share: every small change of a reading
  recoloured a whole tile (a build that held the heat went from 62.5 to 32.4 KB/s).
* What fixed it, biggest first: the heat tint holds until a reading moves 3 °C (`tile_heat`); a
  tile's window moves only when the hero leaves a dead zone (`follow`, `ANCHOR_ZONE_X` (9, 9),
  `ANCHOR_ZONE_Y` (3, 2), the anchor kept in `SagaMemory`); unfocused tiles are drawn
  `Motion::Calm` (one colour and one light level, blanks in that colour so a row is one run, no
  glow, still goal and portals, one-colour half trail) from a picture held for `CALM_EVERY` (3,
  then 5 from Task B.5's fix round) ticks, staggered by floor; the focused tile is `Motion::Banded` (three shades of light and
  trail); the chronicle shows beats up to the last multiple of `CHRONICLE_EVERY` (20) ticks. Now
  1,469 bytes a frame on the 32-chip log (1,603 with `CALM_EVERY` 3), and 1,242 on the same
  log with a ring of links and a model on every chip (`records_with_ring_model`, from Task
  B.5's fix round); `the_party_view_stays_inside_its_traffic_budget` bounds both at 1,800 (2,000 a frame at ten frames a second, less the app's status bar and the
  heat, about 2 KB/s on a real run). Seen red with re-centring restored (4,338), every tile
  animated (4,278) and no held picture (2,071).
* What remains: the windows' steps (a tile's map is 6 rows at 140 x 40 with 32 chips, so a hero
  walking up or down moves the window every 5 rows), the focused tile, the chronicle's batches and
  the heroes' hops, in that order. The margin is about 1 to 2 KB/s; a story with more walking
  could pass 20 KB/s. If it must shrink further: a longer `CALM_EVERY` (now 5), a longer
  `CHRONICLE_EVERY`, or
  unfocused tiles drawn as a whole-floor minimap that never scrolls.
* Known look: tiles 26 to 29 columns wide show first names only, so two tiles can share a name.
  Tiles are one blank column apart, so neighbouring maps can look joined. A hero can stand on its
  tile's top or bottom row (the dead zone reaches them). Unfocused tiles have no light pool.
* `.target-*` build directories are not git-ignored: stage explicit paths only.

### Known limits (0.18.0, from the final review)

* A `LinkPeer` that recables a port while a hero is in transit through it is not checked. The hero
  still arrives at the stored far end, and a later mask change on any chip can break the transit
  with that chip's mask as the cause. Real backends send no `LinkPeer` and the mock's cables are
  fixed, so it cannot happen today. A real peer source should break such a transit on the
  `LinkPeer` itself ("Crossing" in `saga.rs`).
* `portal_order_matches_die3d_cage_order` (`src/animation/die3d/saga_floor_tests.rs`) copies the
  Wafer Waffler's (Die 3D's) cage-order rule into the test. A change to the rule in that view alone
  does not turn it red.
* The traffic guard (`the_party_view_stays_inside_its_traffic_budget`) has no chip heat in its
  frames and no world birth in its window. Frames with a birth reach about 1,660 to 1,690 bytes
  against the 1,800 bound.
* A party tile's HUD says `no hero here`; the one-floor status row says `no hero on F2`. Both
  mean the same thing.

### Determinism rules the core keeps

* The same ordered stream of record contents gives the same saga. Only a record's source and
  payload are read. Sequence numbers and timestamps never reach the core.
* Records about the host process take no ordinal and give no observation: records from source
  `saga`, `ViewChanged` events (a TUI publishes them on its first frame and on view keys) and gaps
  (a replay host adds one at each hole; a bus adds one for a disk outage). Final review C1.
* Time is counted in pacemaker ticks. Only a chip sweep can be the pacemaker. After three backend
  updates without it (counted in sweeps of other chips, never in time) the next chip takes over.
  A season is a number of ticks. Final review I2.
* The season in ticks is in the bus header tag `saga.season_ticks`, written by the host that opens
  the bus and copied by a replay host; the local driver, an attached driver (snapshot `tags`) and
  `--saga-digest` read it. A log without it uses 12,000. Final review I4.
* The seed ring holds the whole `to_bits` of the last 64 sample values. Final review I1 (it
  replaced ruling R26).
* A local driver starts at `Bus::first_seq`, this bus instance's first record. Final review I3.
* `crates/tt-toplike-saga/clippy.toml` bans `Instant::now`, `SystemTime::now`, `env::var`,
  `HashMap` and `HashSet` in the library; `tests/fences.rs` checks the fences and the dependency
  list. Use `BTreeMap`/`BTreeSet`, integer arithmetic, and the crate's `Pcg32`.
* The digest is an explicit byte encoding through FNV-1a (R19), never a derived `Debug` string.

### Rulings worth keeping

* R1: the pure crate first, then the root-crate tasks on the merged branch.
* R2: each task adds its own `pub mod` line.
* R3: `Pcg32` matches reference PCG32; known answers for (42, 54) pin it.
* R4: `SagaEvent` lives in `event.rs`; phases add variants.
* R5: a `RealName` is one token: no whitespace, no control characters, no leading `-`, no `=`, at most 32 characters.
* R6: committed fixtures carry no real process names; `busy.jsonl` comes from a generator.
* R7: the driver publishes at most 10 snapshots a second; the chronicle shares its lines (`Arc`).
* R8: `saga_config` is a free function (orphan rule).
* R9: no production code that exists only for a test.
* R10: the Blackhole floor constants are cross-checked against Die 3D in the root crate.
* R11 and R13: no world is born before the seed pool has 64 samples or tick 5; early births wait.
* R12: each floor's seed mixes in the chip key.
* R14: `ModelGone` ends only that model's dungeon; a reset ends a world only on its chips (or no chips named).
* R15: the core pushes `saga.heartbeat_alive` and the temperature baseline; the hero replans on no path.
* R16: the chronicle has its own generator stream, so `names` cannot change mazes or walks.
* R17: in generated mode published causes are aliased and do not exist in the log.
* R18: the mock heartbeat counts up, so mock sagas are not stalled.
* R19: the digest's byte encoding is explicit.
* R20 to R22: caps on chips (64), floors (32), trails, ready models, hooks, pending events, and 256 bytes per key or name.
* R23: Grid, Training and the hivemind still keep their own copy of the away rule.
* R24: the driver starts at TUI start-up unless `[saga] enabled = false`.
* R25: the driver publishes `stopped`, runs at lowered priority, and the batch-cost doc states the measurement.
* R26: the seed pool's low byte is always zero for widened `f32` readings (replaced by I1's full-word ring).
* R27: `--saga-digest` uses the Replay label, so a live mock saga's own digest differs on the same records.
* R28: one fix wave takes C1, I1 to I4 and the cheap minors; every golden re-pin is deliberate and listed below.
* R29 (party): both stages, party then crossing; link peers from mock and recorded logs first; a reset ends the whole world; heroes cross freely; one floor of routine lines per second.
* R30: a golden the task did not name may be re-pinned in the same commit when the cause is the same as a named one (the 70x16 panel frames show the busy log's chronicle).
* R31: named chip keys that are not kept chips share one set capped at `MAX_CHIPS`, first seen wins.
* R32: `OVERDUE_TICKS` (300) keeps every floor heard within a minute on the 32-chip log; a heuristic with a thin margin.
* R33: the 32-chip cost test bounds the steady cost (worst non-birth record under 33,000, mean per tick under 1,200) and checks a birth's cells equal its floors' areas.
* R34: the grid rule in the code is right and the addendum's table follows it; the roster also shows on a single page when chips have no floor.
* R35: A.7's fix round was verified item by item with mutations, without a separate re-review.

What crossing adds (0.18.0, Tasks B.1 to B.5):

* **`LinkPeer`** (bus 0.2.0, an additive event naming both Ethernet port keys). A reader built
  before it counts the line as a bad line (`tests/unknown_event.rs`). `docs/bus.md` documents it.
  Only the mock backend writes it today: a ring from each chip's highest live port in the low 12
  to the next chip's lowest live port (R38; ports inside the low 12 so that Blackhole portals bind).
  No real backend writes it, so on real hardware portals stay unbound and no hero crosses.
* **Core.** `links.rs` holds the link table (at most 64 chips by 64 ports, no port keys stored).
  Each portal of a floor is bound to a live Ethernet port, west to east; a generic floor's portal
  count follows its known live mask. A `U64` register is read from its exact bits (R39: through
  an f64 the mock's `0xAAAA...` mask lost its low bits). `Verb::Cross`, `Hook::port`, `Transit`
  (`TRANSIT_TICKS` 3), `HeroCrossed`, `CrossingFailed` and four crossing beat kinds (notable, so
  they skip the routine budget). A link that drops while a hero is in transit throws the hero back
  (`a_link_down_in_transit_throws_the_hero_back`). A crossing line ends in ` ~` when the last
  live-mask sample of either chip was `Estimated`. `SagaState::portals` lists every portal for the
  view and is not hashed.
* **View.** Open portals take the far floor's hue, closed ones are dim, a crossing glows yellow
  on both ends; a hero in transit is on no tile, both tiles' HUDs say `crossing F2 → F1`, and the
  roster shows `»`. An empty floor keeps its tile's window (R43). The legend has a portal row.
* **Traffic** stayed inside 20 KB/s only after `CALM_EVERY` went from 3 to 5 (R44); a calm tile
  can show a hero that has crossed away for up to 5 ticks.
* Rulings: R36 the party view's traffic fix (A.9), R37 B.1 and B.2 reviewed together, R38 the
  mock ring's ports, R39 the exact 64-bit mask, R40 B.3's fix round accepted without re-review,
  R41 transit in the floor byte, R42 `cross4.jsonl` and its pin unchanged (B.5 builds its failure
  frames in the test), R43 and R44 B.5's fix round and the numbers measured on the release binary.

### Re-pinning the digest goldens

`crates/tt-toplike-saga/tests/determinism.rs`, `a_snapshot_of_the_digests_matches`, pins one digest
per fixture (`quiet.jsonl`, `bringup.jsonl`, `busy.jsonl`, `solo.jsonl`, `party4.jsonl`, `cross4.jsonl`) for each
name mode. A change to the digest encoding, the seed rule, the maze, the walk, quest planning, the
grammar, the lexicon or the event order changes
them. Re-pin only on purpose: run `cargo test -p tt-toplike-saga --test determinism`, copy the
values the failure prints, and name the rule that changed in the commit message. An unexplained
change means the same log now tells another story, which breaks replay. The view's golden frames
in `src/ui/tui/saga_view_tests.rs` hash the drawing and follow the same rule. After changing
`tests/support/busy.rs`, regenerate the fixture with the ignored test `write_busy_fixture`.

Re-pins so far (the final fix wave, Nov 2 2026, then the party tasks). Each was made in the commit of the change that
moved it, and each diff is explained by that change:

| Commit | Change | Moved |
|---|---|---|
| `fix(saga): ViewChanged events and gaps take no ordinal` | C1 | `busy.jsonl` (both modes): it holds one `ViewChanged`, at record 1,506. All 8 view frames: both cut points come after it. `quiet` and `bringup` hold none. |
| `fix(saga): the seed ring keeps each value's whole 64-bit pattern` | I1 | `quiet.jsonl` and `busy.jsonl` (both modes) and all 8 view frames: every world seed changed. `bringup.jsonl` births no world and did not move. |
| the I2, I3 and I4 commits | pacemaker, first record, season tag | nothing: the fixtures sweep only chips and never lose the pacemaker, the core tests feed records directly, and the fixtures carry no season tag. |
| `feat(saga): digest version 2, with a floor on every beat and quest event` (party Task A.2, Nov 3 2026) | the digest encoding: a version item first, a floor on `QuestStarted`, `QuestDone`, `Beat` and each chronicle line, and a member count in the end item | every row, both modes: `quiet`, `bringup`, `busy`, `solo` and `party4`. `bringup` births no world, so only the version item and the end item's count move it. The story print and trace of `solo.jsonl` and all 8 view frames did not move. |
| `feat(saga): a party, one hero per floor, each with its own hooks and generator` (party Task A.3, Nov 3 2026) | one member per floor, each with its own hooks, plan generator and quests; a model's dungeon spans every chip, with its sage on the model's chips | `quiet` (3 chips), `busy` (2 chips) and `party4` (4 chips), both modes: the extra members' quests, events and end-item triples, and in `busy` `demo-scribe`'s dungeon gained chip B's floor. The 8 busy view frames and the two 70x16 panel frames: chip B's member writes quest beats into the chronicle they show, and shares the chronicle's generator. `bringup` (no world) and `solo` (one chip) did not move; the solo story print, trace and frames and the two 20x6 panel frames did not move. |
| `feat(saga): a merged chronicle with a shared pace, a party line, and target labels in the core` (party Task A.4, Nov 3 2026) | a party's birth writes one `PartyBorn` line; routine lines share one 10-tick window per floor, with overdue members first; an unwritten quest's reason goes through `clean_cause` in generated mode | `quiet` (3 chips), `busy` (2 chips) and `party4` (4 chips), both modes: new party lines, unwritten member lines, and the chronicle generator's later draws. The 8 busy view frames and the two 70x16 panel frames: the chronicle they show changed. `bringup` and `solo` did not move; the solo story print, trace and frames and the two 20x6 panel frames did not move. |
| `feat(saga): the party view, a tile per floor with a roster and focus keys` (party Task A.7, Nov 3 2026) | the view draws a world of two or more floors as a grid of tiles, each from its own floor's memory, with floor tags on the chronicle's member lines and the party's keys on the status row | no digest. The 8 busy view frames: the busy worlds have two floors, so each frame is now two tiles side by side (the frames are drawn from a `PartyMemory`, as the TUI draws them). New: the 8 party frames (`party_frames_are_pinned`, `party4.jsonl` and the 32-chip log at 80x23 and 140x39, why off and on). The solo frames, the story print and the four panel frames did not move. |
| `fix(saga): the party keys show at 80 columns and only the focused tile marks a reached goal` (party Task A.7, fix round 1) | the status row puts the party's keys right after the quest (`[ ] z` when short), then the tick and the mapped share; only the focused tile's HUD shows `✓` | no digest. The 8 busy view frames and the 8 party frames: every status row moved, and the unfocused tiles lost their `✓`. The solo frames, the story print and the four panel frames did not move. |
| `fix(saga): a world's birth opens the routine window again` (party Task A.8) | a birth clears the pace window's owner | nothing: no digest, story pin, busy, party, solo or panel frame moved. `routine_lines_come_from_one_floor_per_window` now keys windows by world. |
| `fix(saga): the party view's tiles move less, inside the 20 KB/s budget` (party Task A.9) | calm unfocused tiles from a held picture, banded focused tile, dead-zone windows, held tile heat, chronicle batches of 20 ticks | no digest. The 8 party frames: the tiles and the chronicle's batches (with the batching undone they still differ from the old pins). The 8 busy view frames: the tiles alone (with the batching undone the hashes are the same). The solo frames, the story print and the four panel frames did not move. |
| `feat(saga): portals know their Ethernet port, and a link table from the bus (digest version 3)` (party Task B.3, Nov 4 2026) | `DIGEST_VERSION` 3 (only the version byte; the items are version 2's); each portal is bound to an Ethernet port; a generic floor's portal count follows its known live mask | every row, both modes, by the version byte alone: with the version set back to 2 on the B.3 code every row matched the version 2 pins, so no fixture's floor changed (the fixtures' chips are Blackhole-shaped or have no mask). No view frame, story print or panel frame moved. New: `a_blackhole_floor_keeps_its_cells`, a hash of 500 Blackhole floors pinned on 0.17.0's code before the change. |
| `fix(saga): registers reach the floor and the link table with every bit` (party Task B.3, fix round 1) | a sample's `U64` register (live mask, Tensix columns, harvesting) is read from its exact bits; before, it went through an f64 | `quiet.jsonl` (both modes) only: its mock chips' mask 0xAAAA_AAAA_AAAA_AAAA lost its low bits as an f64 (one portal, port 11); exact, each floor has six portals (ports 1 to 11, odd). The other fixtures' registers are below 2^53. No view frame, story print or panel frame moved. |
| `feat(saga): heroes cross Ethernet portals into the linked chip's floor` (party Task B.4, Nov 4 2026) | the crossing quest: `Verb::Cross` (code 7), `HeroCrossed` (tag 0x07) and `CrossingFailed` (tag 0x08), four crossing beat kinds, and the transit bit 0x80 on a member's floor byte in the end item | nothing moved: the five fixtures hold no `LinkPeer`, so no portal is bound, no hero crosses, and every member's transit bit is 0. New: `cross4.jsonl` 0x2a88827bd487ef7a (real) and 0x34a41fcbacbba99c (generated). No view frame, story print or panel frame moved. |
| `feat(saga): portals, crossings and travellers drawn on every tile` (party Task B.5, Nov 4 2026) | the view draws crossings: portals in the far floor's hue (open) or dimmed (closed), a glow on both portals in transit, `crossing F2 → F5` HUDs, empty and crowded tiles, the roster's transit glyph; the core lists every portal in `SagaState::portals` (not hashed) | nothing moved: no digest row (the portal list is not in the digest), and no solo, busy, party4 or panel frame (those logs have no peers, and an unbound portal is drawn as before). New: `CROSS_GOLDEN`, ten frames of `cross4.jsonl` at 80x23 and 140x39 (link 1 down at tick 410, a hero in transit, a crossing thrown back and a dark portal, both injected into the log in the test, and the end of the last full world). |
| `fix(saga): calmer party tiles and steady windows for crossings, inside the traffic budget` (party Task B.5, fix round 1) | an empty floor keeps its tile's window (`anchor` kept); an unfocused tile's held picture every 5 ticks (`CALM_EVERY`, was 3) | view frames only, no digest row: `PARTY_GOLDEN` all 8 and the busy `GOLDEN` frames at half the log (4 of 8) by `CALM_EVERY`; `CROSS_GOLDEN` all 10 (tick 410 and the end by the kept window, transit, thrown back, dark and the end by `CALM_EVERY`). Solo and panel frames did not move: one floor and the panel draw with `Motion::Full`. |
| `feat(saga): heroes cross Ethernet links between chips (0.18.0)` (party Task B.6, Nov 4 2026) | docs, versions and verification only | nothing: no digest row, story pin, or view frame moved. |
| final fix wave (Nov 4 2026, folded into 0.18.0) | a `ModelGone` lets the other ready models re-offer their crossings; `split_port` reads plain digits only; a cable between two ports of one chip is ignored; the `!` text, the legend's `~` and the `y` words for a live-mask cause | nothing moved: no fixture has two models on one link, a malformed port key or a one-chip cable, and no view frame, story print or panel frame moved (the full lib suite passed without a re-pin). |

Pinned now (digest version 3, with the party, its merged chronicle, bound portals and crossings):
`quiet.jsonl` 0xd6e0200609dcd3eb (both modes), `bringup.jsonl` 0xc9142f2256b8175a (both),
`busy.jsonl` 0x23a8d7bcf22b2d8b (real) and 0xfd4e69d1d98aa692 (generated), `solo.jsonl`
0xa2eadd2b95cffd79 and 0x3abf9f424e37b575, `party4.jsonl` 0x01b9f4175d5de836 and
0x0976f42c301be352, `cross4.jsonl` 0x2a88827bd487ef7a and 0x34a41fcbacbba99c.

### Checking the contract with the binary

Record a `--headless --mock` run (without `--mock-workloads`), print `--bus-inspect DIR
--saga-digest`, replay the recording into a second directory with `--replay`, and print the
digest of that one. The two digests must match. Then record a second session the same way: its
digest must differ, or the seed is not taking the readings.

0.18.0 (digest version 3, Task B.6), each a 12-second `--headless --mock N --record DIR`
recording, replayed with `--headless --replay DIR --speed 50 --bus-dir DIR2`:

| Run | Records | Digest (printed twice, equal) | Replay at `--speed 50` |
|---|---|---|---|
| `--mock 4` | 9,048, 1 world, 10 beats | `0xad8cec85d321c8a0` | span 0.234 s against 11.938 s, same digest |
| `--mock 32` | 70,390, 1 world, 14 beats | `0x7f96a9496a75fea5` | span 0.199 s against 11.930 s, same digest |
| second `--mock 4` | 9,048, 1 world, 11 beats | `0x6f82483e31a9010c` (differs) | |

In 0.18.0 as first built, a plain `--mock` run showed no crossing: its live masks never changed
(no `LinkChanged`) and it announces no model, so no crossing hook was offered, although its four
`LinkPeer` events bound the portals. Task B.7 fixed that. The mock backend (`ring_link_is_dark` in
`src/backend/mock.rs`) drops each chip's ring port bit from the live mask for 80 to 120 updates
(8 to 12 s at 10 Hz) on a cycle of 600, 700 or 800 updates, first fall at update 100 plus an
offset by chip. The peers are taken from the steady mask, so the wiring does not change; the far
end stays up. The source already sent `LinkChanged` on a mask change, so the rise now offers a
crossing, and a `--mock N` (N of 2 or more) chronicle gets crossing lines ending in `~`. The flap
also darkens that port's cage in the Wafer Waffler and other views of the mask for those seconds. Crossings
also come from logs with a model on two linked chips (`cross4.jsonl`).
B.7 smoke (release, `--mock 4`, 150 s): 109,532 records, 152 beats, 20 `HeroCrossed`, digest
`0xb5ecf34f983007b8` three times (twice in place, once after `--replay --speed 50`). Crossing lines
end in `~`. `tools/party_traffic.py` at `--mock 32`, 3 runs: 15.6, 18.4 and 14.7 KB/s (mean 16.3).
Final fix wave smoke (release, 12-second `--headless --mock 4 --record`): 9,050 records (four
`LinkPeer`, one `LinkChanged`), 1 world, 10 beats, digest `0x538c5ea1d851c5be` twice in place and
again after `--replay --speed 50`; a second recording printed `0x2782e7c24489cccc`. Traffic at
`--mock 32`, 3 runs: 16.9, 14.5 and 16.6 KB/s (mean 16.0). This is the example in docs/saga.md.

0.17.0 (digest version 2, Task A.8), each a 12-second `--headless --mock N` recording:

| Run | Records | Digest (printed twice, equal) | Replay at `--speed 50` |
|---|---|---|---|
| `--mock 4` | 9,044 (480 sweeps), 1 world, 13 beats | `0x7342df1937efd939` | span 0.232 s against 11.948 s, same digest |
| `--mock 32` | 70,358 (3,776 sweeps), 1 world, 14 beats | `0x571993fc48fe7014` | span 0.194 s against 11.913 s, same digest |
| second `--mock 4` | 9,044, 1 world, 12 beats | `0xdebf57ae6a5e9aa4` (differs) | |

Before the party (0.16.x, digest version 1), the final fix wave's 12-second `--mock` recording
printed `0x0b5598cead3a912f`; under version 2 that number no longer applies. Before the fix wave
two separate recordings both printed `0x1ec90317adb4fa0a` (ruling R26).

---

## Viz plugins (Nov 4 2026, branch `viz-plugins`, 0.19.0)

Prompt (Taylor): make tt-toplike a platform people remix. Someone tells a coding agent "add a viz
that does X", and the agent adds it in one place; a PR touches only its own folder or file. Spec:
`docs/superpowers/specs/2026-11-04-viz-plugins-design.md`. Reference: `docs/viz-plugins.md`. Recipe:
"Add a viz" near the top of this file.

Decisions: the built-in views stay on `DisplayMode` (the user did not want them disturbed), and the
registry holds plugins only. Two tiers share it: a Rust folder found by `build.rs`, and a YAML or
JSON file with seven widgets that reloads on save (a 2 second poll, the last good version kept). The
`v` cycle goes from the Wafer Waffler to each enabled plugin in id order. Both shipped examples are
hidden by default. A panic guard turns off a plugin that panics. A key method in the first draft of
the trait was removed before release, because the host never called it. Docs are guarded by `src/viz/docs_tests.rs`: the recipe's commands, the paths
the docs name and the version pins are checked against the code. The bus (0.2.0) and saga (0.3.0)
crates did not change; the bus carried no new signal and the party traffic is unchanged (one run: 14.2 KB/s; the 0.18.0
three-run mean was 16.3 KB/s).

---

## Wafer Waffler on other silicon (Nov 19 2026, branch `waffler-any-silicon`, 0.20.0)

Prompt (Taylor): "can we create a branch that allows the 3d viz to work with other chip types, even
CPU, GPU, or other silicon". Asked what it was for: "this mac. wormhole would be good to support
too. let's try it". No design doc was written; the user chose to try it directly.

Decisions:
- Every die is drawn in the same 17 x 12 slot, the size of a Blackhole die. A smaller die sits in
  the middle of the slot. The camera, the fit, the flags and the board grid constants did not
  change, and the Blackhole picture is the same pixels as before (the existing frame tests pass
  unedited, apart from the ones listed below).
- `layout::DieShape` says which die a device gets: `Blackhole` (the measured table), `Wormhole`
  (the NoC0 grid from `chip_portrait::core_type_wh`, slot columns 3 to 12) or `Units { n }` (pads
  for a device with no known floorplan). `DieShape::of(device)` goes by architecture, then by
  `grid_override`, which the host backend sets. `Die3dView::draws` is the one gate; the TUI's
  `has_drawable_chip` calls it for the rotation and the Insights inset.
- `TelemetryBackend::unit_loads` is new and only `HostBackend` implements it: the unit count, one
  utilisation for the device and, for a CPU, one load per logical core. `chip_inputs` puts the
  per-core loads in `ChipInputs::tile_flow`, the slot that was reserved for measured per-tile
  data, so no drawing code changed to show them. A host device over `--remote` has no unit loads
  and falls back to the estimate wave.
- A measured utilisation is the chip's load, and `calibrate_loads` leaves it alone
  (`ChipInputs::utilisation`). Tenstorrent chips still use power relative to idle.
- A unit grid has no card parts: no GDDR blocks, PCIe connector, Ethernet cages or packets
  (`DieLayout::card_parts`). Wormhole keeps them, with the GDDR blocks two columns outside its own
  die (`DieLayout::span_x`).
- The estimate label now stays until every drawn chip has per-tile data. It used to go when any
  chip had it. On a Mac the CPU is measured and the GPU is an estimate, so "any" would have
  dropped the label while an estimate was on screen.

Tests changed because Wormhole is now drawn: four in `die3d/tests.rs` and one in `ui/tui/mod.rs`
used a Wormhole card as the device the view does not draw, and now use Grayskull. New tests are in
`die3d/silicon_tests.rs` and `die3d/layout.rs`.

Not done: Grayskull has no die. Wormhole harvesting (by row) is not drawn. The host's devices are
grouped two to a board by the topology fallback, so a Mac shows CPU and GPU on one board and the
Neural Engine on a second. The TUI's bottom strip still names host devices `UK0`, `UK1`, `UK2`
(`Device::short_label`); the Waffler's own flags and history panel say `CPU0`, `GPU`, `ANE`.
Checked on an Apple Silicon Mac with `tt-toplike-tui --host --mode waffler`; not checked on real
Wormhole hardware, only with the test backend.

### Saga with `--host` (same day, same branch; tt-toplike-saga 0.4.0)

Prompt: "saga could work better with --host too". Asked which of three paths to take (heroes that
react to load, floors shaped by core count, naming), the user asked what each would change for
Tenstorrent hardware, then chose the recommendation: the first two, each driven by a signal only
the host backend sends, with Wormhole left on the default floor and the names left alone.

What was found first: `HostBackend` reported `heartbeat: Some(1)` forever. Saga counts a heartbeat
that has not changed for 20 ticks as a stalled chip, so every host hero had vitality 0 and rested.
The heartbeat now counts samples (`HostBackend::beats`, never 0, because the TUI reads 0 as a dead
chip). This alone fixed most of what looked wrong.

Decisions:
- Two bus signals, sent only when `TelemetryBackend::unit_loads` returns something:
  `toplike.utilisation` (fast lane, 0 to 1) and `toplike.unit_count` (slow lane). No Tenstorrent
  backend implements `unit_loads`, so no Tenstorrent chip carries either.
- Floors: a chip that is not Blackhole and has reported a unit count gets
  `FloorSpec::for_units`: the tile footprint of its Waffler die, no vaults, portals only from a
  live mask. `topology::unit_footprint` is a copy of `UnitGrid::for_units` (the saga crate cannot
  depend on the root crate); `a_unit_floor_has_the_footprint_of_the_waffler_die` in
  `die3d/layout.rs` checks them against each other for 1 to 600 units. The footprint never exceeds
  17 x 12, so `saga_party::TILE_MAX` (the Blackhole floor) is still the largest floor.
- Heroes: `Hero::load` is the mean of the chip's utilisation trail, `None` without one.
  `quest::plan` picks rest when load is under `IDLE_BELOW` (0.05). Load does not enter vitality.
- The digest: no item was added and `DIGEST_VERSION` stays 3. A log with neither signal replays
  to the same saga. The determinism and party goldens passed unedited.

Not done: the rest quest of an idle device still names the world's birth as its cause in `y: why`,
since the rest hook is the one made at birth. The utilisation trail is not a reserved trail, so a
writer that sends more than 128 signal names for one chip could crowd it out (ruling R20's cap).

