// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Tenstorrent USA, Inc.

//! Die layouts: which kind of tile sits at each die coordinate, and the NoC0
//! coordinate it answers to.
//!
//! Every die is drawn in the same 17 x 12 slot of the board grid, the size of
//! a Blackhole die ([`SLOT_COLS`], [`SLOT_ROWS`]). The camera, the fit and the
//! flags are sized for that slot. A smaller die ([`DieShape::Wormhole`], or the
//! pads of [`DieShape::Units`]) sits in the middle of the slot and leaves the
//! rest of it empty, so no other part of the view has to know its size.
//!
//! Blackhole:
//!
//! The NoC is a folded torus. Tiles are placed on the die in an interleaved
//! order so the torus wrap-around wires stay physically short; die column `d`
//! therefore has NoC0 index `fold(d, n)`. The tile table itself is generated
//! from hardware by `scripts/gen_die_layout.py` (see `bh_layout_data.rs`).

use super::bh_layout_data::BH_TILES;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Columns of the slot every die is drawn in: the width of a Blackhole die.
pub const SLOT_COLS: usize = 17;
/// Rows of the slot every die is drawn in.
pub const SLOT_ROWS: usize = 12;

/// What a tile does. `Mgmt` groups ARC, PCIe, L2CPU and security tiles, which
/// the view draws the same way. `Tensix` is also the compute tile of a die
/// that has no Tensix cores: a CPU core, a GPU core or a neural engine core
/// on a [`DieShape::Units`] die is drawn as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileKind {
    Tensix,
    Dram,
    Eth,
    Mgmt,
}

impl TileKind {
    /// Decode the kind code written by `scripts/gen_die_layout.py`.
    fn from_code(code: u8) -> TileKind {
        match code {
            0 => TileKind::Tensix,
            1 => TileKind::Dram,
            2 => TileKind::Eth,
            _ => TileKind::Mgmt,
        }
    }
}

/// One tile: its physical (die) position, its NoC0 position, and its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    pub die: (u8, u8),
    pub noc0: (u8, u8),
    pub kind: TileKind,
}

/// The full tile grid of one die, in slot coordinates.
#[derive(Debug)]
pub struct DieLayout {
    /// Always [`SLOT_COLS`]: the slot's width, whatever the die's own.
    pub cols: usize,
    /// Always [`SLOT_ROWS`].
    pub rows: usize,
    pub tiles: Vec<Tile>,
    /// First and last slot column that holds a tile. The GDDR blocks stand
    /// two columns outside these.
    pub span_x: (u8, u8),
    /// Whether the board parts of a Tenstorrent card are drawn around the
    /// die: the GDDR blocks, the PCIe connector and the Ethernet cages.
    pub card_parts: bool,
    /// Compute units that share one pad (one `noc0`) on a
    /// [`DieShape::Units`] die: 1 unless the device has more units than the
    /// slot has tiles. Always 1 on the other shapes.
    pub group: usize,
}

/// Which die a chip is drawn as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DieShape {
    /// The measured Blackhole die (`bh_layout_data.rs`).
    Blackhole,
    /// The Wormhole NoC0 grid, 10 x 12.
    Wormhole,
    /// A device with no known floorplan: `n` equal compute units (CPU logical
    /// cores, GPU cores, neural engine cores) drawn as a grid of pads. The
    /// arrangement is invented; only the count is real.
    Units { n: u16 },
}

impl DieShape {
    /// The shape `device` is drawn as, or `None` when the view has no picture
    /// for it. A Tenstorrent chip goes by its architecture. Any other device
    /// is a unit grid when its backend gave it a `grid_override` (the host
    /// backend does, for a CPU socket, an Apple GPU and the neural engine);
    /// the unit count is then rows times columns until the backend reports
    /// the exact number (`TelemetryBackend::unit_loads`, see
    /// `scene::chip_inputs`).
    pub fn of(device: &crate::models::Device) -> Option<DieShape> {
        use crate::models::Architecture;
        match device.architecture {
            Architecture::Blackhole => Some(DieShape::Blackhole),
            Architecture::Wormhole => Some(DieShape::Wormhole),
            _ => device
                .grid_override
                .map(|(rows, cols)| rows.saturating_mul(cols))
                .filter(|&n| n > 0)
                .map(DieShape::units),
        }
    }

