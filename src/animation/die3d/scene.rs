// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Tenstorrent USA, Inc.

//! The Die 3D board scene: what to draw (`ChipInputs`), how big (`fit`) and the
//! drawing itself (`draw_board_scene`).
//!
//! Ported from `Scene.draw` in
//! `docs/superpowers/specs/assets/2026-10-29-die-3d/die-3d-resolution.html`.
//!
//! This is the tier 0 scene: only passive telemetry is available, so the glow
//! on each Tensix tile follows the chip-wide load and is an estimate. The view
//! must show [`ESTIMATE_LABEL`] while that is the case. [`ChipInputs::tile_flow`]
//! is the slot where measured per-tile data goes; when it is `Some`, every tile
//! reads its heat from it (see [`tile_value`]).

use super::layout::{tensix_mask_to_die_cols, DieLayout, DieShape, Tile, TileKind, UnitGrid};
use super::overlay::{ChipFx, FxMap};
use super::palette;
use super::raster::{draw_block, Iso, PixelBuf};
use super::super_scene::mean_heat;
use crate::backend::TelemetryBackend;
use crate::models::{Architecture, Device};
use std::collections::HashMap;

/// Shown next to the view whenever the tile glow is not measured per tile.
pub const ESTIMATE_LABEL: &str = "per-tile glow: estimate from chip load";

// Colours come from the `Palette` in the `DrawCtx`: `palette::GRAYSKULL` unless a
// caller (the view, under `/theme`) passes another.

// Board grid. Each die sits in a band of `BOARD_BAND` rows: one row of Ethernet
// cages (die row -1), the 12 die rows, then the PCIe connector row (die row
// 12). The cages of one die and the connector of the next therefore sit side
// by side in the 2-row gap between the two dies' tiles. Columns carry two
// extra tile columns each side for the GDDR blocks.
pub(super) const MARGIN_X: usize = 2;
pub(super) const MARGIN_Y: usize = 1;
pub(super) const BOARD_COLS: usize = 17 + 2 * MARGIN_X;
pub(super) const BOARD_BAND: usize = 12 + 2;
/// Ethernet cages along the back edge, one per `eth_live` bit.
const ETH_CAGES: usize = 12;
/// Rows of GDDR blocks (die rows) on each side, two rows per memory chip.
const GDDR_ROWS: [i32; 4] = [0, 3, 6, 9];

/// The GDDR channel drawn at row `row` (an index into `GDDR_ROWS`) on the
/// west (`east` false) or east side of a die: channels 0 to 3 down the west
/// side, 4 to 7 down the east side, top to bottom in channel order.
///
/// The side is documented: channels 0 to 3 sit on the west DRAM NoC column
/// (x=0) and 4 to 7 on the east one (x=9), per Jira SYS-5391 and the
/// tt-metal/tt-umd `blackhole_140_arch` soc descriptor. The order of the four
/// rows within a side is not documented anywhere found: each channel is a
/// bank of three NoC tiles spread over the column (bank 0 reaches both the
/// top and the bottom of the west column, bank 3 sits in the middle). So the
/// rows here are in channel order, and a row's vertical position is not a
/// measured die position. The legend and the explain text say so.
pub(super) fn gddr_channel(east: bool, row: usize) -> usize {
    usize::from(east) * GDDR_ROWS.len() + row
}
/// Size, in cells, at which the view's full layout starts (two footer rows,
/// clouds and flags). [`fit`] draws nothing below it; the view itself draws
/// smaller layouts below it (see `tiers`).
pub(super) const MIN_CELLS: (usize, usize) = (100, 30);
/// Packets are drawn only above this rate (bytes per second); below it the
/// counter is idle noise.
const MIN_PACKET_BPS: f64 = 1000.0;
/// Rate at which the packet stream is densest (PCIe 5.0 x16, about 64 GB/s).
const FULL_PACKET_BPS: f64 = 64.0e9;
const MAX_PACKETS: usize = 6;

/// Everything the scene needs to know about one chip, already reduced to plain
/// numbers so drawing never touches a backend.
#[derive(Debug, Clone)]
pub struct ChipInputs {
    pub index: usize,
    /// The chip's name in the scene: the architecture abbreviation and the
    /// device index, as `BH0` (see `Device::short_label`).
    pub label: String,
    /// Power draw in watts; `None` when the chip reports none, or a value
    /// that is not a finite number.
    pub power_w: Option<f32>,
    pub arch: Architecture,
    /// Which die the chip is drawn as (see `layout`).
    pub shape: DieShape,
    /// Utilisation of the whole device, 0..1, when the backend measures it
    /// (`TelemetryBackend::unit_loads`: the host's CPU, GPU and neural
    /// engine). `load` is then this number, and the view leaves it alone
    /// instead of replacing it with power relative to idle. `None` for a
    /// Tenstorrent chip, which reports no utilisation.
    pub utilisation: Option<f32>,
    /// Activity, 0..1. [`chip_inputs`] fills it with power over TDP (`0.0`
    /// when either is unknown). `Die3dView` replaces that with the chip's
    /// power relative to its own idle over the last day once it has a few
    /// seconds of samples (see `load`): on the test box idle chips drew
    /// about 0.30 of TDP, so power over TDP alone barely moved.
    pub load: f32,
    /// Bytes per second into the chip, `None` without PCIe counters.
    pub pcie_in_bps: Option<f64>,
    /// Bytes per second out of the chip.
    pub pcie_out_bps: Option<f64>,
    /// Hottest GDDR temperature mapped from 40..90 C onto 0..1.
    pub gddr_heat: Option<f32>,
    /// Bit `i` set when Ethernet port `i` has a live link.
    pub eth_live: u64,
    /// Whether `eth_live` is a reading: without one it is 0, which would
    /// otherwise look like every link going down.
    pub eth_known: bool,
    pub temp_c: Option<f32>,
    /// `enabled_tensix_col` mask: a clear bit is a harvested column.
    pub enabled_tensix_col: Option<u32>,
    /// Measured per-tile heat, keyed by noc0 coordinate, one value per NoC
    /// (0..1). `None` from [`chip_inputs`] for a Tenstorrent chip in tier 0;
    /// tier 1 fills it. For a unit grid whose backend measures each unit (CPU
    /// cores), [`chip_inputs`] fills it with each pad's utilisation, the same
    /// value in both slots.
    pub tile_flow: Option<HashMap<(u8, u8), [f32; 2]>>,
}

/// A chip's TDP in watts: SMBUS first, the tt-smi `limits` block second, `None`
/// when neither reports a positive value. Same rule as `TrainView::chip_tdp`,
/// which is private to that view.
pub(crate) fn chip_tdp(backend: &dyn TelemetryBackend, device: &Device) -> Option<f32> {
    backend
        .smbus_telemetry(device.index)
        .and_then(|s| s.tdp_watts())
        .or_else(|| device.limits.as_ref().and_then(|l| l.tdp_limit))
        .filter(|v| *v > 0.0)
}

/// A unit-grid device's name in the scene. The host backend names its
/// devices by `board_type`: `cpu-0` is `CPU0`, `apple-gpu` is `GPU` and
/// `apple-ane` is `ANE`. Anything else keeps `Device::short_label`.
fn unit_label(device: &Device) -> String {
    let board = device.board_type.to_ascii_lowercase();
    if let Some(n) = board.strip_prefix("cpu-") {
        format!("CPU{n}")
    } else if board.ends_with("-gpu") {
        "GPU".to_string()
    } else if board.ends_with("-ane") {
        "ANE".to_string()
    } else {
        device.short_label()
    }
}

/// Each pad's utilisation from the per-unit readings `per_unit`: the mean of
/// the pad's `group` consecutive units, keyed by the pad's grid position (the
/// `noc0` of its tiles, see `DieLayout::of`). A reading that is not a finite
/// number counts as 0.
fn pad_loads(per_unit: &[f32], grid: &UnitGrid) -> HashMap<(u8, u8), [f32; 2]> {
    per_unit
        .chunks(grid.group)
        .take(grid.pads)
        .enumerate()
        .map(|(p, units)| {
            let sum: f32 = units.iter().filter(|l| l.is_finite()).sum();
            let mean = (sum / units.len() as f32).clamp(0.0, 1.0);
            (((p % grid.cols) as u8, (p / grid.cols) as u8), [mean, mean])
        })
        .collect()
}

/// Read one chip's scene inputs from a backend. Reads only data the backend
/// already holds, nothing new is requested from the device.
///
/// The die is `DieShape::of(device)`; a device with no shape is read as a
/// Blackhole die, and the view does not pass one. For a unit grid the backend's
/// `unit_loads`, when it has them, give the exact unit count, the load (the
/// device's utilisation) and, where units are measured one by one, the
/// per-tile heat.
pub fn chip_inputs(backend: &dyn TelemetryBackend, device: &Device) -> ChipInputs {
    let idx = device.index;
    let telem = backend.telemetry(idx);
    let smbus = backend.smbus_telemetry(idx);
    let mut load = match (telem.map(|t| t.power_w()), chip_tdp(backend, device)) {
        (Some(p), Some(tdp)) if p.is_finite() => (p / tdp).clamp(0.0, 1.0),
        _ => 0.0,
    };
    let mut shape = DieShape::of(device).unwrap_or(DieShape::Blackhole);
    let (mut utilisation, mut tile_flow) = (None, None);
    if let (DieShape::Units { .. }, Some(units)) = (shape, backend.unit_loads(idx)) {
        shape = DieShape::units(units.count);
        if units.overall.is_finite() {
            load = units.overall.clamp(0.0, 1.0);
            utilisation = Some(load);
        }
        if let (DieShape::Units { n }, Some(per_unit)) = (shape, units.per_unit.as_ref()) {
            tile_flow = Some(pad_loads(per_unit, &UnitGrid::for_units(n as usize)));
        }
    }
    let pcie = backend.pcie_bandwidth(idx);
    ChipInputs {
        index: idx,
        // `short_label` is the architecture abbreviation and the index: BH0.
        label: if shape.is_tenstorrent() {
            device.short_label()
        } else {
            unit_label(device)
        },
        power_w: telem.and_then(|t| t.power).filter(|p| p.is_finite()),
        arch: device.architecture,
        shape,
        utilisation,
        load,
        pcie_in_bps: pcie.map(|p| p.rx_bytes_per_sec),
        pcie_out_bps: pcie.map(|p| p.tx_bytes_per_sec),
        gddr_heat: smbus
            .and_then(|s| s.max_gddr_temp_computed())
            .map(|c| ((c - 40.0) / 50.0).clamp(0.0, 1.0)),
        eth_live: smbus.and_then(|s| s.eth_live_status).unwrap_or(0),
        eth_known: smbus.and_then(|s| s.eth_live_status).is_some(),
        temp_c: telem.and_then(|t| t.asic_temperature),
        enabled_tensix_col: smbus.and_then(|s| s.enabled_tensix_col),
        tile_flow,
    }
}

