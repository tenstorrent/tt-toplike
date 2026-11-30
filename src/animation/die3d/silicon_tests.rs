// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Tenstorrent USA, Inc.

//! Dies other than Blackhole: Wormhole, and the unit grids the host backend's
//! CPU, GPU and neural engine are drawn as.
//!
//! The Blackhole picture itself is pinned by the tests that were here before
//! (`tests.rs`, `scene.rs`, `perf_tests.rs`); these check that the other
//! shapes reach the view, the scene inputs and the pixels.

use super::layout::{DieLayout, DieShape, TileKind};
use super::scene::{
    chip_inputs, draw_board_scene, fit, tile_value, ChipInputs, Detail, ESTIMATE_LABEL,
};
use super::test_backend::Fake;
use super::*;

const TDP: &str = "150";

/// One board's scene for `chips` at 120 x 40 cells, t = 1.3.
fn painted(chips: &[ChipInputs]) -> PixelBuf {
    let f = fit(120, 40, chips.len()).expect("120 x 40 fits a board");
    let mut buf = PixelBuf::new(240, 160);
    draw_board_scene(&mut buf, chips, &f, 1.3, Detail::Full);
    buf
}

fn footer(lines: &[Line<'static>]) -> String {
    let row = |l: &Line<'static>| {
        l.spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>()
    };
    lines[lines.len() - 2..]
        .iter()
        .map(row)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_wormhole_chip_is_drawn_as_its_own_die() {
    let b = Fake::boards(&["n150"], Some(TDP));
    let mut v = Die3dView::new(150, 42);
    v.update(&b, None, 0.0);
    assert_eq!(v.chips.len(), 1, "the Wormhole card is a drawn board");
    assert!(v.undrawn.is_empty());
    let wh = &v.chips[0][0];
    assert_eq!(wh.shape, DieShape::Wormhole);
    assert_eq!(wh.label, "WH0");
    // The scene is drawn, not the hint line.
    let lines = v.render(None, 0.0);
    assert_eq!(lines.len(), 42);
    // The die is not the Blackhole die: same inputs, another shape, other pixels.
    let mut as_bh = wh.clone();
    as_bh.shape = DieShape::Blackhole;
    assert_ne!(painted(&[wh.clone()]).rgb, painted(&[as_bh]).rgb);
}

#[test]
fn a_mixed_box_draws_both_architectures() {
    let b = Fake::boards(&["p150", "n150"], Some(TDP));
    let mut v = Die3dView::new(150, 42);
    v.update(&b, None, 0.0);
    let shapes: Vec<DieShape> = v.chips.iter().flatten().map(|c| c.shape).collect();
    assert_eq!(shapes, vec![DieShape::Blackhole, DieShape::Wormhole]);
    assert!(v.undrawn.is_empty());
}

#[test]
fn a_harvest_mask_flattens_columns_on_blackhole_only() {
    // The mask rule was measured on Blackhole. On a Wormhole die the same
    // mask must change nothing.
    let b = Fake::boards(&["n150"], Some(TDP));
    let d = &b.devices[0];
    let mut wh = chip_inputs(&b, d);
    wh.load = 0.8;
    let mut masked = wh.clone();
    masked.enabled_tensix_col = Some(0x3edf);
    wh.enabled_tensix_col = Some(0x3fff);
    assert_eq!(painted(&[wh.clone()]).rgb, painted(&[masked.clone()]).rgb);
    // The same pair on a Blackhole die does differ, so the comparison can fail.
    wh.shape = DieShape::Blackhole;
    masked.shape = DieShape::Blackhole;
    assert_ne!(painted(&[wh]).rgb, painted(&[masked]).rgb);
}

#[test]
fn a_host_cpu_is_a_unit_grid_with_one_measured_load_per_core() {
    let mut cores = vec![0.0f32; 14];
    cores[5] = 0.9;
    let b = Fake::host(&cores, None);
    let cpu = chip_inputs(&b, &b.devices[0]);
    // 14 cores, not the 16 of the 4 x 4 grid override.
    assert_eq!(cpu.shape, DieShape::Units { n: 14 });
    assert_eq!(cpu.label, "CPU0");
    assert_eq!(cpu.utilisation, Some(0.9 / 14.0));
    assert_eq!(cpu.load, 0.9 / 14.0);
    let flow = cpu.tile_flow.as_ref().expect("measured per core");
    assert_eq!(flow.len(), 14);
    // Every tile of core 5's pad reads 0.9; every other tile reads 0.
    let layout = DieLayout::of(cpu.shape);
    assert!(layout.tiles.iter().all(|t| t.kind == TileKind::Tensix));
    let mut hot = 0;
    for t in &layout.tiles {
        let want = if t.noc0 == (1, 1) { 0.9 } else { 0.0 };
        assert_eq!(tile_value(&cpu, t, 1.3), want, "{t:?}");
        hot += usize::from(want > 0.0);
    }
    assert_eq!(hot, 4, "core 5 is a 2 x 2 pad at grid (1, 1)");
}

#[test]
fn which_core_is_busy_changes_the_picture() {
    let scene = |busy: usize| {
        let mut cores = vec![0.0f32; 8];
        cores[busy] = 1.0;
        let b = Fake::host(&cores, None);
        painted(&[chip_inputs(&b, &b.devices[0])]).rgb
    };
    assert_ne!(scene(0), scene(7));
    assert_eq!(scene(3), scene(3));
}

#[test]
fn a_unit_grid_has_no_card_parts() {
    // GDDR heat, Ethernet links and PCIe traffic draw the card around a
    // Tenstorrent die. A CPU die has no card: the same readings change nothing.
    let b = Fake::host(&[0.2; 8], None);
    let cpu = chip_inputs(&b, &b.devices[0]);
    let mut dressed = cpu.clone();
    dressed.gddr_heat = Some(1.0);
    dressed.eth_live = 0xfff;
    dressed.eth_known = true;
    dressed.pcie_in_bps = Some(1.0e9);
    dressed.pcie_out_bps = Some(1.0e9);
    assert_eq!(painted(&[cpu.clone()]).rgb, painted(&[dressed.clone()]).rgb);
    // On a Blackhole die they do show, so the comparison can fail.
    let (mut a, mut c) = (cpu, dressed);
    a.shape = DieShape::Blackhole;
    c.shape = DieShape::Blackhole;
    a.tile_flow = None;
    c.tile_flow = None;
    assert_ne!(painted(&[a]).rgb, painted(&[c]).rgb);
}

#[test]
fn a_gpu_with_one_utilisation_figure_is_an_estimate_wave() {
    let b = Fake::host(&[0.1; 8], Some((20, 0.6)));
    let gpu = chip_inputs(&b, &b.devices[1]);
    assert_eq!(gpu.shape, DieShape::Units { n: 20 });
    assert_eq!(gpu.label, "GPU");
    assert_eq!(gpu.load, 0.6);
    assert!(gpu.tile_flow.is_none(), "one figure is not per-core data");
    // Utilisation drives the wave: a busier GPU is a different picture.
    let mut idle = gpu.clone();
    idle.load = 0.0;
    assert_ne!(painted(&[gpu]).rgb, painted(&[idle]).rgb);
}

#[test]
fn the_view_draws_a_host_and_keeps_its_measured_load() {
    let b = Fake::host(&[0.5; 8], Some((20, 0.25)));
    let mut v = Die3dView::new(150, 42);
    // Long enough for the power scale to be ready: it must not replace a
    // measured utilisation (the CPU reports a power figure, the GPU none).
    for tick in 0..120 {
        v.update(&b, None, tick as f64);
    }
    assert!(v.undrawn.is_empty());
    let chips: Vec<&ChipInputs> = v.chips.iter().flatten().collect();
    assert_eq!(chips.len(), 2);
    assert_eq!(chips[0].load, 0.5);
    assert_eq!(chips[1].load, 0.25);
    let lines = v.render(None, 120.0);
    assert_eq!(lines.len(), 42);
    // The GPU die is still an estimate, so the label stays.
    assert!(
        footer(&lines).contains(ESTIMATE_LABEL),
        "{}",
        footer(&lines)
    );
}

#[test]
fn a_host_with_only_measured_dies_drops_the_estimate_label() {
    let b = Fake::host(&[0.5; 8], None);
    let mut v = Die3dView::new(150, 42);
    v.update(&b, None, 0.0);
    let lines = v.render(None, 0.0);
    assert!(
        !footer(&lines).contains(ESTIMATE_LABEL),
        "{}",
        footer(&lines)
    );
}

#[test]
fn a_cpu_with_more_threads_than_tiles_averages_them_per_tile() {
    // 256 threads on 128 tiles: the first two threads share tile (0, 0).
    let mut cores = vec![0.0f32; 256];
    cores[0] = 1.0;
    let b = Fake::host(&cores, None);
    let cpu = chip_inputs(&b, &b.devices[0]);
    let flow = cpu.tile_flow.as_ref().unwrap();
    assert_eq!(flow.len(), 128);
    assert_eq!(flow[&(0, 0)], [0.5, 0.5]);
}