    /// A unit grid of `n` units (at least 1, at most `u16::MAX`).
    pub fn units(n: usize) -> DieShape {
        DieShape::Units {
            n: n.clamp(1, u16::MAX as usize) as u16,
        }
    }

    /// True for the two Tenstorrent dies.
    pub fn is_tenstorrent(self) -> bool {
        !matches!(self, DieShape::Units { .. })
    }
}

/// How `n` compute units are arranged in the slot: `cols` x `rows` pads of
/// `pad` x `pad` tiles, `gap` empty tiles between pads, `group` units per pad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitGrid {
    pub cols: usize,
    pub rows: usize,
    pub pad: usize,
    pub gap: usize,
    pub group: usize,
    /// Number of pads: `n` over `group`, rounded up.
    pub pads: usize,
}

impl UnitGrid {
    /// The arrangement for `n` units.
    ///
    /// Up to 204 units (17 x 12) get a pad each; above that each pad stands
    /// for `group` consecutive units, so a 256 thread CPU still fits. The
    /// pads form the squarest grid that fits the slot, each pad is as big as
    /// the slot allows up to 3 x 3 tiles, and pads are one empty tile apart
    /// whenever there is room, so few cores make a few large pads and many
    /// cores make a field of single tiles.
    pub fn for_units(n: usize) -> UnitGrid {
        let n = n.max(1);
        let group = n.div_ceil(SLOT_COLS * SLOT_ROWS);
        let pads = n.div_ceil(group);
        let mut cols = ((pads as f64).sqrt().ceil() as usize).max(1);
        let mut rows = pads.div_ceil(cols);
        while rows > SLOT_ROWS {
            cols += 1;
            rows = pads.div_ceil(cols);
        }
        let fits = |pad: usize, gap: usize| {
            cols * (pad + gap) - gap <= SLOT_COLS && rows * (pad + gap) - gap <= SLOT_ROWS
        };
        let (pad, gap) = (1..=3)
            .rev()
            .find(|&pad| fits(pad, 1))
            .map_or((1, 0), |pad| (pad, 1));
        UnitGrid {
            cols,
            rows,
            pad,
            gap,
            group,
            pads,
        }
    }
}