/// Wave amplitude at load 0. The view measures load against each chip's own
/// idle, so an idle chip reads 0.0. When load was power over the limit, an
/// idle chip read about 0.30 and its die showed a quiet wave at that
/// amplitude in every recording. This floor keeps that look at idle.
pub const IDLE_WAVE_AMPLITUDE: f32 = 0.30;

/// Steps per second of the clock the tile wave runs on. Every Tensix tile's
/// glow moves with the wave, so each wave step repaints hundreds of cells;
/// stepping the wave 12 times a second, while the view draws 20 frames a
/// second, leaves a third or more of those frames with only the packets
/// moving. The wave front advances 0.075 of a tile per step.
pub const WAVE_STEPS_PER_SEC: f32 = 12.0;

#[cfg(test)]
thread_local! {
    /// Test hook: run the wave on the unquantised clock, to measure what the
    /// quantisation saves. Per thread, so it never leaks into another test.
    pub(super) static SMOOTH_WAVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Test hook: ignore PCIe traffic, so the wave is the sideways sweep it
    /// was before it followed traffic. Per thread, like `SMOOTH_WAVE`.
    pub(super) static NO_FLOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The wave's time for view time `t`: `t` rounded down to a whole
/// [`WAVE_STEPS_PER_SEC`] step. Exact on the step points themselves.
pub(super) fn wave_time(t: f32) -> f32 {
    #[cfg(test)]
    if SMOOTH_WAVE.with(std::cell::Cell::get) {
        return t;
    }
    (t * WAVE_STEPS_PER_SEC).floor() / WAVE_STEPS_PER_SEC
}

/// Estimated heat of a tile at time `t` (on the wave's stepped clock, see
/// [`wave_time`]): a wave sweeping across the Tensix columns over a 0.06
/// floor. Its amplitude is [`IDLE_WAVE_AMPLITUDE`] at load
/// 0 and rises linearly to 1.0 at load 1, so an idle die keeps a quiet wave
/// and activity brightens it. A NaN load counts as 0. This is invented motion
/// shaped by real chip-wide load, not a measurement of the tile. Other kinds
/// of tile have no wave.
pub fn tile_heat(load: f32, tile: &Tile, t: f32) -> f32 {
    if tile.kind != TileKind::Tensix {
        return 0.0;
    }
    let cols = DieLayout::blackhole().cols as f32;
    let t = wave_time(t);
    let x = tile.die.0 as f32;
    let front = (t * 0.9).rem_euclid(cols + 6.0) - 3.0;
    let wave = (1.0 - (x - front).abs() / 4.0).max(0.0);
    glow(load, wave, tile, t)
}

/// Turn a wave strength (0..1 at the tile) into the tile's heat: the shimmer
/// on top of the wave, scaled by an amplitude that is [`IDLE_WAVE_AMPLITUDE`]
/// at load 0 and 1.0 at load 1, over a 0.06 floor. A NaN load counts as 0.
fn glow(load: f32, wave: f32, tile: &Tile, t: f32) -> f32 {
    let (x, y) = (tile.die.0 as f32, tile.die.1 as f32);
    let shimmer = 0.15 * (0.5 + 0.5 * (t * 5.0 + x * 1.7 + y * 2.3).sin());
    // `clamp` passes NaN through, so NaN is mapped to 0 first.
    let load = if load.is_nan() {
        0.0
    } else {
        load.clamp(0.0, 1.0)
    };
    let amplitude = IDLE_WAVE_AMPLITUDE + (1.0 - IDLE_WAVE_AMPLITUDE) * load;
    ((wave * 0.9 + shimmer * wave) * amplitude + 0.06).min(1.0)
}

/// Tiles per second the traffic fronts travel along the die: the speed of the
/// idle sweep. A faster front repaints more cells per wave step (see
/// [`WAVE_STEPS_PER_SEC`]), and the redraw budget in `perf_tests` is set for
/// this speed.
const FLOW_TILES_PER_SEC: f32 = 0.9;

/// How far a front's glow reaches to each side of its centre, in tiles. The
/// idle sweep reaches 4. Every tile under a front changes height on each wave
/// step, so this sets how many cells the traffic waves repaint.
const FRONT_HALF_WIDTH: f32 = 2.0;

/// How strongly one direction of PCIe traffic drives the wave, 0..1. Zero for
/// a missing, non-finite, negative or idle rate (at or below
/// [`MIN_PACKET_BPS`]). Above that it runs from 0.3 to 1.0 on the same log
/// scale as the packet count, reaching 1.0 at [`FULL_PACKET_BPS`].
fn flow_weight(rate: Option<f64>) -> f32 {
    match rate {
        Some(r) if r.is_finite() && r > MIN_PACKET_BPS => {
            let frac = (r / MIN_PACKET_BPS).log10() / (FULL_PACKET_BPS / MIN_PACKET_BPS).log10();
            0.3 + 0.7 * frac.clamp(0.0, 1.0) as f32
        }
        _ => 0.0,
    }
}

/// [`tile_heat`] with the wave tied to the direction of PCIe traffic.
/// `flow` is the weight of inbound and outbound traffic (see [`flow_weight`]).
///
/// The PCIe connector is on the front edge of the die, the highest row.
/// Inbound traffic sends fronts from that edge toward the back; outbound
/// traffic sends them from the back toward the connector. With both, the two
/// fronts run half a period apart and each tile takes the stronger one. A
/// heavier rate makes its front brighter. With no traffic in either direction
/// the wave is the sideways sweep of [`tile_heat`]. Like that sweep, this is
/// invented motion that follows a real measurement, not a measurement of the
/// tile.
pub fn tile_heat_flow(load: f32, flow: (f32, f32), tile: &Tile, t: f32) -> f32 {
    let (inbound, outbound) = flow;
    if !(inbound > 0.0 || outbound > 0.0) {
        return tile_heat(load, tile, t);
    }
    if tile.kind != TileKind::Tensix {
        return 0.0;
    }
    let rows = DieLayout::blackhole().rows as f32;
    let t = wave_time(t);
    // Distance from the connector's edge: 0 on the front row.
    let dist = rows - 1.0 - tile.die.1 as f32;
    let period = rows + 6.0;
    let travelled = t * FLOW_TILES_PER_SEC;
    let front_in = travelled.rem_euclid(period) - 3.0;
    let front_out = rows + 3.0 - (travelled + period / 2.0).rem_euclid(period);
    let near = |front: f32| (1.0 - (dist - front).abs() / FRONT_HALF_WIDTH).max(0.0);
    let wave = (inbound.max(0.0) * near(front_in)).max(outbound.max(0.0) * near(front_out));
    glow(load, wave, tile, t)
}

/// The heat the scene draws for a tile. Measured data wins when the chip has
/// it (the busier of the two NoCs, 0.0 for a tile the data does not mention);
/// otherwise it is the load estimate. A NaN or infinite input gives 0.0: the
/// callers turn the value into a height and a colour, and `f32::max` would
/// otherwise let a NaN in one NoC slip through as the other's value.
pub fn tile_value(chip: &ChipInputs, tile: &Tile, t: f32) -> f32 {
    match &chip.tile_flow {
        Some(flow) => flow
            .get(&tile.noc0)
            .filter(|v| v.iter().all(|x| x.is_finite()))
            .map_or(0.0, |v| v[0].max(v[1])),
        None if chip.load.is_finite() => {
            #[allow(unused_mut)]
            let mut flow = (
                flow_weight(chip.pcie_in_bps),
                flow_weight(chip.pcie_out_bps),
            );
            #[cfg(test)]
            if NO_FLOW.with(std::cell::Cell::get) {
                flow = (0.0, 0.0);
            }
            tile_heat_flow(chip.load, flow, tile, t)
        }
        None => 0.0,
    }
}

/// True when any chip carries measured per-tile data, i.e. when the estimate
/// label no longer applies to the whole picture.
pub fn has_per_tile_data(chips: &[ChipInputs]) -> bool {
    chips.iter().any(|c| c.tile_flow.is_some())
}

/// How much detail to draw.
///
/// `Blocks(n)` is for coarser pixel grids: each n x n group of tiles that holds
/// a live Tensix tile is drawn as one block, lit by the mean heat of the
/// group's live Tensix tiles (see `super_scene::block_heat`). `Blocks(0)` and
/// `Blocks(1)` are the same as `Full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Full,
    Blocks(u8),
}