impl DieLayout {
    /// The Blackhole layout, built once from the generated `BH_TILES` table.
    /// The table is the union over several chips, so harvested tiles that are
    /// missing on one chip are still present here.
    pub fn blackhole() -> &'static DieLayout {
        static LAYOUT: OnceLock<DieLayout> = OnceLock::new();
        LAYOUT.get_or_init(|| {
            let tiles: Vec<Tile> = BH_TILES
                .iter()
                .map(|&(dx, dy, nx, ny, k)| Tile {
                    die: (dx, dy),
                    noc0: (nx, ny),
                    kind: TileKind::from_code(k),
                })
                .collect();
            let cols = tiles
                .iter()
                .map(|t| t.die.0 as usize + 1)
                .max()
                .unwrap_or(0);
            let rows = tiles
                .iter()
                .map(|t| t.die.1 as usize + 1)
                .max()
                .unwrap_or(0);
            debug_assert_eq!((cols, rows), (SLOT_COLS, SLOT_ROWS));
            DieLayout::in_slot(tiles, true, 1)
        })
    }

    /// A layout from tiles already in slot coordinates.
    fn in_slot(tiles: Vec<Tile>, card_parts: bool, group: usize) -> DieLayout {
        let x0 = tiles.iter().map(|t| t.die.0).min().unwrap_or(0);
        let x1 = tiles.iter().map(|t| t.die.0).max().unwrap_or(0);
        DieLayout {
            cols: SLOT_COLS,
            rows: SLOT_ROWS,
            tiles,
            span_x: (x0, x1),
            card_parts,
            group,
        }
    }

    /// The Wormhole layout: the 10 x 12 NoC0 grid in the middle of the slot
    /// (slot columns 3 to 12).
    ///
    /// Rows 0 and 6 are Ethernet, columns 0 and 5 hold the DRAM, ARC and PCIe
    /// tiles, and the other 80 tiles are Tensix: the same map the grid view's
    /// chip portrait uses (`ui::tui::chip_portrait::core_type_wh`). This is
    /// the NoC0 grid. It is not a measured physical placement like the
    /// Blackhole table, and columns 0 and 5 are all drawn as DRAM because the
    /// map does not tell their tiles apart.
    pub fn wormhole() -> &'static DieLayout {
        static LAYOUT: OnceLock<DieLayout> = OnceLock::new();
        LAYOUT.get_or_init(|| {
            const WH_COLS: u8 = 10;
            let x0 = (SLOT_COLS as u8 - WH_COLS) / 2;
            let tiles = (0..SLOT_ROWS as u8)
                .flat_map(|y| (0..WH_COLS).map(move |x| (x, y)))
                .map(|(x, y)| Tile {
                    die: (x0 + x, y),
                    noc0: (x, y),
                    kind: if y == 0 || y == 6 {
                        TileKind::Eth
                    } else if x == 0 || x == 5 {
                        TileKind::Dram
                    } else {
                        TileKind::Tensix
                    },
                })
                .collect();
            DieLayout::in_slot(tiles, true, 1)
        })
    }

    /// The layout of a unit grid of `n` units: the pads of
    /// [`UnitGrid::for_units`], centred in the slot. Every tile of a pad
    /// carries the pad's grid position as its `noc0`, so per-unit readings
    /// are keyed like per-tile ones (`ChipInputs::tile_flow`). No card parts
    /// are drawn around it.
    fn unit_grid(n: usize) -> DieLayout {
        let g = UnitGrid::for_units(n);
        let step = g.pad + g.gap;
        let (w, h) = (g.cols * step - g.gap, g.rows * step - g.gap);
        let (x0, y0) = ((SLOT_COLS - w) / 2, (SLOT_ROWS - h) / 2);
        let mut tiles = Vec::with_capacity(g.pads * g.pad * g.pad);
        for p in 0..g.pads {
            let (c, r) = (p % g.cols, p / g.cols);
            for dy in 0..g.pad {
                for dx in 0..g.pad {
                    tiles.push(Tile {
                        die: ((x0 + c * step + dx) as u8, (y0 + r * step + dy) as u8),
                        noc0: (c as u8, r as u8),
                        kind: TileKind::Tensix,
                    });
                }
            }
        }
        DieLayout::in_slot(tiles, false, g.group)
    }

    /// The layout for `shape`. Unit grids are built once per unit count and
    /// kept for the life of the process (a box has a handful of counts).
    pub fn of(shape: DieShape) -> &'static DieLayout {
        match shape {
            DieShape::Blackhole => DieLayout::blackhole(),
            DieShape::Wormhole => DieLayout::wormhole(),
            DieShape::Units { n } => {
                static GRIDS: OnceLock<Mutex<HashMap<u16, &'static DieLayout>>> = OnceLock::new();
                let mut grids = GRIDS
                    .get_or_init(|| Mutex::new(HashMap::new()))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                grids
                    .entry(n)
                    .or_insert_with(|| Box::leak(Box::new(DieLayout::unit_grid(n as usize))))
            }
        }
    }

    /// The tile at a die coordinate, if the table has one there.
    pub fn tile_at(&self, die: (u8, u8)) -> Option<&Tile> {
        self.tiles.iter().find(|t| t.die == die)
    }
}

/// NoC0 index of die index `d` on an axis of `n` tiles.
///
/// The die order interleaves the two ends of the torus: 0, 1, n-1, 2, n-2, ...
/// so die 0 is noc0 0, odd `d` is `(d + 1) / 2`, even `d > 0` is `n - d / 2`.
pub fn fold(d: usize, n: usize) -> usize {
    if d == 0 {
        0
    } else if d % 2 == 1 {
        (d + 1) / 2
    } else {
        n - d / 2
    }
}

/// Hop count between two NoC0 coordinates on a `cols` x `rows` torus
/// (toroidal Manhattan distance).
pub fn torus_hops(a: (u8, u8), b: (u8, u8), cols: usize, rows: usize) -> usize {
    let dx = (a.0 as isize - b.0 as isize).unsigned_abs();
    let dy = (a.1 as isize - b.1 as isize).unsigned_abs();
    dx.min(cols - dx) + dy.min(rows - dy)
}

/// Die columns harvested for an `enabled_tensix_col` mask, ascending.
///
/// Rule: die column = bit index + 1 for each CLEAR bit among the low 14 bits
/// (Tensix lives in die columns 1..=14). Measured on two chips only: mask
/// 0x3edf gave missing die columns [6, 9] and 0x3fdd gave [2, 6], which
/// exercises bits 1, 5 and 8. The other bits follow by assumption.
pub fn tensix_mask_to_die_cols(mask: u32) -> Vec<u8> {
    (0..14u8)
        .filter(|bit| mask & (1 << bit) == 0)
        .map(|bit| bit + 1)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_matches_the_interleave_for_17_columns() {
        let want = [0, 1, 16, 2, 15, 3, 14, 4, 13, 5, 12, 6, 11, 7, 10, 8, 9];
        for d in 0..17 {
            assert_eq!(fold(d, 17), want[d], "die column {d}");
        }
    }

    #[test]
    fn torus_hops_wraps_around() {
        assert_eq!(torus_hops((0, 0), (16, 0), 17, 12), 1);
    }

    #[test]
    fn blackhole_layout_is_17_by_12() {
        let l = DieLayout::blackhole();
        assert_eq!((l.cols, l.rows), (17, 12));
    }

    #[test]
    fn blackhole_layout_has_24_dram_and_13_eth_tiles() {
        // One chip has 12 Ethernet tiles; the two measured chips each lack a
        // different one, so their union holds 13. Die column 9 had none on
        // either chip and is not filled.
        let l = DieLayout::blackhole();
        let n = |k| l.tiles.iter().filter(|t| t.kind == k).count();
        assert_eq!(n(TileKind::Dram), 24);
        assert_eq!(n(TileKind::Eth), 13);
    }

    #[test]
    fn die_coordinates_are_unique() {
        let l = DieLayout::blackhole();
        let mut seen = std::collections::HashSet::new();
        for t in &l.tiles {
            assert!(seen.insert(t.die), "duplicate die coordinate {:?}", t.die);
        }
    }

    #[test]
    fn every_tile_noc0_equals_fold_of_its_die_coordinate() {
        let l = DieLayout::blackhole();
        for t in &l.tiles {
            assert_eq!(
                t.noc0.0 as usize,
                fold(t.die.0 as usize, l.cols),
                "x of {t:?}"
            );
            assert_eq!(
                t.noc0.1 as usize,
                fold(t.die.1 as usize, l.rows),
                "y of {t:?}"
            );
        }
    }

    #[test]
    fn harvest_mask_matches_the_missing_die_columns() {
        // Measured on board A (chips 0 and 1).
        assert_eq!(tensix_mask_to_die_cols(0x3edf), vec![6, 9]);
        assert_eq!(tensix_mask_to_die_cols(0x3fdd), vec![2, 6]);
    }

    #[test]
    fn harvest_hole_columns_are_filled_with_tensix() {
        // Die column 6 was harvested on both measured chips; the generator
        // fills it from its neighbours. It must have Tensix wherever column 5
        // and column 7 both do.
        let l = DieLayout::blackhole();
        let is_tensix = |x: u8, y: u8| {
            l.tile_at((x, y))
                .map_or(false, |t| t.kind == TileKind::Tensix)
        };
        let mut checked = 0;
        for y in 0..l.rows as u8 {
            if is_tensix(5, y) && is_tensix(7, y) {
                assert!(is_tensix(6, y), "no Tensix at die (6, {y})");
                checked += 1;
            }
        }
        assert!(checked > 0);
    }

    #[test]
    fn wormhole_layout_is_the_10_by_12_grid_centred_in_the_slot() {
        let l = DieLayout::wormhole();
        assert_eq!((l.cols, l.rows), (SLOT_COLS, SLOT_ROWS));
        assert_eq!(l.tiles.len(), 120);
        assert_eq!(l.span_x, (3, 12));
        let n = |k| l.tiles.iter().filter(|t| t.kind == k).count();
        assert_eq!(n(TileKind::Tensix), 80);
        assert_eq!(n(TileKind::Eth), 20);
        assert_eq!(n(TileKind::Dram), 20);
        assert!(l.card_parts);
    }

    #[test]
    fn a_unit_grid_fits_the_slot_at_every_count() {
        for n in [1, 2, 4, 8, 10, 14, 16, 20, 32, 64, 128, 204, 205, 256, 1024] {
            let l = DieLayout::of(DieShape::units(n));
            let g = UnitGrid::for_units(n);
            assert!(g.pads * g.group >= n, "{n}: {g:?}");
            assert!(g.pads <= SLOT_COLS * SLOT_ROWS, "{n}: {g:?}");
            assert_eq!(l.tiles.len(), g.pads * g.pad * g.pad, "{n}");
            assert_eq!(l.group, g.group);
            assert!(!l.card_parts);
            let mut seen = std::collections::HashSet::new();
            for t in &l.tiles {
                assert!((t.die.0 as usize) < SLOT_COLS, "{n}: {t:?}");
                assert!((t.die.1 as usize) < SLOT_ROWS, "{n}: {t:?}");
                assert!(seen.insert(t.die), "{n}: duplicate {t:?}");
            }
        }
    }

    #[test]
    fn few_units_get_large_pads_and_many_get_single_tiles() {
        // 14 cores: a 4 x 4 grid of 2 x 2 pads, one tile apart (11 x 11).
        let g = UnitGrid::for_units(14);
        assert_eq!((g.cols, g.rows, g.pad, g.gap, g.group), (4, 4, 2, 1, 1));
        // 4 cores: 2 x 2 pads of 3 x 3.
        assert_eq!(UnitGrid::for_units(4).pad, 3);
        // 128 threads: single tiles, no gaps.
        let g = UnitGrid::for_units(128);
        assert_eq!((g.pad, g.gap, g.group), (1, 0, 1));
        // 256 threads: two per tile.
        assert_eq!(UnitGrid::for_units(256).group, 2);
    }

    #[test]
    fn a_device_is_drawn_by_architecture_or_by_its_grid_override() {
        use crate::models::Device;
        let dev = |board: &str| Device::new(0, board.to_string(), "b".to_string(), "".into());
        assert_eq!(DieShape::of(&dev("p150a")), Some(DieShape::Blackhole));
        assert_eq!(DieShape::of(&dev("n150")), Some(DieShape::Wormhole));
        // Grayskull has no layout here.
        assert_eq!(DieShape::of(&dev("e75")), None);
        let mut cpu = dev("cpu-0");
        assert_eq!(DieShape::of(&cpu), None);
        cpu.grid_override = Some((4, 4));
        assert_eq!(DieShape::of(&cpu), Some(DieShape::Units { n: 16 }));
    }

    /// Saga sizes a host device's floor with its own copy of this
    /// arithmetic (`tt_toplike_saga::topology::unit_footprint`; that crate
    /// cannot depend on this one). The floor must have the footprint of the
    /// die drawn here.
    #[test]
    fn a_unit_floor_has_the_footprint_of_the_waffler_die() {
        for n in (1..=600).chain([1024, 4096, u16::MAX as usize]) {
            let g = UnitGrid::for_units(n);
            let step = g.pad + g.gap;
            let want = ((g.cols * step - g.gap) as u8, (g.rows * step - g.gap) as u8);
            assert_eq!(
                tt_toplike_saga::topology::unit_footprint(n as u64),
                want,
                "{n} units: {g:?}"
            );
            // And it is what the layout's tiles actually cover.
            let l = DieLayout::of(DieShape::units(n));
            let span = |f: fn(&Tile) -> u8| {
                let (lo, hi) = l
                    .tiles
                    .iter()
                    .map(f)
                    .fold((u8::MAX, 0), |(lo, hi), v| (lo.min(v), hi.max(v)));
                hi - lo + 1
            };
            let covered = (span(|t| t.die.0), span(|t| t.die.1));
            // The last row of pads may be short, so the width is exact and
            // the height is exact whenever the grid's last row has a pad.
            assert_eq!(covered.0, want.0, "{n}");
            assert_eq!(covered.1, want.1, "{n}");
        }
    }
}