/// The projection chosen for a terminal size.
#[derive(Debug, Clone, Copy)]
pub struct SceneFit {
    pub iso: Iso,
    /// Whole-pixel unit (`tw / 8`, at least 1): the packet blob size.
    pub scale: i32,
    /// `Some((width, height))` in pixels when the scene is bigger than its
    /// buffer even at the smallest tile ([`fit_last_resort`]): the buffer then
    /// shows the middle of that whole picture, and `iso` places it so. `None`
    /// when the whole scene is in the buffer.
    pub virtual_px: Option<(i32, i32)>,
}

/// Pixels the tallest block rises above its tile centre at tile width `tw`:
/// 13 scale units (a hot Tensix tile is 11.5 plus its 1 unit lift).
pub(super) fn lift(tw: i32) -> i32 {
    (13.0 * tw as f32 / 8.0).ceil() as i32
}

/// Choose the tile size and origin for a `cells_w` x `cells_h` terminal area
/// drawn as braille (2 x 4 pixels per cell) with `dies` dies stacked on the
/// board. The largest even tile width that keeps the whole scene in the buffer
/// at every camera angle wins, and one origin serves every angle so the camera
/// can turn (and spin, see `Iso::spin`) without re-fitting. `None` below
/// 100 x 30 cells.
///
/// `Iso` rotates about the grid centre, and the board grid is not square, so
/// each angle has its own footprint. The sizing takes the union of them all.
pub fn fit(cells_w: usize, cells_h: usize, dies: usize) -> Option<SceneFit> {
    fit_grid(cells_w, cells_h, board_grid(dies))
}

/// The tile grid (columns, rows) of one board carrying `dies` dies; at least
/// one band even for zero dies, so the grid is never empty.
pub(super) fn board_grid(dies: usize) -> (usize, usize) {
    (BOARD_COLS, BOARD_BAND * dies.max(1))
}

/// [`fit`] for any tile grid of `grid` (columns, rows), such as the several
/// boards of the super scene.
pub(super) fn fit_grid(cells_w: usize, cells_h: usize, grid: (usize, usize)) -> Option<SceneFit> {
    if cells_w < MIN_CELLS.0 || cells_h < MIN_CELLS.1 {
        return None;
    }
    fit_pixels((cells_w * 2) as i32, (cells_h * 4) as i32, grid)
}

/// Degrees between two camera angles sampled by [`fit_pixels`]. The spin
/// transition passes through every angle; a corner's screen position is a
/// sine of the angle, so between two samples 5 degrees apart it can pass the
/// larger by up to `1 - cos(2.5 deg)`, about 0.1% of its distance from the
/// centre. That is a fraction of a pixel at these sizes, but rounding can
/// still carry it one pixel further, so the sampling alone does not prove
/// the bound. The margin comes from the allowance around each corner:
/// [`lift`] reserves 13 units above a tile where the tallest block reaches
/// 12.5. `fit_holds_every_degree_of_spin_without_drawing` checks the corners
/// with that allowance at every whole degree for the sizes it lists.
const FIT_STEP_DEG: usize = 5;

/// The sizing of [`fit_grid`] for a buffer of `pw` x `ph` pixels, with no
/// minimum terminal size. The view needs this: it keeps two rows for its
/// footer, and half-block cells hold 1 x 2 pixels where `fit` assumes the
/// 2 x 4 of braille, so neither case is a `cells_w` x `cells_h` braille area.
/// The view draws at any size where this finds a fit, with fewer parts below
/// 100 x 30 cells (see `tiers`). `None` when even a 4 pixel tile does not
/// hold the grid.
///
/// The footprint is the union over every [`FIT_STEP_DEG`] angle from 0 to 355
/// degrees of the four grid corners (the projection is linear, so the corners
/// are the extremes). Whole quarter turns are among the samples and are
/// computed exactly (`quarter_turns`, `spin` 0), so every preset still fits.
pub(super) fn fit_pixels(pw: i32, ph: i32, grid: (usize, usize)) -> Option<SceneFit> {
    fit_pixels_min(pw, ph, grid, FIT_MIN_TW)
}

/// Tile width below which [`fit_pixels`] gives up. The view's choice between
/// the scene of every board and one board's scene rests on it, so it stays at
/// 4; only the last resort for one board goes lower ([`SMALL_MIN_TW`]).
const FIT_MIN_TW: i32 = 4;

/// The smallest tile the scene of one board shrinks to before it is clipped
/// ([`fit_last_resort`]). A two pixel tile is a dot per tile: the board's shape,
/// its heat and its packets still read, which a text summary cannot show.
pub(super) const SMALL_MIN_TW: i32 = 2;

/// The pixel extent `(x0, y0, x1, y1)` of `grid` at tile width `tw`, with the
/// origin at 0: the union over every [`FIT_STEP_DEG`] angle from 0 to 355
/// degrees of the four grid corners, each grown to the block that stands on it.
fn extent(tw: i32, grid: (usize, usize)) -> (i32, i32, i32, i32) {
    let corners = [
        (0.0, 0.0),
        ((grid.0 - 1) as f32, 0.0),
        (0.0, (grid.1 - 1) as f32),
        ((grid.0 - 1) as f32, (grid.1 - 1) as f32),
    ];
    let th = tw / 2;
    let per_turn = 90 / FIT_STEP_DEG;
    let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for k in 0..4 * per_turn {
        let iso = Iso {
            tw,
            th,
            ox: 0,
            oy: 0,
            quarter_turns: (k / per_turn) as u8,
            spin: ((k % per_turn) * FIT_STEP_DEG) as f32 * std::f32::consts::PI / 180.0,
        };
        for &(gx, gy) in &corners {
            let (x, y) = iso.project(gx, gy, grid);
            // A block spans cx - tw/2 ..= cx + tw/2, from `lift` above to
            // one row below its tile's base.
            x0 = x0.min(x - tw / 2);
            x1 = x1.max(x + tw / 2 + 1);
            y0 = y0.min(y - lift(tw));
            y1 = y1.max(y + th + 1);
        }
    }
    (x0, y0, x1, y1)
}

/// [`fit_pixels`] with the smallest tile width as a parameter (even, at
/// least 2).
pub(super) fn fit_pixels_min(
    pw: i32,
    ph: i32,
    grid: (usize, usize),
    min_tw: i32,
) -> Option<SceneFit> {
    for tw in (min_tw..=64).rev().filter(|w| w % 2 == 0) {
        let (x0, y0, x1, y1) = extent(tw, grid);
        if x1 - x0 <= pw && y1 - y0 <= ph {
            return Some(SceneFit {
                iso: Iso {
                    tw,
                    th: tw / 2,
                    ox: (pw - (x1 - x0)) / 2 - x0,
                    oy: (ph - (y1 - y0)) / 2 - y0,
                    quarter_turns: 0,
                    spin: 0.0,
                },
                scale: ((tw + 4) / 8).max(1),
                virtual_px: None,
            });
        }
    }
    None
}

/// The fit for one board's scene when [`fit_pixels`] found none: the largest
/// tile down to [`SMALL_MIN_TW`] that holds the whole scene, and when even that
/// is too big, the scene at [`SMALL_MIN_TW`] placed so that the buffer shows
/// the middle of it (`virtual_px` says how big the whole picture is).
///
/// Drawing outside the buffer is harmless (`PixelBuf::put` ignores it), so the
/// crop is only a negative origin: the whole scene is "drawn" and the buffer
/// is the window onto it. The origin keeps the grid centre at the buffer
/// centre, so one origin still serves every camera angle.
pub(super) fn fit_last_resort(pw: i32, ph: i32, grid: (usize, usize)) -> SceneFit {
    if let Some(fit) = fit_pixels_min(pw, ph, grid, SMALL_MIN_TW) {
        return fit;
    }
    let tw = SMALL_MIN_TW;
    let (x0, y0, x1, y1) = extent(tw, grid);
    let (vw, vh) = (x1 - x0, y1 - y0);
    SceneFit {
        iso: Iso {
            tw,
            th: tw / 2,
            // Floor division so a negative offset (a crop) and a positive one
            // (padding on the axis that does fit) are the same formula.
            ox: (pw - vw).div_euclid(2) - x0,
            oy: (ph - vh).div_euclid(2) - y0,
            quarter_turns: 0,
            spin: 0.0,
        },
        scale: 1,
        virtual_px: Some((vw, vh)),
    }
}

/// A GDDR block's height (in block units) and colour: from the chip's
/// hottest channel (`chip_heat`) as before the bus, or, with a per-channel
/// row from the bus (`row`), from that channel, dim and flat when it is
/// harvested or disabled, and blended toward the alarm red while its ECC
/// flash lasts.
pub(super) fn gddr_rgb(
    pal: &palette::Palette,
    chip_heat: Option<f32>,
    row: Option<super::overlay::GddrFx>,
) -> (f32, [u8; 3]) {
    match row {
        Some(g) if g.dim => (1.0, lerp_rgb(pal.tile, pal.dram, 0.12)),
        Some(g) => {
            let heat = g.heat.or(chip_heat).unwrap_or(0.0);
            let colour = lerp_rgb(pal.tile, pal.dram, 0.35 + 0.55 * heat);
            (
                2.0 + 2.0 * heat,
                lerp_rgb(colour, super::overlay::ALARM_RED, g.flash),
            )
        }
        None => {
            let heat = chip_heat.unwrap_or(0.0);
            (
                2.0 + 2.0 * heat,
                lerp_rgb(pal.tile, pal.dram, 0.35 + 0.55 * heat),
            )
        }
    }
}

/// Linear blend of two colours, rounded like the mockup's clamped byte array.
fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let f = |i: usize| {
        (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [f(0), f(1), f(2)]
}

/// Tile colour for a heat value: idle indigo grey to lilac to hot pink.
fn heat_rgb(p: &palette::Palette, h: f32) -> [u8; 3] {
    if h < 0.5 {
        lerp_rgb(p.tile, p.warm, h * 2.0)
    } else {
        lerp_rgb(p.warm, p.hot, (h - 0.5) * 2.0)
    }
}

/// How many packets to draw for a PCIe rate. None for a missing, non-finite
/// or idle rate; otherwise 1..=6 on a log scale from 1 kB/s to 64 GB/s.
fn packet_count(rate: Option<f64>) -> usize {
    match rate {
        Some(r) if r.is_finite() && r > MIN_PACKET_BPS => {
            let frac = (r / MIN_PACKET_BPS).log10() / (FULL_PACKET_BPS / MIN_PACKET_BPS).log10();
            1 + (frac.clamp(0.0, 1.0) * (MAX_PACKETS - 1) as f64).round() as usize
        }
        _ => 0,
    }
}

/// A square blob of `n` x `n` pixels with its top-left corner at (`x`, `y`).
fn blob(buf: &mut PixelBuf, x: i32, y: i32, c: [u8; 3], n: i32) {
    for a in 0..n {
        for b in 0..n {
            buf.put(x + a, y + b, c);
        }
    }
}

/// What every tile of one drawing shares: the projection, the sizes derived
/// from it, the time and the detail level.
pub(super) struct DrawCtx {
    pub(super) iso: Iso,
    /// Tile width over 8: the unit the block heights are measured in.
    s: f32,
    /// Height unit for the raised blocks (faces are smooth, 15% taller).
    hs: f32,
    /// Pixels a slab is raised.
    up: i32,
    /// Packet blob size in pixels.
    n: i32,
    t: f32,
    detail: Detail,
    /// The colours this drawing paints with.
    pal: palette::Palette,
}

impl DrawCtx {
    /// A drawing context in the Grayskull palette.
    #[cfg(test)]
    pub(super) fn new(fit: &SceneFit, t: f32, detail: Detail) -> DrawCtx {
        DrawCtx::in_palette(fit, t, detail, palette::GRAYSKULL)
    }

    pub(super) fn in_palette(
        fit: &SceneFit,
        t: f32,
        detail: Detail,
        pal: palette::Palette,
    ) -> DrawCtx {
        let s = fit.iso.tw as f32 / 8.0;
        DrawCtx {
            iso: fit.iso,
            s,
            hs: s * 1.15,
            up: s.round() as i32,
            n: fit.scale,
            t,
            detail,
            pal,
        }
    }

    fn blocks(&self, h: f32) -> i32 {
        (h * self.hs).round() as i32
    }
}

/// One die on a board grid: its inputs, where its band starts on the grid and
/// a number that is unique among the dies of one drawing.
pub(super) struct DieSlot<'a> {
    pub(super) chip: &'a ChipInputs,
    /// Harvested die columns (see `tensix_mask_to_die_cols`).
    pub(super) harvested: &'a [u8],
    /// Grid position of the band's tile (0, 0): the first margin column of the
    /// die's cage row.
    pub(super) origin: (usize, usize),
    pub(super) slot: usize,
    /// What the bus draws on this die (see `overlay`); `None` draws the die
    /// as it was before the bus.
    pub(super) fx: Option<&'a ChipFx>,
}

/// The grid position of the middle of a die whose band starts at `origin`
/// (the `DieSlot::origin` of its tiles): the centre of its 17 x 12 tiles,
/// past the margin columns and the cage row. The view labels the die here.
pub(super) fn die_centre(origin: (usize, usize)) -> (f32, f32) {
    let layout = DieLayout::blackhole();
    (
        (origin.0 + MARGIN_X) as f32 + (layout.cols as f32 - 1.0) / 2.0,
        (origin.1 + MARGIN_Y) as f32 + (layout.rows as f32 - 1.0) / 2.0,
    )
}

/// Grid position of die `die`'s band on a lone board: dies stack along the
/// grid y axis, one band each.
pub(super) fn board_band_origin(die: usize) -> (usize, usize) {
    (0, die * BOARD_BAND)
}

/// Harvested die columns of every chip, in chip order. Only a Blackhole die
/// has any: the mask rule was measured on Blackhole (`tensix_mask_to_die_cols`),
/// and Wormhole harvests rows, which no reading here reports.
pub(super) fn harvested_columns(chips: &[ChipInputs]) -> Vec<Vec<u8>> {
    chips
        .iter()
        .map(|c| {
            c.enabled_tensix_col
                .filter(|_| c.shape == DieShape::Blackhole)
                .map(tensix_mask_to_die_cols)
                .unwrap_or_default()
        })
        .collect()
}

/// Paint the checkerboard slab tile at grid position (`bx`, `by`), lighter on
/// odd (gx + gy) as in the mockup.
pub(super) fn draw_slab(
    buf: &mut PixelBuf,
    ctx: &DrawCtx,
    (bx, by): (usize, usize),
    at: (i32, i32),
) {
    let slab = if (bx + by) % 2 == 0 {
        ctx.pal.slab.map(|v| (v as f32 * 1.1).round() as u8)
    } else {
        ctx.pal.slab
    };
    draw_block(buf, at.0, at.1, ctx.iso.tw, ctx.iso.th, ctx.up, slab, true);
}

/// Everything that stands on one grid tile of a die band: the die tile, the
/// GDDR, PCIe and Ethernet blocks and the packets passing through. `local` is
/// the tile's position in the band (margins included), `at` its projected
/// centre and `grid` the whole grid the scene is projected on.
///
/// With `Detail::Blocks(n)` the tiles of an n x n group that holds a live
/// Tensix tile are not drawn one by one: when the group's last tile comes up in
/// back to front order the group is drawn as a single block, so everything in
/// front of it still paints over it. `visits` counts the tiles of each group
/// seen so far. A group with no live Tensix tile (Ethernet, DRAM, management
/// and harvested tiles) keeps its tiles.
pub(super) fn draw_die_tile(
    buf: &mut PixelBuf,
    ctx: &DrawCtx,
    die: &DieSlot,
    grid: (usize, usize),
    local: (usize, usize),
    at: (i32, i32),
    visits: &mut HashMap<(usize, i32, i32), usize>,
) {
    let layout = DieLayout::of(die.chip.shape);
    let (cx, cy) = at;
    let (s, n, t, chip) = (ctx.s, ctx.n, ctx.t, die.chip);
    let blocks = |h: f32| ctx.blocks(h);
    let gx = local.0 as i32 - MARGIN_X as i32;
    let gy = local.1 as i32 - MARGIN_Y as i32;
    let (cy_top, th, tw) = (cy - ctx.up, ctx.iso.th, ctx.iso.tw);
    let cube =
        |buf: &mut PixelBuf, h: i32, c: [u8; 3]| draw_block(buf, cx, cy_top, tw, th, h, c, true);
    let live = |tile: &Tile| tile.kind == TileKind::Tensix && !die.harvested.contains(&tile.die.0);

    // The die itself.
    if (0..layout.cols as i32).contains(&gx) && (0..layout.rows as i32).contains(&gy) {
        if let Some(tile) = layout.tile_at((gx as u8, gy as u8)) {
            // Coarse detail: a group holding a live Tensix tile is drawn once,
            // from its last tile. Its other tiles (a stray Ethernet or
            // management tile at the die edge) are folded into the block.
            let (x0, y0, x1, y1, members) = match ctx.detail {
                Detail::Blocks(g) if g >= 2 => {
                    let g = g as i32;
                    let (x0, y0) = (gx / g * g, gy / g * g);
                    let (x1, y1) = (
                        (x0 + g).min(layout.cols as i32),
                        (y0 + g).min(layout.rows as i32),
                    );
                    let members: Vec<&Tile> = (y0..y1)
                        .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                        .filter_map(|(x, y)| layout.tile_at((x as u8, y as u8)))
                        .collect();
                    (x0, y0, x1, y1, members)
                }
                _ => (0, 0, 0, 0, Vec::new()),
            };
            if members.iter().any(|m| live(m)) {
                let seen = visits.entry((die.slot, x0, y0)).or_insert(0);
                *seen += 1;
                if *seen == members.len() {
                    let heats: Vec<f32> = members
                        .iter()
                        .filter(|m| live(m))
                        .map(|m| tile_value(chip, m, t).clamp(0.0, 1.0))
                        .collect();
                    let h = mean_heat(&heats);
                    // The block stands over the middle of its group. A group cut
                    // short by the die edge is narrower or shallower, and its
                    // footprint is the average of its two sides.
                    let (k, m) = ((x1 - x0) as f32, (y1 - y0) as f32);
                    let (mx, my) = (
                        die.origin.0 as f32 + MARGIN_X as f32 + x0 as f32 + (k - 1.0) / 2.0,
                        die.origin.1 as f32 + MARGIN_Y as f32 + y0 as f32 + (m - 1.0) / 2.0,
                    );
                    let (bx, by) = ctx.iso.project(mx, my, grid);
                    let side = (k + m) / 2.0;
                    let mut colour = heat_rgb(&ctx.pal, h);
                    if let Some(fx) = die.fx {
                        // The group's middle column.
                        colour = fx.tint(x0 as f32 + (k - 1.0) / 2.0, colour);
                    }
                    draw_block(
                        buf,
                        bx,
                        by - ctx.up,
                        (tw as f32 * side).round() as i32,
                        (th as f32 * side).round() as i32,
                        blocks(1.0 + h * 9.0),
                        colour,
                        true,
                    );
                }
            } else {
                match tile.kind {
                    TileKind::Tensix if die.harvested.contains(&tile.die.0) => {
                        cube(buf, blocks(1.0), ctx.pal.tile)
                    }
                    TileKind::Tensix => {
                        let h = tile_value(chip, tile, t).clamp(0.0, 1.0);
                        let mut colour = heat_rgb(&ctx.pal, h);
                        if let Some(fx) = die.fx {
                            colour = fx.tint(tile.die.0 as f32, colour);
                        }
                        cube(buf, blocks(1.0 + h * 9.0), colour);
                    }
                    TileKind::Dram => {
                        let h = tile_value(chip, tile, t).clamp(0.0, 1.0);
                        cube(
                            buf,
                            blocks(2.0),
                            lerp_rgb(ctx.pal.tile, ctx.pal.dram, 0.35 + 0.4 * h),
                        );
                    }
                    // A still tint: with no per-tile data there is no activity to show.
                    TileKind::Eth => {
                        cube(buf, blocks(1.5), lerp_rgb(ctx.pal.tile, ctx.pal.eth, 0.45))
                    }
                    TileKind::Mgmt => {
                        cube(buf, blocks(1.0), lerp_rgb(ctx.pal.tile, ctx.pal.mgmt, 0.3))
                    }
                }
            }
        }
    }
    // The rest is the card around the die and its PCIe traffic, which only a
    // Tenstorrent chip has.
    if !layout.card_parts {
        return;
    }
    // GDDR blocks, taller and brighter as the memory warms, two columns
    // outside the die's own first and last column. With the bus, each row
    // takes its own channel's reading (see `gddr_channel`).
    let (west, east) = (layout.span_x.0 as i32, layout.span_x.1 as i32);
    let side = gx == west - MARGIN_X as i32 || gx == east + MARGIN_X as i32;
    if let Some(row) = GDDR_ROWS
        .iter()
        .position(|&r| gy >= r && gy < r + 2)
        .filter(|_| side)
    {
        let channel = gddr_channel(gx > west, row);
        let (h, colour) = gddr_rgb(
            &ctx.pal,
            chip.gddr_heat,
            die.fx.and_then(|fx| fx.gddr[channel]),
        );
        cube(buf, blocks(h), colour);
    }
    // PCIe connector on the front edge.
    let front = gy == layout.rows as i32;
    if front && (6..=10).contains(&gx) {
        let colour = lerp_rgb(ctx.pal.tile, ctx.pal.noc1, 0.7);
        match die.fx.map_or(0.0, |fx| fx.pulse) {
            // Requests completed: the connector glows serving teal, fading
            // over a second (see `overlay`).
            p if p > 0.0 => cube(
                buf,
                blocks(2.5),
                lerp_rgb(colour, super::overlay::SERVE_TEAL, p),
            ),
            _ => cube(buf, blocks(2.5), colour),
        }
    }
    // Ethernet cages on the back edge, lit by the live-link bits.
    if gy == -1 && (1..=ETH_CAGES as i32).contains(&gx) {
        if chip.eth_live >> (gx - 1) & 1 == 1 {
            cube(buf, blocks(2.5), lerp_rgb(ctx.pal.tile, ctx.pal.eth, 0.7));
        } else {
            cube(buf, blocks(1.0), lerp_rgb(ctx.pal.tile, ctx.pal.eth, 0.15));
        }
        // A hivemind spark over this cage: a blob above it, fading out.
        for &(col, rgb, w) in die.fx.map_or(&[][..], |fx| &fx.sparks[..]) {
            if col as i32 == gx {
                let m = (n + 1).max(2);
                let c = lerp_rgb(ctx.pal.tile, rgb, w);
                blob(
                    buf,
                    cx - m / 2,
                    cy_top - blocks(2.5) - (3.0 * s).round() as i32,
                    c,
                    m,
                );
            }
        }
    }
    // Packet streams along the middle of the die, in from the connector
    // (column 8) and out toward it (column 9). Only for a real rate.
    let near = |a: f32, b: f32| (a - gx as f32).abs() < 0.5 && (b - gy as f32).abs() < 0.5;
    let dz = (4.0 * s).round() as i32;
    let span = layout.rows as f32 + 1.0;
    for k in 0..packet_count(chip.pcie_in_bps) {
        let p = layout.rows as f32 - (t * 5.0 + k as f32 * 2.3).rem_euclid(span);
        if near(8.0, p) {
            blob(buf, cx, cy - dz, ctx.pal.white, n);
            blob(buf, cx, cy - dz - n, ctx.pal.packet_in, n);
        }
    }
    for k in 0..packet_count(chip.pcie_out_bps) {
        let p = (t * 5.0 + k as f32 * 2.3 + 1.1).rem_euclid(span) - 1.0;
        if near(9.0, p) {
            blob(buf, cx, cy - dz, ctx.pal.white, n);
            blob(buf, cx, cy - dz - n, ctx.pal.packet_out, n);
        }
    }
}

/// Draw the board: a slab, one die per chip stacked along the grid y axis, the
/// GDDR blocks beside each die, the PCIe connector at the front edge and the
/// Ethernet cages at the back.
///
/// `fit` must come from `fit(.., chips.len())`. Harvested Tensix columns stay
/// flat. Blocks and packets that depend on data (GDDR, Ethernet, PCIe) are
/// drawn only from the chip's own numbers; nothing animates without a reason,
/// so an idle chip with no counters is a still picture apart from the load
/// wave. The picture is a pure function of its inputs and `t`.
///
/// Only what stands in the scene is painted; the background is the caller's to
/// choose. A fresh `PixelBuf` leaves it transparent, and `fill_solid` first
/// makes it opaque (the view does the latter, in black, with `T` off).
#[cfg(test)]
pub fn draw_board_scene(
    buf: &mut PixelBuf,
    chips: &[ChipInputs],
    fit: &SceneFit,
    t: f32,
    detail: Detail,
) {
    draw_board_scene_in(
        palette::GRAYSKULL,
        buf,
        chips,
        fit,
        t,
        detail,
        &FxMap::new(),
    )
}

/// [`draw_board_scene`] painted in `pal`.
pub fn draw_board_scene_in(
    pal: palette::Palette,
    buf: &mut PixelBuf,
    chips: &[ChipInputs],
    fit: &SceneFit,
    t: f32,
    detail: Detail,
    fx: &FxMap,
) {
    let ctx = DrawCtx::in_palette(fit, t, detail, pal);
    let grid = board_grid(chips.len());
    let harvested = harvested_columns(chips);
    let mut visits = HashMap::new();
    for (bx, by) in ctx.iso.draw_order(grid) {
        let at = ctx.iso.project(bx as f32, by as f32, grid);
        draw_slab(buf, &ctx, (bx, by), at);
        let die = by / BOARD_BAND;
        let Some(chip) = chips.get(die) else { continue };
        let slot = DieSlot {
            chip,
            harvested: &harvested[die],
            origin: board_band_origin(die),
            slot: die,
            fx: fx.get(&chip.index),
        };
        draw_die_tile(
            buf,
            &ctx,
            &slot,
            grid,
            (bx, by % BOARD_BAND),
            at,
            &mut visits,
        );
    }
}

/// The bounding box `(x0, y0, x1, y1)` (exclusive end) of everything the board
/// scene painted with `f` in a `cells` terminal area, found by drawing into a
/// buffer with `PAD` spare pixels on every side. `PixelBuf::put` drops
/// out-of-range pixels silently, so only a larger buffer can show what a scene
/// would have clipped. Shared with the camera tests.
#[cfg(test)]
pub(super) fn painted_bbox_for(
    chips: &[ChipInputs],
    cells: (usize, usize),
    f: &SceneFit,
) -> (usize, usize, usize, usize) {
    const PAD: usize = 80;
    let mut f = *f;
    f.iso.ox += PAD as i32;
    f.iso.oy += PAD as i32;
    let (w, h) = (cells.0 * 2 + 2 * PAD, cells.1 * 4 + 2 * PAD);
    let mut drawn = PixelBuf::new(w, h);
    draw_board_scene(&mut drawn, chips, &f, 1.3, Detail::Full);
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if drawn.covered(x, y) {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    assert!(x0 != usize::MAX, "nothing was painted");
    assert!(
        x0 >= PAD && y0 >= PAD,
        "scene clipped on the {}: bbox starts at {},{} in the padded buffer",
        if x0 < PAD { "left" } else { "top" },
        x0 as i64 - PAD as i64,
        y0 as i64 - PAD as i64
    );
    (x0 - PAD, y0 - PAD, x1 - PAD, y1 - PAD)
}

/// The first corner of `grid` that lands outside a `pw` x `ph` buffer under
/// `iso`, with the allowance [`fit_pixels`] makes for a block around it: half
/// a tile each side, [`lift`] above, `th` and a row below. `None` when all
/// four are inside. The projection is linear, so the corners are the
/// extremes; this checks a camera angle without drawing it.
#[cfg(test)]
pub(super) fn corner_outside(
    iso: &Iso,
    grid: (usize, usize),
    pw: i32,
    ph: i32,
) -> Option<((f32, f32), (i32, i32))> {
    let (tw, th) = (iso.tw, iso.th);
    [
        (0.0, 0.0),
        ((grid.0 - 1) as f32, 0.0),
        (0.0, (grid.1 - 1) as f32),
        ((grid.0 - 1) as f32, (grid.1 - 1) as f32),
    ]
    .into_iter()
    .map(|(gx, gy)| ((gx, gy), iso.project(gx, gy, grid)))
    .find(|&(_, (x, y))| {
        !(x - tw / 2 >= 0 && x + tw / 2 + 1 <= pw && y - lift(tw) >= 0 && y + th + 1 <= ph)
    })
}

// Ledger ruling R10: the saga's Blackhole floor against these constants.
#[cfg(test)]
#[path = "saga_floor_tests.rs"]
mod saga_floor_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::die3d::test_backend::Fake;
    use crate::backend::pcie_counters::PcieBandwidth;
    use crate::models::Architecture;

    fn chip(load: f32) -> ChipInputs {
        ChipInputs {
            index: 0,
            label: "BH0".to_string(),
            power_w: Some(load * 150.0),
            arch: Architecture::Blackhole,
            shape: crate::animation::die3d::layout::DieShape::Blackhole,
            utilisation: None,
            load,
            pcie_in_bps: None,
            pcie_out_bps: None,
            gddr_heat: Some(0.0),
            eth_live: 0,
            eth_known: false,
            temp_c: None,
            enabled_tensix_col: None,
            tile_flow: None,
        }
    }

    fn tensix_tiles() -> Vec<Tile> {
        DieLayout::blackhole()
            .tiles
            .iter()
            .copied()
            .filter(|t| t.kind == TileKind::Tensix)
            .collect()
    }

    /// Render one board scene at the 150 x 42 cell reference size.
    fn render(chips: &[ChipInputs], turn: u8, t: f32) -> PixelBuf {
        let mut fit = fit(150, 42, chips.len()).expect("150 x 42 fits");
        fit.iso.quarter_turns = turn;
        let mut buf = PixelBuf::new(300, 168);
        draw_board_scene(&mut buf, chips, &fit, t, Detail::Full);
        buf
    }

    #[test]
    fn load_is_power_over_tdp_clamped() {
        // 300 W against a 150 W SMBUS TDP is twice the TDP: clamps to 1.0.
        let b = Fake::new(300.0, Some("150"), None);
        assert_eq!(chip_inputs(&b, &b.devices[0]).load, 1.0);
        // Half of the TDP.
        let b = Fake::new(75.0, Some("150"), None);
        assert!((chip_inputs(&b, &b.devices[0]).load - 0.5).abs() < 1e-6);
        // No SMBUS TDP: the device limits block supplies it.
        let b = Fake::new(75.0, None, Some(300.0));
        assert!((chip_inputs(&b, &b.devices[0]).load - 0.25).abs() < 1e-6);
        // No TDP anywhere: unknown is 0.0, not a divide by zero.
        let mut b = Fake::new(300.0, None, None);
        b.has_smbus = false;
        assert_eq!(chip_inputs(&b, &b.devices[0]).load, 0.0);
        // Per-tile data is never filled at tier 0.
        assert!(chip_inputs(&b, &b.devices[0]).tile_flow.is_none());
    }

    #[test]
    fn chip_inputs_carry_a_label_and_power() {
        let b = Fake::new(44.0, Some("150"), None);
        let c = chip_inputs(&b, &b.devices[0]);
        assert_eq!(c.label, "BH0");
        assert_eq!(c.power_w, Some(44.0));
        // The index is the device's own: the fourth chip of two p300 boards.
        let b = Fake::boards(&["p300"; 4], Some("150"));
        let c = chip_inputs(&b, &b.devices[3]);
        assert_eq!((c.label.as_str(), c.index), ("BH3", 3));
        // No power reading, or one that is not a number: no power.
        let mut b = Fake::new(44.0, Some("150"), None);
        b.telem[0].power = None;
        assert_eq!(chip_inputs(&b, &b.devices[0]).power_w, None);
        b.telem[0].power = Some(f32::NAN);
        assert_eq!(chip_inputs(&b, &b.devices[0]).power_w, None);
    }

    #[test]
    fn fit_holds_every_degree_of_spin_without_drawing() {
        // The cheap counterpart of the drawn sweep in `super_scene`: every
        // degree, the four grid corners with the same allowance `fit_pixels`
        // makes for a block (half a tile each side, `lift` above, `th` and a
        // row below) must land inside the buffer the fit was made for. A fit
        // that sampled only the quarter turns fails this for the two-die
        // board.
        let grids = [
            ("1 die", board_grid(1)),
            ("2 dies", board_grid(2)),
            (
                "4 x 2",
                super::super::super_scene::super_grid(&[2, 2, 2, 2]).0,
            ),
        ];
        for (pw, ph) in [(300, 160), (300, 168), (200, 112), (150, 112), (440, 232)] {
            for (what, grid) in grids {
                let Some(f) = fit_pixels(pw, ph, grid) else {
                    continue;
                };
                for deg in 0..360 {
                    let mut iso = f.iso;
                    iso.quarter_turns = (deg / 90) as u8;
                    iso.spin = ((deg % 90) as f32).to_radians();
                    let out = corner_outside(&iso, grid, pw, ph);
                    assert!(
                        out.is_none(),
                        "{what} in {pw} x {ph} at {deg} degrees: {out:?} (tw {})",
                        iso.tw
                    );
                }
            }
        }
    }

    #[test]
    fn chip_inputs_reads_pcie_eth_harvest_and_gddr() {
        let mut b = Fake::new(10.0, Some("150"), None);
        b.pcie = Some(PcieBandwidth {
            rx_bytes_per_sec: 2.0e9,
            tx_bytes_per_sec: 1.0e6,
        });
        b.smbus.eth_live_status = Some(0b1011);
        b.smbus.enabled_tensix_col = Some(0x3edf);
        b.smbus.gddr_temps[0] = Some(crate::models::telemetry::GddrTempPair([
            65.0, 65.0, 65.0, 65.0,
        ]));
        let c = chip_inputs(&b, &b.devices[0]);
        assert_eq!(c.pcie_in_bps, Some(2.0e9));
        assert_eq!(c.pcie_out_bps, Some(1.0e6));
        assert_eq!(c.eth_live, 0b1011);
        assert_eq!(c.enabled_tensix_col, Some(0x3edf));
        // (65 - 40) / 50 = 0.5
        assert!((c.gddr_heat.unwrap() - 0.5).abs() < 1e-6);
        // Without SMBUS, eth is 0 and the rest is absent.
        b.has_smbus = false;
        let c = chip_inputs(&b, &b.devices[0]);
        assert_eq!(
            (c.eth_live, c.gddr_heat, c.enabled_tensix_col),
            (0, None, None)
        );
    }

    /// The die row where the wave is strongest at time `t`: the mean heat of
    /// each row's Tensix tiles, so the per-tile shimmer does not pick the row.
    fn peak_row(load: f32, flow: (f32, f32), t: f32) -> u8 {
        let tiles = tensix_tiles();
        let mut best = (f32::MIN, 0u8);
        for y in 0..DieLayout::blackhole().rows as u8 {
            let row: Vec<f32> = tiles
                .iter()
                .filter(|tile| tile.die.1 == y)
                .map(|tile| tile_heat_flow(load, flow, tile, t))
                .collect();
            if row.is_empty() {
                continue;
            }
            let mean = row.iter().sum::<f32>() / row.len() as f32;
            if mean > best.0 {
                best = (mean, y);
            }
        }
        best.1
    }

    #[test]
    fn inbound_traffic_sweeps_the_wave_away_from_the_pcie_edge() {
        // PCIe sits on the front edge (the highest die row). Inbound data
        // enters there, so the strongest row moves to lower row numbers.
        let flow = (1.0, 0.0);
        // The front is 0.9t - 3 tiles from the edge, so at these times it is
        // 0.6, 2.4, 4.2 and 6.0 tiles in.
        let rows: Vec<u8> = [4.0, 6.0, 8.0, 10.0]
            .iter()
            .map(|&t| peak_row(1.0, flow, t))
            .collect();
        assert!(
            rows.windows(2).all(|w| w[1] < w[0]),
            "inbound peak rows over time: {rows:?}"
        );
    }

    #[test]
    fn outbound_traffic_sweeps_the_wave_toward_the_pcie_edge() {
        let flow = (0.0, 1.0);
        // The outbound front starts half a period (9 tiles of travel) behind,
        // so at these times it is 6.0, 4.2, 2.4 and 0.6 tiles from the edge.
        let rows: Vec<u8> = [0.0, 2.0, 4.0, 6.0]
            .iter()
            .map(|&t| peak_row(1.0, flow, t))
            .collect();
        assert!(
            rows.windows(2).all(|w| w[1] > w[0]),
            "outbound peak rows over time: {rows:?}"
        );
    }

    #[test]
    fn without_traffic_the_wave_is_the_sideways_sweep() {
        for tile in &tensix_tiles() {
            for step in 0..40 {
                let t = step as f32 * 0.37;
                assert_eq!(
                    tile_heat_flow(0.6, (0.0, 0.0), tile, t),
                    tile_heat(0.6, tile, t),
                    "{:?} at {t}",
                    tile.die
                );
            }
        }
    }

    #[test]
    fn both_directions_show_both_fronts() {
        // Each tile shows the stronger of the two fronts.
        for tile in &tensix_tiles() {
            for step in 0..40 {
                let t = step as f32 * 0.37;
                let both = tile_heat_flow(0.8, (0.7, 0.9), tile, t);
                let one = tile_heat_flow(0.8, (0.7, 0.0), tile, t);
                let other = tile_heat_flow(0.8, (0.0, 0.9), tile, t);
                assert_eq!(both, one.max(other), "{:?} at {t}", tile.die);
            }
        }
    }

    #[test]
    fn flow_weight_follows_the_log_of_the_rate() {
        assert_eq!(flow_weight(None), 0.0);
        assert_eq!(flow_weight(Some(0.0)), 0.0);
        assert_eq!(flow_weight(Some(MIN_PACKET_BPS)), 0.0);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0e9] {
            assert_eq!(flow_weight(Some(bad)), 0.0, "{bad}");
        }
        let (low, mid, full) = (
            flow_weight(Some(1.0e5)),
            flow_weight(Some(1.0e8)),
            flow_weight(Some(FULL_PACKET_BPS)),
        );
        assert!(0.2 < low && low < mid && mid < full, "{low} {mid} {full}");
        assert_eq!(full, 1.0);
        assert_eq!(flow_weight(Some(1.0e15)), 1.0);
    }

    #[test]
    fn heavier_traffic_lights_the_wave_brighter() {
        let tiles = tensix_tiles();
        let peak = |w: f32| {
            let mut best = 0.0f32;
            for step in 0..200 {
                for tile in &tiles {
                    best = best.max(tile_heat_flow(1.0, (w, 0.0), tile, step as f32 * 0.05));
                }
            }
            best
        };
        assert!(peak(1.0) > peak(0.3) + 0.1, "{} {}", peak(1.0), peak(0.3));
    }

    #[test]
    fn the_scene_wave_follows_the_chips_pcie_rates() {
        let tile = tensix_tiles()[40];
        let mut quiet = chip(0.7);
        let mut busy = chip(0.7);
        busy.pcie_in_bps = Some(2.0e9);
        quiet.pcie_in_bps = Some(0.0);
        let differs = (0..60).any(|s| {
            let t = s as f32 * 0.31;
            tile_value(&busy, &tile, t) != tile_value(&quiet, &tile, t)
        });
        assert!(differs, "inbound traffic never changed the wave");
        // Zero traffic is the old sweep.
        assert_eq!(tile_value(&quiet, &tile, 2.0), tile_heat(0.7, &tile, 2.0));
    }

    #[test]
    fn heat_scales_with_load() {
        // Load 0 is the quiet baseline: the wave at 0.30 amplitude over the
        // 0.06 floor, so at most (0.9 + 0.15) * 0.30 + 0.06 = 0.375. It must
        // stay well below the hot end that load 1 reaches.
        let tiles = tensix_tiles();
        let mut best = 0.0f32;
        for step in 0..400 {
            let t = step as f32 * 0.05;
            for tile in &tiles {
                let idle = tile_heat(0.0, tile, t);
                assert!(idle <= 0.38, "load 0 must stay quiet, got {idle}");
                best = best.max(tile_heat(1.0, tile, t));
            }
        }
        assert!(best >= 0.8, "load 1 peaked at {best}");
    }

    /// The highest heat any Tensix tile reaches at `load` over a 10 s sweep.
    fn peak_heat(load: f32) -> f32 {
        let tiles = tensix_tiles();
        let mut best = 0.0f32;
        for step in 0..200 {
            let t = step as f32 * 0.05;
            for tile in &tiles {
                best = best.max(tile_heat(load, tile, t));
            }
        }
        best
    }

    #[test]
    fn idle_die_keeps_a_visible_wave() {
        // With load measured against the chip's own idle, an idle chip reads
        // 0.0. The die must still show the quiet wave it showed when idle
        // read about 0.30 of the power limit.
        let p = peak_heat(0.0);
        assert!(p > 0.2, "idle peaked at {p}");
    }

    #[test]
    fn full_load_still_reaches_the_hot_end() {
        let p = peak_heat(1.0);
        assert!(p >= 0.8, "full load peaked at {p}");
    }

    #[test]
    fn heat_is_monotonic_in_load() {
        let tiles = tensix_tiles();
        for step in 0..100 {
            let t = step as f32 * 0.1;
            for tile in &tiles {
                let mut prev = f32::NEG_INFINITY;
                for i in 0..=10 {
                    let load = i as f32 / 10.0;
                    let h = tile_heat(load, tile, t);
                    assert!(
                        h >= prev,
                        "{:?} at {t}: {h} at load {load} < {prev}",
                        tile.die
                    );
                    prev = h;
                }
            }
        }
    }

    #[test]
    fn nan_load_gives_the_floor() {
        // A NaN load is treated as load 0: the quiet wave, never NaN.
        let tiles = tensix_tiles();
        for step in 0..100 {
            let t = step as f32 * 0.1;
            for tile in &tiles {
                let h = tile_heat(f32::NAN, tile, t);
                assert_eq!(h, tile_heat(0.0, tile, t), "{:?} at {t}", tile.die);
            }
        }
        assert!(peak_heat(f32::NAN) > 0.2);
    }

    #[test]
    fn non_tensix_tiles_have_no_wave() {
        let l = DieLayout::blackhole();
        for kind in [TileKind::Dram, TileKind::Eth] {
            let tile = l.tiles.iter().find(|t| t.kind == kind).unwrap();
            for step in 0..40 {
                assert_eq!(tile_heat(1.0, tile, step as f32 * 0.5), 0.0);
            }
        }
    }

    #[test]
    fn fit_returns_none_below_100_by_30() {
        assert!(fit(99, 42, 1).is_none());
        assert!(fit(150, 29, 1).is_none());
        assert!(fit(100, 30, 1).is_some());
    }

    #[test]
    fn fit_at_150_by_42_matches_the_mockup_scale() {
        // The mockup's 16 x 8 tile fitted the four quarter turns. Fitting
        // every spin angle as well (the diagonal of the board is longer than
        // its sides) takes it one even step down, to 14 x 7.
        let f = fit(150, 42, 1).unwrap();
        assert_eq!((f.iso.tw, f.iso.th, f.scale), (14, 7, 2));
    }

    /// The slim window of the bug report: 50 columns is 100 pixels, too narrow
    /// for the four pixel tile of a two-die board but not for a two pixel one.
    #[test]
    fn a_two_pixel_tile_fits_where_a_four_pixel_one_does_not() {
        let grid = board_grid(2);
        assert!(fit_pixels(100, 212, grid).is_none(), "4 px should not fit");
        let f = fit_pixels_min(100, 212, grid, SMALL_MIN_TW).expect("2 px fits");
        assert_eq!(f.iso.tw, 2);
        assert_eq!(f.virtual_px, None);
        // The ordinary fit is the same function with a floor of 4.
        assert_eq!(
            fit_pixels(300, 200, grid).map(|f| f.iso.tw),
            fit_pixels_min(300, 200, grid, FIT_MIN_TW).map(|f| f.iso.tw)
        );
    }

    #[test]
    fn the_last_resort_is_the_ordinary_fit_when_the_scene_fits() {
        let grid = board_grid(2);
        let f = fit_last_resort(100, 212, grid);
        assert_eq!(f.virtual_px, None, "nothing to clip at 100 x 212");
        assert_eq!(f.iso.tw, 2);
        // And where the four pixel tile fits it is chosen, as `fit_pixels` does.
        let big = fit_last_resort(300, 200, grid);
        assert_eq!(big.iso.tw, fit_pixels(300, 200, grid).unwrap().iso.tw);
        assert_eq!(big.virtual_px, None);
    }

    #[test]
    fn the_last_resort_clips_around_the_middle_of_the_scene() {
        let grid = board_grid(2);
        let (pw, ph) = (30, 20);
        let f = fit_last_resort(pw, ph, grid);
        assert_eq!(f.iso.tw, SMALL_MIN_TW);
        let (vw, vh) = f.virtual_px.expect("30 x 20 px cannot hold the scene");
        assert!(vw > pw && vh > ph, "{vw} x {vh}");
        // The whole picture is what a buffer of exactly its size shows. The
        // window is the middle of it: the window's origin is the picture's
        // moved by the floored half of the size difference.
        let whole = fit_last_resort(vw, vh, grid);
        assert_eq!(
            whole.virtual_px, None,
            "a buffer of the picture's size holds it"
        );
        assert_eq!(whole.iso.tw, f.iso.tw, "the same tile");
        let (dx, dy) = ((vw - pw).div_euclid(2), (vh - ph).div_euclid(2));
        assert_eq!((f.iso.ox, f.iso.oy), (whole.iso.ox - dx, whole.iso.oy - dy));
    }

    #[test]
    fn two_dies_get_a_smaller_tile_than_one() {
        let one = fit(150, 42, 1).unwrap();
        let two = fit(150, 42, 2).unwrap();
        assert!(two.iso.tw < one.iso.tw);
    }

    /// [`painted_bbox_for`] with the fit chosen for `cells`, at quarter turn `turn`.
    fn painted_bbox(
        chips: &[ChipInputs],
        cells: (usize, usize),
        turn: u8,
    ) -> (usize, usize, usize, usize) {
        let mut f = fit(cells.0, cells.1, chips.len()).unwrap();
        f.iso.quarter_turns = turn;
        painted_bbox_for(chips, cells, &f)
    }

    fn busy_chip() -> ChipInputs {
        let mut c = chip(1.0);
        c.gddr_heat = Some(1.0);
        c.eth_live = u64::MAX;
        c.pcie_in_bps = Some(40.0e9);
        c.pcie_out_bps = Some(40.0e9);
        c
    }

    #[test]
    fn two_die_board_fits_the_reference_buffer() {
        // Every quarter turn, one and two dies: the rotated footprint of the
        // non-square grid must stay inside the 300 x 168 buffer.
        for dies in [1usize, 2] {
            let chips: Vec<ChipInputs> = (0..dies).map(|_| busy_chip()).collect();
            for turn in 0..4 {
                let (x0, y0, x1, y1) = painted_bbox(&chips, (150, 42), turn);
                assert!(
                    x1 <= 300 && y1 <= 168,
                    "dies={dies} turn={turn}: {x0},{y0}..{x1},{y1}"
                );
                // Not vacuous: the scene fills most of the buffer.
                assert!(
                    x1 - x0 > 200 && y1 - y0 > 100,
                    "dies={dies} turn={turn}: {x0},{y0}..{x1},{y1}"
                );
            }
        }
    }

    #[test]
    fn the_scene_fits_the_smallest_terminal_at_every_turn() {
        for dies in [1usize, 2] {
            let chips: Vec<ChipInputs> = (0..dies).map(|_| busy_chip()).collect();
            for turn in 0..4 {
                let (_, _, x1, y1) = painted_bbox(&chips, (100, 30), turn);
                assert!(x1 <= 200 && y1 <= 120, "dies={dies} turn={turn}: {x1},{y1}");
            }
        }
    }

    #[test]
    fn no_packets_for_a_missing_or_non_finite_pcie_rate() {
        let mut base = chip(0.5);
        base.pcie_in_bps = None;
        base.pcie_out_bps = None;
        let want = render(&[base.clone()], 0, 2.0);
        for bad in [
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
            Some(500.0),
            Some(0.0),
        ] {
            let mut c = base.clone();
            c.pcie_in_bps = bad;
            c.pcie_out_bps = bad;
            assert_eq!(render(&[c], 0, 2.0).rgb, want.rgb, "{bad:?}");
        }
        // Control: a real rate does draw packets, so the comparison can fail.
        let mut c = base.clone();
        c.pcie_in_bps = Some(1.0e9);
        assert_ne!(render(&[c], 0, 2.0).rgb, want.rgb);
        let mut c = base;
        c.pcie_out_bps = Some(1.0e9);
        assert_ne!(render(&[c], 0, 2.0).rgb, want.rgb);
    }

    #[test]
    fn drawing_is_deterministic_for_a_given_time() {
        let c = busy_chip();
        assert_eq!(render(&[c.clone()], 1, 3.7).rgb, render(&[c], 1, 3.7).rgb);
    }

    #[test]
    fn harvested_columns_are_drawn_flat() {
        // Mask 0 harvests every Tensix column. The chip's load then changes
        // nothing on the die (the GDDR, Ethernet and PCIe inputs are held
        // fixed), so the two draws are identical at any time.
        let mut cold = chip(0.0);
        let mut hot = chip(1.0);
        cold.enabled_tensix_col = Some(0);
        hot.enabled_tensix_col = Some(0);
        for t in [0.0, 4.0, 9.0] {
            assert_eq!(
                render(&[cold.clone()], 0, t).rgb,
                render(&[hot.clone()], 0, t).rgb
            );
        }
        // Control: with no column harvested the same load change is visible.
        cold.enabled_tensix_col = Some(0x3fff);
        hot.enabled_tensix_col = Some(0x3fff);
        assert_ne!(render(&[cold], 0, 4.0).rgb, render(&[hot], 0, 4.0).rgb);
    }

    #[test]
    fn per_tile_flow_overrides_the_estimate() {
        let tiles = tensix_tiles();
        let hot = *tiles.iter().find(|t| t.die == (2, 5)).unwrap();
        let flat = *tiles.iter().find(|t| t.die == (7, 5)).unwrap();
        let mut c = chip(0.0);
        let mut flow = HashMap::new();
        flow.insert(hot.noc0, [1.0f32, 0.25]);
        c.tile_flow = Some(flow);
        // The value comes from the map: the larger NoC, 0.0 when absent.
        assert_eq!(tile_value(&c, &hot, 0.0), 1.0);
        assert_eq!(tile_value(&c, &flat, 0.0), 0.0);
        // And it is what the scene draws: the hot tile's top face is the hot
        // colour, a neighbour's is the cold tile colour.
        let f = fit(150, 42, 1).unwrap();
        let buf = render(&[c.clone()], 0, 1.0);
        let grid = (BOARD_COLS, BOARD_BAND);
        let s = f.iso.tw as f32 / 8.0;
        let up = s.round() as i32;
        let probe = |tile: &Tile, height: f32| {
            let (cx, cy) = f.iso.project(
                (tile.die.0 as usize + MARGIN_X) as f32,
                (tile.die.1 as usize + MARGIN_Y) as f32,
                grid,
            );
            buf.get(
                cx as usize,
                (cy - up - height.round() as i32 + f.iso.th / 2) as usize,
            )
        };
        let hs = s * 1.15;
        assert_eq!(probe(&hot, hs + 9.0 * hs), palette::GRAYSKULL.hot);
        assert_eq!(probe(&flat, hs), palette::GRAYSKULL.tile);
        // Without the flow the same load 0.0 chip draws only the quiet idle
        // wave, so the picture differs.
        c.tile_flow = None;
        let cold = render(&[c], 0, 1.0);
        assert_ne!(cold.rgb, buf.rgb);
    }

    #[test]
    fn has_per_tile_data_is_false_when_every_flow_is_none() {
        let a = chip(0.3);
        let mut b = chip(0.3);
        assert!(!has_per_tile_data(&[a.clone(), b.clone()]));
        assert!(!has_per_tile_data(&[]));
        b.tile_flow = Some(HashMap::new());
        assert!(has_per_tile_data(&[a, b]));
    }

    #[test]
    fn tile_value_is_zero_for_non_finite_inputs() {
        let tiles = tensix_tiles();
        let tile = *tiles.iter().find(|t| t.die == (2, 5)).unwrap();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            // The estimate: a bad load is no load.
            assert_eq!(tile_value(&chip(bad), &tile, 1.0), 0.0, "load {bad}");
            // Measured: a bad value on either NoC voids the tile, even when the
            // other NoC is fine (`f32::max` alone would return that one).
            for v in [[bad, 0.25], [0.25, bad], [bad, bad]] {
                let mut c = chip(0.5);
                c.tile_flow = Some(HashMap::from([(tile.noc0, v)]));
                assert_eq!(tile_value(&c, &tile, 1.0), 0.0, "flow {v:?}");
            }
        }
        // Control: finite inputs still give their value.
        let mut c = chip(0.5);
        c.tile_flow = Some(HashMap::from([(tile.noc0, [0.25f32, 0.5])]));
        assert_eq!(tile_value(&c, &tile, 1.0), 0.5);
        assert!(tile_value(&chip(1.0), &tile, 1.0) > 0.0);
    }

    #[test]
    fn blocks_detail_draws_a_group_as_one_block_lit_by_its_mean() {
        let layout = DieLayout::blackhole();
        // Die tiles (2,4) (3,4) (2,5) (3,5): one group of four live Tensix tiles.
        let group: Vec<Tile> = [(2u8, 4u8), (3, 4), (2, 5), (3, 5)]
            .iter()
            .map(|&d| *layout.tile_at(d).unwrap())
            .collect();
        assert!(group.iter().all(|t| t.kind == TileKind::Tensix));
        // Only one of the four is hot: the block is lit at the mean, 0.25.
        let mut c = chip(0.0);
        c.tile_flow = Some(HashMap::from([(group[0].noc0, [1.0f32, 0.0])]));
        let f = fit(150, 42, 1).unwrap();
        let grid = (BOARD_COLS, BOARD_BAND);
        let mut blocks = PixelBuf::new(300, 168);
        draw_board_scene(&mut blocks, &[c.clone()], &f, 1.0, Detail::Blocks(2));
        let mut full = PixelBuf::new(300, 168);
        draw_board_scene(&mut full, &[c], &f, 1.0, Detail::Full);
        assert_ne!(blocks.rgb, full.rgb);

        let s = f.iso.tw as f32 / 8.0;
        let up = s.round() as i32;
        let height = ((1.0 + 0.25 * 9.0) * s * 1.15).round() as i32;
        let (cx, cy) = f.iso.project(
            (2 + MARGIN_X) as f32 + 0.5,
            (4 + MARGIN_Y) as f32 + 0.5,
            grid,
        );
        let top = (cy - up - height + f.iso.th) as usize;
        // The middle of the block's top face is the mean colour ...
        assert_eq!(
            blocks.get(cx as usize, top),
            heat_rgb(&palette::GRAYSKULL, 0.25)
        );
        // ... where tile by tile there is the seam between four tiles, which
        // the hot tile's own colour does not fill.
        assert_ne!(
            full.get(cx as usize, top),
            heat_rgb(&palette::GRAYSKULL, 0.25)
        );
        // Blocks(1) is Full.
        let mut one = PixelBuf::new(300, 168);
        let mut c = chip(0.0);
        c.tile_flow = Some(HashMap::from([(group[0].noc0, [1.0f32, 0.0])]));
        draw_board_scene(&mut one, &[c], &f, 1.0, Detail::Blocks(1));
        assert_eq!(one.rgb, full.rgb);
    }

    #[test]
    fn grayskull_hot_is_pink_and_idle_tile_is_low_saturation() {
        let hot = palette::GRAYSKULL.hot;
        assert!(hot[0] > hot[2] && hot[2] > hot[1], "{hot:?}");
        let t = palette::GRAYSKULL.tile;
        let spread = t.iter().max().unwrap() - t.iter().min().unwrap();
        assert!(spread < 40, "{t:?}");
    }

    #[test]
    fn heat_ramp_never_goes_through_orange_or_green() {
        for i in 0..=20 {
            let c = heat_rgb(&palette::GRAYSKULL, i as f32 / 20.0);
            let (r, g, b) = (c[0] as i32, c[1] as i32, c[2] as i32);
            assert!(!(g > r && g > b), "step {i}: {c:?} is green");
            assert!(r - g <= 140 || b > g, "step {i}: {c:?} is orange");
        }
    }

    #[test]
    fn the_transparent_scene_leaves_its_corners_uncovered() {
        let buf = render(&[chip(1.0)], 0, 1.0);
        for (x, y) in [(0, 0), (299, 0), (0, 167), (299, 167)] {
            assert!(!buf.covered(x, y), "corner {x},{y}");
        }
        // The die interior is painted: the middle of the buffer is covered.
        assert!(buf.covered(150, 84));
        let covered = buf.cover.iter().filter(|&&c| c).count();
        assert!(covered > 0 && covered < buf.cover.len());
    }
}
