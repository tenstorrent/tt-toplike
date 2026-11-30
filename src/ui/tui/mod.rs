// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Tenstorrent USA, Inc.

//! Terminal User Interface module
//!
//! This module provides the TUI implementation using Ratatui.
//! It displays real-time telemetry data in a beautiful terminal interface.
//!
//! Supports two display modes:
//! - Normal mode: Traditional table view with real-time telemetry
//! - Visualization mode: Hardware-responsive starfield animation
//!
//! # The signal bus
//!
//! The TUI hosts the signal bus in this process ([`crate::bus::tui_bus`]),
//! memory only unless `--record DIR`/`--bus-dir DIR` is given (then it
//! records there, with `--bus-retain`), and serves it on `--bus-socket PATH`
//! when given. At start-up it tries the default socket path once with a
//! short timeout; when a `--headless` host answers there, the TUI attaches
//! to it and hosts no bus of its own (chip telemetry still comes from its
//! own backend). `--no-bus-attach` skips that probe; `--bus-attach PATH`
//! attaches to PATH or fails. `--replay` stays a `--headless` mode: run
//! `tt-toplike-tui --headless --replay PATH --bus-socket S` and then the TUI
//! with `--bus-attach S`.
//!
//! The bus is driven on the loop's data tick (the same pass that calls
//! `backend.update()`), never per render frame. Every display-mode change
//! publishes `ViewChanged` once (`view_name` gives the names). An attached
//! or replay bus is named in the status bar (`bus: <path>`, `bus: replay`);
//! a local bus adds nothing there. Views read the world with
//! [`crate::bus::tui_bus::TuiBus::read`].

pub mod bench;
pub use bench::BenchResult;
pub mod chip_portrait;
pub mod perf;
pub use perf::PerfMeter;
#[cfg(test)]
mod arcade_traffic;
pub(crate) mod proc_scan;
pub(crate) mod reset_status;
pub mod splash;
pub mod throttle;
pub use throttle::ThrottleState;
mod backdrop_bus;
mod grid_bus;
mod hivemind_bus;
mod hivemind_view;
pub(crate) mod inference_bus;
pub(crate) mod inference_panel;
pub(crate) mod saga_view;
mod saga_why;
mod viz_host;

use crate::animation::{
    ArcadeVisualization, DefragVis, HardwareStarfield, MemoryCastle, MemoryFlowVis, TrainView,
};
use crate::backend::{factory, BackendConfig, TelemetryBackend};
use crate::cli::{BackendType, Cli};
use crate::error::TTTopError;
use crate::ui::colors;
use crate::workload::train::{MockTrainRun, TrainMonitor};
use crate::workload::ProcRow;
// InferenceEngine + the /proc-based probes are only used on the Linux/TT path,
// so gate the import to match (keeps non-Linux builds warning-clean under -D warnings).
#[cfg(all(target_os = "linux", feature = "linux-procfs"))]
use crate::workload::{InferenceEngine, ProcessMonitor, ServingMetrics};
use crossterm::{
    event::{self, DisableFocusChange, EnableFocusChange, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
#[cfg(all(target_os = "linux", feature = "linux-procfs"))]
use libc;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame, Terminal,
};
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Pending kill confirmation state.
///
/// Cross-platform so the unified Insights render path can take a
/// `Option<&KillConfirmState>` without a `cfg` gate. It is only ever populated
/// by the Linux-gated kill key handlers; off-Linux it stays `None`, so the
/// kill dialog never appears.
#[derive(Debug, Clone)]
struct KillConfirmState {
    pid: i32,
    name: String,
    device_idx: usize,
}

/// UI display mode
#[derive(Debug, Clone, Copy, PartialEq)]
enum DisplayMode {
    /// Insights screen (human-readable inference per chip + process panel)
    Insights,
    /// Full-screen grid of chip portraits for all devices.
    Grid,
    /// Hardware-responsive starfield visualization
    Starfield,
    /// Memory Castle mode (architectural memory hierarchy visualization)
    MemoryCastle,
    /// Memory Flow Topology (full-screen DRAM motion visualization)
    MemoryFlow,
    /// Arcade mode (the views as panels of one screen, laid out by `[arcade]`)
    Arcade,
    /// Defrag view — model-loading visualization (inspired by disk defragmenters)
    Defrag,
    /// Dedicated full-screen Inference Server Monitor — entered via `i`/`I`
    /// only (deliberately excluded from the `v`-cycle rotation, see the `v`
    /// key handler below). Supersedes the old `[i]` overlay strip that used
    /// to live inside the Insights screen.
    InferenceMonitor,
    /// HivemindSweeper — opt-in passive activity sniffer board + feed.
    /// Entered via `~` only (like `InferenceMonitor`, excluded from the
    /// `v`-cycle rotation): `~` toggles in (remembering `prev_mode`) and
    /// back out again, Esc also backs out to `prev_mode`. Both exit paths
    /// stop the engine's collector threads — see the `~` and Esc handlers.
    HivemindSweeper,
    /// Training view — a live tt-train run. Entered via `t` only
    /// (deliberately excluded from the `v`-cycle rotation, like
    /// `InferenceMonitor` and `HivemindSweeper`); `t` toggles back out to
    /// `prev_mode`, as does Esc.
    Training,
    /// Die 3D view — isometric Blackhole boards drawn from live telemetry.
    /// Entered via `3` only (excluded from the `v`-cycle rotation and from
    /// `--rotate`, like `Training`); `3` toggles back out to `prev_mode`, as
    /// does Esc (to `Insights` when that is Die3d itself; see `back_target`).
    /// While active it also takes `[ ] m c C B T X W H L` (see
    /// `die3d_key_for`).
    Die3d,
    /// Saga: a party of heroes, one per chip's floor, questing through a
    /// dungeon the machine's signals build (`saga_view`). Entered with `S`
    /// only (`saga_view::ENTRY_KEY`; excluded from the `v` cycle, and not in
    /// `--rotate` yet);
    /// `S` toggles back out to `prev_mode`, as does Esc. While active it
    /// also takes `y` for "why", `[` `]` for the party's focus and `z` for
    /// zoom (see `saga_key_for`).
    Saga,
    /// A plugin view (`crate::viz`), by its registry handle. Everything a
    /// plugin needs (render, cycle, legend, help) lives in `viz_host`; each
    /// arm here is a one-line call into it. Reached with `v` after Die 3D,
    /// `/mode <id>`, `/viz <id>` or `--viz <id>`; Esc leaves to `prev_mode`.
    Plugin(crate::viz::VizHandle),
}

/// Every mode, for tests that must cover each one.
#[cfg(test)]
const ALL_DISPLAY_MODES: [DisplayMode; 12] = [
    DisplayMode::Insights,
    DisplayMode::Grid,
    DisplayMode::Starfield,
    DisplayMode::MemoryCastle,
    DisplayMode::MemoryFlow,
    DisplayMode::Arcade,
    DisplayMode::Defrag,
    DisplayMode::InferenceMonitor,
    DisplayMode::HivemindSweeper,
    DisplayMode::Training,
    DisplayMode::Die3d,
    DisplayMode::Saga,
];

/// The `v` rotation. `HivemindSweeper`, `Training` and `Saga` are entry-key-only
/// modes and are never cycled into; a `v` pressed while one of them is active
/// leaves to `Insights`. Die 3D is the last stop before the cycle wraps.
fn next_display_mode(m: DisplayMode) -> DisplayMode {
    match m {
        DisplayMode::Insights | DisplayMode::Grid => DisplayMode::MemoryFlow,
        DisplayMode::MemoryFlow => DisplayMode::Starfield,
        DisplayMode::Starfield => DisplayMode::MemoryCastle,
        DisplayMode::MemoryCastle => DisplayMode::Arcade,
        DisplayMode::Arcade => DisplayMode::Defrag,
        // Defrag and the Inference Server Monitor round out the rotation
        // just before it wraps back to Insights, so both are reachable by
        // cycling with `v` (the monitor is also still a direct toggle via
        // `i`).
        DisplayMode::Defrag => DisplayMode::InferenceMonitor,
        DisplayMode::InferenceMonitor => DisplayMode::Die3d,
        // HivemindSweeper and Training are deliberately excluded from the
        // `v`-cycle rotation (only reachable via `~`/`t`), but `v` is a
        // global hotkey, so pressing it while either happens to be active
        // still needs to leave cleanly.
        DisplayMode::HivemindSweeper => DisplayMode::Insights,
        DisplayMode::Training => DisplayMode::Insights,
        // Die3d ends the cycle (it is also entered directly with `3`).
        DisplayMode::Die3d => DisplayMode::Insights,
        // Saga too, with `S`.
        DisplayMode::Saga => DisplayMode::Insights,
        // Plugins follow Die 3D in the cycle; `viz_host::next_mode_in`
        // decides that. This table alone, with no plugin list, leaves.
        DisplayMode::Plugin(_) => DisplayMode::Insights,
    }
}

/// Rows at the bottom of the terminal that the global status bar draws over.
/// Views that draw their own footer are sized to the terminal minus this.
const STATUS_BAR_ROWS: usize = 1;

/// Where Esc (or the entry key pressed again) leaves `mode` for: the saved
/// `prev_mode`, unless that is `mode` itself, and then `Insights`.
///
/// `prev_mode` can equal the mode on show after a detour: in Die 3D, `i`
/// opens the inference monitor and saves Die3d as the previous mode, and Esc
/// from the monitor goes back to Die 3D with that saved mode unchanged.
/// Going "back" to Die3d from Die3d would leave nothing, so the key would
/// do nothing while the footer says `3 leave`.
fn back_target(mode: DisplayMode, prev_mode: DisplayMode) -> DisplayMode {
    if prev_mode == mode {
        DisplayMode::Insights
    } else {
        prev_mode
    }
}

/// The Die 3D view's area for a terminal of `width` x `height` cells, and
/// the rows kept for the global status bar: (columns, rows, reserved rows).
/// The scene is drawn above the status bar, so the view gets one row less
/// than the terminal.
fn die3d_area(width: u16, height: u16) -> (usize, usize, usize) {
    (
        width as usize,
        (height as usize).saturating_sub(STATUS_BAR_ROWS),
        STATUS_BAR_ROWS,
    )
}

/// A full Die 3D view with the app's canvas background (black unless
/// `TT_TOPLIKE_TRANSPARENT` is set). Every place the app makes one goes through
/// here, so the views agree with the rest of the screen.
fn new_die3d_view(cols: usize, rows: usize, reserved: usize) -> crate::animation::Die3dView {
    crate::animation::Die3dView::with_reserved_rows(cols, rows, reserved)
        .with_transparent(colors::canvas_transparent())
        .with_theme(colors::current_theme())
        // The cell style follows the hardware (`/cells` changes it). The
        // Insights inset below keeps braille: it only fits a board that way.
        .with_cell_mode(crate::animation::die3d::cellmode::CellMode::Auto)
}

/// The Insights inset, with the same background rule as [`new_die3d_view`].
fn new_inset_view(cols: usize, rows: usize) -> crate::animation::Die3dView {
    crate::animation::Die3dView::inset(cols, rows)
        .with_transparent(colors::canvas_transparent())
        .with_theme(colors::current_theme())
}

/// On a terminal resize, resize the Die 3D view in place when it is open.
/// It keeps its switches, history, load calibration, clouds and camera; only
/// its size and its size-dependent caches change (`Die3dView::resize`). With
/// no view open there is nothing to do: the next entry makes one at the
/// size of the moment.
fn resize_die3d(die3d: &mut Option<crate::animation::Die3dView>, width: u16, height: u16) {
    if let Some(view) = die3d.as_mut() {
        let (cols, rows, reserved) = die3d_area(width, height);
        view.resize(cols, rows, reserved);
    }
}

/// The mode a `3` press leads to, and the `prev_mode` to keep: entering
/// remembers where we came from, leaving goes back to it (to `Insights` when
/// the saved mode is Die3d itself; see `back_target`). Pulled out of the key
/// handler so the toggle can be tested without a terminal.
fn die3d_toggle(mode: DisplayMode, prev_mode: DisplayMode) -> (DisplayMode, DisplayMode) {
    if mode == DisplayMode::Die3d {
        let back = back_target(mode, prev_mode);
        (back, back)
    } else {
        (DisplayMode::Die3d, mode)
    }
}

/// The mode an `S` press (`saga_view::ENTRY_KEY`) leads to, and the
/// `prev_mode` to keep: the same toggle as [`die3d_toggle`], for Saga.
fn saga_toggle(mode: DisplayMode, prev_mode: DisplayMode) -> (DisplayMode, DisplayMode) {
    if mode == DisplayMode::Saga {
        let back = back_target(mode, prev_mode);
        (back, back)
    } else {
        (DisplayMode::Saga, mode)
    }
}

/// Whether `c` is a Saga key in `mode`: `y` (`saga_view::WHY_KEY`, which
/// shows each chronicle line's cause), `[` and `]` (move the party view's
/// focus) and `z` (zoom), and only in Saga. Elsewhere they keep their
/// meaning (Insights confirms a kill with `y`, Die 3D changes boards with
/// `[` and `]`). The handler checks this before its general character
/// arms.
fn saga_key_for(mode: DisplayMode, c: char) -> bool {
    mode == DisplayMode::Saga
        && [
            saga_view::WHY_KEY,
            saga_view::PREV_FLOOR_KEY,
            saga_view::NEXT_FLOOR_KEY,
            saga_view::ZOOM_KEY,
        ]
        .contains(&c)
}

/// The party view's focus after `[` (`next` false) or `]` (`next` true) in
/// a world of `floors` floors: one floor back or on, wrapping at the ends.
/// A focus left past the last floor by a smaller world starts from the
/// last floor.
fn saga_focus_step(focus: usize, floors: usize, next: bool) -> usize {
    let floors = floors.max(1);
    let focus = focus.min(floors - 1);
    if next {
        (focus + 1) % floors
    } else {
        (focus + floors - 1) % floors
    }
}

/// The Die 3D key `c` stands for in `mode`, if the view takes it. Outside
/// `Die3d` it is always `None`, so these letters keep their meaning (or lack
/// of one) everywhere else. The handler checks this before its general
/// character arms.
fn die3d_key_for(mode: DisplayMode, c: char) -> Option<crate::animation::die3d::Die3dKey> {
    if mode == DisplayMode::Die3d {
        crate::animation::die3d::key_to_die3d(c)
    } else {
        None
    }
}

/// The arcade layout step `c` stands for in `mode`: `}` next and `{`
/// previous in Arcade, `None` anywhere else and for any other key.
fn arcade_step_for(mode: DisplayMode, c: char) -> Option<crate::animation::arcade_presets::Step> {
    if mode == DisplayMode::Arcade {
        crate::animation::arcade_presets::step_for(c)
    } else {
        None
    }
}

/// What asks the arcade to change its layout: the `{` or `}` key, or the
/// argument of an `/arcade` command.
#[derive(Debug, Clone, Copy)]
enum ArcadeInput<'a> {
    Key(char),
    Command(&'a str),
}

/// The arcade's state that `{`, `}` and `/arcade` change, as `run_app`
/// holds it.
struct ArcadeSwitch<'a> {
    arcade: &'a mut Option<ArcadeVisualization>,
    config: &'a mut crate::animation::arcade_layout::ArcadeConfig,
    cycle: &'a mut crate::animation::arcade_presets::LayoutCycle,
}

/// The body of the `{` `}` key arm and of `/arcade`: step or select the
/// layout, and lay the arcade out again. Returns the
/// status-line message and whether it is an error, or `None` for a key
/// that is not a layout key in `mode`.
///
/// After a relayout the new arcade gets one update from the state it
/// carried over (services, training run, devices) before it is drawn, as
/// a resize builds and updates in one tick. Without it, the first frame
/// after a switch shows "no Tenstorrent device found" and "0 of 0 models"
/// in the new panels.
fn arcade_switch(
    input: ArcadeInput<'_>,
    mode: DisplayMode,
    s: ArcadeSwitch<'_>,
    backend: &dyn TelemetryBackend,
) -> Option<(String, bool)> {
    use crate::animation::arcade_presets as presets;
    let (message, error, relayout) = match input {
        ArcadeInput::Key(c) => {
            let step = arcade_step_for(mode, c)?;
            (presets::step_status(s.cycle, step), false, true)
        }
        ArcadeInput::Command(arg) => {
            let r = presets::command(arg, s.cycle);
            (r.message, r.error, r.relayout)
        }
    };
    if relayout {
        s.config.rows = s.cycle.current().rows.clone();
        let config = &*s.config;
        *s.arcade = s.arcade.take().map(|a| {
            let (w, h) = (a.width(), a.height());
            a.relayout(w, h, config, backend)
        });
    }
    if let (true, Some(a)) = (relayout, s.arcade.as_mut()) {
        a.update(backend);
    }
    Some((message, error))
}

/// How long an informational message that belongs to a view stays on the
/// status line, in seconds of animation time.
const VIEW_MESSAGE_SECS: f64 = 4.0;

/// A status-line message that belongs to one view: a layout switch, the
/// the `w` key, a `/backdrop` or `/arcade` reply. It goes
/// away when that view is left, and an informational one after
/// [`VIEW_MESSAGE_SECS`]. A global message (rotation, config problems,
/// `/mode` errors) has no `ViewMessage` and stays as before.
#[derive(Debug, Clone, PartialEq)]
struct ViewMessage {
    /// The message's text, to tell whether `cmd_message` still holds it.
    text: String,
    view: DisplayMode,
    /// The animation time it was shown at.
    at_s: f64,
}

impl ViewMessage {
    /// Tag the message now in `msg` as belonging to `view`.
    fn tag(msg: &Option<(String, bool)>, view: DisplayMode, now_s: f64) -> Option<ViewMessage> {
        msg.as_ref().map(|(text, _)| ViewMessage {
            text: text.clone(),
            view,
            at_s: now_s,
        })
    }
}

/// Clear `msg` when it belongs to a view (`tag`) and that view is no
/// longer `mode`, or when it is informational and older than
/// [`VIEW_MESSAGE_SECS`] of animation time. An error stays until the next
/// command. A message the tag does not describe (another message has
/// replaced it) is left alone and the tag dropped. Called every loop turn,
/// at the mode-transition choke point.
fn tidy_view_message(
    msg: &mut Option<(String, bool)>,
    tag: &mut Option<ViewMessage>,
    mode: DisplayMode,
    now_s: f64,
) {
    let Some(t) = tag.as_ref() else {
        return;
    };
    match msg.as_ref() {
        Some((text, error)) if *text == t.text => {
            let left = t.view != mode;
            let old = !*error && now_s - t.at_s >= VIEW_MESSAGE_SECS;
            if left || old {
                *msg = None;
                *tag = None;
            }
        }
        _ => *tag = None,
    }
}

/// The Die 3D pan key `code` stands for in `mode`: an arrow key in the Die 3D
/// view, `None` anywhere else so the arrows keep their other uses.
fn die3d_pan_for(mode: DisplayMode, code: KeyCode) -> Option<crate::animation::die3d::Die3dKey> {
    use crate::animation::die3d::Die3dKey;
    if mode != DisplayMode::Die3d {
        return None;
    }
    match code {
        KeyCode::Left => Some(Die3dKey::PanLeft),
        KeyCode::Right => Some(Die3dKey::PanRight),
        KeyCode::Up => Some(Die3dKey::PanUp),
        KeyCode::Down => Some(Die3dKey::PanDown),
        _ => None,
    }
}

/// The stable lowercase name a mode is published under in `ViewChanged`.
fn view_name(mode: DisplayMode) -> &'static str {
    match mode {
        DisplayMode::Insights => "insights",
        DisplayMode::Grid => "grid",
        DisplayMode::Starfield => "starfield",
        DisplayMode::MemoryCastle => "castle",
        DisplayMode::MemoryFlow => "flow",
        DisplayMode::Arcade => "arcade",
        DisplayMode::Defrag => "defrag",
        DisplayMode::InferenceMonitor => "inference",
        DisplayMode::HivemindSweeper => "hivemind",
        DisplayMode::Training => "training",
        DisplayMode::Die3d => "die3d",
        DisplayMode::Saga => "saga",
        // Every plugin view publishes as "plugin" (no backdrop takes it).
        DisplayMode::Plugin(_) => "plugin",
    }
}

/// The status-bar hint for the bus: shown only when the bus is not this
/// process's own live bus (attached to a headless host, or a replay), so a
/// default run's status bar is unchanged. Borrows the label the bus keeps
/// (rebuilt only when it changes), so a frame allocates nothing.
fn bus_status_hint(bus: &crate::bus::tui_bus::TuiBus) -> Option<&str> {
    let label = bus.bus_label_str();
    (label != "bus: local").then_some(label)
}

/// Name shown in the global status bar for a mode that adds a hint there.
/// `Die3d` and `Saga` do (the status bar shows `3 leave` or `S leave` next
/// to the view's name); every other mode has none.
fn statusbar_mode_name(mode: DisplayMode) -> &'static str {
    match mode {
        DisplayMode::Die3d => crate::animation::DIE3D_DISPLAY_NAME,
        DisplayMode::Saga => saga_view::DISPLAY_NAME,
        _ => "",
    }
}

/// True when moving from `prev` to `next` leaves the Die 3D view. The loop's
/// mode-transition choke point drops the view on this, so every exit (`3`,
/// Esc, `v`, `g`, `i`, the rotation, `/mode`) starts the next entry afresh.
fn leaves_die3d(prev: DisplayMode, next: DisplayMode) -> bool {
    prev == DisplayMode::Die3d && next != DisplayMode::Die3d
}

/// True when moving from `prev` to `next` leaves the Insights screen. The
/// mode-transition choke point drops the Die 3D inset on this, so each return
/// to Insights starts a fresh inset.
fn leaves_insights(prev: DisplayMode, next: DisplayMode) -> bool {
    prev == DisplayMode::Insights && next != DisplayMode::Insights
}

/// True when the Die 3D scene has a die to draw for any device: a Blackhole
/// or Wormhole chip, or a host device with a unit grid (see
/// `Die3dView::draws`). Without one the inset has nothing to show, so none
/// is made.
fn has_drawable_chip(devices: &[crate::models::Device]) -> bool {
    devices.iter().any(crate::animation::Die3dView::draws)
}

/// Resize the Insights inset in place to `rect`, when it exists and the rect
/// differs from its size. It keeps its camera, load calibration and history
/// (`Die3dView::resize`). With no rect (the terminal is below the inset's
/// threshold) the view is hidden and kept, so a drag-resize that dips below
/// the threshold and back does not lose its state. Only the board waiting to
/// become the busiest is forgotten, so it cannot take over on the first frame
/// that shows again.
fn resize_inset(inset: &mut Option<crate::animation::Die3dView>, rect: Option<Rect>) {
    let Some(view) = inset.as_mut() else {
        return;
    };
    match rect {
        Some(rect) => {
            if view.size() != (rect.width as usize, rect.height as usize) {
                view.resize(rect.width as usize, rect.height as usize, 0);
            }
        }
        None => view.clear_pending_board(),
    }
}

/// Bring the Insights inset in line with where it would go now, and say
/// whether it should be updated this tick.
///
/// - No Blackhole chip: the view is dropped and nothing is updated.
/// - No rect (too small): the view is kept but hidden; not updated. Its
///   pending busiest-board candidate is cleared.
/// - A rect: the view is made if missing, resized if the rect changed, and
///   updated.
fn sync_inset(
    inset: &mut Option<crate::animation::Die3dView>,
    rect: Option<Rect>,
    blackhole: bool,
) -> bool {
    if !blackhole {
        *inset = None;
        return false;
    }
    let Some(rect) = rect else {
        resize_inset(inset, None);
        return false;
    };
    if inset.is_none() {
        *inset = Some(new_inset_view(rect.width as usize, rect.height as usize));
    }
    resize_inset(inset, Some(rect));
    true
}

/// The inset's rect on a terminal of `width` x `height` showing `devices`
/// (zoomed to the page at `fleet_zoom_start`, if any).
fn inset_rect_for(
    width: u16,
    height: u16,
    devices: &[crate::models::Device],
    fleet_zoom_start: Option<usize>,
) -> Option<Rect> {
    insights_inset_rect(
        Rect::new(0, 0, width, height),
        insights_panel_devices(devices, fleet_zoom_start),
    )
}

/// How long `--rotate`/`R` dwells on a view before advancing.
const ROTATE_LINGER: Duration = Duration::from_secs(30);
/// Arcade packs three visualizations into one screen, so it gets longer.
const ROTATE_LINGER_ARCADE: Duration = Duration::from_secs(45);
/// Training and the Inference Monitor are *about* a workload, and the rotation
/// skips them while there is none (`rotation_visits`). This is for the case
/// that is left: a run or server that ends while the view is on screen leaves
/// a near-empty screen, so the rotation glances at it and moves on.
const ROTATE_LINGER_IDLE: Duration = Duration::from_secs(10);

/// The unattended rotation (`--rotate`, or `R` in-app).
///
/// Unlike the `v` cycle this deliberately includes the entry-key-only views
/// (`i`, `~`, `t`, `3`) — the whole point is to surface everything, including the
/// screens a passer-by would never know to press a key for.
///
/// `Grid` is the one deliberate omission. It is not a distinct view but an
/// alternate layout of the *same* chip portraits Insights already draws, so
/// rotating through both shows the same data twice in a row. `next_display_mode`
/// takes the same position — it treats `Insights | Grid` as one stop and never
/// cycles into Grid either; `g` is how you ask for that layout.
const ROTATION: &[DisplayMode] = &[
    DisplayMode::Insights,
    DisplayMode::MemoryFlow,
    DisplayMode::Starfield,
    DisplayMode::MemoryCastle,
    DisplayMode::Arcade,
    DisplayMode::Die3d,
    DisplayMode::Defrag,
    DisplayMode::InferenceMonitor,
    DisplayMode::HivemindSweeper,
    DisplayMode::Training,
];

/// The next view in the unattended rotation.
///
/// A mode that somehow isn't in `ROTATION` restarts it rather than getting
/// stuck, so the rotation can never wedge on an unlisted view.
fn next_rotation_mode(m: DisplayMode) -> DisplayMode {
    match ROTATION.iter().position(|&x| x == m) {
        Some(i) => ROTATION[(i + 1) % ROTATION.len()],
        None => ROTATION[0],
    }
}

/// How often the rotation looks at the workload views it is not on.
const ROTATE_PROBE_EVERY: Duration = Duration::from_secs(3);

/// Whether the rotation stops at `mode`. Training and the Inference Monitor are
/// about a workload, so they are visited only while one exists: a model
/// starting or serving, or a training run. Die 3D is visited only when the
/// box has a device it draws (`die3d`, from `has_drawable_chip`); on any
/// other box it would show a hint line. Every other view draws live telemetry and is always
/// visited.
fn rotation_visits(mode: DisplayMode, training: bool, inference: bool, die3d: bool) -> bool {
    match mode {
        DisplayMode::Training => training,
        DisplayMode::InferenceMonitor => inference,
        DisplayMode::Die3d => die3d,
        _ => true,
    }
}

/// The next view in the rotation that [`rotation_visits`] accepts. Insights is
/// always accepted, so this ends within one lap. A view that is not in
/// `ROTATION` starts the rotation again, as `next_rotation_mode` does.
fn next_rotation_mode_for(
    m: DisplayMode,
    training: bool,
    inference: bool,
    die3d: bool,
) -> DisplayMode {
    let mut next = next_rotation_mode(m);
    for _ in 0..ROTATION.len() {
        if rotation_visits(next, training, inference, die3d) {
            return next;
        }
        next = next_rotation_mode(next);
    }
    // Unreachable while Insights is in ROTATION and always visited; the first
    // view is a safe place to land if that ever changes.
    ROTATION[0]
}

/// What the rotation knows about the workload views, refreshed while it is on
/// another view. The views' own flags (`train_active`, `inference_active`) are
/// only kept while their view is on screen, which is too late to decide
/// whether to go there.
///
/// Training comes from the background scan worker (`note_trainer`), whose
/// `/proc` walk stays off the render thread, and from a look at the bus's
/// world every [`ROTATE_PROBE_EVERY`] for a training run (an attached host's
/// trainer, which the local scan cannot see). Inference is a cheap read of the
/// background monitor's snapshot (or the attached host's models), taken at the
/// same probe.
#[derive(Debug, Default)]
struct RotationActivity {
    /// A trainer found by the local scan.
    training: bool,
    /// A training run in the bus's world (`train_bus::run_on_bus`), as of the
    /// last probe. An attached TUI's local scan finds nothing on a headless
    /// host, so this is how the rotation learns of the host's run.
    training_on_bus: bool,
    inference: bool,
    probed: Option<Instant>,
}

impl RotationActivity {
    /// Whether it is time to look at inference again (the first time,
    /// immediately).
    fn due(&self) -> bool {
        self.probed
            .map_or(true, |t| t.elapsed() >= ROTATE_PROBE_EVERY)
    }

    /// The scan worker's trainer search: a trainer found means training is
    /// going, a search that found none means it is not, and a scan that did not
    /// search (`None`) says nothing.
    fn note_trainer(&mut self, found: &Option<Option<crate::workload::train::TrainProcess>>) {
        if let Some(result) = found {
            self.training = result.is_some();
        }
    }

    /// The probe taken every [`ROTATE_PROBE_EVERY`]: whether the bus's
    /// `world` holds a training run, and, unless the Inference Monitor is on
    /// screen (it keeps its own flag), whether anything serves (`inference`,
    /// asked only then).
    fn probe(
        &mut self,
        mode: DisplayMode,
        world: &dyn tt_toplike_bus::WorldRead,
        inference: impl FnOnce() -> bool,
    ) {
        self.probed = Some(Instant::now());
        if mode != DisplayMode::InferenceMonitor {
            self.inference = inference();
        }
        self.training_on_bus = crate::animation::train_bus::run_on_bus(world);
    }

    /// Whether Training is worth a visit: a local trainer, or a run on the bus.
    fn wants_training(&self) -> bool {
        self.training || self.training_on_bus
    }
}

/// Whether the background scan should look for a trainer: Arcade follows a run
/// (not under mock or remote, which build their lanes elsewhere), and so does
/// the rotation, to know whether Training is worth a visit (not under mock,
/// whose synthetic run always counts).
fn scan_wants_trainer(mode: DisplayMode, rotating: bool, backend_type: BackendType) -> bool {
    let arcade = mode == DisplayMode::Arcade
        && backend_type != BackendType::Mock
        && backend_type != BackendType::Remote;
    arcade || (rotating && backend_type != BackendType::Mock)
}

/// Whether any service is starting or running: a row whose phase is not `Down`.
/// A `Down` service (the container is there but its process or readiness is
/// gone) is not a workload to look at, so a dead server does not earn the
/// Inference Monitor a visit.
fn inference_rows_active(rows: &[crate::workload::inference_server::ServiceState]) -> bool {
    use crate::workload::inference_server::Phase;
    rows.iter().any(|s| s.phase != Phase::Down)
}

/// Whether anything is starting or serving a model, read without leaving the
/// current view: the background monitor's snapshot (a cheap read), the remote
/// box's rows, or the mock roster. Linux only, as the monitor is: elsewhere
/// there is nothing to look at, and the rotation treats it as idle.
#[cfg(target_os = "linux")]
fn peek_inference_active(
    backend: &dyn crate::backend::TelemetryBackend,
    backend_type: BackendType,
    monitor: &crate::workload::InferenceServerMonitor,
    mock_started: Instant,
) -> bool {
    #[cfg(feature = "remote")]
    if backend_type == BackendType::Remote {
        if let Some(list) = backend.remote_inference() {
            let rows: Vec<_> = list.iter().map(remote_inference_to_service_state).collect();
            return inference_rows_active(&rows);
        }
    }
    let _ = backend;
    if backend_type == BackendType::Mock {
        return inference_rows_active(&crate::workload::inference_server::mock::mock_services(
            mock_started.elapsed().as_secs_f32(),
        ));
    }
    inference_rows_active(&monitor.snapshot())
}

/// How long to dwell on `mode`.
///
/// `active` is only consulted for the two workload views; every other screen
/// draws live hardware telemetry and is never "empty", so it always gets the
/// full dwell.
fn linger_for(mode: DisplayMode, active: bool) -> Duration {
    match mode {
        DisplayMode::Arcade => ROTATE_LINGER_ARCADE,
        DisplayMode::Training | DisplayMode::InferenceMonitor if !active => ROTATE_LINGER_IDLE,
        _ => ROTATE_LINGER,
    }
}

/// The view `--mode <name>` launches into.
///
/// Split out of `run_tui` so the pairing is testable: an omitted arm is a
/// compile error, but a *wrong* one — pointing a mode at its neighbour —
/// compiles happily and only shows up as launching the wrong screen.
fn display_mode_for(mode: crate::cli::VisualizationMode) -> DisplayMode {
    use crate::cli::VisualizationMode as V;
    match mode {
        V::Normal => DisplayMode::Insights,
        V::Starfield => DisplayMode::Starfield,
        V::Castle => DisplayMode::MemoryCastle,
        V::Flow => DisplayMode::MemoryFlow,
        V::Arcade => DisplayMode::Arcade,
        V::Hivemind => DisplayMode::HivemindSweeper,
        V::Training => DisplayMode::Training,
        V::Die3d => DisplayMode::Die3d,
        V::Saga => DisplayMode::Saga,
    }
}

/// Floating overlay panel type — toggled by hotkeys, auto-dismissed on any other keypress.
#[derive(Debug, Clone, Copy, PartialEq)]
enum OverlayPanel {
    /// Symbol/color legend for the current visualization.
    Legend,
    /// Quick reference card: all keys and commands.
    Help,
    /// Prose description of what the current mode is showing and why.
    Explain,
}

/// Run the TUI application
///
/// This is the main entry point for the TUI. It creates the backend,
/// sets up the terminal, runs the event loop, and cleans up on exit.
///
/// # Arguments
///
/// * `cli` - CLI configuration
/// Max rows shown in the Insights process panel (inference-matched rows are
/// always kept; the rest are the busiest processes filling remaining slots).
const PROC_PANEL_MAX_ROWS: usize = 12;

/// Install the TUI's panic hook: it restores the terminal BEFORE the panic
/// prints. Without it, a panic anywhere in the render/event loop unwinds
/// straight past the normal cleanup, leaving the terminal in raw mode and the
/// alternate screen, which makes every later shell command "staircase" until
/// the user runs `reset`. Restoring first also lets the panic message print
/// in cooked mode so the failure is visible.
pub fn install_panic_hook() {
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The process-scan worker catches its own panics and keeps
        // serving (see `proc_scan`), so the UI stays up. Log it and
        // leave the terminal alone; restoring it here would drop the
        // live UI out of the alternate screen.
        if proc_scan::is_scan_thread() {
            log::warn!("process scan thread panicked: {info}");
            return;
        }
        // The saga driver catches its own panic too (`crate::saga::driver`).
        if crate::saga::driver::is_saga_thread() {
            log::warn!("saga driver thread panicked: {info}");
            return;
        }
        // A panic in plugin code is caught by `viz_host`, which turns the
        // plugin off; the UI stays up.
        if viz_host::hook_skips_restore() {
            log::warn!("viz plugin panicked: {info}");
            return;
        }
        // Stop the start-up splash first, without letting it clear the
        // screen, so it cannot draw over or erase the message below.
        splash::abandon();
        let _ = disable_raw_mode();
        // Leave the alternate screen and turn focus reports off (the bytes
        // crossterm's `LeaveAlternateScreen` and `DisableFocusChange` write),
        // through the splash's writer so a test can see their order.
        splash::emit_for_hook(b"\x1b[?1049l\x1b[?1004l");
        crate::logging::enable_stderr();
        original_hook(info);
    }));
}

/// Install the TUI's panic hook, then start the signal bus.
///
/// The order matters. A hosted bus installs the quiet reducer hook
/// (`tt_toplike_bus::install_quiet_reducer_hook`), which runs once per
/// process and wraps whatever hook is current then. Installed after the TUI
/// hook, it keeps a reducer panic (which the bus catches and survives) from
/// reaching the TUI hook, which would drop the screen out of raw mode and
/// print over the UI. Installed before, the TUI hook would replace it.
pub fn start_bus_after_panic_hook(
    opts: &crate::bus::tui_bus::TuiBusOptions,
    backend: &dyn TelemetryBackend,
) -> Result<crate::bus::tui_bus::TuiBus, String> {
    install_panic_hook();
    crate::bus::tui_bus::TuiBus::start(opts, backend)
}

pub fn run_tui(cli: &Cli) -> Result<(), TTTopError> {
    crate::startup_log::begin();
    // Check if we have a TTY available
    if !std::io::stdout().is_terminal() {
        return Err(TTTopError::Terminal(
            "No TTY available. The TUI requires an interactive terminal.\n\
             Try running with an actual terminal (not through SSH without -t, pipes, or redirects)."
                .to_string()
        ));
    }

    // The config file is read here, once, before raw mode: reading it
    // after `enable_raw_mode` would leave a blank raw-mode screen if the
    // read ever stalled. `config::read_config_file` reads only a regular
    // file of at most 256 KiB. Every problem goes to the log and the first
    // to the status line (see `cmd_message` in `run_app`), and a bad
    // `[arcade]` keeps the default layout. Pinned by
    // `config_read_tests::the_config_is_read_before_raw_mode`. It is read
    // before the bus opens, because the bus header records the saga's
    // season (below).
    let mut loaded_config = crate::config::load_config();
    // `--arcade-layout NAME` wins over `[arcade] layout`.
    crate::config::choose_layout(&mut loaded_config, cli.arcade_layout.as_deref());

    // Plugin views (`viz_host`): register them, scan the YAML folders, and
    // turn `--viz` / `--mode` into the first view. All of it happens before
    // the backend, the bus, the saga and raw mode start, so an unknown
    // `--viz` exits with its message on an untouched terminal and nothing
    // (a `--record` log, a served socket) has begun. Stderr logging is still
    // on here, so a plugin or YAML load warning prints on the normal
    // terminal before the TUI starts. Pinned by
    // `config_read_tests::plugins_are_resolved_before_anything_starts`.
    let mut viz = viz_host::VizHost::new(&loaded_config.viz);
    let start_mode = viz.start_mode(cli).map_err(TTTopError::Config)?;

    // The start-up splash (`splash`): it draws only if the first frame takes
    // longer than 150 ms, and the guard gives the screen back on an error.
    let splash_guard = splash::start();

    // Create backend config
    let config = BackendConfig::new()
        .with_interval(cli.interval)
        .with_max_errors(cli.max_errors);

    let config = if cli.verbose {
        config.verbose()
    } else {
        config
    };

    // Create initial backend
    let backend_type = cli.effective_backend();
    splash::set_step(if backend_type == BackendType::Json {
        splash::Step::ReadingTtSmi
    } else {
        splash::Step::LookingForChips
    });
    let mut backend =
        factory::create_backend(backend_type, config.clone(), cli).map_err(TTTopError::Backend)?;

    log::info!("TUI started with {:?} backend", backend_type);
    crate::startup_log::phase("backend ready");

    // Disable stderr log output BEFORE entering raw mode. Once the terminal is
    // in raw mode, a stray `\n` from a log line doesn't return the cursor to
    // column 0, so any log emitted between raw-mode-enable and this call would
    // "staircase" diagonally across the screen. Logs still reach the in-app
    // message buffer (shown in the Insights panel); stderr is re-enabled on exit.
    crate::logging::disable_stderr();

    // The panic hook, then the signal bus, in that order (see
    // `start_bus_after_panic_hook`). Both before raw mode, so a bus that
    // cannot start (a log directory another process holds, `--bus-attach`
    // to a dead socket) reports on a normal terminal.
    let mut bus_opts =
        crate::bus::tui_bus::TuiBusOptions::from_cli(cli, backend_type, &backend.backend_info());
    // The bus header records the season this TUI's saga uses, in ticks, so
    // a replay of its recording and `--saga-digest` use the same one (final
    // review finding I4). A `--replay` host replaces it with the recorded
    // log's.
    crate::saga::config::write_season_tag(
        &mut bus_opts.bus.header_tags,
        &loaded_config.saga,
        cli.interval,
    );
    splash::set_step(splash::Step::StartingBus);
    let mut tui_bus = match start_bus_after_panic_hook(&bus_opts, backend.as_ref()) {
        Ok(b) => b,
        Err(e) => {
            crate::logging::enable_stderr();
            return Err(TTTopError::Config(e));
        }
    };

    crate::startup_log::phase("bus started");
    // The saga's driver runs from start-up, on or off screen, unless
    // `[saga] enabled = false` (ledger ruling R24; see `crate::saga`).
    let saga = crate::saga::start_for_tui(&loaded_config, &tui_bus, cli.interval);

    // Setup terminal
    enable_raw_mode().map_err(|e| {
        TTTopError::Terminal(format!(
            "Failed to enable raw mode: {}. \n\
         This usually means the terminal is not properly configured.",
            e
        ))
    })?;
    let mut stdout = io::stdout();
    // Note: Mouse capture disabled - we don't use mouse events and they were causing
    // performance issues (faster animation when mousing over the terminal)
    execute!(stdout, EnterAlternateScreen, EnableFocusChange)
        .map_err(|e| TTTopError::Terminal(e.to_string()))?;

    let backend_term = CrosstermBackend::new(stdout);
    let mut terminal =
        Terminal::new(backend_term).map_err(|e| TTTopError::Terminal(e.to_string()))?;

    // Clear terminal before starting (helps with tmux/Terminal.app rendering)
    terminal
        .clear()
        .map_err(|e| TTTopError::Terminal(e.to_string()))?;

    splash::handover();
    crate::startup_log::phase("alt screen");
    // Create app state and run
    let res = run_app(
        &mut terminal,
        &mut backend,
        backend_type,
        config,
        cli,
        &mut tui_bus,
        &loaded_config,
        saga.as_ref(),
        viz,
        start_mode,
    );

    // Stop the splash if no frame was ever drawn, before the screen is
    // restored below.
    drop(splash_guard);

    // Re-enable stderr output before exiting
    crate::logging::enable_stderr();

    // Restore terminal
    disable_raw_mode().map_err(|e| TTTopError::Terminal(e.to_string()))?;
    execute!(
        terminal.backend_mut(),
        DisableFocusChange,
        LeaveAlternateScreen
    )
    .map_err(|e| TTTopError::Terminal(e.to_string()))?;
    terminal
        .show_cursor()
        .map_err(|e| TTTopError::Terminal(e.to_string()))?;

    // Drop the bus after the terminal is restored, so a slow shutdown never
    // leaves the screen frozen in the alternate screen: a recording
    // flushes, a served socket file is removed, and an attached follower
    // gets at most half a second to stop (`RemoteWorld`'s drop). The saga
    // driver stops first: it holds a clone of a hosted bus.
    if let Some(d) = saga {
        d.stop();
    }
    drop(tui_bus);

    res
}

/// Main application event loop
fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    backend: &mut Box<dyn TelemetryBackend>,
    mut backend_type: BackendType,
    config: BackendConfig,
    cli: &Cli,
    tui_bus: &mut crate::bus::tui_bus::TuiBus,
    loaded_config: &crate::config::LoadedConfig,
    // The saga's driver, started in `run_tui`; `None` when `[saga] enabled
    // = false` or it could not start (the Saga view says which).
    saga: Option<&crate::saga::SagaDriver>,
    // The plugin host and the first view, both made in `run_tui` before
    // raw mode (`--viz` / `--mode` already resolved).
    mut viz_host: viz_host::VizHost,
    start_mode: DisplayMode,
) -> Result<(), TTTopError> {
    let update_interval = Duration::from_millis(cli.interval);
    let mut last_update = Instant::now();

    // Build animation config from CLI --profile flag, merged with any user config file overrides.
    // sensitivity is read at viz construction time and applied to the viz's internal AdaptiveBaseline.
    // The config file was read in `run_tui`, before raw mode.
    for p in &loaded_config.problems {
        log::warn!("config: {p}");
    }
    let mut arcade_config = loaded_config.arcade.clone();
    // Each view's backdrop (`[backdrop]`, `/backdrop`, the `w` key) and the
    // one the TUI lays over the view on screen (see `backdrop_bus`). The
    // settings live here, so they hold across a resize.
    let mut backdrop_settings =
        crate::animation::backdrop::BackdropSettings::new(loaded_config.backdrop.clone());
    let mut shared_backdrop = backdrop_bus::SharedBackdrop::default();
    let backdrop_started = Instant::now();
    // The layouts `{` and `}` step through (`arcade_presets`). The choice
    // lives here, so it holds across a resize and when the arcade is left
    // and entered again; `arcade_config.rows` follows it.
    let mut arcade_cycle = crate::animation::arcade_presets::LayoutCycle::new(
        &loaded_config.layouts,
        loaded_config.start_layout.as_deref(),
    );
    arcade_config.rows = arcade_cycle.current().rows.clone();
    let anim_cfg = {
        use crate::config::AnimConfig;
        AnimConfig::from_profile(cli.profile).merge(crate::config::AnimConfigOverrides {
            sensitivity: loaded_config.overrides.sensitivity,
            max_particles_scale: loaded_config.overrides.max_particles_scale,
            tt_smi_reset_behavior: None,
        })
    };

    // UI refresh rates — animation modes target 60 FPS, data modes ~10 FPS.
    // Input polling is always 16 ms so keystrokes are never delayed.
    // No focus throttle — tt-toplike is designed to run alongside other work.
    let mut ui_poll_rate_anim = Duration::from_millis(16); // ~60 FPS for animated modes
    let mut ui_poll_rate_data = Duration::from_millis(100); // ~10 FPS for data modes
    let mut last_anim_render = Instant::now();
    let mut last_data_render = Instant::now();
    // Force an immediate redraw outside the FPS cadence — set on the first frame
    // and after any input event so keystrokes feel instant even on the 10 FPS
    // data screens (where the draw is otherwise gated to the slow tick).
    let mut force_redraw = true;

    // Adaptive frame-rate throttle — both flags default to false, so the
    // default render cadence is unchanged (60 FPS anim, 10 FPS data).
    let mut throttle_state = ThrottleState::new(cli.throttle, cli.idle_on_blur);

    // Live self-instrumentation — off by default, toggled with `P`.
    let mut perf_meter = PerfMeter::new();
    let mut show_perf = false;

    // The 2-second process scan (see `proc_scan`). `Scanner` owns the
    // cross-platform sysinfo process listing and, on Linux with
    // `linux-procfs`, the /proc TT attribution and the serving probes. It
    // runs on a worker thread (`scan_handle`) from the start, so the first
    // frame does not wait for it: the first scan is asked for here and its
    // result is applied by the loop like every later one, a few hundred
    // milliseconds in (`TT_TOPLIKE_STARTUP_LOG` writes the timeline; see
    // `crate::startup_log`).
    crate::ui::tui::splash::set_step(crate::ui::tui::splash::Step::ScanningProcesses);
    let mut scan_handle = proc_scan::ScannerHandle::spawn_with(proc_scan::Scanner::new);
    scan_handle.request(proc_scan::ScanRequest {
        // TT-attributed backends (Sysfs/Hybrid/Json/Luwen — anything but
        // --host/--mock) show the TT-filtered list.
        only_tt: crate::cli::backend_shows_only_tt(backend_type),
        // The prober has no verdicts before its first cycle.
        verdicts: std::collections::HashMap::new(),
        // No reset scan and no trainer search in the first scan, as before.
        want_processes: false,
        want_trainer: false,
        devices: proc_scan::device_keys(backend.devices()),
    });
    // Background liveness prober: confirms server runtimes (vllm, ollama) via
    // their local API off the render path. It gets its first targets when
    // the first scan result is applied.
    let liveness_prober = crate::workload::LivenessProber::spawn();
    // Background inference-server monitor: probes detected TT inference-server
    // containers (docker stats + /health) off the render path. Its first
    // targets also come with the first scan result.
    #[cfg(target_os = "linux")]
    let inference_monitor = crate::workload::InferenceServerMonitor::spawn();
    // Multi-model roster lines for the `[i]` view, recomputed each monitor tick
    // (in the InferenceMonitor update branch). Held here so the render pass —
    // which must reserve the same number of rows the snake was sized against —
    // reads the exact same set. Empty for 0/1 detected service.
    let mut inference_roster: Vec<Line<'static>> = Vec::new();
    // Education footer band for the [i] loading view (composed on the inference
    // tick, like `inference_roster`). `band_rotation` advances each recompute; the
    // visible fact changes every `BAND_ROTATE_EVERY` recomputes (~8s at the ~2s
    // inference cadence).
    let mut inference_band: Vec<Line<'static>> = Vec::new();
    let mut band_rotation: usize = 0;
    // Background model-catalog refresher: curl-refreshes the compatibility
    // catalog off the render path; feeds the cold-trail starfield screensaver.
    let catalog_refresher = crate::workload::CatalogRefresher::spawn();
    // Empty until the first scan result is applied.
    let mut proc_rows: Vec<ProcRow> = Vec::new();
    // The loop asks for the next scan 2 s from now and applies each result
    // when it arrives.
    let mut last_proc_rows_update = Instant::now();

    // Host CPU / RAM monitoring — sampled on the same 2s cadence as processes.
    // Cross-platform: the bars are useful on macOS too. sysinfo needs two calls
    // separated in time to compute a CPU%. The first is made here; the second
    // when the first scan result arrives (`host_cpu_primed`), so start-up
    // does not sleep for it. Until then the CPU bar reads 0.
    let (mut sys_monitor, mut host_cpu_pct, mut host_mem_used, mut host_mem_total) = {
        use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
        let mut s = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
                .with_memory(MemoryRefreshKind::everything()),
        );
        s.refresh_cpu_usage();
        s.refresh_memory();
        let cpu = s.global_cpu_usage();
        let used = s.used_memory();
        let tot = s.total_memory();
        (s, cpu, used, tot)
    };
    let mut host_cpu_primed = false;

    crate::startup_log::phase("loop setup");
    // UI state - initialize from CLI --mode option if provided
    // The first view: `--viz` or `--mode`, resolved in `run_tui`.
    let mut display_mode = start_mode;
    // ── Unattended rotation (`--rotate`, `R`) ───────────────────────────────
    // `rotate_since` is the moment the current view became visible; each tick
    // compares its age against `linger_for(display_mode, …)`. Any explicit
    // mode change resets it (see the mode-transition choke point) so a view
    // you just navigated to gets its whole dwell rather than a leftover
    // sliver. The two activity flags below are refreshed by the Training and
    // InferenceMonitor update arms while those views are on screen — which is
    // exactly when the rotation needs them, so nothing is probed off-view.
    let mut rotate_enabled = cli.rotate;
    let mut rotate_since = Instant::now();
    let mut train_active = false;
    let mut inference_active = false;
    let mut rotation_activity = RotationActivity::default();
    let mut starfield: Option<HardwareStarfield> = None;
    let mut memory_castle: Option<MemoryCastle> = None;
    let mut memory_flow: Option<MemoryFlowVis> = None;
    let mut arcade: Option<ArcadeVisualization> = None;
    let mut defrag: Option<DefragVis> = None;
    let mut train_view: Option<TrainView> = None;
    // Die 3D view and the clock it runs on: the view takes seconds since it
    // was made, so one `Instant` lives beside it.
    let mut die3d: Option<crate::animation::Die3dView> = None;
    let mut die3d_started = Instant::now();
    // Saga: whether each chronicle line shows its cause (`y`), and a frame
    // counter for the view's small animations (portals, the waiting dots),
    // advanced once per data tick while the view is on screen. The story
    // itself runs on the driver's thread (`saga`).
    let mut saga_why = false;
    let mut saga_frame: u64 = 0;
    // The party view's focused floor (`[` and `]`) and whether it draws
    // that floor alone (`z`). View state only: the story never sees it.
    let mut saga_focus: usize = 0;
    let mut saga_zoom = false;
    // What the Saga view remembers between frames, one memory per floor:
    // the cells its heroes have lit, their trails and the floor's chip's
    // temperature (`saga_view::PartyMemory`). Fed on every update in every
    // view, so the maps are still remembered when Saga comes back on
    // screen. The view draws a tile per floor from it; the arcade panel
    // draws the lead's floor.
    let mut saga_party = saga_view::PartyMemory::new();
    // The Die 3D inset beside the Insights process table (see
    // `insights_inset_rect`), with its own clock. It exists only on Insights,
    // once there is room and a chip it draws; it is hidden but kept while
    // the terminal is too small, and dropped on leaving Insights.
    let mut insights_inset: Option<crate::animation::Die3dView> = None;
    // What the bus puts on the Grid cells and the Insights panel rules
    // (`grid_bus`), read at the data rate.
    let mut grid_bus = grid_bus::GridBus::default();
    let mut insights_flags = grid_bus::ChipFlags::default();
    let mut insights_inset_started = Instant::now();
    let mut train_monitor: Option<TrainMonitor> = None;
    // Arcade's activity lanes. A training run is found by the background scan
    // worker (it reads `/proc/<pid>/maps`, which must not run on this thread);
    // the tracker turns that run and the inference roster into lanes.
    // `latest_trainer` holds the newest search result for one tick;
    // `arcade_clock` is the lanes' time base.
    let mut train_watch = crate::workload::train::TrainWatch::new();
    let mut activity_tracker = crate::animation::ActivityTracker::new();
    let mut latest_trainer: Option<Option<crate::workload::train::TrainProcess>> = None;
    let arcade_clock = Instant::now();
    // `--mock` substitutes a synthetic run for the /proc scan; see the
    // Training arm of the per-mode update below.
    // Shared clock for both synthetic sources, so a mock session's training
    // run and inference roster advance on the same timeline.
    //
    // Linux-gated because its only consumer — the synthetic inference roster
    // — is: the real roster comes from a Docker probe that exists on Linux
    // alone. Left ungated it is an unused binding everywhere else, which is
    // a hard error under CI's `-D warnings`.
    #[cfg(target_os = "linux")]
    let mock_started = Instant::now();
    let mut mock_train: Option<MockTrainRun> = None;
    let mut mock_train_state: Option<crate::workload::train::TrainState> = None;
    let mut prev_display_mode = display_mode;
    // The starting view goes on the bus; every change after it is published
    // at the mode-transition choke point below.
    tui_bus.note_view(view_name(display_mode));
    // The mode to return to when `i`/`I`/`Esc` exits the dedicated
    // `DisplayMode::InferenceMonitor` view — captured at entry so `i` (or
    // `Esc`) always lands back wherever the user came from, not a hardcoded
    // Insights. Only meaningful while `display_mode == InferenceMonitor`.
    let mut prev_mode = DisplayMode::Insights;

    // ── HivemindSweeper state (`~` to activate) ─────────────────────────────
    // `None` until first entered — `~`'s key handler does
    // `hivemind.get_or_insert_with(Hivemind::new).start()` on entry (as does
    // the `/hivemind` and `/watch`/`/wrap` command-bar dispatch — see the
    // Enter handler below). Exit is handled once, centrally, by the
    // mode-transition choke point (near the `prev_display_mode` update
    // below): any change of `display_mode` away from `HivemindSweeper` — via
    // `~`, Esc, `v`, `a`/`A`, `d`/`D`, `g`, `i`/`I`, or `/mode <x>` — calls
    // `hivemind.as_mut().map(|h| h.stop())`, so the five collector threads
    // only ever run while this mode is active.
    // `hm_cursor`/`hm_unified`/`hm_sev` select and filter the feed pane;
    // moved/toggled by the in-mode key handlers (arrows + vim `h`/`j`/`k`, `f`,
    // `s`; `l` opens the legend as everywhere else) — see the "HivemindSweeper
    // in-mode keys" block in the non-cmd_mode match.
    let mut hivemind: Option<crate::workload::hivemind::Hivemind> = None;
    let mut hm_cursor = (0usize, 0usize);
    // The focus follows the busiest cell until a cursor key is pressed, so
    // the sweeper says something useful without being driven. Enter hands
    // it back.
    let mut hm_auto = true;
    let mut hm_unified = false;
    let mut hm_sev = crate::workload::hivemind::Severity::Trace;
    // Launched directly into HivemindSweeper via `--mode hivemind`? Start the
    // engine now. Normally `~`/`/hivemind` starts it on entry, but a CLI launch
    // sets `display_mode` before any keypress, so nothing else would spawn the
    // collectors. Exit still tears down centrally via the mode-transition choke
    // point below (and `Hivemind::drop` is the process-exit backstop).
    if display_mode == DisplayMode::HivemindSweeper {
        hivemind
            .get_or_insert_with(crate::workload::hivemind::Hivemind::new)
            .start();
    }
    // KITT-style (Knight Rider) red-gradient scanner bar drawn along the
    // bottom row of the HivemindSweeper view (see
    // `hivemind_view::{KittScanner, beam_cells}`). Persists across frames the
    // same way other per-mode animation state (starfield, arcade, …) does;
    // advanced once per animated redraw in the draw branch below, driven by
    // total board activity (`FeedAgg::total_rate`).
    let mut kitt = hivemind_view::KittScanner::new();
    // What the sweeper last read from the bus (see `hivemind_bus`).
    let mut hm_bus = hivemind_bus::HivemindBus::default();
    // Stashed argv from a first `/wrap <argv…>` — `/wrap` is the one command
    // in this subsystem with a real side effect (it spawns the given
    // command), so it's gated behind a confirmation: typing the exact same
    // `/wrap <argv…>` a second time (while this still matches) is what
    // actually calls `add_wrap`. Cleared whenever any *other* command is
    // submitted, so a stale pending confirmation can't be silently confirmed
    // by an unrelated later `/wrap` with different args typed after it.
    let mut hm_pending_wrap: Option<Vec<String>> = None;

    // ── Slash command state ────────────────────────────────────────────────
    // Press '/' from any mode to open the command bar at the bottom of the
    // screen.  Type a command, press Enter to execute, Esc to cancel.
    // The command bar is rendered as an overlay on top of the current view
    // so it works from every mode without mode-specific plumbing.
    let mut cmd_mode = false;
    let mut cmd_buf = String::new();
    // (text, is_error)
    let mut cmd_message: Option<(String, bool)> = crate::config::status_message(loaded_config);
    cmd_message = cmd_message.or_else(|| viz_host.status_problem());
    // The view `cmd_message` belongs to, if it belongs to one, and the
    // animation clock its lifetime runs on: the nominal frame time of each
    // tick, so a stalled loop does not age it.
    let mut cmd_message_view: Option<ViewMessage> = None;
    let mut message_clock_s = 0.0f64;

    // `/remote` discovery picker: boxes from the most recent `/remote` (no-arg)
    // discovery, retained so `/remote <n>` can select by list position. Empty
    // until the user runs `/remote`. Only touched by the explicit `/remote`
    // command — never by auto-detect or Tab (additive-safety).
    #[cfg(feature = "remote")]
    let mut remote_boxes: Vec<crate::backend::discovery::DiscoveredBox> = Vec::new();

    // In-flight `/remote` discovery/connect. The blocking work (mDNS discovery,
    // WebSocket connect + init) runs on a worker thread; the loop polls this
    // receiver once per tick with `try_recv()` so the render thread never
    // stalls. `None` when idle. Dropping it (Esc) cancels the wait.
    #[cfg(feature = "remote")]
    let mut pending_remote: Option<std::sync::mpsc::Receiver<RemoteOutcome>> = None;

    // ── `--serve` / `/serve` telemetry publisher (feature = "remote") ──────
    // Holds the in-app publisher, started either right here (a `--serve` flag
    // given at a real TTY — see the auto-start block immediately below) or
    // later via the `/serve` command (see the key-handler dispatch). `None`
    // means "not serving". Dropping it (`/serve off`/`/serve stop`, or simply
    // exiting the TUI) stops the publisher's background accept loop and every
    // connected client's task (see `TelemetryPublisher`'s `Drop`).
    #[cfg(feature = "remote")]
    let mut publisher: Option<crate::backend::TelemetryPublisher> = None;

    // Shared "can't serve" message: a publisher can only broadcast a backend
    // that retains verbatim `tt-smi -s` JSON — see
    // `TelemetryBackend::snapshot_json`'s doc comment for which backends
    // qualify (json/hybrid/ws) and which don't (mock/host/sysfs/luwen, which
    // have nothing to broadcast). Shared by both the `--serve` auto-start
    // below and the `/serve` command dispatch so the wording never drifts
    // between the two call sites.
    #[cfg(feature = "remote")]
    const SERVE_NEEDS_JSON_HYBRID: &str =
        "needs the json or hybrid backend (tt-smi); relaunch with --backend hybrid or --backend json";

    // `--serve` given at a real TTY: start the publisher immediately, inline
    // on this thread. Unlike `/remote`'s discovery (mDNS, seconds), a slow
    // off-thread worker is unnecessary here — `TelemetryPublisher::spawn`
    // binds synchronously and returns fast (a plain `TcpListener::bind` plus
    // spawning its own dedicated Tokio runtime), so there is nothing to hide
    // behind an mpsc worker. `--serve` given WITHOUT a TTY never reaches this
    // function at all — see `bin/tui.rs::run_headless_serve`, which handles
    // that case before the TUI is ever entered.
    #[cfg(feature = "remote")]
    if let Some(spec) = cli.serve.as_deref() {
        // Prime the backend with one `update()` before checking capability —
        // mirroring `run_headless_serve`'s Step-2 priming (bin/tui.rs). `init()`
        // alone does NOT cache a raw JSON frame for JSONBackend/HybridBackend
        // (only `update()` → `apply_raw_snapshot` does), so without this,
        // `snapshot_json()` would read `None` here even for `--backend json`,
        // failing the very check meant to distinguish JSON/Hybrid from
        // Mock/Host/Sysfs. Errors are ignored here — a failed first sample
        // just means the check below reports the same "needs json/hybrid"
        // message it always would if the backend truly lacks a raw snapshot.
        let _ = backend.update();
        if backend.snapshot_json().is_none() {
            cmd_message = Some((format!("--serve {SERVE_NEEDS_JSON_HYBRID}"), true));
        } else {
            match crate::cli::parse_serve_bind(spec).and_then(|addr| {
                crate::backend::TelemetryPublisher::spawn(addr).map_err(|e| e.to_string())
            }) {
                Ok(p) => {
                    cmd_message = Some((
                        format!(
                            "serving on {} — plaintext, unauthed, trusted-LAN only",
                            p.bind_addr()
                        ),
                        false,
                    ));
                    publisher = Some(p);
                }
                Err(e) => {
                    cmd_message = Some((e, true));
                }
            }
        }
    }

    // ── Floating overlay panel state ──────────────────────────────────────
    // Toggled by l (legend), ? (help), ! (explain).
    // Auto-dismissed on any other keypress — stays until explicit re-toggle.
    let mut overlay: Option<OverlayPanel> = None;

    // Portrait particle state — per-device particle list keyed by device index,
    // a shared AdaptiveBaseline (one entry per device), and a monotonic tick counter.
    // Particles are ticked on every Insights-mode draw frame so the animation runs
    // at the full UI rate (~60 FPS) independently of the backend update interval.
    let mut portrait_particles: std::collections::HashMap<
        usize,
        Vec<crate::ui::tui::chip_portrait::Particle>,
    > = std::collections::HashMap::new();
    let mut portrait_baseline = crate::animation::baseline::AdaptiveBaseline::new();
    portrait_baseline.sensitivity = anim_cfg.sensitivity;
    let mut portrait_tick: u64 = 0;

    // Insights mode state
    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
    let mut inference_engine = InferenceEngine::new();
    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
    let mut serving_metrics: std::collections::HashMap<i32, ServingMetrics> =
        std::collections::HashMap::new();
    // Cross-platform: the unified render path reads these. They're only mutated
    // by the Linux-gated process-navigation / kill key handlers; off-Linux they
    // stay at their defaults (cursor 0, no kill dialog).
    #[cfg_attr(
        not(all(target_os = "linux", feature = "linux-procfs")),
        allow(unused_mut)
    )]
    let mut process_cursor: usize = 0;
    #[cfg_attr(
        not(all(target_os = "linux", feature = "linux-procfs")),
        allow(unused_mut)
    )]
    let mut kill_confirm: Option<KillConfirmState> = None;

    // Fleet navigation state (Insights with 32+ devices).
    // fleet_cursor: which device cell is highlighted in the galaxy overview.
    // fleet_zoom_start: when Some(n), show portrait grid for devices [n..n+PAGE_SIZE]
    //                   instead of the compact fleet map.
    let mut fleet_cursor: usize = 0;
    let mut fleet_zoom_start: Option<usize> = None;

    // The `[i]` Inference Server Monitor view is one unified creature: it roams
    // the model-catalog starfield when nothing serves, grows the boxed-snake
    // while a model loads, and feeds on live serving telemetry once Ready. All
    // behavior selection, resizing, and the loading→ready burst live inside
    // `Snake` (see `crate::animation::snake`); the loop just feeds it a
    // `SnakeWorld` each tick and hands it the terminal at render time.
    let mut snake = crate::animation::Snake::new();

    // `tt-smi -r` reset handling, chosen by `--tt-smi-reset-behavior` (or the
    // `tt_smi_reset_behavior` config key; default `inform`). `ignore` never
    // runs the detector. `inform` shows the status-bar segment. `dazzle`
    // and `demo` add a takeover animation (drawn in a centered box over a
    // full-screen tint). `demo` plays all five in a row at boot and again
    // on every real reset, tagged DEMO in the box title. HivemindSweeper
    // never gets a takeover; it injects a real feed event instead.
    // `reset_status` follows every live `tt-smi -r` process and drives the
    // status-bar segment and the feed events. `reset_detector` holds only
    // the reset a takeover is waiting on, so a second reset during a
    // takeover gets no takeover of its own (see `reset_status`).
    let reset_behavior = crate::cli::resolve_reset_behavior(
        cli.tt_smi_reset_behavior,
        loaded_config.overrides.tt_smi_reset_behavior.as_deref(),
    );
    let mut reset_status = reset_status::ResetStatus::new();
    let mut reset_detector = crate::workload::reset_detect::ResetDetector::new();
    // `demo` opens with the whole sequence over the first view. A real reset
    // later replaces it (see `reset_status::replace_takeover`). On a terminal
    // too small to draw the box (under 8x4) it does not start at all.
    let boot_area = terminal
        .size()
        .map(|s| Rect::new(0, 0, s.width, s.height))
        .unwrap_or_default();
    let mut takeover: Option<crate::animation::takeover::Takeover> = reset_status::boot_takeover(
        reset_behavior,
        display_mode == DisplayMode::HivemindSweeper,
        backend.devices().len(),
        boot_area,
    );
    // Time-since-last-tick source for `takeover.tick()` — deliberately its
    // own timer rather than reusing the nearby `draw_start` (which is
    // captured immediately before `terminal.draw()` and would read back
    // ~0 elapsed if consulted right after creation).
    let mut last_takeover_tick = Instant::now();

    loop {
        let iter_start = Instant::now();
        // Decide whether to advance animations this iteration.
        // nvtop-style trick: input always polls at INPUT_POLL_MS (16 ms) so
        // keystrokes are never delayed.  Viz updates are gated separately so
        // animation modes tick at their target FPS while data modes tick slower.
        // Defrag uses 60 FPS only when devices are active (Running/DMA/Deconstructing);
        // in Idle/Init it drops to the data rate to avoid wasting CPU.
        let defrag_is_animated = defrag.as_ref().map(|d| d.is_animated()).unwrap_or(false);
        let is_anim_mode = matches!(
            display_mode,
            DisplayMode::Starfield
                | DisplayMode::MemoryCastle
                | DisplayMode::MemoryFlow
                | DisplayMode::Arcade
                // The [i] view is a live animated dashboard (snake wave, token
                // exhaust, timeline, coiling loader) — it must redraw at anim
                // cadence, not the 10 FPS data rate, or it reads as frozen.
                | DisplayMode::InferenceMonitor
                // The heat board decays every tick and the feed pane streams
                // live events — same "must redraw at anim cadence" reasoning.
                | DisplayMode::HivemindSweeper
                // Continuously animated: forward/backward sweeps travel the
                // network, the aurora drifts, stars twinkle, and a checkpoint
                // comet crosses the sky. At the 10 FPS data rate all of that
                // reads as stepping rather than moving.
                | DisplayMode::Training
                // Camera cuts, the chaos effect and the scene's own motion
                // are timed in fractions of a second.
                | DisplayMode::Die3d
        ) || (display_mode == DisplayMode::Defrag && defrag_is_animated);
        let render_interval = if is_anim_mode {
            throttle_state.effective_anim_interval(ui_poll_rate_anim)
        } else {
            ui_poll_rate_data
        };
        let should_tick = if is_anim_mode {
            last_anim_render.elapsed() >= render_interval
        } else {
            last_data_render.elapsed() >= render_interval
        };
        if should_tick {
            if is_anim_mode {
                last_anim_render = Instant::now();
            } else {
                last_data_render = Instant::now();
            }
            message_clock_s += render_interval.as_secs_f64();
        }

        // Whether to redraw this iteration: on the mode's FPS tick, or once
        // immediately after input. Gating the draw (and the portrait particle
        // tick below) by this is what keeps the data screens at ~10 FPS instead
        // of redrawing the full screen on every 16 ms input-poll wakeup.
        let do_draw = should_tick || std::mem::take(&mut force_redraw);

        // Under `--remote`, prefer the box's actual process list carried on
        // the `tt_toplike` frame extension over this machine's own process
        // scan for the *process panel display*. This is deliberately never
        // substituted into `proc_rows` itself — `proc_rows` also feeds the
        // `/serve` broadcast (`build_extension` below), which must always
        // describe what THIS machine is actually running, independent of
        // what `--remote` happens to be displaying. `None` here means the
        // peer isn't streaming that sub-key (or isn't a `tt-toplike --serve`
        // publisher at all) — fall back to `proc_rows` and let
        // `remote_local_fallback_note` label it as such.
        //
        // Computed once per loop iteration (not only inside `do_draw`) so the
        // kill-dialog handlers further down — which index by `process_cursor`
        // into whichever list is currently on screen — can tell the two apart
        // and refuse to signal a local PID that merely happens to share the
        // highlighted row's index with an unrelated remote process.
        #[cfg(feature = "remote")]
        let remote_proc_rows: Option<Vec<ProcRow>> = if backend_type == BackendType::Remote {
            backend
                .remote_processes()
                .map(|procs| procs.iter().map(remote_proc_to_row).collect())
        } else {
            None
        };
        #[cfg(not(feature = "remote"))]
        let remote_proc_rows: Option<Vec<ProcRow>> = None;
        let has_remote_proc_rows = remote_proc_rows.is_some();
        // If the stream just started delivering remote process rows (e.g. a
        // local→remote panel switch mid-session), drop any kill-confirm
        // dialog that's still open — it would otherwise keep naming an
        // earlier LOCAL pid while remote rows are now on screen (see M1 in
        // the final review). The legitimate local kill path (dialog opened
        // and confirmed while `!has_remote_proc_rows` throughout) is
        // untouched — this only fires once remote rows appear.
        if has_remote_proc_rows {
            kill_confirm = None;
        }
        // Length of whatever the process panel is *actually* showing this
        // iteration — the remote list when present, else `proc_rows` — used
        // to keep cursor clamping in sync with the on-screen rows (see the
        // `Down` handler below). Only consumed by the Linux/procfs cursor
        // navigation code, hence the matching cfg (kept unused otherwise).
        #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
        let displayed_proc_row_len = remote_proc_rows
            .as_ref()
            .map(Vec::len)
            .unwrap_or(proc_rows.len());

        // Initialize or update visualizations (only on tick to match target FPS)
        let size = terminal
            .size()
            .map_err(|e| TTTopError::Terminal(e.to_string()))?;

        if should_tick {
            match display_mode {
                DisplayMode::Starfield => {
                    if starfield.is_none() {
                        let content_h = (size.height as usize).saturating_sub(8);
                        let content_w = (size.width as usize).saturating_sub(2);
                        let mut sf = HardwareStarfield::new(content_w, content_h);
                        sf.initialize_from_devices(backend.devices());
                        sf.set_sensitivity(anim_cfg.sensitivity);
                        starfield = Some(sf);
                    }
                    if let Some(ref mut sf) = starfield {
                        // The bus: clusters, labels, comets, twinkle, ECC
                        // flares, sparks and resets (see `starfield_bus`).
                        sf.set_bus(Some(&tui_bus.read()), backend.devices());
                        sf.update_from_telemetry(backend);
                    }
                }
                DisplayMode::MemoryCastle => {
                    if memory_castle.is_none() {
                        // Create new MemoryCastle with density scaled by animation profile
                        let glyph_count = ((30.0 * anim_cfg.max_particles_scale) as usize).max(5);
                        let mut mc = MemoryCastle::new_with_density(
                            size.width as usize,
                            size.height as usize,
                            anim_cfg.castle_max_particles(),
                            glyph_count,
                        );
                        mc.set_sensitivity(anim_cfg.sensitivity);
                        memory_castle = Some(mc);
                    }
                    if let Some(ref mut tg) = memory_castle {
                        // The bus: wings, banners, messengers, torches,
                        // cracks and reset flashes (see `castle_bus`).
                        tg.set_bus(Some(&tui_bus.read()), backend);
                        tg.update(backend);
                    }
                }
                DisplayMode::MemoryFlow => {
                    if memory_flow.is_none() {
                        // Create new MemoryFlow visualization with density scaled by animation profile
                        let mut mf = MemoryFlowVis::new_with_density(
                            size.width as usize,
                            size.height as usize,
                            anim_cfg.flow_max_particles(),
                        );
                        mf.set_sensitivity(anim_cfg.sensitivity);
                        memory_flow = Some(mf);
                    }
                    if let Some(ref mut mf) = memory_flow {
                        // The bus: lane states, weight stream, pulses, ECC
                        // flashes, model row (see `memory_flow_bus`).
                        mf.set_bus(Some(&tui_bus.read()), backend.devices());
                        mf.update(backend);
                    }
                }
                DisplayMode::Arcade => {
                    // Re-create if size changed — arcade pre-allocates at construction size.
                    if let Some(ref arc) = arcade {
                        if arc.width() != size.width as usize
                            || arc.height() != size.height as usize
                        {
                            arcade = None;
                        }
                    }
                    if arcade.is_none() {
                        // Create new Arcade visualization
                        // Laid out by the `[arcade]` config (the default
                        // layout without one; see `arcade_layout`).
                        let mut arc = ArcadeVisualization::with_config(
                            size.width as usize,
                            size.height as usize,
                            &arcade_config,
                        );
                        arc.initialize_from_devices(backend.devices());
                        // Forward sensitivity so --profile paranoid (or any non-default profile)
                        // takes effect inside Arcade just like it does in the standalone modes.
                        arc.set_sensitivity(anim_cfg.sensitivity);
                        // Build board topology from SMBUS board_id data so the
                        // header diagram, stream characters, and castle separators
                        // are all topology-aware from the first frame.
                        arc.initialize_topology(backend);
                        arcade = Some(arc);
                    }
                    // Thread the first Ready inference service's serving stats
                    // into the hero ⚔ snake duel. Zero new probing: this only
                    // reads the monitor snapshot already maintained on Linux.
                    // The design is Docker/TT-only, so off-Linux there is never
                    // a serving model — hand the duel None.
                    #[cfg(target_os = "linux")]
                    let serving = {
                        use crate::workload::inference_server::Phase;
                        inference_monitor
                            .snapshot()
                            .iter()
                            .find(|s| s.phase == Phase::Ready)
                            .and_then(|s| s.serving)
                    };
                    #[cfg(not(target_os = "linux"))]
                    let serving: Option<
                        crate::workload::inference_server::ServingStats,
                    > = None;

                    // Under --remote the chips on screen belong to the REMOTE
                    // box, but the serving snapshot is a LOCAL Docker/HTTP probe
                    // of *this* machine. Pitting local serving against remote
                    // silicon in the hero ⚔ duel is incoherent, so suppress the
                    // serving feed under Remote (no-op off-Linux, where it's
                    // already None).
                    let serving = if backend_type == BackendType::Remote {
                        None
                    } else {
                        serving
                    };

                    // The activity lanes: a training run (from the background
                    // scan, or the synthetic run under `--mock`) and the
                    // inference roster. Suppressed under `--remote`, where the
                    // silicon on screen is not this machine's.
                    let train_state: Option<crate::workload::train::TrainState> =
                        if backend_type == BackendType::Mock {
                            Some(mock_train.get_or_insert_with(MockTrainRun::new).state())
                        } else if backend_type == BackendType::Remote {
                            None
                        } else {
                            train_watch.update(latest_trainer.take());
                            train_watch.state().cloned()
                        };
                    // Attached to a headless host: the host's models, as the
                    // `i` view draws them.
                    let world_rows = inference_bus::attached_rows(tui_bus, backend.as_ref());
                    // Attached: the hero duel's serving stats are the host's,
                    // from the same rows as the lanes.
                    let serving =
                        crate::animation::arcade_bus::duel_serving(serving, world_rows.as_deref());
                    #[cfg(target_os = "linux")]
                    let service_rows = if let Some(r) = world_rows {
                        r
                    } else if backend_type == BackendType::Mock {
                        crate::workload::inference_server::mock::mock_services(
                            mock_started.elapsed().as_secs_f32(),
                        )
                    } else if backend_type == BackendType::Remote {
                        Vec::new()
                    } else {
                        inference_monitor.snapshot()
                    };
                    #[cfg(not(target_os = "linux"))]
                    let service_rows: Vec<
                        crate::workload::inference_server::ServiceState,
                    > = world_rows.unwrap_or_default();
                    let activities = activity_tracker.update(
                        train_state.as_ref(),
                        &service_rows,
                        arcade_clock.elapsed().as_secs_f32(),
                    );

                    if let Some(ref mut arc) = arcade {
                        arc.set_serving(serving);
                        arc.set_activities(activities);
                        // The Training and inference panels; the Die 3D
                        // panel's clock.
                        arc.set_services(service_rows);
                        arc.set_train_state(train_state);
                        arc.set_clock(arcade_clock.elapsed().as_secs_f64());
                        // The bus: gauges, labels, hits, heartbeat, sparks
                        // and reset flashes (see `arcade_bus`).
                        arc.set_bus(Some(&tui_bus.read()), backend);
                        // The Saga panel: the driver's last state and the
                        // memory of the lead's floor (a layout without one
                        // ignores it).
                        let feed = saga_panel_feed(saga, loaded_config.saga.enabled);
                        let memory = match &feed {
                            saga_view::PanelFeed::Live { state, .. } => saga_party.lead(state),
                            _ => saga_view::SagaMemory::none(),
                        };
                        arc.set_saga(feed, memory);
                        arc.update(backend);
                    }
                }
                DisplayMode::Insights => {
                    // Ingestion now happens in the backend update block (runs at ~10 Hz,
                    // not 60 FPS). The Die 3D inset and the panels' model rules are fed here.
                    insights_flags =
                        grid_bus::ChipFlags::from_world(&tui_bus.read(), backend.devices())
                            .with_attached(tui_bus.is_attached());
                    let rect = inset_rect_for(
                        size.width,
                        size.height,
                        backend.devices(),
                        fleet_zoom_start,
                    );
                    if insights_inset.is_none() {
                        insights_inset_started = Instant::now();
                    }
                    if sync_inset(
                        &mut insights_inset,
                        rect,
                        has_drawable_chip(backend.devices()),
                    ) {
                        if let Some(view) = insights_inset.as_mut() {
                            // `/theme` may have changed since the last tick.
                            view.set_theme(colors::current_theme());
                            // The inset draws the bus's fill and pulses, no text.
                            let world = tui_bus.read();
                            view.update(
                                backend,
                                Some(&world),
                                insights_inset_started.elapsed().as_secs_f64(),
                            );
                        }
                    }
                }
                DisplayMode::Grid => {
                    // The bus: model text, bring-up bar, pulses, sparks, resets.
                    grid_bus.update(&tui_bus.read(), backend.devices());
                }
                DisplayMode::InferenceMonitor => {
                    // Feed the unified snake a fresh view of the world; it owns
                    // behavior selection (roaming/growing/feeding) and the
                    // loading→ready burst internally. The live service rows only
                    // exist on Linux (the design is Docker/TT-only); off Linux we
                    // hand it an empty slice, so it simply roams the catalog.
                    // Under `--mock` there are no containers to probe, so
                    // this view could only ever show its cold "no server"
                    // state. Substitute a synthetic roster that walks the
                    // real lifecycle; every label carries a `(mock)` suffix
                    // so its serving numbers can't read as real ones.
                    // Attached to a headless host: the rows come from its
                    // world (see `inference_bus`), so the local rows below
                    // are not computed.
                    let world_rows = inference_bus::attached_rows(tui_bus, backend.as_ref());
                    #[cfg(target_os = "linux")]
                    let local_rows = if world_rows.is_some() {
                        Vec::new()
                    } else if backend_type == BackendType::Mock {
                        crate::workload::inference_server::mock::mock_services(
                            mock_started.elapsed().as_secs_f32(),
                        )
                    } else {
                        inference_monitor.snapshot()
                    };
                    #[cfg(not(target_os = "linux"))]
                    let local_rows: Vec<
                        crate::workload::inference_server::ServiceState,
                    > = Vec::new();
                    // Under `--remote`, prefer the box's authoritative inference
                    // data carried on the `tt_toplike` frame extension over this
                    // machine's own Docker probe. `None` means the peer isn't
                    // streaming that sub-key (or isn't a `tt-toplike --serve`
                    // publisher at all) — fall back to `local_rows` and let
                    // `remote_local_fallback_note` below label it as such.
                    // (The non-`remote`-feature arm skips the `Option`
                    // round-trip entirely rather than hard-coding a `None` to
                    // `unwrap_or` — clippy flags an unwrap of a statically-known
                    // `None` as dead code.)
                    #[cfg(feature = "remote")]
                    let (rows, has_remote_rows): (
                        Vec<crate::workload::inference_server::ServiceState>,
                        bool,
                    ) = {
                        let remote_rows = if backend_type == BackendType::Remote {
                            backend.remote_inference().map(|list| {
                                list.iter().map(remote_inference_to_service_state).collect()
                            })
                        } else {
                            None
                        };
                        let has_remote_rows = remote_rows.is_some();
                        (remote_rows.unwrap_or(local_rows), has_remote_rows)
                    };
                    #[cfg(not(feature = "remote"))]
                    let (rows, has_remote_rows): (
                        Vec<crate::workload::inference_server::ServiceState>,
                        bool,
                    ) = (local_rows, false);
                    // Attached to a headless host: draw that host's models
                    // from its world (see `inference_bus`). A local bus keeps
                    // the rows above. The host's rows are not a local probe,
                    // so they count as remote data for the fallback note.
                    let (rows, has_remote_rows) = match world_rows {
                        Some(world_rows) => (world_rows, true),
                        None => (rows, has_remote_rows),
                    };
                    let catalog = catalog_refresher.snapshot();
                    let arch = backend
                        .devices()
                        .first()
                        .map(|d| d.architecture.name())
                        // Matches Architecture::name()'s "Unknown" for a
                        // detected-but-unknown device (consistent footer casing).
                        .unwrap_or("Unknown");
                    // Per-chip telemetry snapshot for the Feeding silicon strip:
                    // one reading per detected device, with power/temp/clock when
                    // the backend exposes them (all `None` otherwise).
                    let chips: Vec<crate::animation::ChipReading> = backend
                        .devices()
                        .iter()
                        .map(|d| {
                            let t = backend.telemetry(d.index);
                            crate::animation::ChipReading {
                                index: d.index,
                                arch: d.architecture.name(),
                                power_w: t.and_then(|t| t.power),
                                temp_c: t.and_then(|t| t.asic_temperature),
                                aiclk_mhz: t.and_then(|t| t.aiclk),
                            }
                        })
                        .collect();
                    // Multi-model roster (empty for <2 services). The snake gets
                    // the remaining height so `render_snake_view` can reserve the
                    // same rows for the roster and the fixed-dim loading/roaming
                    // renderers line up.
                    inference_roster = inference_roster_lines(&rows, size.width as usize);
                    // A lone service has no roster; give it the one-line
                    // placement header instead.
                    if inference_roster.is_empty() {
                        inference_roster =
                            inference_single_service_line(&rows, size.width as usize);
                    }
                    // Under `--remote`, while `remote_rows` is `None` (the peer
                    // isn't streaming inference data) this view is still
                    // probing LOCAL docker, not the remote box's serving stack.
                    // Prepend a dim one-line banner so that's obvious, computed
                    // here (not in `render_snake_view`) so the extra row is
                    // counted in `roster_h` below and the snake's reserved
                    // height stays in sync with what actually gets drawn.
                    if let Some(note) = remote_local_fallback_note(backend_type, has_remote_rows) {
                        inference_roster.insert(
                            0,
                            Line::from(Span::styled(
                                note,
                                Style::default()
                                    .fg(colors::text_secondary())
                                    .add_modifier(Modifier::DIM),
                            )),
                        );
                    }
                    // A lost host: its last models stay, marked stale.
                    if let Some(note) = inference_bus::stale_note(tui_bus) {
                        inference_bus::mark_stale(&mut inference_roster, note);
                    }
                    let roster_h = inference_roster.len();
                    // Drives the rotation's dwell (see `train_active`): a
                    // server that goes away while this view is on screen
                    // leaves the snake roaming an empty catalog, so `--rotate`
                    // gives it the short glance and moves on.
                    inference_active = inference_rows_active(&rows);
                    // Education band: describe the featured *loading* service.
                    band_rotation = band_rotation.wrapping_add(1);
                    inference_band = {
                        use crate::workload::inference_server::{education, Phase};
                        let featured = inference_panel::featured_loading(&rows);
                        match featured {
                            Some(s)
                                if matches!(
                                    s.phase,
                                    Phase::Compiling | Phase::Loading | Phase::Alarm
                                ) =>
                            {
                                let avail = (size.height as usize)
                                    .saturating_sub(1 + roster_h + 3) // status + roster + min snake
                                    .min(INFERENCE_BAND_MAX_H);
                                education::compose_band(
                                    &s.label,
                                    s.phase,
                                    size.width as usize,
                                    avail,
                                    band_rotation / BAND_ROTATE_EVERY,
                                )
                            }
                            _ => Vec::new(),
                        }
                    };
                    let band_h = inference_band.len();
                    snake.update(&crate::animation::SnakeWorld {
                        rows: &rows,
                        catalog: &catalog,
                        arch,
                        chips: &chips,
                        cadence_secs: crate::workload::inference_server::CADENCE_SECS,
                        width: size.width as usize,
                        height: (size.height as usize).saturating_sub(1 + roster_h + band_h),
                    });
                }
                DisplayMode::Defrag => {
                    if defrag.is_none() {
                        defrag = Some(DefragVis::new(size.width as usize, size.height as usize));
                    }
                    if let Some(ref mut dv) = defrag {
                        // The bus: phase and fill per model, eviction on an
                        // unload, bursts and sparks (see `defrag_bus`).
                        let world = tui_bus.read();
                        dv.set_bus(Some(&world), backend, !tui_bus.is_attached());
                        dv.update(backend);
                    }
                }
                DisplayMode::HivemindSweeper => {
                    // The engine is started on `~` entry (see the key handler)
                    // and stopped on exit — here we just drain its channel
                    // into the ring/heat grid and let the grid decay a step.
                    if let Some(h) = hivemind.as_mut() {
                        h.poll();
                    }
                    // The bus strip, bus feed rows and the scanner's bus input.
                    hm_bus.update(tui_bus, backend.as_ref());
                }
                DisplayMode::Training => {
                    if train_view.is_none() {
                        train_view =
                            Some(TrainView::new(size.width as usize, size.height as usize));
                    }
                    // Under `--mock` there is no trainer to find, so scanning
                    // /proc would leave this view permanently empty — the one
                    // screen a mock backend couldn't demo. Drive it from a
                    // synthetic run instead; the header marks it as mock.
                    if backend_type == BackendType::Mock {
                        let run = mock_train.get_or_insert_with(MockTrainRun::new);
                        mock_train_state = Some(run.state());
                        train_active = true;
                    } else if train_monitor.is_none() {
                        train_monitor = Some(TrainMonitor::new());
                    }
                    if let Some(ref mut tm) = train_monitor {
                        tm.poll();
                        // Drives the rotation's dwell: a run that ends while
                        // this view is on screen leaves an empty-state card, so
                        // `--rotate` glances and moves on. Re-read every tick, so a run
                        // that the (≤2s) rescan only just found extends the
                        // dwell instead of being cut short.
                        train_active = tm.state().proc.is_some();
                    }
                    if let Some(ref mut tv) = train_view {
                        // The bus: a run seen through the world, step pulses,
                        // the sky's pace, the run's chips and the models beside
                        // it (see `train_bus`).
                        tv.set_bus(Some(&tui_bus.read()), backend);
                        train_active |= tv.shows_bus_run();
                        tv.update();
                    }
                }
                DisplayMode::Die3d => {
                    // The scene is drawn above the global status bar, so the
                    // view gets one row less than the terminal (`die3d_area`).
                    let dv = die3d.get_or_insert_with(|| {
                        die3d_started = Instant::now();
                        let (cols, rows, reserved) = die3d_area(size.width, size.height);
                        new_die3d_view(cols, rows, reserved)
                    });
                    dv.set_theme(colors::current_theme());
                    // Die 3D reads the bus: model flags, the bring-up fill,
                    // pulses, per-channel GDDR rows and sparks, and the bus
                    // label when it is not the plain local one.
                    dv.set_bus_label(Some(tui_bus.bus_label_str()));
                    let world = tui_bus.read();
                    dv.update(backend, Some(&world), die3d_started.elapsed().as_secs_f64());
                }
                // The story runs on the driver's thread; the view only
                // reads its published state when it draws. Here the view's
                // own animation clock moves on.
                DisplayMode::Saga => saga_frame = saga_frame.wrapping_add(1),
                // A plugin's state moves in `viz_host.tick` below.
                DisplayMode::Plugin(_) => {}
            }
            viz_host.tick(Instant::now(), display_mode, || tui_bus.read());
            // The Saga view's memories follow the story in every view (see
            // `saga_party` above), and each floor takes the temperature of
            // its own chip from the backend, matched by its bus key.
            if let Some(d) = saga {
                let state = d.published().state;
                saga_party.observe(&state);
                // Each device's bus key is built once per update, so a
                // floor's lookup compares keys and allocates nothing.
                let keys: Vec<(tt_toplike_bus::EntityKey, usize)> = backend
                    .devices()
                    .iter()
                    .map(|dev| (tt_toplike_bus::EntityKey::chip(&dev.bus_id), dev.index))
                    .collect();
                saga_party.set_heats(&state, |chip| {
                    keys.iter()
                        .find(|(key, _)| key == chip)
                        .and_then(|&(_, index)| backend.telemetry(index))
                        .and_then(|t| t.asic_temperature)
                });
            }

            // The backdrops (see `backdrop_bus`): the views' own painters
            // follow their settings, and the TUI's layer is fed for the view
            // on screen.
            snake.set_atmosphere(backdrop_bus::own_painter(&backdrop_settings, "inference"));
            if let Some(tv) = train_view.as_mut() {
                tv.set_sky(backdrop_bus::own_painter(&backdrop_settings, "training"));
            }
            if let Some(dv) = die3d.as_mut() {
                dv.set_clouds(backdrop_bus::own_painter(&backdrop_settings, "die3d"));
            }
            shared_backdrop.update(
                &backdrop_settings,
                view_name(display_mode),
                overlay == Some(OverlayPanel::Legend),
                |want_rows| {
                    // The scene follows the rows the arcade and `i` use.
                    #[cfg(target_os = "linux")]
                    let local_rows = || inference_monitor.snapshot();
                    #[cfg(not(target_os = "linux"))]
                    let local_rows = Vec::new;
                    // The synthetic roster's clock exists on Linux alone (see
                    // `mock_started`); elsewhere the mock has no roster.
                    #[cfg(target_os = "linux")]
                    let mock_rows = || {
                        crate::workload::inference_server::mock::mock_services(
                            mock_started.elapsed().as_secs_f32(),
                        )
                    };
                    #[cfg(not(target_os = "linux"))]
                    let mock_rows = Vec::new;
                    let rows = if !want_rows {
                        Vec::new()
                    } else if let Some(r) = inference_bus::attached_rows(tui_bus, backend.as_ref())
                    {
                        r
                    } else if backend_type == BackendType::Mock {
                        mock_rows()
                    } else if backend_type == BackendType::Remote {
                        Vec::new()
                    } else {
                        local_rows()
                    };
                    crate::animation::backdrop::BackdropSignals::gather(
                        Some(&tui_bus.read()),
                        backend.as_ref(),
                        rows,
                        backdrop_started.elapsed().as_secs_f64(),
                        backend_type == BackendType::Mock,
                    )
                },
            );

            // Unattended rotation: advance once this view has had its dwell.
            // Placed after the per-mode update so the activity flags reflect
            // the tick just processed, and inside `should_tick` so the
            // decision is made at the data rate rather than the (much faster)
            // animation rate.
            if rotate_enabled {
                // Keep what the rotation knows about the workload views: the
                // one on screen from its own flag, the other from a peek every
                // few seconds, so a view with nothing to show is skipped
                // instead of visited.
                match display_mode {
                    DisplayMode::Training => rotation_activity.training = train_active,
                    DisplayMode::InferenceMonitor => rotation_activity.inference = inference_active,
                    _ => {}
                }
                if backend_type == BackendType::Mock {
                    // The mock backend drives a synthetic run.
                    rotation_activity.training = true;
                }
                if rotation_activity.due() {
                    // Inference: attached, the host's models; otherwise the
                    // local monitor, which exists only on Linux. Training: a
                    // run in the bus's world, which is how an attached TUI
                    // sees a headless host's trainer.
                    rotation_activity.probe(display_mode, &tui_bus.read(), || {
                        inference_bus::inference_active(tui_bus, backend.as_ref(), || {
                            #[cfg(target_os = "linux")]
                            {
                                peek_inference_active(
                                    backend.as_ref(),
                                    backend_type,
                                    &inference_monitor,
                                    mock_started,
                                )
                            }
                            // No inference monitor off Linux, so nothing to show.
                            #[cfg(not(target_os = "linux"))]
                            {
                                false
                            }
                        })
                    });
                }
                let active = match display_mode {
                    DisplayMode::Training => train_active,
                    DisplayMode::InferenceMonitor => inference_active,
                    // Every other view draws live telemetry and is never
                    // "empty", so the activity question doesn't apply.
                    _ => true,
                };
                if rotate_since.elapsed() >= linger_for(display_mode, active) {
                    display_mode = next_rotation_mode_for(
                        display_mode,
                        rotation_activity.wants_training(),
                        rotation_activity.inference,
                        has_drawable_chip(backend.devices()),
                    );
                    force_redraw = true;
                }
            }
        } // end if should_tick

        // A message that belongs to a view goes when the view is left, and
        // an informational one after a few seconds.
        tidy_view_message(
            &mut cmd_message,
            &mut cmd_message_view,
            display_mode,
            message_clock_s,
        );
        // Clear terminal when switching modes to remove artifacts
        if display_mode != prev_display_mode {
            // Single choke point for tearing down the HivemindSweeper engine:
            // `start()` spawns five collector threads (including possible
            // `docker logs -f` children). `Hivemind::drop` is a process-exit
            // backstop, but to stop collectors PROMPTLY when you leave the
            // sweeper for another screen (rather than leaving them running
            // until process exit), ANY transition away from the sweeper —
            // regardless of which key or command caused it (~, Esc, v, a/A,
            // d/D, g, i/I, /mode, …) — calls `stop()` here, exactly once.
            // Centralizing (rather than scattering `stop()` into every exit
            // handler) means new exit paths can never forget to tear it down.
            if prev_display_mode == DisplayMode::HivemindSweeper
                && display_mode != DisplayMode::HivemindSweeper
            {
                if let Some(h) = hivemind.as_mut() {
                    h.stop();
                }
            }
            // Matching choke point for *entering* the sweeper. `~` and the
            // `/hivemind` command start the engine in their own handlers, but
            // the unattended rotation also lands here with no keypress
            // involved, and a sweeper with no collectors running draws a
            // permanently empty board. `start()` early-returns when already
            // running, so double-starting is harmless and the handlers above
            // stay as they are.
            if display_mode == DisplayMode::HivemindSweeper
                && prev_display_mode != DisplayMode::HivemindSweeper
            {
                hivemind
                    .get_or_insert_with(crate::workload::hivemind::Hivemind::new)
                    .start();
            }
            // Die 3D's view is dropped on any exit, whichever key or command
            // caused it, so the next entry starts afresh: all boards, every
            // switch at its default (auto-cuts on), an empty history (the
            // update arm re-creates the view and its clock).
            if leaves_die3d(prev_display_mode, display_mode) {
                die3d = None;
            }
            // The Insights inset is dropped the same way.
            if leaves_insights(prev_display_mode, display_mode) {
                insights_inset = None;
                insights_flags = Default::default();
            }
            // Grid's bus memory too, so the next entry is a first sight.
            if prev_display_mode == DisplayMode::Grid {
                grid_bus = Default::default();
            }
            // Any arrival at a new view — rotated to or navigated to — starts
            // its dwell fresh, so pressing a mode key never lands you on a
            // view that's about to rotate away.
            rotate_since = Instant::now();
            // The incoming view's activity is unknown until its update arm
            // runs; assume active so a view is never cut to the short glance
            // on a stale flag left by the previous one.
            train_active = true;
            inference_active = true;
            // Once per change, never on a redraw.
            tui_bus.note_view(view_name(display_mode));
            terminal.clear().ok();
            prev_display_mode = display_mode;
        }

        // Tick portrait particles once per UI frame when on the Insights screen.
        // This must happen *before* the immutable borrow inside terminal.draw().
        if do_draw && display_mode == DisplayMode::Insights {
            use crate::ui::tui::chip_portrait::tick_particles;
            portrait_tick = portrait_tick.wrapping_add(1);
            let devices_snapshot: Vec<_> = backend.devices().to_vec();
            for device in &devices_snapshot {
                let plist = portrait_particles.entry(device.index).or_default();
                if let Some(telem) = backend.telemetry(device.index) {
                    let smbus = backend.smbus_telemetry(device.index);
                    tick_particles(
                        plist,
                        telem,
                        smbus,
                        device.architecture,
                        &mut portrait_baseline,
                        device.index,
                        portrait_tick,
                        anim_cfg.portrait_max_particles(),
                    );
                }
            }
        }

        // Draw UI based on mode — only on a render tick (or just after input).
        // On data screens this is ~10 FPS; without this gate the full screen was
        // redrawn on every 16 ms input-poll wakeup (~60 FPS), wasting CPU.
        if do_draw {
            // Sample the perf meter (own CPU at most ~1/s) only when the readout
            // is toggled on, so it costs nothing by default. `perf_status` must
            // outlive the draw closure, so compute it here.
            if show_perf {
                perf_meter.maybe_sample_cpu();
            }
            let perf_status = if show_perf {
                Some(perf_meter.status_string())
            } else {
                None
            };
            let perf_arg = perf_status.as_deref();
            // Compute throttle hint before the draw closure (borrow safety: status_hint()
            // returns Option<&'static str> so no lifetime issue, but keep pattern consistent
            // with perf_arg to avoid any future borrow conflicts inside the closure).
            let throttle_hint = throttle_state.status_hint();
            // `/serve` status indicator: `◉ serving :PORT · N clients` while a
            // publisher is held, absent otherwise. Built as an owned `String`
            // (rather than borrowed inside the draw closure) for the same
            // borrow-safety/consistency reasons as `perf_arg`/`throttle_hint`
            // above — `client_count()` also changes every tick, so this is
            // recomputed fresh each draw rather than cached.
            #[cfg(feature = "remote")]
            let serve_status = publisher.as_ref().map(|p| {
                format!(
                    "◉ serving :{} · {} clients",
                    p.bind_addr().port(),
                    p.client_count()
                )
            });
            #[cfg(feature = "remote")]
            let serve_hint = serve_status.as_deref();
            #[cfg(not(feature = "remote"))]
            let serve_hint: Option<&str> = None;
            // `bus: <path>` / `bus: replay` when the bus is not this
            // process's own live bus; nothing otherwise.
            let bus_hint = bus_status_hint(tui_bus);
            // Whether `proc_rows` above was actually built via the TT-filtered
            // path this cycle — only possible on Linux/procfs builds (see the
            // proc_rows assignments). Drives the process panel's empty-state
            // message so "no TT processes" reads differently from "no host
            // processes at all".
            #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
            let tt_filtered = crate::cli::backend_shows_only_tt(backend_type);
            #[cfg(not(all(target_os = "linux", feature = "linux-procfs")))]
            let tt_filtered = false;
            // Honest-labeling note for the process panel: `Some` only while
            // `remote_proc_rows` (computed above) is `None` under `--remote` —
            // i.e. the list below is still LOCAL processes, not the remote
            // box's. See `remote_local_fallback_note`.
            // Before the first scan lands (`host_cpu_primed` is set then)
            // the panel says it is scanning (`SCANNING_NOTE`).
            let remote_note = remote_local_fallback_note(backend_type, has_remote_proc_rows)
                .or((!host_cpu_primed).then_some(SCANNING_NOTE));
            // The rows the panel actually renders this frame: the remote list
            // when present, else the local scan.
            let display_proc_rows: &[ProcRow] = remote_proc_rows.as_deref().unwrap_or(&proc_rows);

            // ── Reset takeover: tick + cleanup ─────────────────────────────
            // Settled before this frame decides what to render.
            reset_status::tick_takeover(
                &mut takeover,
                &mut reset_detector,
                last_takeover_tick.elapsed(),
            );
            last_takeover_tick = Instant::now();

            // Status-bar reset segment for this frame (None once expired).
            let reset_seg = reset_status.text(Instant::now());

            // The bus as Die 3D and the Insights inset read it this frame
            // (their effects are timed by its clock). Taken only for those
            // two screens.
            let bus_world = matches!(
                display_mode,
                DisplayMode::Die3d | DisplayMode::Insights | DisplayMode::Plugin(_)
            )
            .then(|| tui_bus.read());
            let bus_world = bus_world
                .as_ref()
                .map(|w| w as &dyn tt_toplike_bus::WorldRead);
            // The legend's backdrop line: the view's setting, and whether its
            // signals are estimates.
            let backdrop_legend = (
                backdrop_settings.choice(view_name(display_mode)),
                shared_backdrop.estimated(),
            );
            // The splash (if it is up) stops and clears before the first frame.
            splash::first_frame();
            let draw_start = Instant::now();
            let mut viz_outcome = None;
            terminal
                .draw(|f| {
                    // Clear frame with explicit black background for tmux compatibility
                    f.render_widget(
                        Block::default().style(Style::default().bg(colors::canvas_bg())),
                        f.area(),
                    );

                    match display_mode {
                        DisplayMode::Plugin(h) => {
                            viz_outcome = Some(viz_host.render(h, f, bus_world))
                        }
                        DisplayMode::Insights => {
                            render_insights(
                                f,
                                backend,
                                display_proc_rows,
                                process_cursor,
                                kill_confirm.as_ref(),
                                cli,
                                &portrait_particles,
                                &portrait_baseline,
                                fleet_cursor,
                                fleet_zoom_start,
                                host_cpu_pct,
                                host_mem_used,
                                host_mem_total,
                                tt_filtered,
                                remote_note,
                                // The inset, only while its rect exists (the
                                // renderer checks again).
                                insights_inset.as_ref(),
                                bus_world,
                                insights_inset_started.elapsed().as_secs_f64(),
                                &insights_flags,
                                #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                                &serving_metrics,
                            );
                        }
                        DisplayMode::Grid => {
                            render_grid_mode(f, backend);
                            let area = f.area();
                            grid_bus::draw_grid(
                                f.buffer_mut(),
                                area,
                                backend.devices(),
                                grid_bus.fx(),
                            );
                        }
                        DisplayMode::InferenceMonitor => {
                            render_snake_view(f, &snake, &inference_roster, &inference_band);
                        }
                        DisplayMode::Starfield => {
                            if let Some(ref sf) = starfield {
                                ui_visualization(f, sf, backend);
                            }
                        }
                        DisplayMode::MemoryCastle => {
                            if let Some(ref tg) = memory_castle {
                                ui_memory_castle(f, tg, backend);
                            }
                        }
                        DisplayMode::MemoryFlow => {
                            if let Some(ref mf) = memory_flow {
                                ui_memory_flow(f, mf, backend);
                            }
                        }
                        DisplayMode::Arcade => {
                            if let Some(ref arc) = arcade {
                                ui_arcade(f, arc, backend);
                            }
                        }
                        DisplayMode::Defrag => {
                            if let Some(ref dv) = defrag {
                                ui_defrag(f, dv, backend);
                            }
                        }
                        DisplayMode::HivemindSweeper => {
                            if let Some(ref h) = hivemind {
                                // KITT scanner bar: advanced once per animated
                                // redraw, driven by total board activity (see
                                // `FeedAgg::total_rate`) — idle is brisk, dim,
                                // and wide; busy slows down and focuses into a
                                // bright core (see `hivemind_view::KittScanner`).
                                let kitt_activity =
                                    hm_bus.kitt_activity(h.feed().total_rate(), Instant::now());
                                kitt.advance(kitt_activity);
                                hivemind_view::render_hivemind(
                                    f,
                                    f.area(),
                                    h,
                                    &hm_bus,
                                    hm_cursor,
                                    hm_auto,
                                    hm_unified,
                                    hm_sev,
                                    &kitt,
                                );
                            }
                        }
                        DisplayMode::Die3d => {
                            if let Some(ref dv) = die3d {
                                ui_die3d(f, dv, bus_world, die3d_started.elapsed().as_secs_f64());
                            }
                        }
                        DisplayMode::Saga => {
                            let flags = saga_view::SagaFlags {
                                stopped: false,
                                why: saga_why,
                                focus: saga_focus,
                                zoom: saga_zoom,
                            };
                            ui_saga(
                                f,
                                saga,
                                &saga_party,
                                loaded_config.saga.enabled,
                                flags,
                                saga_frame,
                            );
                        }
                        DisplayMode::Training => {
                            // Under `--mock` the state comes from the
                            // synthetic run rather than a /proc scan; the
                            // header marks it so it can't be mistaken for a
                            // real one.
                            if let Some(ref tv) = train_view {
                                if let Some(ref st) = mock_train_state {
                                    ui_train(f, tv, st, backend);
                                } else if let Some(ref tm) = train_monitor {
                                    ui_train(f, tv, tm.state(), backend);
                                }
                            }
                        }
                    }

                    // The shared backdrop, in the blank cells the view left.
                    let backdrop_area = backdrop_bus::area(f.area(), STATUS_BAR_ROWS as u16);
                    shared_backdrop.draw(f.buffer_mut(), backdrop_area, view_name(display_mode));

                    // ── Global status bar (all modes) ─────────────────────────
                    render_global_statusbar(
                        f,
                        backend,
                        display_mode,
                        perf_arg,
                        throttle_hint,
                        serve_hint,
                        bus_hint,
                        reset_seg.as_ref(),
                    );

                    // ── Command bar overlay (all modes) ───────────────────────
                    if cmd_mode || cmd_message.is_some() {
                        let msg_ref = cmd_message.as_ref().map(|(s, e)| (s.as_str(), *e));
                        render_command_bar(f, &cmd_buf, msg_ref);
                    }

                    // ── Floating overlay panel (legend / help / explain) ───────
                    if let Some(kind) = overlay {
                        let plugins = viz_host.help_rows(kind);
                        render_overlay_panel_with(f, kind, display_mode, backdrop_legend, &plugins);
                    }

                    // ── Reset takeover (full-screen, drawn over everything) ──
                    if let Some(t) = &takeover {
                        t.render(f, f.area());
                    }
                })
                .map_err(|e| TTTopError::Terminal(e.to_string()))?;
            // A plugin that crashed or went away closes: back to Insights,
            // with the reason on the status line for a few seconds.
            if let Some(why) = viz_host::active(display_mode)
                .zip(viz_outcome)
                .and_then(|(h, o)| viz_host.leave_message(h, &o))
            {
                display_mode = DisplayMode::Insights;
                cmd_message = Some((why, false));
                cmd_message_view = ViewMessage::tag(&cmd_message, display_mode, message_clock_s);
            }
            perf_meter.record_frame(draw_start.elapsed());
            crate::startup_log::frame(draw_start.elapsed(), draw_start - iter_start);
        } // end if do_draw

        // Input always polls at 16 ms so keystrokes respond immediately.
        let input_poll = Duration::from_millis(16);
        if event::poll(input_poll).map_err(|e| TTTopError::Terminal(e.to_string()))? {
            // Any input event redraws on the next iteration, regardless of the
            // FPS cadence, so the screen reflects the keystroke immediately.
            force_redraw = true;
            match event::read().map_err(|e| TTTopError::Terminal(e.to_string()))? {
                Event::FocusGained => {
                    throttle_state.focused = true;
                }
                Event::FocusLost => {
                    throttle_state.focused = false;
                }
                Event::Resize(width, height) => {
                    // Drop all size-dependent visualizations so they reinitialize
                    // at the new dimensions on the next loop iteration.
                    starfield = None;
                    memory_castle = None;
                    memory_flow = None;
                    arcade = None;
                    defrag = None;
                    train_view = None;
                    // Die 3D keeps its state (switches, history, load
                    // calibration, camera) and its clock across a resize;
                    // only its size and size-dependent caches change.
                    resize_die3d(&mut die3d, width, height);
                    // The inset follows too, so a redraw before the next tick
                    // never draws a stale size.
                    resize_inset(
                        &mut insights_inset,
                        inset_rect_for(width, height, backend.devices(), fleet_zoom_start),
                    );
                    terminal.clear().ok();
                }
                // ── Reset takeover intercepts all keystrokes while active ──────
                // Tried before the general key-handling arm below so a
                // takeover in progress consumes the keypress entirely (any
                // key skips straight to the animation's "done" tail) rather
                // than also falling through to mode/view keybindings.
                Event::Key(key) if key.kind == KeyEventKind::Press && takeover.is_some() => {
                    // Any key skips; during a demo Esc and q/Q end it instead.
                    if let Some(t) = takeover.as_mut() {
                        reset_status::apply_key_action(t, key.code);
                    }
                }
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    // ── Command mode intercepts all keystrokes ─────────────────
                    if cmd_mode {
                        match key.code {
                            KeyCode::Esc => {
                                cmd_mode = false;
                                cmd_buf.clear();
                                cmd_message = None;
                            }
                            KeyCode::Enter => {
                                // `/remote` is dispatched here (not in
                                // execute_command) because connecting needs the
                                // live backend/backend_type, which execute_command
                                // doesn't get. It also runs OFF the render thread
                                // (see spawn_remote_worker) so mDNS discovery and
                                // the WebSocket connect never freeze the UI — the
                                // outcome is applied later when the worker reports
                                // back (see the pending_remote poll below).
                                // Everything else flows through execute_command.
                                let verb = cmd_buf
                                    .trim()
                                    .trim_start_matches('/')
                                    .split_whitespace()
                                    .next()
                                    .unwrap_or("")
                                    .to_lowercase();

                                // Any command other than a repeated `/wrap` drops a
                                // pending wrap confirmation — see the `wrap` branch
                                // below for why one might be stashed, and `hm_pending_wrap`'s
                                // declaration for the reasoning on clearing it here.
                                if verb != "wrap" {
                                    hm_pending_wrap = None;
                                }

                                if verb == "remote" {
                                    #[cfg(feature = "remote")]
                                    {
                                        let arg = cmd_buf
                                            .trim()
                                            .trim_start_matches('/')
                                            .split_once(char::is_whitespace)
                                            .map(|(_, rest)| rest)
                                            .unwrap_or("")
                                            .trim()
                                            .to_string();
                                        // Connecting swaps the backend, which a
                                        // recording or served bus refuses.
                                        // Discovery alone (no argument) is fine.
                                        let refusal = if arg.is_empty() {
                                            None
                                        } else {
                                            tui_bus.switch_refusal()
                                        };
                                        if let Some(why) = refusal {
                                            cmd_message = Some((why, true));
                                        } else {
                                            // Show progress immediately; the worker
                                            // replaces this when it finishes.
                                            cmd_message = Some((
                                                if arg.is_empty() {
                                                    "discovering boxes…".to_string()
                                                } else {
                                                    format!("connecting to {}…", arg)
                                                },
                                                false,
                                            ));
                                            pending_remote = Some(spawn_remote_worker(
                                                arg,
                                                remote_boxes.clone(),
                                                config.clone(),
                                            ));
                                        }
                                    }
                                    #[cfg(not(feature = "remote"))]
                                    {
                                        cmd_message = Some((
                                            "remote unavailable (built without the 'remote' feature)"
                                                .to_string(),
                                            true,
                                        ));
                                    }
                                } else if verb == "serve" {
                                    // `/serve` is dispatched here (not in
                                    // execute_command) for the same reason
                                    // `/remote` is: starting/stopping needs the
                                    // live backend (for `snapshot_json()`) and
                                    // mutates the loop's `publisher` slot,
                                    // neither of which execute_command has
                                    // access to. Unlike `/remote` this runs
                                    // INLINE (no off-thread worker) because
                                    // `TelemetryPublisher::spawn` binds
                                    // synchronously and returns fast — see the
                                    // `--serve` auto-start comment above for
                                    // why that's safe on the render thread.
                                    #[cfg(feature = "remote")]
                                    {
                                        let arg = cmd_buf
                                            .trim()
                                            .trim_start_matches('/')
                                            .split_once(char::is_whitespace)
                                            .map(|(_, rest)| rest)
                                            .unwrap_or("")
                                            .trim()
                                            .to_string();
                                        match parse_serve_command(&arg) {
                                            ServeCmd::Stop => {
                                                cmd_message = Some((
                                                    if publisher.take().is_some() {
                                                        "stopped serving".to_string()
                                                    } else {
                                                        "not serving".to_string()
                                                    },
                                                    false,
                                                ));
                                            }
                                            ServeCmd::Bad(reason) => {
                                                cmd_message = Some((reason, true));
                                            }
                                            ServeCmd::Start(spec) => {
                                                if let Some(existing) = publisher.as_ref() {
                                                    cmd_message = Some((
                                                        format!(
                                                            "already serving on {}",
                                                            existing.bind_addr()
                                                        ),
                                                        false,
                                                    ));
                                                } else if backend.snapshot_json().is_none() {
                                                    cmd_message = Some((
                                                        format!(
                                                            "/serve: broadcast {SERVE_NEEDS_JSON_HYBRID}"
                                                        ),
                                                        true,
                                                    ));
                                                } else {
                                                    let bind_spec = spec.unwrap_or_else(|| {
                                                        format!(
                                                            "0.0.0.0:{}",
                                                            crate::cli::DEFAULT_SERVE_PORT
                                                        )
                                                    });
                                                    match crate::cli::parse_serve_bind(&bind_spec)
                                                        .and_then(|addr| {
                                                            crate::backend::TelemetryPublisher::spawn(
                                                                addr,
                                                            )
                                                            .map_err(|e| e.to_string())
                                                        }) {
                                                        Ok(p) => {
                                                            cmd_message = Some((
                                                                format!(
                                                                    "serving on {} — plaintext, unauthed, trusted-LAN only",
                                                                    p.bind_addr()
                                                                ),
                                                                false,
                                                            ));
                                                            publisher = Some(p);
                                                        }
                                                        Err(e) => {
                                                            cmd_message = Some((e, true));
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    #[cfg(not(feature = "remote"))]
                                    {
                                        cmd_message = Some((
                                            "serve unavailable (built without the 'remote' feature)"
                                                .to_string(),
                                            true,
                                        ));
                                    }
                                } else if verb == "rotate" {
                                    // Handled here rather than in
                                    // `execute_command` because the rotation
                                    // lives in the loop's own state, which
                                    // that function cannot reach — the same
                                    // reason `/hivemind` is intercepted below.
                                    // `/rotate` toggles; `/rotate on|off` is
                                    // explicit, so a script or a kiosk unit
                                    // can set a known state rather than
                                    // flipping whatever it happens to find.
                                    let arg = cmd_buf
                                        .trim()
                                        .trim_start_matches('/')
                                        .split_once(char::is_whitespace)
                                        .map(|(_, rest)| rest.trim().to_ascii_lowercase())
                                        .unwrap_or_default();
                                    let want = match arg.as_str() {
                                        "" => Some(!rotate_enabled),
                                        "on" | "start" => Some(true),
                                        "off" | "stop" => Some(false),
                                        _ => None,
                                    };
                                    match want {
                                        Some(v) => {
                                            rotate_enabled = v;
                                            rotate_since = Instant::now();
                                            cmd_message = Some((
                                                if v {
                                                    "rotation on — cycling the views (R to stop)"
                                                        .to_string()
                                                } else {
                                                    "rotation off".to_string()
                                                },
                                                false,
                                            ));
                                        }
                                        None => {
                                            cmd_message = Some((
                                                format!("rotate: expected on|off, got '{arg}'"),
                                                true,
                                            ));
                                        }
                                    }
                                    force_redraw = true;
                                } else if verb == "hivemind"
                                    || (verb == "mode"
                                        && cmd_buf
                                            .trim()
                                            .trim_start_matches('/')
                                            .split_once(char::is_whitespace)
                                            .map(|(_, rest)| rest.trim())
                                            .unwrap_or("")
                                            == "hivemind")
                                {
                                    // `/hivemind` and `/mode hivemind` both land here (not
                                    // in `execute_command`'s "mode" match) because entering
                                    // needs to *start the engine*, and `execute_command`
                                    // has no access to the loop's `hivemind` slot. This
                                    // mirrors the `~` key handler exactly: remember where
                                    // we came from, switch, start (idempotent — safe even
                                    // if already running). See `execute_command`'s
                                    // `"hivemind"` mode-arm doc comment for the thin-alias
                                    // fallback this leaves in place for direct callers.
                                    if display_mode != DisplayMode::HivemindSweeper {
                                        prev_mode = display_mode;
                                        display_mode = DisplayMode::HivemindSweeper;
                                    }
                                    hivemind
                                        .get_or_insert_with(
                                            crate::workload::hivemind::Hivemind::new,
                                        )
                                        .start();
                                    cmd_message =
                                        Some(("hivemindsweeper active".to_string(), false));
                                } else if verb == "watch" {
                                    let arg = cmd_buf
                                        .trim()
                                        .trim_start_matches('/')
                                        .split_once(char::is_whitespace)
                                        .map(|(_, rest)| rest)
                                        .unwrap_or("")
                                        .trim()
                                        .to_string();
                                    match parse_hivemind_cmd(&arg) {
                                        HmCmd::WatchPath(path) => {
                                            hivemind
                                                .get_or_insert_with(
                                                    crate::workload::hivemind::Hivemind::new,
                                                )
                                                .add_watch_path(path.clone());
                                            if display_mode != DisplayMode::HivemindSweeper {
                                                prev_mode = display_mode;
                                                display_mode = DisplayMode::HivemindSweeper;
                                            }
                                            cmd_message = Some((
                                                format!("watching {}", path.display()),
                                                false,
                                            ));
                                        }
                                        HmCmd::WatchPid(pid) => {
                                            hivemind
                                                .get_or_insert_with(
                                                    crate::workload::hivemind::Hivemind::new,
                                                )
                                                .add_watch_pid(pid);
                                            if display_mode != DisplayMode::HivemindSweeper {
                                                prev_mode = display_mode;
                                                display_mode = DisplayMode::HivemindSweeper;
                                            }
                                            cmd_message =
                                                Some((format!("watching pid {}", pid), false));
                                        }
                                        HmCmd::Bad(reason) => {
                                            cmd_message =
                                                Some((format!("watch: {}", reason), true));
                                        }
                                        HmCmd::Wrap(_) => {
                                            unreachable!("parse_hivemind_cmd never returns Wrap")
                                        }
                                    }
                                } else if verb == "wrap" {
                                    let arg = cmd_buf
                                        .trim()
                                        .trim_start_matches('/')
                                        .split_once(char::is_whitespace)
                                        .map(|(_, rest)| rest)
                                        .unwrap_or("")
                                        .trim()
                                        .to_string();
                                    match parse_hivemind_cmd_wrap(&arg) {
                                        HmCmd::Wrap(argv) => {
                                            if hm_pending_wrap.as_ref() == Some(&argv) {
                                                // Confirmed — same argv typed twice in a
                                                // row. This is the one place in
                                                // HivemindSweeper that spawns a process,
                                                // hence the gate.
                                                hm_pending_wrap = None;
                                                match hivemind
                                                    .get_or_insert_with(
                                                        crate::workload::hivemind::Hivemind::new,
                                                    )
                                                    .add_wrap(argv.clone())
                                                {
                                                    Ok(()) => {
                                                        if display_mode
                                                            != DisplayMode::HivemindSweeper
                                                        {
                                                            prev_mode = display_mode;
                                                            display_mode =
                                                                DisplayMode::HivemindSweeper;
                                                        }
                                                        cmd_message = Some((
                                                            format!("wrapping: {}", argv.join(" ")),
                                                            false,
                                                        ));
                                                    }
                                                    Err(e) => {
                                                        cmd_message =
                                                            Some((format!("wrap: {}", e), true));
                                                    }
                                                }
                                            } else {
                                                // First ask: stash it and require the
                                                // exact same command again to confirm —
                                                // nothing is spawned yet.
                                                hm_pending_wrap = Some(argv.clone());
                                                cmd_message = Some((
                                                    format!(
                                                        "wrap runs `{}` — re-run /wrap {} to confirm",
                                                        argv.join(" "),
                                                        argv.join(" ")
                                                    ),
                                                    false,
                                                ));
                                            }
                                        }
                                        HmCmd::Bad(reason) => {
                                            cmd_message = Some((format!("wrap: {}", reason), true));
                                        }
                                        HmCmd::WatchPath(_) | HmCmd::WatchPid(_) => {
                                            unreachable!(
                                                "parse_hivemind_cmd_wrap never returns Watch*"
                                            )
                                        }
                                    }
                                } else if verb == "arcade" {
                                    // `/arcade layout ...`; the old `/arcade
                                    // cloudfield` only says the arcade carries no
                                    // backdrop.
                                    let arg = cmd_buf
                                        .trim()
                                        .trim_start_matches('/')
                                        .split_once(char::is_whitespace)
                                        .map(|(_, rest)| rest)
                                        .unwrap_or("");
                                    cmd_message = arcade_switch(
                                        ArcadeInput::Command(arg),
                                        display_mode,
                                        ArcadeSwitch {
                                            arcade: &mut arcade,
                                            config: &mut arcade_config,
                                            cycle: &mut arcade_cycle,
                                        },
                                        backend.as_ref(),
                                    );
                                    cmd_message_view = ViewMessage::tag(
                                        &cmd_message,
                                        display_mode,
                                        message_clock_s,
                                    );
                                    force_redraw = true;
                                } else if verb == "backdrop" {
                                    // `/backdrop [off|scene|sky|clouds]` for the view
                                    // on screen; the next update applies it.
                                    let arg = cmd_buf
                                        .trim()
                                        .trim_start_matches('/')
                                        .split_once(char::is_whitespace)
                                        .map(|(_, rest)| rest)
                                        .unwrap_or("");
                                    cmd_message = Some(crate::animation::backdrop::command(
                                        arg,
                                        view_name(display_mode),
                                        &mut backdrop_settings,
                                    ));
                                    cmd_message_view = ViewMessage::tag(
                                        &cmd_message,
                                        display_mode,
                                        message_clock_s,
                                    );
                                    force_redraw = true;
                                } else if crate::animation::die3d::commands::is_command(&verb) {
                                    // A Die 3D setting. It belongs to the open view, so it
                                    // is dispatched here, where the view is, and not in
                                    // `execute_command`, which has no view.
                                    let arg = cmd_buf
                                        .trim()
                                        .trim_start_matches('/')
                                        .split_once(char::is_whitespace)
                                        .map(|(_, rest)| rest)
                                        .unwrap_or("")
                                        .trim()
                                        .to_string();
                                    cmd_message = Some(match (display_mode, die3d.as_mut()) {
                                        (DisplayMode::Die3d, Some(dv)) => {
                                            let out = dv.command(
                                                &verb,
                                                &arg,
                                                die3d_started.elapsed().as_secs_f64(),
                                            );
                                            // `/clouds` is the view's backdrop
                                            // setting: clouds or off.
                                            if verb == "clouds" {
                                                let _ = backdrop_settings.set(
                                                    "die3d",
                                                    dv.clouds_on().then_some(
                                                        crate::animation::backdrop::BackdropKind::Clouds,
                                                    ),
                                                );
                                            }
                                            out
                                        }
                                        _ => (
                                            format!(
                                                "/{verb} is a {} command (press 3 to open it)",
                                                crate::animation::DIE3D_DISPLAY_NAME
                                            ),
                                            true,
                                        ),
                                    });
                                    force_redraw = true;
                                } else {
                                    let (msg, is_err, should_quit) = execute_command(
                                        &cmd_buf,
                                        &mut display_mode,
                                        &mut ui_poll_rate_anim,
                                        &mut ui_poll_rate_data,
                                        anim_cfg.sensitivity,
                                        &mut overlay,
                                        &mut throttle_state,
                                    );
                                    if should_quit {
                                        return Ok(());
                                    }
                                    // `/mode <id>` and `/viz <id>` for plugins.
                                    let (msg, is_err) = viz_host.command_fallthrough(
                                        &cmd_buf,
                                        (msg, is_err),
                                        &mut display_mode,
                                    );
                                    // Empty message (e.g. /help opens overlay) →
                                    // don't leave a blank command bar on screen.
                                    cmd_message = if msg.is_empty() {
                                        None
                                    } else {
                                        Some((msg, is_err))
                                    };
                                }
                                cmd_mode = false;
                                cmd_buf.clear();
                            }
                            KeyCode::Backspace => {
                                cmd_buf.pop();
                            }
                            KeyCode::Char(c) => {
                                cmd_buf.push(c);
                            }
                            _ => {}
                        }
                    } else {
                        // Any keypress dismisses an open overlay, except the three
                        // toggle hotkeys which flip it (handled explicitly below).
                        // We reset here so every arm below starts from a clean slate;
                        // the toggle arms then set it back to the desired panel.
                        let prior_overlay = overlay.take();

                        match key.code {
                            // ── HivemindSweeper in-mode keys (cursor/feed) ─────────
                            // Scoped to `display_mode == HivemindSweeper` via match
                            // guards so these never shadow the same letters' meanings
                            // elsewhere (`k`/`K` = kill-confirm in Insights, arrows =
                            // fleet nav in Insights — all guarded to their own modes).
                            // Cursor-right is bound to the Right arrow only, NOT `l`:
                            // `l` intentionally falls through to the unguarded legend
                            // toggle below, so it opens the legend here exactly as it
                            // does in every other mode (vim `h`/`j`/`k` still move the
                            // cursor, and Right covers rightward movement).
                            // Hand the focus back to the sweeper. Guarded to
                            // the mode so Insights' own Enter (portrait zoom)
                            // is untouched.
                            KeyCode::Enter if display_mode == DisplayMode::HivemindSweeper => {
                                hm_auto = true;
                                force_redraw = true;
                            }
                            KeyCode::Char('h') | KeyCode::Left
                                if display_mode == DisplayMode::HivemindSweeper =>
                            {
                                hm_cursor.1 = hm_cursor.1.saturating_sub(1);
                                hm_auto = false;
                            }
                            KeyCode::Right if display_mode == DisplayMode::HivemindSweeper => {
                                if let Some(h) = hivemind.as_ref() {
                                    let rows = hivemind_view::board_rows(h, Instant::now());
                                    if let Some(max_col) =
                                        rows.first().map(|r| r.cells.len().saturating_sub(1))
                                    {
                                        hm_cursor.1 = (hm_cursor.1 + 1).min(max_col);
                                        hm_auto = false;
                                    }
                                }
                            }
                            KeyCode::Char('k') | KeyCode::Up
                                if display_mode == DisplayMode::HivemindSweeper =>
                            {
                                hm_cursor.0 = hm_cursor.0.saturating_sub(1);
                                hm_auto = false;
                            }
                            KeyCode::Char('j') | KeyCode::Down
                                if display_mode == DisplayMode::HivemindSweeper =>
                            {
                                if let Some(h) = hivemind.as_ref() {
                                    let rows = hivemind_view::board_rows(h, Instant::now());
                                    let max_row = rows.len().saturating_sub(1);
                                    hm_cursor.0 = (hm_cursor.0 + 1).min(max_row);
                                    hm_auto = false;
                                }
                            }
                            KeyCode::Char('f') if display_mode == DisplayMode::HivemindSweeper => {
                                // Toggle unified feed: show every event (subject to
                                // the severity floor) instead of just the selected
                                // board cell's.
                                hm_unified = !hm_unified;
                            }
                            KeyCode::Char('s') if display_mode == DisplayMode::HivemindSweeper => {
                                // Cycle the feed's severity floor upward, wrapping
                                // back to Trace after Error.
                                use crate::workload::hivemind::Severity;
                                hm_sev = match hm_sev {
                                    Severity::Trace => Severity::Info,
                                    Severity::Info => Severity::Notice,
                                    Severity::Notice => Severity::Warn,
                                    Severity::Warn => Severity::Error,
                                    Severity::Error => Severity::Trace,
                                };
                            }
                            // ── Overlay toggle hotkeys (l / ? / !) ─────────────────
                            KeyCode::Char('l') => {
                                overlay = if prior_overlay == Some(OverlayPanel::Legend) {
                                    None
                                } else {
                                    Some(OverlayPanel::Legend)
                                };
                            }
                            KeyCode::Char('?') => {
                                overlay = if prior_overlay == Some(OverlayPanel::Help) {
                                    None
                                } else {
                                    Some(OverlayPanel::Help)
                                };
                            }
                            KeyCode::Char('!') => {
                                overlay = if prior_overlay == Some(OverlayPanel::Explain) {
                                    None
                                } else {
                                    Some(OverlayPanel::Explain)
                                };
                            }
                            KeyCode::Char('P') => {
                                show_perf = !show_perf;
                                force_redraw = true;
                            }
                            KeyCode::Char('i') | KeyCode::Char('I') => {
                                // Toggle between the dedicated Inference Server Monitor and
                                // Insights: `i` from anywhere opens the monitor (remembering
                                // where we came from), and `i` while in the monitor lands on
                                // Insights specifically — the two pair as a quick back-and-forth.
                                // (Esc, by contrast, backs out to `prev_mode` — wherever you
                                // came from — see the Esc handler.)
                                if display_mode != DisplayMode::InferenceMonitor {
                                    prev_mode = display_mode;
                                    display_mode = DisplayMode::InferenceMonitor;
                                } else {
                                    display_mode = DisplayMode::Insights;
                                }
                                force_redraw = true;
                            }
                            KeyCode::Char('~') => {
                                // Toggle the HivemindSweeper board+feed view — mirrors
                                // the `i`/`I` handler above: entering remembers
                                // `prev_mode` and starts the engine. Leaving (via `~`
                                // again) hands off teardown to the mode-transition
                                // choke point above — every exit path must call
                                // `stop()` to stop collectors promptly, and that's
                                // now centralized there rather than living here.
                                if display_mode != DisplayMode::HivemindSweeper {
                                    prev_mode = display_mode;
                                    display_mode = DisplayMode::HivemindSweeper;
                                    hivemind
                                        .get_or_insert_with(
                                            crate::workload::hivemind::Hivemind::new,
                                        )
                                        .start();
                                } else {
                                    display_mode = back_target(display_mode, prev_mode);
                                }
                                force_redraw = true;
                            }
                            // ── Die 3D keys ([ ] and Space) ────────────────────
                            // Checked before the general character arms so the
                            // view consumes them. They are the keys that mean the
                            // same in every view (change board, nudge); the view's
                            // own settings are slash commands. `die3d_key_for` is
                            // `None` outside the mode, so nothing else is
                            // shadowed.
                            KeyCode::Char(c) if die3d_key_for(display_mode, c).is_some() => {
                                if let (Some(k), Some(dv)) =
                                    (die3d_key_for(display_mode, c), die3d.as_mut())
                                {
                                    dv.handle_key(k, die3d_started.elapsed().as_secs_f64());
                                }
                                force_redraw = true;
                            }
                            // The arrows move the window over a scene too big
                            // for the terminal (`die3d_pan_for` is `None` outside
                            // the mode and for any other key).
                            code if die3d_pan_for(display_mode, code).is_some() => {
                                if let (Some(k), Some(dv)) =
                                    (die3d_pan_for(display_mode, code), die3d.as_mut())
                                {
                                    dv.handle_key(k, die3d_started.elapsed().as_secs_f64());
                                }
                                force_redraw = true;
                            }
                            // ── Saga keys ──────────────────────────────────
                            // In Saga only (`saga_key_for`): `y` shows or
                            // hides each chronicle line's cause (Insights
                            // keeps `y` for its kill dialog), `[` and `]`
                            // move the party view's focus from floor to
                            // floor (Die 3D keeps them for its boards), and
                            // `z` draws the focused floor alone or goes back
                            // to the grid.
                            KeyCode::Char(c) if saga_key_for(display_mode, c) => {
                                let floors = saga
                                    .map_or(1, |d| d.published().state.world.floors.len())
                                    .max(1);
                                match c {
                                    saga_view::PREV_FLOOR_KEY => {
                                        saga_focus = saga_focus_step(saga_focus, floors, false);
                                    }
                                    saga_view::NEXT_FLOOR_KEY => {
                                        saga_focus = saga_focus_step(saga_focus, floors, true);
                                    }
                                    saga_view::ZOOM_KEY => saga_zoom = !saga_zoom,
                                    _ => saga_why = !saga_why,
                                }
                                force_redraw = true;
                            }
                            KeyCode::Char(saga_view::ENTRY_KEY) => {
                                // Toggle Saga, like `3` for Die 3D. The
                                // story keeps running off screen (the
                                // driver's thread), so leaving drops nothing.
                                let (m, p) = saga_toggle(display_mode, prev_mode);
                                display_mode = m;
                                prev_mode = p;
                                force_redraw = true;
                            }
                            KeyCode::Char('3') => {
                                // Toggle the Die 3D view, like `t` for Training. The
                                // view is dropped at the mode-transition choke point
                                // on any exit, so each entry starts afresh on all
                                // boards with every switch at its default.
                                let (m, p) = die3d_toggle(display_mode, prev_mode);
                                display_mode = m;
                                prev_mode = p;
                                force_redraw = true;
                            }
                            KeyCode::Char('t') => {
                                // Toggle the Training view — mirrors the `~` handler
                                // above: entering remembers `prev_mode`, leaving (via
                                // `t` again, or Esc) hands back to it. Training owns no
                                // threads (`TrainMonitor` is polled inline each tick),
                                // so unlike HivemindSweeper there is nothing for the
                                // mode-transition choke point to tear down.
                                if display_mode == DisplayMode::Training {
                                    display_mode = back_target(display_mode, prev_mode);
                                } else {
                                    prev_mode = display_mode;
                                    display_mode = DisplayMode::Training;
                                }
                                force_redraw = true;
                            }
                            KeyCode::Char('R') => {
                                // Toggle the unattended rotation. Capital `R`
                                // because lowercase `r` is force-refresh; the
                                // two are unrelated, but `R` is the only free
                                // key with the right mnemonic.
                                rotate_enabled = !rotate_enabled;
                                // Starting the rotation gives the current view
                                // a full dwell rather than advancing on
                                // whatever time had already elapsed.
                                rotate_since = Instant::now();
                                cmd_message = Some((
                                    if rotate_enabled {
                                        "rotation on — cycling the views (R to stop)".to_string()
                                    } else {
                                        "rotation off".to_string()
                                    },
                                    false,
                                ));
                                force_redraw = true;
                            }
                            KeyCode::Char('/') => {
                                // Open command bar — clears any previous result message
                                cmd_mode = true;
                                cmd_buf.clear();
                                cmd_message = None;
                                // overlay already cleared above
                            }
                            KeyCode::Char('q') => {
                                return Ok(());
                            }
                            KeyCode::Esc => {
                                // Cancel an in-flight /remote wait first: drop the
                                // receiver so the worker's send fails harmlessly
                                // (it finishes on its own), then clear the
                                // "discovering…/connecting…" status line.
                                #[cfg(feature = "remote")]
                                if pending_remote.take().is_some() {
                                    cmd_message = Some(("remote cancelled".to_string(), false));
                                    // Handled — skip the dismiss chain below.
                                    force_redraw = true;
                                    continue;
                                }
                                // Dismiss command message, zoom, kill confirm (in that order).
                                // Overlays are already dismissed by the take() above.
                                if prior_overlay.is_some() {
                                    // Was showing overlay — already cleared, nothing else to do.
                                } else if cmd_message.is_some() {
                                    cmd_message = None;
                                } else if fleet_zoom_start.is_some() {
                                    // Zoom out from portrait drill-down back to galaxy overview.
                                    fleet_zoom_start = None;
                                } else if display_mode == DisplayMode::HivemindSweeper {
                                    // Back out of the sniffer view to wherever the user
                                    // came from; the mode-transition choke point above
                                    // stops the engine's collector threads.
                                    display_mode = back_target(display_mode, prev_mode);
                                } else if display_mode == DisplayMode::InferenceMonitor {
                                    // Back out of the dedicated Inference Server Monitor
                                    // view to wherever the user came from (see the
                                    // `i`/`I` handler above) rather than quitting.
                                    display_mode = back_target(display_mode, prev_mode);
                                } else if display_mode == DisplayMode::Training {
                                    // Back out of the Training view to wherever the
                                    // user came from (see the `t` handler above).
                                    display_mode = back_target(display_mode, prev_mode);
                                } else if display_mode == DisplayMode::Die3d {
                                    // Back out of Die 3D (see the `3` handler above);
                                    // `back_target` makes sure Esc always leaves.
                                    display_mode = back_target(display_mode, prev_mode);
                                } else if display_mode == DisplayMode::Saga {
                                    // Back out of Saga (see the `S` handler above).
                                    display_mode = back_target(display_mode, prev_mode);
                                } else if viz_host::active(display_mode).is_some() {
                                    // Back out of a plugin view, as from Saga.
                                    display_mode = back_target(display_mode, prev_mode);
                                } else {
                                    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                                    if kill_confirm.is_some() {
                                        kill_confirm = None;
                                    } else {
                                        return Ok(());
                                    }
                                    #[cfg(not(all(
                                        target_os = "linux",
                                        feature = "linux-procfs"
                                    )))]
                                    return Ok(());
                                }
                            }
                            KeyCode::Char('r') => {
                                // Force refresh
                                if let Err(e) = backend.update() {
                                    log::warn!("Update failed: {}", e);
                                }
                            }
                            KeyCode::Char('v') => {
                                // Cycle through visualization modes (see `next_display_mode`
                                // for the rotation itself). Grid mode is intentionally
                                // excluded — the Insights screen already is the
                                // chip-portrait grid.
                                //
                                // A couple of transitions reset the *next* mode's
                                // visualization state so it reinitializes fresh rather
                                // than resuming stale particles/state from a previous
                                // visit; these resets are tied to the mode being left,
                                // so they stay here rather than in the pure rotation
                                // function.
                                match display_mode {
                                    DisplayMode::Starfield => {
                                        memory_castle = None;
                                    }
                                    DisplayMode::MemoryCastle => {
                                        arcade = None;
                                    }
                                    _ => {}
                                }
                                // Die 3D and plugins go on to the next plugin.
                                display_mode = viz_host.next_mode(display_mode);
                                log::info!("Switched to {:?} mode", display_mode);
                            }
                            KeyCode::Char(crate::animation::backdrop::KEY) => {
                                // The next backdrop for the view on screen
                                // (see `backdrop::key_message`).
                                cmd_message = Some((
                                    crate::animation::backdrop::key_message(
                                        view_name(display_mode),
                                        &mut backdrop_settings,
                                    ),
                                    false,
                                ));
                                cmd_message_view =
                                    ViewMessage::tag(&cmd_message, display_mode, message_clock_s);
                            }
                            // `}` and `{`: the next and previous arcade layout,
                            // in Arcade only (`arcade_step_for` is `None`
                            // elsewhere, so nothing else is shadowed). The
                            // arcade is laid out again at once, so the next
                            // draw shows the new layout.
                            KeyCode::Char(c) if arcade_step_for(display_mode, c).is_some() => {
                                cmd_message = arcade_switch(
                                    ArcadeInput::Key(c),
                                    display_mode,
                                    ArcadeSwitch {
                                        arcade: &mut arcade,
                                        config: &mut arcade_config,
                                        cycle: &mut arcade_cycle,
                                    },
                                    backend.as_ref(),
                                );
                                cmd_message_view =
                                    ViewMessage::tag(&cmd_message, display_mode, message_clock_s);
                                force_redraw = true;
                            }
                            KeyCode::Char('d') | KeyCode::Char('D') => {
                                // Jump directly to Defrag mode. If the sweeper happens
                                // to be active, the mode-transition choke point stops
                                // its collector threads.
                                defrag = None; // reinit at new frame
                                display_mode = DisplayMode::Defrag;
                                log::info!("Switched directly to Defrag mode");
                            }
                            KeyCode::Char('g') => {
                                display_mode = DisplayMode::Grid;
                                log::info!("Switched to Grid mode");
                            }
                            KeyCode::Char('a') | KeyCode::Char('A') => {
                                // Jump directly to Arcade mode. Same HivemindSweeper
                                // teardown guard as the Defrag/Grid jumps above (now
                                // handled by the mode-transition choke point).
                                arcade = None; // Reset arcade to reinitialize
                                display_mode = DisplayMode::Arcade;
                                log::info!("Switched directly to Arcade mode");
                            }
                            KeyCode::Char('b') => {
                                // Switch to next backend
                                log::info!("Attempting to switch from {:?} backend", backend_type);

                                // A recording or served bus names one backend
                                // for the whole run.
                                if let Some(why) = tui_bus.switch_refusal() {
                                    cmd_message = Some((why, true));
                                    force_redraw = true;
                                } else {
                                    match factory::switch_to_next_backend(
                                        backend_type,
                                        config.clone(),
                                        cli,
                                    ) {
                                        Ok((new_backend, new_type)) => {
                                            *backend = new_backend;
                                            backend_type = new_type;
                                            tui_bus.backend_switched(
                                                backend_type,
                                                &backend.backend_info(),
                                                cli.mock_workloads,
                                            );
                                            log::info!(
                                                "Successfully switched to {:?} backend",
                                                backend_type
                                            );

                                            // Reinitialize visualizations with new backend
                                            if let DisplayMode::Starfield = display_mode {
                                                starfield = None;
                                            }
                                            if let DisplayMode::MemoryCastle = display_mode {
                                                memory_castle = None;
                                            }
                                            if let DisplayMode::MemoryFlow = display_mode {
                                                memory_flow = None;
                                            }
                                            if let DisplayMode::Arcade = display_mode {
                                                arcade = None;
                                            }
                                            if let DisplayMode::Defrag = display_mode {
                                                defrag = None;
                                            }
                                            // Drop any fleet drill-down: the new backend
                                            // may expose a different (smaller) device count.
                                            fleet_zoom_start = None;
                                            fleet_cursor = 0;
                                        }
                                        Err(e) => {
                                            log::error!("Failed to switch backend: {}", e);
                                        }
                                    }
                                }
                            }
                            // Insights-mode navigation, fleet drill-down, and kill
                            KeyCode::Up if display_mode == DisplayMode::Insights => {
                                let n = backend.devices().len();
                                if n >= FLEET_DEVICE_THRESHOLD && fleet_zoom_start.is_none() {
                                    // Move cursor up one row in the galaxy overview.
                                    let cells_per_row = (size.width / FLEET_CELL_W).max(1) as usize;
                                    fleet_cursor = fleet_cursor.saturating_sub(cells_per_row);
                                } else {
                                    // Normal process-list navigation.
                                    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                                    if kill_confirm.is_none() {
                                        process_cursor = process_cursor.saturating_sub(1);
                                    }
                                }
                            }
                            KeyCode::Down if display_mode == DisplayMode::Insights => {
                                let n = backend.devices().len();
                                if n >= FLEET_DEVICE_THRESHOLD && fleet_zoom_start.is_none() {
                                    let cells_per_row = (size.width / FLEET_CELL_W).max(1) as usize;
                                    fleet_cursor =
                                        (fleet_cursor + cells_per_row).min(n.saturating_sub(1));
                                } else {
                                    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                                    if kill_confirm.is_none() {
                                        // Clamp to `displayed_proc_row_len` — the SAME list the
                                        // panel renders this iteration (remote rows under
                                        // `--remote` when present, else `proc_rows`) — so the
                                        // cursor always matches the highlighted row.
                                        let max = displayed_proc_row_len.saturating_sub(1);
                                        process_cursor = (process_cursor + 1).min(max);
                                    }
                                }
                            }
                            KeyCode::Left if display_mode == DisplayMode::Insights => {
                                let n = backend.devices().len();
                                if n >= FLEET_DEVICE_THRESHOLD {
                                    if let Some(start) = fleet_zoom_start {
                                        // Page back in zoomed portrait view.
                                        fleet_zoom_start =
                                            Some(start.saturating_sub(FLEET_PAGE_SIZE));
                                        fleet_cursor = fleet_zoom_start.unwrap();
                                    } else {
                                        // Move cursor left one cell.
                                        fleet_cursor = fleet_cursor.saturating_sub(1);
                                    }
                                }
                            }
                            KeyCode::Right if display_mode == DisplayMode::Insights => {
                                let n = backend.devices().len();
                                if n >= FLEET_DEVICE_THRESHOLD {
                                    if let Some(start) = fleet_zoom_start {
                                        // Page forward in zoomed portrait view.
                                        let new =
                                            (start + FLEET_PAGE_SIZE).min(n.saturating_sub(1));
                                        fleet_zoom_start = Some(new);
                                        fleet_cursor = new;
                                    } else {
                                        fleet_cursor = (fleet_cursor + 1).min(n.saturating_sub(1));
                                    }
                                }
                            }
                            KeyCode::Enter if display_mode == DisplayMode::Insights => {
                                let n = backend.devices().len();
                                if n >= FLEET_DEVICE_THRESHOLD && fleet_zoom_start.is_none() {
                                    // Zoom into portrait view for the page containing cursor.
                                    let page_start =
                                        (fleet_cursor / FLEET_PAGE_SIZE) * FLEET_PAGE_SIZE;
                                    fleet_zoom_start = Some(page_start);
                                } else {
                                    // Kill-dialog confirmation.
                                    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                                    if let Some(ref kc) = kill_confirm {
                                        let _ = crate::workload::process_monitor::kill_pid(
                                            kc.pid,
                                            libc::SIGTERM,
                                        );
                                        kill_confirm = None;
                                    }
                                }
                            }
                            #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                            KeyCode::Char('k') if display_mode == DisplayMode::Insights => {
                                // Never under a remote-sourced panel: `proc_rows` (the only
                                // list `kill_pid` can act on — it signals a LOCAL PID) would
                                // diverge from what's highlighted on screen, so `process_cursor`
                                // could pick an unrelated local process by coincidence of index.
                                if kill_confirm.is_none() && !has_remote_proc_rows {
                                    // Use proc_rows (the rendered list) so the kill target
                                    // always matches the highlighted row — not flat_process_list
                                    // (PID-ascending, uncapped) which diverges from the display.
                                    if let Some(row) = proc_rows.get(process_cursor) {
                                        kill_confirm = Some(KillConfirmState {
                                            pid: row.pid,
                                            name: row.name.clone(),
                                            device_idx: row
                                                .tt
                                                .as_ref()
                                                .and_then(|t| t.device_indices.first().copied())
                                                .unwrap_or(0),
                                        });
                                    }
                                }
                            }
                            #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                            KeyCode::Char('K') if display_mode == DisplayMode::Insights => {
                                if let Some(ref kc) = kill_confirm {
                                    // Inside dialog: SIGKILL and close
                                    let _ = crate::workload::process_monitor::kill_pid(
                                        kc.pid,
                                        libc::SIGKILL,
                                    );
                                    kill_confirm = None;
                                } else if !has_remote_proc_rows {
                                    // Outside dialog: SIGKILL immediately using proc_rows
                                    // (the rendered list) so highlight == kill target. Guarded
                                    // the same way as `k` above — never act on a local PID
                                    // while a remote-sourced list is what's actually on screen.
                                    if let Some(row) = proc_rows.get(process_cursor) {
                                        let _ = crate::workload::process_monitor::kill_pid(
                                            row.pid,
                                            libc::SIGKILL,
                                        );
                                    }
                                }
                            }
                            #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                            KeyCode::Char('y') if display_mode == DisplayMode::Insights => {
                                if let Some(ref kc) = kill_confirm {
                                    let _ = crate::workload::process_monitor::kill_pid(
                                        kc.pid,
                                        libc::SIGTERM,
                                    );
                                    kill_confirm = None;
                                }
                            }
                            #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                            KeyCode::Char('n') if display_mode == DisplayMode::Insights => {
                                kill_confirm = None;
                            }
                            _ => {
                                // Overlay already dismissed by take() before this match.
                            }
                        } // end inner key match
                    } // end else (not cmd_mode)
                } // end Event::Key
                _ => {}
            } // end match event::read()
        }

        // ── Poll the in-flight /remote worker (non-blocking) ────────────────
        // One cheap `try_recv()` per loop tick (the 16ms input poll wakes us).
        // While pending, the "discovering…/connecting…" status line set at
        // dispatch stays up. On completion we apply the outcome here, on the
        // main thread: discovery updates the picker cache + message; connect
        // hot-swaps the (already-init()ed) backend and resets per-mode viz.
        #[cfg(feature = "remote")]
        if let Some(rx) = pending_remote.as_ref() {
            match rx.try_recv() {
                Ok(RemoteOutcome::Discovered(Ok(boxes))) if boxes.is_empty() => {
                    remote_boxes.clear();
                    cmd_message = Some((
                        "no boxes discovered — try /remote <host:port>".to_string(),
                        false,
                    ));
                    pending_remote = None;
                    force_redraw = true;
                }
                Ok(RemoteOutcome::Discovered(Ok(boxes))) => {
                    let mut lines =
                        vec!["discovered boxes — /remote <n|name> to connect:".to_string()];
                    for (i, b) in boxes.iter().enumerate() {
                        lines.push(format!("  {}. {}", i + 1, b.summary_line()));
                    }
                    remote_boxes = boxes;
                    cmd_message = Some((lines.join("\n"), false));
                    pending_remote = None;
                    force_redraw = true;
                }
                Ok(RemoteOutcome::Discovered(Err(e))) => {
                    remote_boxes.clear();
                    cmd_message = Some((format!("discover failed: {}", e), true));
                    pending_remote = None;
                    force_redraw = true;
                }
                Ok(RemoteOutcome::Connected { target, result }) => {
                    match result {
                        Ok(ws) => {
                            // Hot-swap the live backend to the WsBackend the worker
                            // already constructed + init()ed (Box<WsBackend> unsizes
                            // to Box<dyn TelemetryBackend> on assignment).
                            *backend = ws;
                            backend_type = BackendType::Remote;
                            // Start feeding the remote frame's extension and
                            // keep `/serve` off the old local raw frame.
                            tui_bus.backend_switched(
                                backend_type,
                                &backend.backend_info(),
                                cli.mock_workloads,
                            );
                            log::info!("/remote: hot-swapped to WsBackend @ {}", target);
                            // Reset per-mode visualizations so they rebuild against
                            // the new device set (mirrors the `b` backend-cycle path).
                            starfield = None;
                            memory_castle = None;
                            memory_flow = None;
                            arcade = None;
                            defrag = None;
                            // Drop any fleet drill-down: the remote box likely has a
                            // different (smaller) device count than we were zoomed into.
                            fleet_zoom_start = None;
                            fleet_cursor = 0;
                            cmd_message = Some((format!("connected to {}", target), false));
                        }
                        Err(e) => {
                            cmd_message = Some((e, true));
                        }
                    }
                    pending_remote = None;
                    force_redraw = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // Still working — leave the progress message up.
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Worker vanished without sending (shouldn't happen).
                    cmd_message = Some(("remote operation failed unexpectedly".to_string(), true));
                    pending_remote = None;
                    force_redraw = true;
                }
            }
        }

        // Hivemind events go on the bus while its collector runs (it runs
        // only on the sweeper view; the bus never starts it). Cheap when
        // nothing is new.
        if let Some(h) = hivemind.as_ref().filter(|h| h.is_running()) {
            tui_bus.feed_hivemind(h);
        }

        // Update backend data, then tick the bus: the data tick. The bus
        // never ticks per render frame (`run_data_tick`).
        if crate::bus::tui_bus::run_data_tick(
            &mut last_update,
            update_interval,
            Instant::now(),
            backend.as_mut(),
            Some(&mut *tui_bus),
        ) {
            // Ingest fresh telemetry into InferenceEngine — runs at backend rate (~10 Hz),
            // not at the UI render rate (60 FPS), so ARC stall counters don't oversaturate.
            #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
            for device in backend.devices() {
                use crate::workload::inference::parse_arc_health_counters;
                let idx = device.index;
                let power = backend.telemetry(idx).map(|t| t.power_w()).unwrap_or(0.0);
                let temp = backend.telemetry(idx).map(|t| t.temp_c()).unwrap_or(0.0);
                let current = backend.telemetry(idx).map(|t| t.current_a()).unwrap_or(0.0);
                let aiclk = backend.telemetry(idx).and_then(|t| t.aiclk);
                let arc_health = backend.smbus_telemetry(idx).map(|s| {
                    parse_arc_health_counters([
                        s.arc0_health.clone(),
                        s.arc1_health.clone(),
                        s.arc2_health.clone(),
                        s.arc3_health.clone(),
                    ])
                });
                inference_engine.ingest(idx, power, temp, current, aiclk, arc_health);
            }
        }

        // ── Apply a finished process scan (checked every iteration) ──────
        // The 2-second scan runs on the `proc_scan` worker thread; the
        // cadence block below only asks for one. When a result is ready it
        // is applied here, about one scan duration (~0.15 s) after the
        // request. Everything in this block is cheap: moves, the reset
        // scan over an already-collected list, channel sends and an
        // `ArcSwap` load. It replaces a ~135 ms inline refresh that dropped
        // about eight frames every 2 s.
        if let Some(res) = scan_handle.try_result() {
            if res.took > Duration::from_millis(500) {
                log::debug!("process scan took {:?}", res.took);
            }
            let applied = proc_scan::apply_scan_result(
                res,
                &mut proc_rows,
                #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                &mut serving_metrics,
            );
            let scanned_processes = applied.processes;
            // The second CPU sample, taken once, when the first scan lands.
            if !std::mem::replace(&mut host_cpu_primed, true) {
                sys_monitor.refresh_cpu_usage();
                host_cpu_pct = sys_monitor.global_cpu_usage();
            }
            // The Wafer Waffler's process events, from this machine's /proc
            // (never on --mock or --remote, whose chips are not these).
            if crate::cli::backend_shows_only_tt(backend_type) {
                for dv in [die3d.as_mut(), insights_inset.as_mut()]
                    .into_iter()
                    .flatten()
                {
                    dv.set_proc_holders(applied.holders.clone());
                }
            }
            // The worker's trainer search result: for Arcade's lane, and for the
            // rotation's idea of whether Training has anything to show.
            rotation_activity.note_trainer(&applied.trainer);
            if applied.trainer.is_some() {
                latest_trainer = applied.trainer;
            }

            // ── `tt-smi -r` detection (`--tt-smi-reset-behavior`) ─────────
            // Reuses the 2-second process scan. The worker takes the
            // process snapshot only when the request asked for it
            // (`reset_behavior.detects()`), and `scan_resets` reads it only
            // when the behavior detects resets, so `ignore` never reads the
            // process list.
            let outcome = reset_status::scan_resets(
                reset_behavior,
                display_mode == DisplayMode::HivemindSweeper,
                &mut reset_detector,
                &mut reset_status,
                || scanned_processes,
                backend.devices(),
                Instant::now(),
            );
            for ev in &outcome.feed_events {
                if let Some(h) = hivemind.as_mut() {
                    // HivemindSweeper keys its grid by `u8` device, so a chip
                    // above 255 has no column there. Drop it; the status
                    // segment and the takeover still name it.
                    let grid_devices: Vec<u8> = ev
                        .device_indices
                        .iter()
                        .filter_map(|&i| u8::try_from(i).ok())
                        .collect();
                    h.inject_reset(
                        format!(
                            "tt-smi -r: {} chip(s) targeted{}",
                            ev.chip_count,
                            if ev.is_full { " (all)" } else { "" }
                        ),
                        &grid_devices,
                    );
                }
            }
            reset_status::apply_takeover_outcome(&mut takeover, reset_behavior, &outcome);

            // Refresh the prober's target set; read back last cycle's verdicts.
            liveness_prober.submit(applied.runtimes);
            // Refresh the inference-server monitor's target set (containers only).
            #[cfg(target_os = "linux")]
            inference_monitor.submit(applied.inference_servers);
            // Defrag's EVICT on a model unload comes from the bus now: the
            // services go on it just below (see `defrag_bus`).

            // The workload monitors' results go on the bus once per applied
            // scan. What the views show: under `--mock` the synthetic
            // roster and run; under `--remote` nothing local (the remote
            // frame's extension is fed on the data tick).
            if backend_type != BackendType::Remote {
                #[cfg(target_os = "linux")]
                let bus_inference = Some(if backend_type == BackendType::Mock {
                    crate::workload::inference_server::mock::mock_services(
                        mock_started.elapsed().as_secs_f32(),
                    )
                } else {
                    inference_monitor.snapshot()
                });
                #[cfg(not(target_os = "linux"))]
                let bus_inference: Option<
                    Vec<crate::workload::inference_server::ServiceState>,
                > = None;
                let bus_training = if backend_type == BackendType::Mock {
                    mock_train_state.clone()
                } else {
                    train_monitor.as_ref().map(|tm| tm.state().clone())
                };
                tui_bus.feed_workloads(&proc_rows, bus_inference.as_deref(), bus_training.as_ref());
            }

            // `/serve` per-tick broadcast. It runs once per applied scan
            // result, so once per 2 s refresh. Clients get one fresh frame
            // per refresh; the 60fps render loop would re-send the same
            // frame dozens of times a second for no visible benefit.
            // `proc_rows` is current as of just above; the inference snapshot
            // is re-read here (cheap: an `ArcSwap` load + clone, see
            // `InferenceServerMonitor::snapshot`), as the bus feed above
            // reads its own copy inside a `#[cfg(target_os = "linux")]`
            // binding.
            //
            // The frame is built from the bus (`serve_frame`): the newest
            // raw `tt-smi` record in the world, which the data tick
            // published from this same backend, so the bytes match the old
            // `inject_extension(snapshot_json(), ext)` frame.
            //
            // Relay (`--remote`): re-broadcast the origin's frame verbatim so
            // downstream viewers see the WATCHED box's processes/inference,
            // not this relay host's. That frame may carry the origin's own
            // `tt_toplike`; injecting our local `build_extension` here would
            // overwrite that key with our laptop's scan, misattributing it
            // to the box being watched (see I1 in the final review). So the
            // relay branch uses `compat::relay_frame` and never builds the
            // local extension.
            #[cfg(feature = "remote")]
            if let Some(pub_handle) = publisher.as_ref() {
                let relay = backend_type == BackendType::Remote;
                let frame = crate::bus::tui_bus::serve_frame(
                    Some(&*tui_bus),
                    backend.snapshot_json(),
                    relay,
                    || {
                        // Local source of truth: enrich our own telemetry
                        // with our own process/inference monitors.
                        #[cfg(target_os = "linux")]
                        let inference_snapshot_for_broadcast = inference_monitor.snapshot();
                        #[cfg(not(target_os = "linux"))]
                        let inference_snapshot_for_broadcast: Vec<
                            crate::workload::inference_server::ServiceState,
                        > = Vec::new();
                        crate::backend::build_extension(
                            &proc_rows,
                            &inference_snapshot_for_broadcast,
                        )
                    },
                );
                if let Some(frame) = frame {
                    pub_handle.broadcast(frame);
                }
            }
        }

        // Ask for a process scan and refresh host stats (every 2 seconds to
        // avoid overhead). Cross-platform: the host CPU/RAM bars and process
        // panel work on macOS. `request` never blocks and is refused while
        // the previous scan is still running, so slow scans never pile up.
        if last_proc_rows_update.elapsed() >= Duration::from_secs(2) {
            scan_handle.request(proc_scan::ScanRequest {
                only_tt: crate::cli::backend_shows_only_tt(backend_type),
                verdicts: liveness_prober.fresh_verdicts(),
                want_processes: reset_behavior.detects(),
                // Arcade follows a training run, and the rotation needs to know
                // if one exists. The worker finds it (the `maps` reads must
                // stay off this thread).
                want_trainer: scan_wants_trainer(display_mode, rotate_enabled, backend_type),
                devices: proc_scan::device_keys(backend.devices()),
            });

            sys_monitor.refresh_cpu_usage();
            sys_monitor.refresh_memory();
            host_cpu_pct = sys_monitor.global_cpu_usage();
            host_mem_used = sys_monitor.used_memory();
            host_mem_total = sys_monitor.total_memory();
            throttle_state.update_load(host_cpu_pct);
            last_proc_rows_update = Instant::now();
        }
    }
}

/// Render header with app title and status
fn render_header(f: &mut Frame, area: Rect, backend: &dyn TelemetryBackend) {
    let header_text = vec![Line::from(vec![
        Span::styled(
            "🦀 TT-TOPLIKE-RS ",
            Style::default()
                .fg(colors::rgb(102, 126, 234)) // Vibrant purple-blue
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " │ ",
            Style::default().fg(colors::rgb(118, 75, 162)), // Deep purple
        ),
        Span::styled(
            format!("{} ", backend.backend_info()),
            Style::default()
                .fg(colors::rgb(56, 178, 172)) // Teal
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ ", Style::default().fg(colors::rgb(118, 75, 162))),
        Span::styled(
            format!("{} devices", backend.device_count()),
            Style::default()
                .fg(colors::rgb(56, 178, 172))
                .add_modifier(Modifier::BOLD),
        ),
    ])];

    let header = Paragraph::new(header_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(
                    Style::default()
                        .fg(colors::rgb(102, 126, 234)) // Vibrant purple-blue
                        .add_modifier(Modifier::BOLD),
                )
                .title(" ⚡ Real-Time Hardware Monitoring ⚡ ")
                .title_alignment(Alignment::Center),
        )
        .alignment(Alignment::Center);

    f.render_widget(header, area);
}

/// Render visualization mode (full-screen starfield)
fn ui_visualization(f: &mut Frame, starfield: &HardwareStarfield, backend: &dyn TelemetryBackend) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header
            Constraint::Min(0),    // Starfield content
        ])
        .split(f.area());

    render_visualization_header(f, chunks[0], starfield, backend);

    let starfield_lines = starfield.render();

    let starfield_widget = Paragraph::new(starfield_lines)
        .style(Style::default().bg(colors::canvas_bg()))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(
                    Style::default()
                        .fg(colors::rgb(100, 200, 255))
                        .add_modifier(Modifier::BOLD),
                )
                .title(" ✧ Hardware-Responsive Starfield ")
                .title_alignment(Alignment::Center)
                .title_style(
                    Style::default()
                        .fg(colors::rgb(150, 220, 255))
                        .add_modifier(Modifier::BOLD),
                )
                .style(Style::default().bg(colors::canvas_bg())),
        );

    f.render_widget(starfield_widget, chunks[1]);
}

/// Render visualization mode header with baseline status
fn render_visualization_header(
    f: &mut Frame,
    area: Rect,
    starfield: &HardwareStarfield,
    backend: &dyn TelemetryBackend,
) {
    let status = starfield.baseline_status();
    let status_color = if starfield.is_baseline_established() {
        colors::success()
    } else {
        colors::warning()
    };

    let header_text = vec![Line::from(vec![
        Span::styled(
            " 🌌 STARFIELD ",
            Style::default()
                .fg(colors::rgb(150, 220, 255)) // Bright cyan
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ ", Style::default().fg(colors::rgb(80, 80, 100))),
        Span::styled(
            format!(" {} ", backend.backend_info()),
            Style::default().fg(colors::rgb(200, 200, 220)),
        ),
        Span::styled(" │ ", Style::default().fg(colors::rgb(80, 80, 100))),
        Span::styled(
            format!(" {} ", status),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
    ])];

    let header = Paragraph::new(header_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(
                    Style::default()
                        .fg(colors::rgb(100, 200, 255))
                        .add_modifier(Modifier::BOLD),
                )
                .title(" ✧ Visualization Mode ")
                .title_alignment(Alignment::Left)
                .title_style(
                    Style::default()
                        .fg(colors::rgb(255, 200, 100)) // Orange
                        .add_modifier(Modifier::BOLD),
                ),
        )
        .alignment(Alignment::Center);

    f.render_widget(header, area);
}

/// Render Memory Castle mode (full-screen architectural memory hierarchy)
fn ui_memory_castle(f: &mut Frame, memory_castle: &MemoryCastle, backend: &dyn TelemetryBackend) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header
            Constraint::Min(0),    // Memory Castle content
        ])
        .split(f.area());

    render_memory_castle_header(f, chunks[0], backend);

    let castle_lines = memory_castle.render(backend);

    let castle_widget = Paragraph::new(castle_lines)
        .style(Style::default().bg(colors::canvas_bg()))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(
                    Style::default()
                        .fg(colors::rgb(255, 150, 200))
                        .add_modifier(Modifier::BOLD),
                )
                .title(" 🏰 Memory Castle - Hardware Memory Hierarchy ")
                .title_alignment(Alignment::Center)
                .title_style(
                    Style::default()
                        .fg(colors::rgb(255, 180, 220))
                        .add_modifier(Modifier::BOLD),
                )
                .style(Style::default().bg(colors::canvas_bg())),
        );

    f.render_widget(castle_widget, chunks[1]);
}

/// Render Memory Flow visualization (full-screen DRAM motion)
fn ui_memory_flow(f: &mut Frame, memory_flow: &MemoryFlowVis, backend: &dyn TelemetryBackend) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header
            Constraint::Min(0),    // Flow content
        ])
        .split(f.area());

    render_memory_flow_header(f, chunks[0], backend);

    let flow_lines = memory_flow.render(backend);

    let flow_widget = Paragraph::new(flow_lines)
        .style(Style::default().bg(colors::canvas_bg()))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(
                    Style::default()
                        .fg(colors::rgb(150, 255, 150))
                        .add_modifier(Modifier::BOLD),
                )
                .title(" 🌊 Memory Flow - NoC & DDR Activity ")
                .title_alignment(Alignment::Center)
                .title_style(
                    Style::default()
                        .fg(colors::rgb(180, 255, 180))
                        .add_modifier(Modifier::BOLD),
                )
                .style(Style::default().bg(colors::canvas_bg())),
        );

    f.render_widget(flow_widget, chunks[1]);
}

/// Render Memory Castle mode header with device info
fn render_memory_castle_header(f: &mut Frame, area: Rect, backend: &dyn TelemetryBackend) {
    let header_text = vec![Line::from(vec![
        Span::styled(
            " 🏰 MEMORY CASTLE ",
            Style::default()
                .fg(colors::rgb(255, 180, 220)) // Bright pink
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ ", Style::default().fg(colors::rgb(80, 80, 100))),
        Span::styled(
            format!(" {} ", backend.backend_info()),
            Style::default().fg(colors::rgb(200, 200, 220)),
        ),
        Span::styled(" │ ", Style::default().fg(colors::rgb(80, 80, 100))),
        Span::styled(
            format!(" {} devices ", backend.device_count()),
            Style::default()
                .fg(colors::rgb(80, 220, 200))
                .add_modifier(Modifier::BOLD),
        ),
    ])];

    let header = Paragraph::new(header_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(
                    Style::default()
                        .fg(colors::rgb(255, 150, 200))
                        .add_modifier(Modifier::BOLD),
                )
                .title(" 🏰 Memory Hierarchy Visualization ")
                .title_alignment(Alignment::Center)
                .title_style(
                    Style::default()
                        .fg(colors::rgb(255, 200, 100))
                        .add_modifier(Modifier::BOLD),
                ),
        )
        .alignment(Alignment::Center);

    f.render_widget(header, area);
}

/// Render Memory Flow mode header with device info
fn render_memory_flow_header(f: &mut Frame, area: Rect, backend: &dyn TelemetryBackend) {
    let header_text = vec![Line::from(vec![
        Span::styled(
            " 🌊 MEMORY FLOW ",
            Style::default()
                .fg(colors::rgb(180, 255, 180)) // Bright green
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ ", Style::default().fg(colors::rgb(80, 80, 100))),
        Span::styled(
            format!(" {} ", backend.backend_info()),
            Style::default().fg(colors::rgb(200, 200, 220)),
        ),
        Span::styled(" │ ", Style::default().fg(colors::rgb(80, 80, 100))),
        Span::styled(
            format!(" {} devices ", backend.device_count()),
            Style::default()
                .fg(colors::rgb(80, 220, 200))
                .add_modifier(Modifier::BOLD),
        ),
    ])];

    let header = Paragraph::new(header_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(
                    Style::default()
                        .fg(colors::rgb(150, 255, 150))
                        .add_modifier(Modifier::BOLD),
                )
                .title(" 🌊 NoC & DDR Visualization ")
                .title_alignment(Alignment::Center)
                .title_style(
                    Style::default()
                        .fg(colors::rgb(255, 200, 100))
                        .add_modifier(Modifier::BOLD),
                ),
        )
        .alignment(Alignment::Center);

    f.render_widget(header, area);
}

/// Render Defrag mode — model-loading visualization.
///
/// Displays a grid of cells per device that fills from empty (░) → loading (▒▓)
/// → resident (█) as a model is transferred into DRAM.  Fill progress is inferred
/// from observable signals: power ramp, aiclk transition, and GDDR temperature delta.
fn ui_defrag(f: &mut Frame, dv: &DefragVis, backend: &dyn TelemetryBackend) {
    let lines = dv.render(backend);
    let widget = Paragraph::new(lines).style(Style::default().bg(colors::canvas_bg()));
    f.render_widget(widget, f.area());
}

/// Render the Training view — full-screen character grid, same shape as
/// `ui_defrag`.
fn ui_train(
    f: &mut Frame,
    tv: &TrainView,
    st: &crate::workload::train::TrainState,
    backend: &dyn TelemetryBackend,
) {
    let lines = tv.render(st, backend);
    let widget = Paragraph::new(lines).style(Style::default().bg(colors::canvas_bg()));
    f.render_widget(widget, f.area());
}

/// Render the Die 3D view. It draws into the area above the global status
/// bar's row (the view was sized for that, see the update arm), so its own
/// footer is not covered.
fn ui_die3d(
    f: &mut Frame,
    view: &crate::animation::Die3dView,
    world: Option<&dyn tt_toplike_bus::WorldRead>,
    now: f64,
) {
    let full = f.area();
    let area = Rect {
        height: full.height.saturating_sub(STATUS_BAR_ROWS as u16),
        ..full
    };
    let lines = view.render(world, now);
    // Reset, not black: the view leaves its background unpainted by default so
    // the terminal's own colour (and any translucency) shows through, and a
    // black base style here would paint over that in every unspanned cell.
    let widget = Paragraph::new(lines).style(
        Style::default()
            .fg(ratatui::style::Color::Reset)
            .bg(ratatui::style::Color::Reset),
    );
    f.render_widget(widget, area);
}

/// Draw the Saga view above the global status bar: the driver's last
/// published state, or a note when there is no driver (`enabled` is the
/// `[saga] enabled` setting, so the note can say why). See `saga_view`.
fn ui_saga(
    f: &mut Frame,
    saga: Option<&crate::saga::SagaDriver>,
    party: &saga_view::PartyMemory,
    enabled: bool,
    flags: saga_view::SagaFlags,
    frame: u64,
) {
    let full = f.area();
    let area = Rect {
        height: full.height.saturating_sub(STATUS_BAR_ROWS as u16),
        ..full
    };
    let size = (area.width, area.height);
    let lines = match saga {
        Some(d) => {
            // One read gives the state and the stopped flag together.
            let p = d.published();
            let flags = saga_view::SagaFlags {
                stopped: p.stopped,
                ..flags
            };
            saga_view::render_saga(&p.state, party, flags, size, frame)
        }
        None => saga_view::render_saga_off(size, enabled),
    };
    let widget = Paragraph::new(lines).style(Style::default().bg(colors::canvas_bg()));
    f.render_widget(widget, area);
}

/// What the arcade's Saga panel is fed: the driver's last published state
/// and its stopped flag in one read, or why there is no driver (`enabled`
/// is the `[saga] enabled` setting).
fn saga_panel_feed(saga: Option<&crate::saga::SagaDriver>, enabled: bool) -> saga_view::PanelFeed {
    match saga {
        Some(d) => {
            let p = d.published();
            saga_view::PanelFeed::Live {
                state: p.state,
                stopped: p.stopped,
            }
        }
        None => saga_view::PanelFeed::Off { enabled },
    }
}

/// Render Arcade mode from the composite canvas (`ArcadeVisualization::render`),
/// so the shared header, the bus effects and the activity lanes, which are
/// drawn across panels, appear.
///
/// The composite path: arcade.render(backend) → Vec<Line> → single Paragraph
/// over the full terminal area.  No border boxes around each sub-panel, but
/// the inline separators from render_separator() provide visual structure.
fn ui_arcade(f: &mut Frame, arcade: &ArcadeVisualization, backend: &dyn TelemetryBackend) {
    let lines = arcade.render(backend);
    let widget = Paragraph::new(lines).style(Style::default().bg(colors::canvas_bg()));
    f.render_widget(widget, f.area());
}

/// Global status bar — 1 raw row at the absolute bottom of every view.
///
/// Left zone, in order: the `tt-smi -r` reset segment (only while a reset is
/// tracked, see [`reset_status`]), the uniform hotkey strip (all modes; three
/// Insights-specific keys are appended in that mode), then the perf, throttle
/// and serve hints. When the zone does not fit beside the right zone, whole
/// hotkey groups are dropped from the right, then hint groups
/// ([`reset_status::fit_left_zone`]). A group is never cut mid-label and the
/// reset segment is never cut: it shrinks to its short form or is hidden.
/// Right zone: per-chip telemetry with fixed-width columns so that a value
/// incrementing from 99 → 100 never shifts the next chip's label.
///
/// ≤4 chips: each shown individually as `BH0  43°  820M  78W`
/// >4 chips: a single `avg  44°  822M  79W` column instead.
///
/// The command bar and overlay panels render on top of this row when active.
/// The chip's ARC firmware has stalled: its heartbeat reads 0. A backend
/// that reports no heartbeat is not stalled (the old arcade hero's `?` rule,
/// now shown in the status bar).
fn arc_stalled(telem: Option<&crate::models::telemetry::Telemetry>) -> bool {
    telem.is_some_and(|t| t.heartbeat == Some(0))
}

fn render_global_statusbar(
    f: &mut Frame,
    backend: &dyn TelemetryBackend,
    mode: DisplayMode,
    perf: Option<&str>,
    throttle_hint: Option<&str>,
    serve_hint: Option<&str>,
    bus_hint: Option<&str>,
    reset_seg: Option<&reset_status::ResetSegment>,
) {
    use crate::models::telemetry::parse_hex_or_dec;

    let area = f.area();
    if area.height < 2 {
        return;
    }
    let bar_area = Rect {
        x: 0,
        y: area.height.saturating_sub(1),
        width: area.width,
        height: 1,
    };

    // ── Colour constants ──────────────────────────────────────────────────
    let key_fg = colors::rgb(80, 220, 200);
    let label_fg = colors::rgb(160, 160, 160);
    let sep_fg = colors::rgb(80, 80, 100);
    let bg = colors::rgb(10, 14, 22);

    // ── Left zone: hotkey strip ───────────────────────────────────────────
    let key_style = Style::default()
        .fg(key_fg)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let lbl = |s: &'static str| Span::styled(s, Style::default().fg(label_fg));
    let key = |s: &'static str| Span::styled(s, key_style);
    let pipe = || Span::styled("  │  ", Style::default().fg(sep_fg));

    // Each hotkey group is one `key label` unit; groups are joined by `pipe()`.
    let mut hotkeys: Vec<Vec<Span>> = vec![
        vec![key(" v "), lbl(" cycle")],
        vec![key(" a "), lbl(" arcade")],
        vec![key(" d "), lbl(" defrag")],
        vec![key(" l "), lbl(" legend")],
        vec![key(" ? "), lbl(" help")],
        vec![key(" ! "), lbl(" explain")],
        vec![key(" / "), lbl(" cmd")],
        vec![key(" q "), lbl(" quit")],
    ];

    // Die 3D: name the view and the key out of it. The view's own footer is
    // two rows above this bar.
    if mode == DisplayMode::Die3d {
        hotkeys.push(vec![
            key(" 3 "),
            Span::styled(
                format!(" leave {}", statusbar_mode_name(mode)),
                Style::default().fg(label_fg),
            ),
        ]);
    }

    // Saga: the "why" key and the key out of it.
    if mode == DisplayMode::Saga {
        hotkeys.push(vec![key(" y "), lbl(" why")]);
        hotkeys.push(vec![
            key(" S "),
            Span::styled(
                format!(" leave {}", statusbar_mode_name(mode)),
                Style::default().fg(label_fg),
            ),
        ]);
    }

    // A plugin view: its title and the key out of it.
    hotkeys.extend(viz_host::statusbar_group(
        mode,
        key_style,
        Style::default().fg(label_fg),
    ));

    // Insights-specific nav appended when in that mode.
    if matches!(mode, DisplayMode::Insights) {
        hotkeys.push(vec![
            Span::styled("↑↓", Style::default().fg(colors::rgb(220, 220, 220))),
            lbl(" nav"),
        ]);
        hotkeys.push(vec![
            Span::styled("K", Style::default().fg(colors::rgb(255, 100, 100))),
            lbl(" destroy"),
        ]);
        hotkeys.push(vec![
            Span::styled("k", Style::default().fg(colors::rgb(220, 180, 80))),
            lbl(" silence"),
        ]);
    }

    // ── Right zone: per-chip telemetry ────────────────────────────────────
    // Collect raw values first so we can decide individual vs average.
    let devices = backend.devices();

    // Build chip telemetry: (label, temp, mhz, watts)
    struct ChipTelem {
        label: String, // "BH0", "WH1", …
        temp: f32,
        mhz: u32,
        watts: f32,
        /// The ARC firmware heartbeat reads 0: the chip's firmware has
        /// stalled. A chip that does not report a heartbeat is not stalled.
        arc_stalled: bool,
    }

    let chips: Vec<ChipTelem> = devices
        .iter()
        .map(|d| {
            let idx = d.index;
            let telem = backend.telemetry(idx);
            let smbus = backend.smbus_telemetry(idx);
            let temp = telem.map(|t| t.temp_c()).unwrap_or(0.0);
            // Prefer SMBUS aiclk (smoothed, decimal string); fall back to telemetry aiclk.
            let mhz = smbus
                .and_then(|s| s.aiclk.as_deref())
                .and_then(|v| parse_hex_or_dec(v))
                .or_else(|| telem.and_then(|t| t.aiclk))
                .unwrap_or(0);
            let watts = telem.map(|t| t.power_w()).unwrap_or(0.0);
            ChipTelem {
                label: format!("{}{}", d.architecture.abbrev(), idx),
                temp,
                mhz,
                watts,
                arc_stalled: arc_stalled(telem),
            }
        })
        .collect();

    let mut right: Vec<Span> = Vec::new();
    let stalled_fg = colors::rgb(255, 100, 80);

    if chips.is_empty() {
        // nothing to show
    } else if chips.len() <= 4 {
        // Individual columns — fixed width per field so no shift on value change.
        // Format: "BH0  43°  820M  78W" — each field right-aligned in fixed width.
        // temp: {:>3.0}° (3 digits + °), mhz: {:>4}M, watts: {:>3.0}W
        right.push(Span::styled("  │  ", Style::default().fg(sep_fg)));
        for (i, c) in chips.iter().enumerate() {
            if i > 0 {
                right.push(Span::raw("  "));
            }
            // Temp hue: <60° cool blue, <80° warm yellow, ≥80° red.
            let temp_color = if c.temp < 60.0_f32 {
                colors::rgb(100, 180, 255)
            } else if c.temp < 80.0_f32 {
                colors::rgb(255, 200, 80)
            } else {
                colors::rgb(255, 100, 80)
            };
            right.push(Span::styled(
                c.label.clone(),
                Style::default().fg(key_fg).add_modifier(Modifier::BOLD),
            ));
            right.push(Span::raw("  "));
            right.push(Span::styled(
                format!("{:>3.0}°", c.temp),
                Style::default().fg(temp_color),
            ));
            right.push(Span::raw("  "));
            right.push(Span::styled(
                format!("{:>4}M", c.mhz),
                Style::default().fg(colors::rgb(140, 200, 255)),
            ));
            right.push(Span::raw("  "));
            right.push(Span::styled(
                format!("{:>3.0}W", c.watts),
                Style::default().fg(colors::rgb(200, 160, 255)),
            ));
            if c.arc_stalled {
                right.push(Span::styled(
                    " ARC!",
                    Style::default().fg(stalled_fg).add_modifier(Modifier::BOLD),
                ));
            }
        }
        right.push(Span::raw(" "));
    } else {
        // Average column for fleets >4 chips.
        let n = chips.len() as f32;
        let avg_temp = chips.iter().map(|c| c.temp).sum::<f32>() / n;
        let avg_mhz = (chips.iter().map(|c| c.mhz as f32).sum::<f32>() / n).round() as u32;
        let avg_watts = chips.iter().map(|c| c.watts).sum::<f32>() / n;
        right.push(Span::styled("  │  ", Style::default().fg(sep_fg)));
        right.push(Span::styled(
            "avg",
            Style::default().fg(key_fg).add_modifier(Modifier::BOLD),
        ));
        right.push(Span::raw("  "));
        right.push(Span::styled(
            format!("{:>3.0}°", avg_temp),
            Style::default().fg(colors::rgb(180, 200, 220)),
        ));
        right.push(Span::raw("  "));
        right.push(Span::styled(
            format!("{:>4}M", avg_mhz),
            Style::default().fg(colors::rgb(140, 200, 255)),
        ));
        right.push(Span::raw("  "));
        right.push(Span::styled(
            format!("{:>3.0}W", avg_watts),
            Style::default().fg(colors::rgb(200, 160, 255)),
        ));
        right.push(Span::styled(
            format!("  ×{}", chips.len()),
            Style::default().fg(label_fg),
        ));
        let stalled = chips.iter().filter(|c| c.arc_stalled).count();
        if stalled > 0 {
            right.push(Span::styled(
                format!(" ARC!×{stalled}"),
                Style::default().fg(stalled_fg).add_modifier(Modifier::BOLD),
            ));
        }
        right.push(Span::raw(" "));
    }

    // Hint groups after the hotkeys: optional perf readout (toggled by `P`,
    // dim), throttle status (e.g. "⏷30" or "⏸2", dim), and the `/serve`
    // indicator (`◉ serving :PORT · N clients`), bright since an active
    // publisher is broadcasting this box's telemetry over the LAN.
    let mut hints: Vec<Vec<Span>> = Vec::new();
    if let Some(p) = perf {
        hints.push(vec![Span::styled(
            p.to_string(),
            Style::default().fg(colors::rgb(120, 120, 140)),
        )]);
    }
    if let Some(hint) = throttle_hint {
        hints.push(vec![Span::styled(
            hint.to_string(),
            Style::default().fg(colors::rgb(100, 100, 120)),
        )]);
    }
    if let Some(hint) = serve_hint {
        hints.push(vec![Span::styled(
            hint.to_string(),
            Style::default()
                .fg(colors::rgb(120, 220, 140))
                .add_modifier(Modifier::BOLD),
        )]);
    }
    // The bus, when it is another process's (`bus: <path>`) or a replay.
    if let Some(hint) = bus_hint {
        hints.push(vec![Span::styled(
            hint.to_string(),
            Style::default().fg(colors::rgb(0x74, 0xC5, 0xDF)),
        )]);
    }

    // ── Fit the left zone beside the right zone ───────────────────────────
    let group_w =
        |g: &Vec<Span>| -> usize { g.iter().map(|s| reset_status::text_width(&s.content)).sum() };
    let right_w: usize = right
        .iter()
        .map(|s| reset_status::text_width(&s.content))
        .sum();
    let hotkey_ws: Vec<usize> = hotkeys.iter().map(group_w).collect();
    let hint_ws: Vec<usize> = hints.iter().map(group_w).collect();
    let fit = reset_status::fit_left_zone(
        area.width as usize,
        right_w,
        reset_seg.map(|g| {
            (
                reset_status::text_width(&g.text),
                reset_status::text_width(&g.short),
            )
        }),
        &hotkey_ws,
        &hint_ws,
    );

    // The reset segment comes first, in brand teal while resetting and brand
    // green once done.
    let mut items: Vec<Vec<Span>> = Vec::new();
    if let Some(g) = reset_seg {
        let text = match fit.segment {
            reset_status::SegmentFit::Full => Some(g.text.clone()),
            reset_status::SegmentFit::Short => Some(g.short.clone()),
            reset_status::SegmentFit::Hidden => None,
        };
        if let Some(text) = text {
            let fg = if g.done {
                colors::rgb(0x6F, 0xAB, 0xA0)
            } else {
                colors::rgb(0x74, 0xC5, 0xDF)
            };
            items.push(vec![Span::styled(
                text,
                Style::default().fg(fg).add_modifier(Modifier::BOLD),
            )]);
        }
    }
    items.extend(hotkeys.into_iter().take(fit.hotkeys));
    items.extend(hints.into_iter().take(fit.hints));

    let mut left: Vec<Span> = vec![Span::raw(" ")];
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            left.push(pipe());
        }
        left.extend(item);
    }

    left.extend(right);

    f.render_widget(Block::default().style(Style::default().bg(bg)), bar_area);
    f.render_widget(
        Paragraph::new(Line::from(left)).style(Style::default().bg(bg)),
        bar_area,
    );
}

/// Render the command bar overlay at the bottom of the terminal.
///
/// When `cmd_buf` is non-empty or command mode is active, shows:
///   `:  <cmd_buf>_`
/// When a result message is present (after Enter), shows the message for one
/// render cycle until dismissed with Esc or the next `/` press.
fn render_command_bar(f: &mut Frame, cmd_buf: &str, msg: Option<(&str, bool)>) {
    let area = f.area();
    if area.height < 2 {
        return;
    }

    // A result message may span multiple lines (the `/remote` picker list); the
    // input prompt is always a single line. Build the lines, then anchor a bar
    // of that height at the bottom of the screen.
    let (lines, bar_h): (Vec<Line>, u16) = if let Some((text, is_error)) = msg {
        let color = if is_error {
            colors::rgb(255, 100, 100)
        } else {
            colors::rgb(80, 220, 140)
        };
        // Cap the bar height so a long list never eats the whole screen.
        let max_rows = area.height.saturating_sub(1).clamp(1, 12) as usize;
        let msg_lines: Vec<&str> = text.lines().collect();
        let shown = msg_lines.len().min(max_rows);
        let lines: Vec<Line> = msg_lines
            .iter()
            .take(shown)
            .map(|l| {
                Line::from(vec![
                    Span::styled("  ", Style::default()),
                    Span::styled(
                        (*l).to_string(),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                ])
            })
            .collect();
        let h = shown.max(1) as u16;
        (lines, h)
    } else {
        let spans = vec![
            Span::styled(
                "  / ",
                Style::default()
                    .fg(colors::rgb(220, 180, 80))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                cmd_buf.to_string(),
                Style::default()
                    .fg(colors::rgb(220, 220, 220))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("_", Style::default().fg(colors::rgb(200, 200, 80))),
        ];
        (vec![Line::from(spans)], 1)
    };

    let bar_area = Rect {
        x: 0,
        y: area.height.saturating_sub(bar_h),
        width: area.width,
        height: bar_h,
    };

    // Clear the bar rows, then give them a dark background, then render
    // text. A `Block` style only recolours a cell and keeps its symbol, so
    // without the `Clear` a backdrop glyph laid in these rows (the shared
    // backdrop draws before the bar) showed to the right of each line.
    f.render_widget(ratatui::widgets::Clear, bar_area);
    f.render_widget(
        Block::default().style(Style::default().bg(colors::rgb(15, 20, 30))),
        bar_area,
    );
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(colors::rgb(15, 20, 30))),
        bar_area,
    );
}

/// Display columns available to a full-mode stats-sidebar row's content
/// (`stats_w` 31 minus the 1-column `║` border — see `panel_layout`).
const STATS_CONTENT_W: usize = 30;

/// Columns the sidebar's fixed label column occupies (`format!("{:<8}", …)`).
const STATS_LABEL_W: usize = 8;

/// How many ETH port dots fit, and the `+N` overflow suffix for the rest.
///
/// The sidebar clips instead of wrapping, so the dot map has to yield to the
/// count text rather than assume a fixed cap: `label(8) + dots + suffix +
/// count` must stay inside [`STATS_CONTENT_W`]. When the ports don't all fit we
/// spend up to a few columns on a `+N` suffix, choosing the largest dot count
/// whose suffix still fits — so the row degrades by dropping dots, never by
/// truncating the live/total numbers, which are the part an operator reads.
///
/// `total` is `None` when firmware reports no ENABLED_ETH mask; there is
/// nothing to size against, so no dots are drawn.
fn eth_dot_budget(total: Option<u32>, count_cols: usize) -> (u32, String) {
    let Some(total) = total else {
        return (0, String::new());
    };
    let budget = STATS_CONTENT_W
        .saturating_sub(STATS_LABEL_W)
        .saturating_sub(count_cols);
    // Everything fits: draw one dot per port, no suffix.
    if (total as usize) <= budget {
        return (total, String::new());
    }
    // Otherwise trade dots for a "+N" suffix, keeping as many dots as possible.
    for dots in (0..=budget).rev() {
        let suffix = format!("+{}", total as usize - dots);
        if dots + suffix.chars().count() <= budget {
            return (dots as u32, suffix);
        }
    }
    (0, String::new())
}

/// Compact rendering of a hardware error counter, bounded to **4 display
/// columns for every possible `u32` input**.
///
/// The sidebar clips instead of wrapping, so the ECC row — the one row whose
/// whole purpose is to announce data corruption — must not be able to lose its
/// tail no matter how bad the memory gets. Counts below 1000 render *exactly*
/// (`3` → `"3"`): low counts are the common real reading and their precision is
/// the point. Above that the count is abbreviated with a `K`/`M`/`G` suffix
/// (`1234567` → `"1.2M"`), trading digits for a guaranteed width.
///
/// # Width bound: 4 columns, unconditional
///
/// * `n < 1000` takes the exact path: 1–3 digits, so <= 3 columns.
/// * Otherwise the unit loop divides by 1000 until the mantissa is below
///   `999.5` (or the top `G` tier is reached), then the first of `{:.1}` /
///   `{:.0}` whose mantissa fits 3 columns wins, plus 1 column for the unit
///   letter. One of the two always fits:
///   * `m < 9.95` → `{:.1}` renders at most `"9.9"` — 3 columns.
///   * `9.95 <= m < 999.5` → `{:.1}` is 4–5 columns and loses, but `{:.0}`
///     rounds to at most `999` — 3 columns.
///   * At the `G` tier the loop cannot promote any further, but there `m` is at
///     most `u32::MAX / 1e9` = `4.295`, i.e. the `m < 9.95` case above.
/// * The loop's threshold is `999.5`, **not** `1000.0`, and that is what makes
///   the middle case true: `999.5..1000.0` is exactly the window where `{:.0}`
///   rounds *up* to the 4-column `"1000"` and would blow the budget, so such a
///   value is promoted a tier (`999600` → `"1.0M"`) instead. That
///   rounding-cliff class of bug bit `format_bandwidth` twice during v0.8.0;
///   the boundaries are pinned in
///   `format_err_count_is_never_wider_than_four_columns`.
fn format_err_count(n: u64) -> String {
    // Small counts are reported verbatim — "3 corr" must never become "0.0K".
    if n < 1000 {
        return n.to_string();
    }

    // Unit letters, applied after each division. Three tiers is enough: a u32
    // tops out at 4.29e9, which is the first G-tier value.
    const UNITS: [&str; 7] = ["", "K", "M", "G", "T", "P", "E"];
    // 999.5 is the `{:.0}` rounding cliff (see the doc comment); dividing at
    // that point rather than at 1000.0 is what keeps the mantissa <= 3 columns.
    const PROMOTE_AT: f64 = 999.5;

    let mut mantissa = n as f64;
    let mut unit_idx = 0usize;
    while mantissa >= PROMOTE_AT && unit_idx < UNITS.len() - 1 {
        mantissa /= 1000.0;
        unit_idx += 1;
    }

    // Mantissa budget: 4 total columns minus the 1-column unit letter. (This
    // branch always has a unit letter — `n >= 1000` guarantees at least one
    // division above.)
    const MANTISSA_BUDGET: usize = 3;
    for &decimals in &[1usize, 0] {
        let s = format!("{:.*}", decimals, mantissa);
        if s.len() <= MANTISSA_BUDGET {
            return format!("{}{}", s, UNITS[unit_idx]);
        }
    }
    // Unreachable given the bound proven in the doc comment, but kept as a
    // safety net rather than an `unreachable!()`: on the ECC row, "slightly too
    // wide" beats "panics in the middle of a corruption warning".
    format!("{:.0}{}", mantissa, UNITS[unit_idx])
}

/// Content of the Insights sidebar's GDDR ECC row (everything right of the
/// label column), bounded to the columns a labeled row actually has.
///
/// The sibling of [`eth_dot_budget`] and `pcie_row_parts`: `Paragraph` clips
/// rather than wraps, so a row that outgrows [`STATS_CONTENT_W`] silently loses
/// its tail. This row used to be a bare
/// `format!("{} uncorr · {} corr", uncorr, corr)` with no budget at all, so a
/// degrading module reporting 1 uncorrectable / 1,234,567 correctable rendered
/// as `ECC     1 uncorr · 1234567 cor` — a truncated error count on precisely
/// the row that signals corruption.
///
/// Three candidate forms are tried widest-first, so nothing is given up until
/// it has to be:
/// 1. **Exact counts, mid-dot separator** — the original form, kept whenever it
///    fits. Covers every count an operator is realistically going to read
///    precisely (`1 uncorr · 65535 corr` is 21 of the 22 columns).
/// 2. **Abbreviated counts** ([`format_err_count`]), same wording.
/// 3. **Abbreviated counts, plain-space separator** — drops the `·` for one
///    more column of numbers.
///
/// Candidate 3 provably fits, so the function can never return an over-wide
/// string: both counts are <= 4 columns and the wording is a fixed 13
/// (`" uncorr"` + `" "` + `" corr"`), i.e. <= 21 columns against a budget of
/// `STATS_CONTENT_W - STATS_LABEL_W` = 22. Pinned by
/// `ecc_row_content_fits_the_row_budget`.
///
/// The uncorrectable count always comes first and keeps its own word, so the
/// caller's red/amber styling plus reading order still distinguish 1
/// uncorrectable from 1 correctable at a glance.
fn ecc_row_content(uncorr: u64, corr: u64) -> String {
    use unicode_width::UnicodeWidthStr;

    let budget = STATS_CONTENT_W.saturating_sub(STATS_LABEL_W);
    let (u_abbrev, c_abbrev) = (format_err_count(uncorr), format_err_count(corr));

    // Widest form first; the loop falls through to the provably-fitting one.
    let candidates = [
        format!("{} uncorr · {} corr", uncorr, corr),
        format!("{} uncorr · {} corr", u_abbrev, c_abbrev),
    ];
    for candidate in candidates {
        // Real display columns, not bytes: the `·` is 2 bytes wide but 1 column.
        if UnicodeWidthStr::width(candidate.as_str()) <= budget {
            return candidate;
        }
    }
    format!("{} uncorr {} corr", u_abbrev, c_abbrev)
}

/// Display width (terminal columns) of a fully-styled line: the sum of every
/// span's unicode display width, so box-drawing, arrows and emoji count as the
/// columns they actually occupy rather than as byte or `char` counts.
fn line_cols(line: &Line<'_>) -> usize {
    use unicode_width::UnicodeWidthStr;
    line.spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// Wrap budget for prose panels on a terminal `width` columns wide: the panel
/// clamps to `width - 2`, and each content line spends 2 columns on the "║ "
/// border plus one trailing padding column. Capped so the text keeps a
/// readable measure on a very wide terminal. A function so the size tests
/// use the same arithmetic.
fn overlay_wrap_cols(width: u16) -> usize {
    (width as usize).saturating_sub(5).clamp(16, 56)
}

/// The rows an overlay of `content_lines` lines needs on screen: the content,
/// its top and bottom border, the command-bar row below it and the one-row
/// margin `render_overlay_panel` keeps. A terminal shorter than this cuts
/// the panel's last lines off.
#[cfg(test)]
fn overlay_rows_needed(content_lines: usize) -> usize {
    content_lines + 4
}

/// The terminal height each overlay must fit in at 80 columns without losing
/// a line (the panel does not scroll): Help in 24 rows, Legend and Explain in
/// 30. `every_overlay_fits_its_row_target_at_80_columns` holds every mode to it.
#[cfg(test)]
fn overlay_row_target(kind: OverlayPanel) -> usize {
    match kind {
        OverlayPanel::Help => 24,
        OverlayPanel::Legend | OverlayPanel::Explain => 30,
    }
}

/// Render the floating overlay panel (legend / help / explain) anchored to the
/// bottom-right corner.  No right-side border characters per project convention.
///
/// The panel composites over whatever view is underneath — it does not consume
/// any layout rows.  Width adapts to the widest content line (clamped to the
/// terminal) so legend/help text is never clipped; height grows with content.
#[cfg(test)]
fn render_overlay_panel(f: &mut Frame, kind: OverlayPanel, mode: DisplayMode) {
    render_overlay_panel_with(f, kind, mode, default_backdrop_legend(mode), &[]);
}

#[cfg(test)]
/// The legend's backdrop line for `mode` with no setting changed: its
/// default backdrop, no estimate.
fn default_backdrop_legend(mode: DisplayMode) -> (crate::animation::backdrop::Choice, bool) {
    (
        crate::animation::backdrop::BackdropConfig::default().choice(view_name(mode)),
        false,
    )
}

/// [`render_overlay_panel`] with the view's backdrop as it is now (its
/// choice and whether its signals are estimates), for the legend's line.
fn render_overlay_panel_with(
    f: &mut Frame,
    kind: OverlayPanel,
    mode: DisplayMode,
    backdrop: (crate::animation::backdrop::Choice, bool),
    // (id, title) of each enabled plugin view, for the help panel.
    plugins: &[(String, String)],
) {
    let area = f.area();
    // Enforce minimum terminal size — skip if it would leave no room.
    if area.width < 24 || area.height < 6 {
        return;
    }

    // Prose panels wrap to the budget `overlay_wrap_cols` sets for this width.
    let lines = overlay_lines_with(kind, mode, overlay_wrap_cols(area.width), backdrop, plugins);

    // Title + accent per panel kind (used for the header and to size the panel).
    let (title, border_color) = match kind {
        OverlayPanel::Legend => ("LEGEND", colors::rgb(79, 209, 197)), // teal
        OverlayPanel::Help => ("HELP", colors::rgb(220, 180, 80)),     // gold
        OverlayPanel::Explain => ("EXPLAIN", colors::rgb(180, 140, 255)), // lavender
    };

    // Width adapts to the widest content line so nothing is clipped. Content
    // lines already include the "║ " left border (there is no right border per
    // project convention), so the widest line's display width is exactly the
    // width the panel needs. The header ("╔═ TITLE ═…") sets a floor. Add one
    // trailing padding column, then clamp to the terminal so a narrow screen
    // can't push the panel off-screen.
    let title_floor = title.chars().count() + 6; // "╔═ " + title + " " + a little rule
    let content_max = lines.iter().map(line_cols).max().unwrap_or(0);
    let panel_w = ((content_max.max(title_floor) + 1) as u16).min(area.width.saturating_sub(2));

    // +2 for the top and bottom border; the clamp leaves the command-bar row
    // and one margin row, so a terminal shorter than
    // `overlay_rows_needed(lines.len())` cuts the last lines off.
    let panel_h = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));

    let x = area.width.saturating_sub(panel_w);
    let y = area.height.saturating_sub(panel_h + 1); // +1 keeps above command bar row

    let panel_rect = Rect {
        x,
        y,
        width: panel_w,
        height: panel_h,
    };

    // Reset the cells behind the panel, then paint its background.
    //
    // A `Block` with a background style only recolours each cell — it does
    // not replace the symbol already there, so whatever the view drew
    // underneath kept showing through wherever a content line was shorter
    // than the panel. Harmless-looking on the sparse views this started on;
    // on the Training view, whose loss river is a solid wall of `█`, the
    // panel was unreadable. `Clear` is the widget that actually blanks the
    // cells.
    f.render_widget(ratatui::widgets::Clear, panel_rect);
    f.render_widget(
        Block::default().style(Style::default().bg(colors::rgb(8, 14, 22))),
        panel_rect,
    );

    // Build full display: top border + content lines + bottom border.
    // Header = "╔═ TITLE " (title.chars().count() + 4 cols) then a rule to panel_w.
    let top_rule = "═".repeat((panel_w as usize).saturating_sub(title.chars().count() + 4));
    let mut display_lines: Vec<Line> = Vec::with_capacity(panel_h as usize);

    display_lines.push(Line::from(vec![
        Span::styled(
            format!("╔═ {} ", title),
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(top_rule, Style::default().fg(colors::rgb(40, 55, 70))),
    ]));

    let content_rows = (panel_h as usize).saturating_sub(2);
    for line in lines.iter().take(content_rows) {
        display_lines.push(line.clone());
    }

    let bottom_rule = "═".repeat((panel_w as usize).saturating_sub(1));
    display_lines.push(Line::from(Span::styled(
        format!("╚{}", bottom_rule),
        Style::default().fg(colors::rgb(40, 55, 70)),
    )));

    f.render_widget(
        Paragraph::new(display_lines).style(Style::default().bg(colors::rgb(8, 14, 22))),
        panel_rect,
    );
}

/// Build the content lines for the overlay panel.
///
/// Lines must fit within PANEL_W - 2 visible columns (no right border means content
/// needs to respect the panel width itself).  Each line is prefixed with `║ ` (2 cols).
#[cfg(test)]
fn overlay_lines(kind: OverlayPanel, mode: DisplayMode, cols: usize) -> Vec<Line<'static>> {
    overlay_lines_with(kind, mode, cols, default_backdrop_legend(mode), &[])
}

/// [`overlay_lines`] with the view's backdrop as it is now: the legend ends
/// with its line.
fn overlay_lines_with(
    kind: OverlayPanel,
    mode: DisplayMode,
    cols: usize,
    backdrop: (crate::animation::backdrop::Choice, bool),
    // (id, title) of each enabled plugin view: the help panel's "Plugin
    // views" section (`viz_host::plugin_views_section`); empty, no section.
    plugins: &[(String, String)],
) -> Vec<Line<'static>> {
    let bg = colors::rgb(8, 14, 22);
    let bar = colors::rgb(40, 55, 70);
    let dim = colors::rgb(90, 100, 120);
    let key = colors::rgb(79, 209, 197); // teal
    let lbl = colors::rgb(180, 190, 210);
    let head = colors::rgb(220, 230, 250);

    // Helper: build a ║-prefixed content line.
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    macro_rules! sep {
        ($label:expr) => {
            ln!(vec![Span::styled(
                $label,
                Style::default().fg(head).add_modifier(Modifier::BOLD)
            )])
        };
    }
    match kind {
        OverlayPanel::Help => {
            // A row of `(label, description)` cells at fixed widths, so the
            // panel packs two or three keys per line and fits 24 rows. Each
            // label pads to `kw` columns but never less than itself plus one
            // space (a long label used to run into its description); each
            // description pads to `dw`, except the last, which needs none.
            let cells = |items: &[(&str, &str)], kw: usize, dw: usize, kc| {
                let mut spans = vec![Span::raw(" ")];
                for (i, (k, d)) in items.iter().enumerate() {
                    let w = kw.max(k.chars().count() + 1);
                    spans.push(Span::styled(
                        format!("{k:<w$}"),
                        Style::default().fg(kc).add_modifier(Modifier::BOLD),
                    ));
                    let d = if i + 1 < items.len() {
                        format!("{d:<dw$}")
                    } else {
                        d.to_string()
                    };
                    spans.push(Span::styled(d, Style::default().fg(dim)));
                }
                ln!(spans)
            };
            let waffler = crate::animation::DIE3D_DISPLAY_NAME;
            // The global keys, four to a line: twenty keys in five rows.
            // The last cell of a row has no padding, so each row's longest
            // description goes last.
            let keys = |kc| {
                let row = |items: &[(&str, &str)]| cells(items, 4, 16, kc);
                vec![
                    row(&[
                        ("!", "explain view"),
                        ("v", "next view"),
                        ("?", "this help"),
                        ("l", "legend"),
                    ]),
                    row(&[
                        ("/", "command bar"),
                        ("Esc", "back, or quit"),
                        ("r", "refresh data"),
                        ("q", "quit"),
                    ]),
                    row(&[
                        ("b", "next backend"),
                        ("a A", "Arcade"),
                        ("d D", "Defrag"),
                        ("g", "Grid"),
                    ]),
                    row(&[
                        ("i I", "Inference"),
                        ("~", "HivemindSweeper"),
                        ("3", waffler),
                        ("t", "Training"),
                    ]),
                    row(&[
                        ("R", "rotate (kiosk)"),
                        ("w", "backdrop"),
                        ("{ }", "Arcade layout"),
                        ("S", saga_view::DISPLAY_NAME),
                    ]),
                ]
            };
            if let DisplayMode::Plugin(h) = mode {
                return viz_host::help_overlay(h, [bar, bg, dim, lbl, head], cols, keys(key));
            }
            if mode == DisplayMode::Die3d {
                // In the Waffler, its own keys and every one of its
                // commands, from the view's table so a command cannot exist
                // without being listed; then the global keys.
                let mut help = vec![
                    sep!(format!("{waffler} keys")),
                    cells(
                        &[
                            ("[ ]", "previous / next board"),
                            ("Space", "cut the camera"),
                        ],
                        6,
                        24,
                        key,
                    ),
                    cells(
                        &[("←↑↓→", "pan a clipped scene"), ("3 Esc", "leave")],
                        6,
                        24,
                        key,
                    ),
                    sep!(format!("{waffler} commands  (/ to open)")),
                ];
                // One column for every description, set by the longest usage.
                use crate::animation::die3d::commands::{usage, COMMANDS};
                let w = COMMANDS.iter().map(|c| usage(c).chars().count() + 1).max();
                help.extend(
                    COMMANDS
                        .iter()
                        .map(|c| cells(&[(usage(c).as_str(), c.help)], w.unwrap_or(12), 0, lbl)),
                );
                // The global keys most used here; the full list is `?` in
                // any other view, which keeps this panel inside 24 rows.
                help.push(sep!("Everywhere  (every key: ? in another view)"));
                // Rows 0, 1 and 3: the panels and quit, then the other
                // key-only views.
                help.extend(
                    keys(key)
                        .into_iter()
                        .enumerate()
                        .filter(|(i, _)| [0, 1, 3].contains(i))
                        .map(|(_, l)| l),
                );
                return help;
            }
            if mode == DisplayMode::Saga {
                // In Saga, its own keys, then the global keys most used
                // here, as the Waffler does.
                let mut help = vec![sep!(format!("{} keys", saga_view::DISPLAY_NAME))];
                help.extend(
                    saga_view::HELP_KEYS
                        .iter()
                        .map(|pair| cells(pair, 6, 30, key)),
                );
                help.push(sep!("Everywhere  (every key: ? in another view)"));
                help.extend(
                    keys(key)
                        .into_iter()
                        .enumerate()
                        .filter(|(i, _)| [0, 1, 3, 4].contains(i))
                        .map(|(_, l)| l),
                );
                return help;
            }
            let cmd = |items: &[(&str, &str)]| cells(items, 19, 18, lbl);
            let settings = format!("{waffler} settings (3, then /help)");
            let mut help = vec![sep!("Keys")];
            help.extend(keys(key));
            help.extend(viz_host::plugin_views_section(
                plugins, bar, bg, head, key, dim,
            ));
            help.extend([
                sep!("Commands  (/ to open)"),
                cmd(&[
                    ("/mode <name>", "switch view"),
                    ("/fps <n>", "anim FPS 1–120"),
                ]),
                cmd(&[
                    ("/datafps <n>", "data FPS 1–30"),
                    ("/rotate [on|off]", "kiosk rotation"),
                ]),
                cmd(&[
                    ("/theme [name]", "grayskull|rainbow"),
                    ("/throttle", "30 FPS under load"),
                ]),
                cmd(&[
                    ("/idle-on-blur", "2 FPS unfocused"),
                    ("/hivemind", "start the sniffer"),
                ]),
                cmd(&[
                    ("/remote [n|box]", "join a box on LAN"),
                    ("/serve [bind:port]", "share (plaintext)"),
                ]),
                cmd(&[
                    ("/serve off", "stop sharing"),
                    ("/wrap <cmd…>", "repeat to confirm"),
                ]),
                cmd(&[
                    ("/watch <path>", "tail a log in ~"),
                    ("/watch pid <n>", "sniff a process"),
                ]),
                // Narrower descriptions, so the /backdrop usage fits.
                cells(
                    &[
                        ("/legend /explain /help", "l ! ? panels"),
                        ("/backdrop [kind]", "off sky scene clouds"),
                    ],
                    19,
                    13,
                    lbl,
                ),
                cmd(&[("/arcade layout", "next prev <name> list")]),
                cmd(&[("/board /scene /cells …", &settings)]),
                sep!("Status bar"),
                cells(
                    &[
                        ("⟳ tt-smi -r", "a reset is running"),
                        ("✓ tt-smi -r done", "for 10 s after"),
                    ],
                    13,
                    20,
                    lbl,
                ),
                cells(
                    &[("--tt-smi-reset-behavior", "ignore · inform · dazzle · demo")],
                    13,
                    0,
                    lbl,
                ),
            ]);
            help
        }

        OverlayPanel::Legend => {
            // Per-view symbol legend — Arcade shows all four combined. The
            // last line is the view's backdrop, in a view that takes one.
            let mut v = match mode {
                DisplayMode::Starfield => {
                    let mut v = starfield_legend_lines(bar, bg, dim, key);
                    v.extend(crate::animation::starfield_bus::legend_lines(bar, bg, dim));
                    v
                }
                DisplayMode::MemoryCastle => {
                    let mut v = castle_legend_lines(bar, bg, dim);
                    v.extend(crate::animation::castle_bus::legend_lines(bar, bg, dim));
                    v
                }
                DisplayMode::Defrag => {
                    let mut v = defrag_legend_lines(bar, bg, dim, key);
                    v.extend(crate::animation::defrag_bus::legend_lines(bar, bg, dim));
                    v
                }
                DisplayMode::MemoryFlow => {
                    let mut v = flow_legend_lines(bar, bg, dim);
                    v.extend(crate::animation::memory_flow_bus::legend_lines(
                        bar, bg, dim,
                    ));
                    v
                }
                DisplayMode::InferenceMonitor => inference_legend_lines(bar, bg, dim),
                DisplayMode::Insights => {
                    let mut v = insights_legend_lines(bar, bg, dim);
                    v.extend(grid_bus::legend_lines(
                        grid_bus::INSIGHTS_LEGEND_TEXT,
                        bar,
                        bg,
                        dim,
                    ));
                    v
                }
                DisplayMode::Grid => {
                    let mut v = grid_legend_lines(bar, bg, dim);
                    v.extend(grid_bus::legend_lines(
                        grid_bus::GRID_LEGEND_TEXT,
                        bar,
                        bg,
                        dim,
                    ));
                    v
                }
                DisplayMode::HivemindSweeper => hivemind_view::legend_lines(bar, bg, dim),
                DisplayMode::Training => {
                    let mut v = train_legend_lines(bar, bg, dim);
                    v.extend(crate::animation::train_bus::legend_lines(bar, bg, dim));
                    v
                }
                DisplayMode::Die3d => die3d_legend_lines(bar, bg, dim),
                DisplayMode::Saga => saga_view::legend_lines(bar, bg, dim),
                DisplayMode::Arcade => arcade_legend_lines(bar, bg, dim),
                DisplayMode::Plugin(h) => viz_host::legend_overlay(h, bar, bg, dim),
            };
            if crate::animation::backdrop::takes_backdrop(view_name(mode)) {
                v.push(ln!(vec![Span::styled(
                    format!(
                        "  {}",
                        crate::animation::backdrop::legend_line(backdrop.0, backdrop.1)
                    ),
                    Style::default().fg(dim)
                )]));
            }
            v
        }

        // Each mode's `!` text: what the screen is and what moves it, then
        // the signal bus paragraph from the view's own `*_bus` module. Each
        // fits 30 rows at 80 columns (`every_overlay_fits_its_row_target_at_80_columns`);
        // symbol-by-symbol detail belongs in the legend and in docs/.
        OverlayPanel::Explain => {
            let with_bus = |own: &[&'static str], bus: &[&'static str]| {
                let text: Vec<&'static str> = own.iter().chain(bus).copied().collect();
                explain_lines(bar, bg, dim, lbl, &text, cols)
            };
            match mode {
                DisplayMode::Starfield => with_bus(
                    &[
                        "Hardware-Responsive Starfield",
                        "",
                        "Each star is a Tensix core. Stars brighten as power",
                        "rises above the chip's idle, and their hue runs from",
                        "cyan (cool) to red (hot) with die temperature. Twinkle",
                        "speeds up with current draw, and a sparkle marks a",
                        "power spike above the learned baseline.",
                        "Planets (○) are L1, L2 and DDR. They orbit faster and",
                        "glow brighter with activity: L1 follows power, L2",
                        "current draw, DDR its channels.",
                    ],
                    crate::animation::starfield_bus::EXPLAIN_TEXT,
                ),
                DisplayMode::MemoryCastle => with_bus(
                    &[
                        "Memory Castle",
                        "",
                        "The memory hierarchy as a tower. Particles rise from",
                        "DRAM at the base through L2 and L1 to the Tensix cores.",
                        "◦ read   · write   ◇ cache hit   • cache miss",
                        "Colour is the tier and density is bandwidth.",
                        "The base has a DDR gate per channel: ▪ healthy,",
                        "· harvested (fused off), ✗ failed its BIST.",
                    ],
                    crate::animation::castle_bus::EXPLAIN_TEXT,
                ),
                DisplayMode::Defrag => with_bus(
                    &[
                        "Model-Loading Defrag Display",
                        "",
                        "A disk defragmenter for model weights, minus the wait",
                        "for it to finish. Each row is a GDDR channel; cells fill",
                        "left to right as weights land in device memory.",
                        "░ empty   ▒ loading   ▓█ resident",
                        "Shade is activity and colour is channel temperature.",
                        "EVICT drains the blocks when a model unloads: the bus",
                        "sees it go, or power falls back to idle after a load.",
                        "A dark-red ✗ is a bad sector, a channel that failed",
                        "its BIST. A bright-red ✗ flashes on an uncorrectable",
                        "error.",
                    ],
                    crate::animation::defrag_bus::EXPLAIN_TEXT,
                ),
                DisplayMode::MemoryFlow => with_bus(
                    &[
                        "Memory Flow — NoC & DDR Activity",
                        "",
                        "NoC and DDR traffic. Particles flowing → are reads and",
                        "← are writes. Reads spawn with chip power, writes with",
                        "current draw or MVDDQ memory power. Speed follows",
                        "current draw and the NoC clock ratio (axiclk/aiclk).",
                        "The DDR channels ring the edge and brighten with",
                        "activity; the heat map in the centre is die",
                        "temperature.",
                    ],
                    crate::animation::memory_flow_bus::EXPLAIN_TEXT,
                ),
                DisplayMode::Arcade => with_bus(
                    &[
                        "Arcade Mode — Unified View",
                        "",
                        "Starfield, Memory Castle, Defrag and Memory Flow on one",
                        "screen. While a model serves, row 2 is a duel: the @",
                        "lunges on a power spike, the snake on each finished",
                        "request, and the ⚔ slides to whoever is winning.",
                        "",
                        "While something trains, loads or serves, the top rows",
                        "become up to two lanes, most urgent first: ▶ TRAIN,",
                        "◐ LOAD, ● SERVE. [t] and [i] open Training and",
                        "Inference. The stars take the lane's tint and flare",
                        "per step or request. No lanes under --remote.",
                    ],
                    &[
                        crate::animation::arcade_bus::EXPLAIN_TEXT,
                        crate::animation::arcade_layout::EXPLAIN_TEXT,
                    ]
                    .concat(),
                ),
                DisplayMode::Insights => with_bus(
                    &[
                        "Insights Screen",
                        "",
                        "A portrait per chip, with live power, temperature,",
                        "clock and DDR, beside the processes holding a device.",
                        "",
                        // First after the intro, so an 80 x 24 terminal
                        // still shows it (see
                        // `the_insights_ecc_sentence_shows_on_a_24_row_terminal`).
                        "ECC and thermal-trip rows appear only when non-zero,",
                        "because zero is healthy. ECC is amber for corrected",
                        "errors and red once any is uncorrectable, which means",
                        "corrupted data.",
                        "",
                    ],
                    &[
                        grid_bus::INSIGHTS_EXPLAIN_TEXT,
                        &[
                            "The sidebar reads the driver: power and temperature",
                            "show against each board's own firmware limits (a p300c",
                            "trips at 90°C / 125 W), and clocks come from tt-kmd.",
                            "PCIe shows the link's generation and width over ▼ in",
                            "and ▲ out byte rates: weights in at load, results out.",
                            "GDDR n/m trn counts trained channels; hv is harvested,",
                            "flt a BIST fault (tt-smi 6.3+). Amber when any are",
                            "harvested, red on a fault.",
                            "",
                            "↑↓ select a process · k SIGTERM · K SIGKILL",
                            "At 32+ devices a fleet heatmap shows; Enter zooms.",
                        ],
                    ]
                    .concat(),
                ),
                DisplayMode::Grid => with_bus(
                    &[
                        "Grid Mode",
                        "",
                        "Chip portraits for every device, full screen, with no",
                        "process panel. Colour and density in each cell follow",
                        "core temperature and power. v moves on.",
                    ],
                    grid_bus::GRID_EXPLAIN_TEXT,
                ),
                DisplayMode::InferenceMonitor => with_bus(
                    &[
                        "Inference Server Monitor",
                        "",
                        "One snake follows a TT inference server (a container",
                        "or a vLLM process) through its life:",
                        "  COLD     no model up: a hungry snake roams the",
                        "           models your hardware could run",
                        "  LOADING  it grows and coils through compile and",
                        "           load, then uncoils at ready",
                        "  SERVING  vLLM /metrics: throughput, the token",
                        "           exhaust, request swimlanes, chip power",
                        "  ALARM    stalled 5+ min: the snake reddens",
                        "",
                        "With two or more models a roster lists each: phase,",
                        "name, :port · chips and a live stat. ▸ marks the model",
                        "the snake features. Chips are the devices the server",
                        "holds open, or those its container was given.",
                        "Diffusion and video servers show jobs in flight and done.",
                        "",
                        "The backdrop fills blank cells, each effect from a",
                        "signal: forge (compile, load), storm (prefill),",
                        "aurora (tokens/s; hue is the KV cache), comets",
                        "(requests), tide (KV cache level), forming (a",
                        "diffusion job), dream (idle). The view never shows",
                        "generated text.",
                    ],
                    &[],
                ),
                DisplayMode::HivemindSweeper => {
                    explain_lines(bar, bg, dim, lbl, hivemind_view::EXPLAIN_TEXT, cols)
                }
                DisplayMode::Die3d => explain_lines(bar, bg, dim, lbl, DIE3D_EXPLAIN_TEXT, cols),
                DisplayMode::Saga => {
                    explain_lines(bar, bg, dim, lbl, saga_view::EXPLAIN_TEXT, cols)
                }
                DisplayMode::Plugin(h) => viz_host::explain_overlay(h, [bar, bg, dim, lbl], cols),
                DisplayMode::Training => with_bus(
                    &[
                        "Training — Robot Brain Food",
                        "",
                        "A live tt-train run, from what the trainer prints and",
                        "this tool's own chip telemetry. Nothing is invented.",
                        "",
                        "STEP ANATOMY (top): a star per step, its height the",
                        "step's wall time. ◆ is a compile, ✺ a checkpoint, ┈ the",
                        "median; (from bar) means polled from a progress bar.",
                        "Then a row per chip (power / TDP), aiclk, PCIe and host",
                        "CPU, a verdict (compiling, compute- or host-bound) and",
                        "a convergence strip (loss slope, noise, best, lr).",
                        "The loss mountains run red (untrained) to cyan",
                        "(converged) under an aurora that opens as loss falls.",
                        "",
                        "It attaches by itself to a tt-train example or a ttml",
                        "script and reads its log. If stdout was not redirected,",
                        "relaunch with '> train.log'. The ETA shows only when",
                        "the run's step budget is known. l has every symbol.",
                    ],
                    crate::animation::train_bus::EXPLAIN_TEXT,
                ),
            }
        }
    }
}

// ── Per-view legend line builders ─────────────────────────────────────────────

/// Legend for Grid mode: a full-screen grid of chip portraits, no process panel.
fn grid_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    vec![
        ln!(vec![
            Span::styled("cell ", Style::default().fg(colors::rgb(120, 200, 255))),
            Span::styled(
                "= one chip portrait per device (all at once)",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled(
                "particles ",
                Style::default().fg(colors::rgb(120, 200, 255)),
            ),
            Span::styled("= Tensix compute activity", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("cyan→red ", Style::default().fg(colors::rgb(200, 230, 255))),
            Span::styled(
                "= cool→hot (core temperature / power)",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("v ", Style::default().fg(colors::warning())),
            Span::styled(
                "= cycle to the next visualization",
                Style::default().fg(dim)
            ),
        ]),
    ]
}

/// Legend for the Insights (default) screen: chip portraits + process panel.
fn insights_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    vec![
        ln!(vec![
            Span::styled("portrait ", Style::default().fg(colors::rgb(120, 200, 255))),
            Span::styled(
                "= one panel per TT chip (power/temp/clock/DDR)",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled(
                "particles ",
                Style::default().fg(colors::rgb(120, 200, 255)),
            ),
            Span::styled("= live compute activity", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("cyan→red ", Style::default().fg(colors::rgb(200, 230, 255))),
            Span::styled("= cool→hot (temperature / power)", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled(
                "proc list ",
                Style::default().fg(colors::rgb(180, 230, 180)),
            ),
            Span::styled(
                "= processes using TT devices (↑↓ to select)",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("k / K ", Style::default().fg(colors::error())),
            Span::styled(
                "= SIGTERM / SIGKILL the selected process",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("fleet grid ", Style::default().fg(colors::warning())),
            Span::styled(
                "= per-chip heatmap at 32+ devices (Enter=zoom)",
                Style::default().fg(dim),
            ),
        ]),
        // ── Sidebar rows ─────────────────────────────────────────────────────
        // The per-chip sidebar carries rows that only appear when the hardware
        // has something to say, so document the conditional ones here — an
        // absent row is a healthy answer, not a missing feature.
        ln!(vec![
            Span::styled("(lim N) ", Style::default().fg(colors::rgb(200, 230, 255))),
            Span::styled("= the board's own firmware limit", Style::default().fg(dim),),
        ]),
        ln!(vec![
            Span::styled("ETH ●·+N ", Style::default().fg(colors::rgb(79, 209, 197))),
            Span::styled(
                "= a dot per enabled port, ● live; +N more",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("PCIe ▼▲ ", Style::default().fg(colors::rgb(79, 209, 197))),
            Span::styled(
                "= host→chip / chip→host bytes/sec on the link",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("GDDR n/m ", Style::default().fg(colors::rgb(79, 209, 197))),
            Span::styled(
                "trn·hv·flt = trained · harvested · BIST-fault",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("ECC ", Style::default().fg(colors::error())),
            Span::styled(
                "= GDDR errors, only when non-zero (red = uncorrectable)",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("Trips ", Style::default().fg(colors::error())),
            Span::styled(
                "= lifetime thermal shutdowns; absent means none",
                Style::default().fg(dim),
            ),
        ]),
        ln!(vec![
            Span::styled("i ", Style::default().fg(colors::rgb(120, 200, 255))),
            Span::styled(
                "= open the Inference Server Monitor",
                Style::default().fg(dim),
            ),
        ]),
    ]
}

/// Legend for the `[i]` Inference Server Monitor (the unified snake dashboard).
fn inference_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    vec![
        ln!(vec![
            Span::styled("● ", Style::default().fg(colors::rgb(80, 160, 150))),
            Span::styled(
                "cold — hungry snake roams the model-star field",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("◉ ", Style::default().fg(colors::rgb(246, 188, 66))),
            Span::styled(
                "loading — coils compile→load, then uncoils",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("▶ ", Style::default().fg(colors::warning())),
            Span::styled(
                "serving — head of the live feeding snake",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("█▓▒░ ", Style::default().fg(colors::success())),
            Span::styled(
                "= body/fill (teal→amber→gold journey)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("» · ", Style::default().fg(colors::text_secondary())),
            Span::styled(
                "= token exhaust (rate = tokens/s)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("✦ ", Style::default().fg(colors::text_primary())),
            Span::styled("= a request completed  ", Style::default().fg(dim)),
            Span::styled("✗ ", Style::default().fg(colors::error())),
            Span::styled("= error/stall", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("swimlanes ", Style::default().fg(colors::warning())),
            Span::styled(
                "= queue→prefill→decode (avg times)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("timeline ", Style::default().fg(colors::success())),
            Span::styled("= tok/s over time (▁▂▃▄▅▆▇█)", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("silicon ", Style::default().fg(colors::rgb(120, 180, 200))),
            Span::styled(
                "= per-chip power/temp/AICLK (live)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled(
                ":8000 · chips 0,1 ",
                Style::default().fg(colors::rgb(120, 180, 200))
            ),
            Span::styled(
                "= port it answers on · chips it holds",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("roster ", Style::default().fg(colors::rgb(200, 230, 255))),
            Span::styled(
                "(2+ models) down·compile·loading·serving·stalled",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("▸ ", Style::default().fg(colors::primary())),
            Span::styled(
                "= the model the snake features (loading wins)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled(
                "N in flight · M done ",
                Style::default().fg(colors::text_secondary())
            ),
            Span::styled(
                "= diffusion/video servers (no tok/s)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![Span::styled(
            "backdrop — what the model is doing:",
            Style::default().fg(colors::rgb(200, 230, 255))
        )]),
        ln!(vec![
            Span::styled("forge   ", Style::default().fg(colors::rgb(255, 140, 70))),
            Span::styled(
                "= compiling/loading: | + beams grow, ✧ sparks",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("storm   ", Style::default().fg(colors::rgb(140, 160, 200))),
            Span::styled(
                "= thinking (prefill): clouds, ◦◦◦ heartbeat",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("aurora  ", Style::default().fg(colors::rgb(120, 220, 200))),
            Span::styled(
                "= generating: bright with tok/s, ⠇ rise, : fall",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("comets  ", Style::default().fg(colors::rgb(120, 220, 220))),
            Span::styled(
                "= ◉ running requests, ⋅ waiting, ○ finished",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("tide    ", Style::default().fg(colors::rgb(90, 150, 220))),
            Span::styled(
                "= KV cache level, blue → amber → red, ^ splash",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("dream   ", Style::default().fg(colors::text_secondary())),
            Span::styled("= ready and idle: a faint sky", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("forming ", Style::default().fg(colors::rgb(180, 140, 230))),
            Span::styled(
                "= a diffusion job in flight (indeterminate)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("stalled ", Style::default().fg(colors::error())),
            Span::styled("= dim red embers, no progress", Style::default().fg(dim)),
        ]),
    ]
}

fn starfield_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
    key: ratatui::style::Color,
) -> Vec<Line<'static>> {
    let _ = key;
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    vec![
        ln!(vec![
            Span::styled("·  ○  ●", Style::default().fg(colors::rgb(100, 180, 255))),
            Span::styled("  each = one Tensix core", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled(
                "brightness",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("  = power draw", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled(
                "cyan→red  ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("  = ASIC temperature", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled(
                "twinkle   ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("  = current draw", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("○ planet  ", Style::default().fg(colors::rgb(255, 200, 80))),
            Span::styled("  = DDR/L2/L1 memory", Style::default().fg(dim))
        ]),
    ]
}

fn castle_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    vec![
        ln!(vec![
            Span::styled("◦", Style::default().fg(colors::rgb(100, 200, 255))),
            Span::styled(" = read access", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("·", Style::default().fg(colors::rgb(255, 180, 80))),
            Span::styled(" = write access", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("◇", Style::default().fg(colors::rgb(100, 255, 180))),
            Span::styled(" = cache hit", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("•", Style::default().fg(colors::rgb(255, 100, 150))),
            Span::styled(" = cache miss", Style::default().fg(dim))
        ]),
        // The four lines above describe the *particle overlay*. The DDR gate
        // row is a different rendering context (the static per-device row at
        // the castle's base, driven by tt-smi ≥ 6.3.0 per-channel
        // gddr_telemetry) and deliberately reuses `·` for a harvested channel
        // — dim gray there, orange for "write access" above. Same glyph,
        // different colour, different meaning: spelled out here rather than
        // left for the reader to infer. Colours match `memory_castle.rs`'s
        // gate row; the healthy gate's `▪` actually hue-cycles, so the blue
        // below stands in for the whole cycle.
        ln!(vec![
            Span::styled("▪", Style::default().fg(colors::rgb(120, 200, 255))),
            Span::styled(" = DDR gate ok  ", Style::default().fg(dim)),
            Span::styled("·", Style::default().fg(ratatui::style::Color::DarkGray)),
            Span::styled(" harvested  ", Style::default().fg(dim)),
            Span::styled("✗", Style::default().fg(colors::rgb(255, 90, 90))),
            Span::styled(" BIST-fail", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled(
                "layers    ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("= DDR→L2→L1→Tensix", Style::default().fg(dim))
        ]),
    ]
}

fn defrag_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
    _key: ratatui::style::Color,
) -> Vec<Line<'static>> {
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    vec![
        ln!(vec![
            Span::styled(
                "each row  ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("= one GDDR channel", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("░", Style::default().fg(colors::rgb(60, 80, 100))),
            Span::styled(" empty / unloaded", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("▒", Style::default().fg(colors::rgb(80, 140, 200))),
            Span::styled(" loading / in-flight DMA", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("▓", Style::default().fg(colors::rgb(79, 209, 197))),
            Span::styled(" resident / running", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("█", Style::default().fg(colors::rgb(220, 240, 255))),
            Span::styled(" peak activity", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("✗", Style::default().fg(colors::rgb(120, 25, 25))),
            Span::styled(
                " bad sector (BIST-fail, static)  ",
                Style::default().fg(dim)
            ),
            Span::styled("✗", Style::default().fg(colors::rgb(255, 60, 60))),
            Span::styled(" uncorr flash", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled("EVICT     ", Style::default().fg(colors::rgb(255, 100, 80))),
            Span::styled("= model unload surge", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled(
                "color     ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("= channel temperature", Style::default().fg(dim))
        ]),
    ]
}

/// The Die 3D view's `i` explanation, wrapped to the overlay's width by
/// `explain_lines`. A constant so a test can check what it says.
const DIE3D_EXPLAIN_TEXT: &[&str] = &[
    crate::animation::DIE3D_DISPLAY_NAME,
    "",
    "Each board in isometric 3D, from live telemetry:",
    "Blackhole, Wormhole, or with --host this CPU and GPU.",
    crate::animation::DIE3D_NAME_STORY,
    "",
    "Tiles glow with activity, relative to each chip's own",
    "idle over the last day: the day's lowest power is zero,",
    "and the highest in the most recent 10 minutes (at least",
    "idle + 25 W) is full. Measured per tile where the driver",
    "reports it, else an estimate, and the footer says so.",
    "",
    "The camera turns every 15 s or so. When something",
    "happens it cuts: chaos for a chip event, a dissolve for",
    "memory or an Ethernet link. A board you choose stays.",
    "",
    "The signal bus adds a flag per model, a purple fill while",
    "it loads, a teal pulse per batch of requests, GDDR heat",
    "per channel, red ECC flashes and hivemind sparks; '~'",
    "marks an estimate. The fill's sweep, the pulse's fade,",
    "the sparks' look and the clouds are decoration. The",
    "history panel plots power and PCIe traffic from real",
    "readings. l lists every symbol, /help every command.",
];

/// The view's display name is one constant, `DIE3D_DISPLAY_NAME`. Its old
/// name may stay in code comments, CHANGELOG and debian/changelog history,
/// AGENTS.md (the project log) and docs/superpowers; anywhere a person reads
/// it (a string in the source, the `--help` text, README, QUICK_START,
/// docs/*.md, the site) it must come from the constant or say the new name.
#[cfg(test)]
mod display_name_tests {
    /// Every `.rs` file under `dir`, recursively.
    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).expect("read source dir").flatten() {
            let p = e.path();
            if p.is_dir() {
                rust_files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    #[test]
    fn no_user_facing_text_uses_the_old_die3d_name() {
        use clap::CommandFactory;
        // Built in two halves so this file does not match itself.
        let old = concat!("die", " 3d");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut hits = Vec::new();

        // Source: a code identifier cannot hold a space, so the old name on a
        // line that is not a comment is inside a string literal.
        let mut files = Vec::new();
        for dir in ["src", "crates", "tests", "examples"] {
            if root.join(dir).is_dir() {
                rust_files(&root.join(dir), &mut files);
            }
        }
        for f in &files {
            let text = std::fs::read_to_string(f).expect("read source");
            for (n, line) in text.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                // A trailing comment after code is still a comment.
                let code = code.split(" // ").next().unwrap_or(code);
                if code.replace('\u{a0}', " ").to_lowercase().contains(old) {
                    hits.push(format!("{}:{}: {line}", f.display(), n + 1));
                }
            }
        }

        // `--help`: clap builds it from doc comments, which the scan above
        // skips, so check the text clap prints.
        let help = crate::cli::Cli::command().render_long_help().to_string();
        if help.to_lowercase().contains(old) {
            hits.push("--help text".to_string());
        }

        // Documents a person reads. docs/superpowers is history.
        let mut docs = vec![
            root.join("README.md"),
            root.join("QUICK_START.md"),
            root.join("site/index.html"),
            root.join("test-modes.sh"),
            root.join("debian/control"),
        ];
        for dir in ["demo", "scripts"] {
            for e in std::fs::read_dir(root.join(dir))
                .into_iter()
                .flatten()
                .flatten()
            {
                if e.path().is_file() {
                    docs.push(e.path());
                }
            }
        }
        for e in std::fs::read_dir(root.join("docs"))
            .expect("docs")
            .flatten()
        {
            if e.path().extension().is_some_and(|x| x == "md") {
                docs.push(e.path());
            }
        }
        for d in &docs {
            let text = std::fs::read_to_string(d).unwrap_or_default();
            for (n, line) in text.lines().enumerate() {
                if line.replace('\u{a0}', " ").to_lowercase().contains(old) {
                    hits.push(format!("{}:{}: {line}", d.display(), n + 1));
                }
            }
        }
        assert!(
            hits.is_empty(),
            "old name still shown:\n{}",
            hits.join("\n")
        );
    }

    /// README, docs/bus.md and the site cannot read a Rust constant, so they
    /// spell the name out. They must spell the current one: change
    /// `die3d_display_name!` and this fails until the prose follows. The
    /// `--help` text is built from the macro, and is checked here too.
    #[test]
    fn docs_name_the_view_by_its_current_name() {
        use clap::CommandFactory;
        let name = crate::animation::DIE3D_DISPLAY_NAME;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for doc in ["README.md", "docs/bus.md", "site/index.html"] {
            let text = std::fs::read_to_string(root.join(doc)).expect("read doc");
            assert!(text.contains(name), "{doc} never says {name:?}");
        }
        let help = crate::cli::Cli::command().render_long_help().to_string();
        assert!(help.contains(name), "--help never says {name:?}:\n{help}");
        assert!(
            help.contains(crate::animation::DIE3D_MODE_ALIAS),
            "--help never names the alias:\n{help}"
        );
    }
}

#[cfg(test)]
mod die3d_text_tests {
    use super::{die3d_legend_lines, DIE3D_EXPLAIN_TEXT};
    use ratatui::style::Color;

    /// Lines of text as one string, whitespace collapsed, so a phrase split
    /// across two lines still matches.
    fn flat<'a>(lines: impl Iterator<Item = String>) -> String {
        lines
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_legend_says_activity_is_relative_to_each_chips_own_idle() {
        let legend = flat(
            die3d_legend_lines(Color::Reset, Color::Reset, Color::Reset)
                .iter()
                // The first span of each line is the `║ ` bar.
                .map(|l| l.spans.iter().skip(1).map(|s| s.content.as_ref()).collect()),
        );
        let explain = flat(DIE3D_EXPLAIN_TEXT.iter().map(|s| s.to_string()));
        for (what, text) in [("legend", &legend), ("explain", &explain)] {
            for phrase in ["own idle", "over the last day"] {
                assert!(text.contains(phrase), "{what} lacks {phrase:?}: {text}");
            }
            // The idle is remembered for a day, and the share of the power
            // limit an idle chip draws was measured on one box only.
            for wrong in ["last ten minutes", "An idle chip draws about a third"] {
                assert!(!text.contains(wrong), "{what} says {wrong:?}: {text}");
            }
        }
    }

    /// The legend (`l`) names every moving thing symbol by symbol: what
    /// drives the clouds, what the history panel plots, and everything the
    /// bus draws, each read from hardware, marked as an estimate, or named as
    /// decoration. The explain text (`!`) fits 30 rows, so it carries the
    /// summary: which parts are measured, which are estimates and which are
    /// decoration. Neither may say what is wrong.
    #[test]
    fn the_legend_says_what_drives_the_clouds() {
        let legend = flat(
            die3d_legend_lines(Color::Reset, Color::Reset, Color::Reset)
                .iter()
                .map(|l| l.spans.iter().skip(1).map(|s| s.content.as_ref()).collect()),
        );
        for phrase in [
            "decoration",
            "drift follows",
            "PCIe traffic",
            "brightness follows chip load",
            "/clouds",
        ] {
            assert!(legend.contains(phrase), "legend lacks {phrase:?}: {legend}");
        }
        let explain = flat(DIE3D_EXPLAIN_TEXT.iter().map(|s| s.to_string()));
        assert!(explain.contains("clouds are decoration"), "{explain}");
    }

    #[test]
    fn the_legend_says_what_the_history_panel_shows() {
        let legend = flat(
            die3d_legend_lines(Color::Reset, Color::Reset, Color::Reset)
                .iter()
                .map(|l| l.spans.iter().skip(1).map(|s| s.content.as_ref()).collect()),
        );
        for phrase in [
            "history",
            "last minute of measured",
            "temperature",
            "PCIe traffic",
            "real readings",
            "/history",
        ] {
            assert!(legend.contains(phrase), "legend lacks {phrase:?}: {legend}");
        }
        let explain = flat(DIE3D_EXPLAIN_TEXT.iter().map(|s| s.to_string()));
        assert!(
            explain.contains("history panel plots power and PCIe traffic from real readings"),
            "{explain}"
        );
    }

    #[test]
    fn the_legend_and_explain_text_name_what_the_bus_draws() {
        // The Die 3D design: every moving thing is read from hardware,
        // marked as an estimate, or named as decoration. The bus overlay
        // added the model flag, the bring-up fill, pulses, per-channel GDDR
        // rows, the ECC flash and sparks.
        let legend = flat(
            die3d_legend_lines(Color::Reset, Color::Reset, Color::Reset)
                .iter()
                .map(|l| l.spans.iter().skip(1).map(|s| s.content.as_ref()).collect()),
        );
        let explain = flat(DIE3D_EXPLAIN_TEXT.iter().map(|s| s.to_string()));
        for phrase in [
            "model",
            "fill",
            "phase and progress",
            "sweep",
            "pulse",
            "requests completed",
            "own temperature",
            "ECC",
            "spark",
            "hivemind",
            "~",
            "estimate",
            "decoration",
            "channels 0-3 west, 4-7 east",
            "channel order",
            "not measured",
        ] {
            assert!(legend.contains(phrase), "legend lacks {phrase:?}: {legend}");
        }
        // The summary names each bus effect and says which parts are
        // decoration.
        for phrase in [
            "a flag per model",
            "a purple fill while it loads",
            "a teal pulse per batch of requests",
            "GDDR heat per channel",
            "red ECC flashes",
            "hivemind sparks",
            "'~' marks an estimate",
        ] {
            assert!(
                explain.contains(phrase),
                "explain lacks {phrase:?}: {explain}"
            );
        }
        // The parts with no reading behind them are named in the sentence
        // that calls them decoration, whatever its wording.
        let decoration = explain
            .split(". ")
            .find(|s| s.contains("decoration"))
            .unwrap_or_else(|| panic!("no sentence names decoration: {explain}"));
        for part in ["fill's sweep", "pulse's fade", "sparks' look", "clouds"] {
            assert!(
                decoration.contains(part),
                "{part:?} not called decoration: {decoration}"
            );
        }
        for (what, text) in [("legend", &legend), ("explain", &explain)] {
            // The flag carries more than the name and power now.
            assert!(
                !text.contains("(name and power) on or off"),
                "{what}: {text}"
            );
        }
        let labels = crate::animation::die3d::commands::COMMANDS
            .iter()
            .find(|c| c.name == "labels")
            .unwrap();
        assert!(labels.help.contains("model"), "{}", labels.help);
    }

    /// The numbers the explain text states come from the code that decides
    /// them, so changing the code fails here until the text is changed too:
    /// the idle turn (`IDLE_ROTATE_SECS`), the smallest idle-to-full span
    /// (`MIN_SPAN_W`), the peak window (`WINDOW_SAMPLES` one-second samples),
    /// the day the idle is kept (`DAY_MINUTES`), and which cut each kind of
    /// event gets (`camera::rotate_kind`).
    #[test]
    fn the_waffler_numbers_follow_the_code() {
        use crate::animation::die3d::camera::{rotate_kind, TransitionKind, IDLE_ROTATE_SECS};
        use crate::animation::die3d::load::{
            DAY_MINUTES, MIN_SPAN_W, SAMPLE_INTERVAL_S, WINDOW_SAMPLES,
        };
        use crate::animation::die3d::triggers::Reason;
        let explain = flat(DIE3D_EXPLAIN_TEXT.iter().map(|s| s.to_string()));

        assert_eq!(IDLE_ROTATE_SECS.fract(), 0.0, "the text says whole seconds");
        let turn = format!("every {} s", IDLE_ROTATE_SECS as u32);
        assert!(explain.contains(&turn), "lacks {turn:?}: {explain}");

        assert_eq!(MIN_SPAN_W.fract(), 0.0, "the text says whole watts");
        let span = format!("idle + {} W", MIN_SPAN_W as u32);
        assert!(explain.contains(&span), "lacks {span:?}: {explain}");

        let minutes = (WINDOW_SAMPLES as f64 * SAMPLE_INTERVAL_S / 60.0).round() as u32;
        let window = format!("most recent {minutes} minutes");
        assert!(explain.contains(&window), "lacks {window:?}: {explain}");

        assert_eq!(DAY_MINUTES, 24 * 60, "the text says the last day");
        assert!(explain.contains("over the last day"), "{explain}");

        let name = |k: TransitionKind| format!("{k:?}").to_lowercase();
        let chip = format!(
            "{} for a chip event",
            name(rotate_kind(Some(Reason::Chip), false))
        );
        assert!(explain.contains(&chip), "lacks {chip:?}: {explain}");
        // Memory and an Ethernet link share one sentence, so they must
        // share one kind of cut.
        let mem = rotate_kind(Some(Reason::Memory), false);
        assert_eq!(mem, rotate_kind(Some(Reason::Board), false));
        let memory = format!("{} for memory or an Ethernet link", name(mem));
        assert!(explain.contains(&memory), "lacks {memory:?}: {explain}");
    }

    /// The name is explained where it is shown: what is waffled is the
    /// wafer-shaped die and its tiles.
    #[test]
    fn the_explain_text_says_where_the_name_comes_from() {
        assert_eq!(DIE3D_EXPLAIN_TEXT[0], crate::animation::DIE3D_DISPLAY_NAME);
        assert!(DIE3D_EXPLAIN_TEXT.contains(&crate::animation::DIE3D_NAME_STORY));
        let story = crate::animation::DIE3D_NAME_STORY;
        assert!(
            story.contains(crate::animation::DIE3D_DISPLAY_NAME),
            "{story}"
        );
        // The pun: what is waffled is the wafer-shaped die and its tiles.
        for phrase in ["wafer", "tiles", "waffle"] {
            assert!(
                story.contains(phrase),
                "the story lacks {phrase:?}: {story}"
            );
        }
    }

    #[test]
    fn the_legend_says_what_the_pcie_packets_are() {
        let legend = flat(
            die3d_legend_lines(Color::Reset, Color::Reset, Color::Reset)
                .iter()
                .map(|l| l.spans.iter().skip(1).map(|s| s.content.as_ref()).collect()),
        );
        for phrase in ["packets", "PCIe edge", "measured PCIe rate", "log scale"] {
            assert!(legend.contains(phrase), "legend lacks {phrase:?}: {legend}");
        }
    }

    #[test]
    fn the_panel_text_says_power_and_pcie_and_latest_temperature() {
        // The panel plots power and PCIe traffic; temperature is only the
        // latest value printed beside each chip's sparkline. Neither text
        // may say the panel plots temperature.
        let legend = flat(
            die3d_legend_lines(Color::Reset, Color::Reset, Color::Reset)
                .iter()
                .map(|l| l.spans.iter().skip(1).map(|s| s.content.as_ref()).collect()),
        );
        let explain = flat(DIE3D_EXPLAIN_TEXT.iter().map(|s| s.to_string()));
        for phrase in ["plots power and PCIe traffic", "latest temperature"] {
            assert!(legend.contains(phrase), "legend lacks {phrase:?}: {legend}");
        }
        assert!(
            explain.contains("plots power and PCIe traffic"),
            "{explain}"
        );
        for (what, text) in [("legend", &legend), ("explain", &explain)] {
            for wrong in ["power, temperature", "power and temperature"] {
                assert!(!text.contains(wrong), "{what} says {wrong:?}: {text}");
            }
        }
    }
}

/// Legend for the Die 3D view: what the scene's colours and the footer mean,
/// and the keys the view takes.
fn die3d_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    [
        crate::animation::DIE3D_DISPLAY_NAME,
        "  tile glow  activity above a quiet wave, relative to each",
        "             chip's own idle over the last day; per tile when",
        "             the driver reports it, else an estimate from",
        "             chip load (the footer says which)",
        "  packets    dots in from and out to the PCIe edge; their",
        "             count follows the measured PCIe rate on a log",
        "             scale (none below 1 kB/s)",
        "  labels     a flag per chip: name, power, its model's phase,",
        "             tokens/s and waiting requests ('~' = estimate), in",
        "             the phase colour: purple loading, teal ready, red alarm",
        "  fill       purple from the DRAM edges inward while a model",
        "             loads, by its phase and progress; with no",
        "             progress, a sweep (decoration)",
        "  pulse      PCIe connector glows teal on requests completed, 1 s",
        "  GDDR       each block in its channel's own temperature; dim",
        "             when harvested; a red flash when its ECC count",
        "             rises. Rows: channels 0-3 west, 4-7 east, in",
        "             channel order; a row's position is not measured",
        "  spark      over a chip's back edge for a hivemind event",
        "  clouds     /clouds: decoration; drift follows PCIe traffic,",
        "             brightness follows chip load",
        "  history    /history, top left: plots power and PCIe traffic",
        "             over the last minute of measured data (real",
        "             readings, one a second), then latest temperature",
    ]
    .iter()
    .map(|s| {
        Line::from(vec![
            Span::styled("║ ", Style::default().fg(bar).bg(bg)),
            Span::styled(*s, Style::default().fg(dim)),
        ])
    })
    .collect()
}

/// Legend for the Training view: the nine colour channels, each of which
/// carries a different live signal.
fn train_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    // One line per thing the view draws, top of the screen to the bottom: the
    // step band (starfield, chip rows, verdict, strip), then the loss river.
    // Glyph colours match the view's own constants. The test
    // `train_legend_documents_every_glyph_the_view_draws` ties the glyphs to
    // `train_view::legend_channels`.
    let teal = colors::rgb(116, 197, 223);
    let purple = colors::rgb(180, 140, 230);
    let amber = colors::rgb(246, 188, 66);
    let mint = colors::rgb(124, 242, 156);
    let label = colors::rgb(200, 230, 255);
    vec![
        ln!(vec![
            Span::styled("● ", Style::default().fg(colors::rgb(214, 92, 208))),
            Span::styled("loss hue: ", Style::default().fg(dim)),
            Span::styled("red", Style::default().fg(colors::rgb(255, 110, 120))),
            Span::styled(" (untrained) → ", Style::default().fg(dim)),
            Span::styled("cyan", Style::default().fg(colors::rgb(79, 209, 197))),
            Span::styled(" (converged)", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("· ⠂ ", Style::default().fg(teal)),
            Span::styled("◆ ", Style::default().fg(purple)),
            Span::styled("✺ ", Style::default().fg(amber)),
            Span::styled(
                "a step: normal / cache grew / checkpoint",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("↕ ", Style::default().fg(teal)),
            Span::styled(
                "star height = wall time of that step",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("┈ ", Style::default().fg(colors::rgb(80, 90, 115))),
            Span::styled(
                "median step time of the steps shown",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("(from bar) ", Style::default().fg(teal)),
            Span::styled("times polled from a progress bar", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("chipN ", Style::default().fg(colors::rgb(200, 200, 120))),
            Span::styled("row height = power / TDP; ", Style::default().fg(dim)),
            Span::styled("coral", Style::default().fg(colors::rgb(255, 158, 138))),
            Span::styled(" = aiclk dropped", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled(
                "aiclk pcie host ",
                Style::default().fg(colors::rgb(120, 180, 200))
            ),
            Span::styled("vs best / best seen / window max", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("verdict ", Style::default().fg(label)),
            Span::styled(
                "compiling · compute-bound (≥50% TDP) ·",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("        ", Style::default().fg(dim)),
            Span::styled(
                "host-bound (<30% TDP and host CPU >100%)",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("strip ", Style::default().fg(label)),
            Span::styled(
                "loss ↘↗→ per 100 logs · noise · best · lr",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("▁▄█ ", Style::default().fg(colors::rgb(180, 120, 200))),
            Span::styled(
                "loss mountains: each column keeps its own hue",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("▼", Style::default().fg(mint)),
            Span::styled(" improving   ", Style::default().fg(dim)),
            Span::styled("▲", Style::default().fg(colors::rgb(255, 138, 107))),
            Span::styled(" regressing (header)", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("░▒ ", Style::default().fg(colors::rgb(120, 180, 150))),
            Span::styled(
                "aurora + stars: the sky opens as loss falls",
                Style::default().fg(dim)
            ),
        ]),
        ln!(vec![
            Span::styled("█ ", Style::default().fg(colors::temp_color(70.0))),
            Span::styled("chip temp  ", Style::default().fg(dim)),
            Span::styled("▓ ", Style::default().fg(colors::rgb(200, 200, 120))),
            Span::styled("chip power draw", Style::default().fg(dim)),
        ]),
        ln!(vec![
            Span::styled("✦ ", Style::default().fg(mint)),
            Span::styled(
                "checkpoint saved (comet in the river)",
                Style::default().fg(dim)
            ),
        ]),
    ]
}

fn flow_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    macro_rules! ln {
        ($spans:expr) => {{
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            v.extend($spans);
            Line::from(v)
        }};
    }
    vec![
        ln!(vec![
            Span::styled(
                "→ particles ",
                Style::default().fg(colors::rgb(100, 220, 255))
            ),
            Span::styled("= DDR reads", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled(
                "← particles ",
                Style::default().fg(colors::rgb(255, 160, 80))
            ),
            Span::styled("= DDR writes", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled(
                "speed       ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("= current draw × NoC clock ratio", Style::default().fg(dim))
        ]),
        ln!(vec![
            Span::styled(
                "density     ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled(
                "= power (reads), current or MVDDQ W (writes)",
                Style::default().fg(dim)
            )
        ]),
        ln!(vec![
            Span::styled(
                "perimeter   ",
                Style::default().fg(colors::rgb(200, 230, 255))
            ),
            Span::styled("= GDDR channel ring", Style::default().fg(dim))
        ]),
    ]
}

/// One legend line from `(text, colour)` parts after the `║ ` bar; a part
/// with no colour is drawn in `dim`. For the packed Arcade legend.
fn legend_parts(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
    parts: &[(&'static str, Option<ratatui::style::Color>)],
) -> Line<'static> {
    let mut v: Vec<Span<'static>> = vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
    v.extend(
        parts
            .iter()
            .map(|(t, c)| Span::styled(*t, Style::default().fg(c.unwrap_or(dim)))),
    );
    Line::from(v)
}

/// Legend for Arcade. It shows the four views at once, so each gets one
/// packed line with the glyphs its own legend explains (`l` in that view has
/// the full list), then the duel and the activity lanes, which only Arcade
/// draws. The glyph colours match the views' own legends.
fn arcade_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    let head = colors::rgb(220, 230, 250);
    let l =
        |parts: &[(&'static str, Option<ratatui::style::Color>)]| legend_parts(bar, bg, dim, parts);
    let mut v = vec![
        l(&[
            ("✧ Starfield ", Some(head)),
            ("·○● ", Some(colors::rgb(100, 180, 255))),
            ("a Tensix core: bright = power, hue = temperature", None),
        ]),
        l(&[
            ("🏰 Castle   ", Some(head)),
            ("◦", Some(colors::rgb(100, 200, 255))),
            (" read ", None),
            ("·", Some(colors::rgb(255, 180, 80))),
            (" write ", None),
            ("◇", Some(colors::rgb(100, 255, 180))),
            (" hit ", None),
            ("•", Some(colors::rgb(255, 100, 150))),
            (" miss ", None),
            ("▪", Some(colors::rgb(120, 200, 255))),
            (" DDR gate ", None),
            ("✗", Some(colors::rgb(255, 90, 90))),
            (" BIST-fail", None),
        ]),
        l(&[
            ("▓ Defrag    ", Some(head)),
            ("░", Some(colors::rgb(60, 80, 100))),
            (" empty ", None),
            ("▒", Some(colors::rgb(80, 140, 200))),
            (" loading ", None),
            ("▓", Some(colors::rgb(79, 209, 197))),
            (" resident ", None),
            ("█", Some(colors::rgb(220, 240, 255))),
            (" peak ", None),
            ("✗", Some(colors::rgb(120, 25, 25))),
            (" bad sector", None),
        ]),
        l(&[
            ("🌊 Flow     ", Some(head)),
            ("→", Some(colors::rgb(100, 220, 255))),
            (" DDR reads ", None),
            ("←", Some(colors::rgb(255, 160, 80))),
            (" writes · ring = GDDR channels", None),
        ]),
    ];
    v.push(l(&[
        ("⚔ Duel ", Some(head)),
        ("row 2 while a model serves: ", None),
        ("@", Some(colors::info())),
        (" chip ⚔ ", None),
        ("▶●●", Some(colors::rgb(80, 200, 230))),
        (" snake", None),
    ]));
    v.push(l(&[
        ("▶ Activity lanes ", Some(head)),
        ("while something runs", None),
    ]));
    v.extend(activity_legend_lines(bar, bg, dim));
    v.push(l(&[("◆ Signal bus", Some(head))]));
    v.extend(crate::animation::arcade_bus::legend_lines(bar, bg, dim));
    v.push(l(&[
        ("▦ Layout  ", Some(head)),
        (crate::animation::arcade_layout::LEGEND_HEAD, None),
    ]));
    v.extend(crate::animation::arcade_layout::legend_lines(bar, bg, dim));
    v
}

/// Legend for Arcade's activity lanes, which appear over the top of the
/// starfield only while something with a goal or a clock is running. The tags
/// are the ones `animation::activity_lanes` draws.
fn activity_legend_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
) -> Vec<Line<'static>> {
    let amber = colors::rgb(246, 188, 66);
    let violet = colors::rgb(180, 140, 230);
    let teal = colors::rgb(79, 209, 197);
    let label = colors::rgb(200, 230, 255);
    let l =
        |parts: &[(&'static str, Option<ratatui::style::Color>)]| legend_parts(bar, bg, dim, parts);
    vec![
        l(&[
            ("  ▶ TRAIN ", Some(amber)),
            ("step, %, ETA  ", None),
            ("◐ LOAD ", Some(violet)),
            (":port · chips  ", None),
            ("● SERVE ", Some(teal)),
            ("tok/s", None),
        ]),
        l(&[
            ("  ✗ STALLED ", Some(colors::error())),
            ("5+ min quiet  ", None),
            ("[t] [i] ", Some(label)),
            ("open Training / Inference", None),
        ]),
        l(&[
            ("  tint ", Some(label)),
            (
                "warm training, violet loading, teal serving, red stalled",
                None,
            ),
        ]),
        l(&[
            ("  ○ ◌ · ", Some(label)),
            ("a flare for each step or request finished", None),
        ]),
    ]
}

/// Build explain lines from a static slice of text strings.
/// Wrap overlay text to `cols` display columns, splitting long lines and
/// never joining short ones.
///
/// The panels were hand-broken to a width someone chose by eye, which made
/// the panel's size a function of whichever literal happened to be longest —
/// one sentence that ran long pushed a line past the panel, and `Paragraph`
/// clips instead of wrapping, silently eating the tail.
///
/// An earlier version of this fixed that by re-flowing whole paragraphs, and
/// that was wrong: these panels are mostly *lists*, and joining consecutive
/// items ran them together — in the worst case separating a glyph from its
/// own definition across a line break (`◇` / `diamond — cache hit`). Author
/// line breaks carry meaning here, including deliberate column alignment that
/// `split_whitespace` would collapse.
///
/// So the rule is one-directional: a line that fits is emitted untouched, and
/// only a line that would overflow is broken, with its continuations keeping
/// the original indent. That still fixes the overflow this exists for, while
/// leaving every authored line exactly where its author put it.
fn wrap_overlay_text(text: &[&str], cols: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let cols = cols.max(8);
    let mut out: Vec<String> = Vec::new();

    for raw in text {
        if raw.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        if UnicodeWidthStr::width(*raw) <= cols {
            out.push((*raw).to_string());
            continue;
        }
        // Too wide: break on word boundaries, hanging continuations at the
        // line's own indent so a wrapped list item stays visually an item.
        let indent = raw.len() - raw.trim_start().len();
        let pad = " ".repeat(indent);
        let budget = cols.saturating_sub(indent).max(4);
        let mut line = String::new();
        for word in raw.split_whitespace() {
            let w = UnicodeWidthStr::width(word);
            let cur = UnicodeWidthStr::width(line.as_str());
            if line.is_empty() {
                line.push_str(word);
            } else if cur + 1 + w <= budget {
                line.push(' ');
                line.push_str(word);
            } else {
                out.push(format!("{pad}{line}"));
                line = word.to_string();
            }
        }
        if !line.is_empty() {
            out.push(format!("{pad}{line}"));
        }
    }
    out
}

fn explain_lines(
    bar: ratatui::style::Color,
    bg: ratatui::style::Color,
    dim: ratatui::style::Color,
    lbl: ratatui::style::Color,
    text: &[&str],
    cols: usize,
) -> Vec<Line<'static>> {
    wrap_overlay_text(text, cols)
        .into_iter()
        .map(|s| {
            let mut v: Vec<Span<'static>> =
                vec![Span::styled("║ ", Style::default().fg(bar).bg(bg))];
            if s.is_empty() {
                // blank separator line
            } else {
                let indented = s.starts_with(' ');
                v.push(Span::styled(
                    s,
                    Style::default().fg(if indented { dim } else { lbl }),
                ));
            }
            Line::from(v)
        })
        .collect()
}

/// Parse and execute a slash command.  Returns `(message, is_error)`.
///
/// Available commands:
/// ```
/// /fps <n>          set animation FPS (1–120)
/// /datafps <n>      set data-mode FPS (1–30)
/// /mode <name>      switch display mode (insights|grid|starfield|castle|flow|arcade|defrag|hivemind)
/// /theme [name]     grayskull | rainbow, every view (bare flips)
/// /legend           toggle legend overlay      (hotkey: l)
/// /explain          toggle explain overlay     (hotkey: !)
/// /help             list commands              (hotkey: ?)
/// /throttle         toggle anim FPS throttle under heavy CPU load (60→30)
/// /idle-on-blur     toggle drop to 2 FPS when terminal loses focus
/// /hivemind         enter HivemindSweeper + start the engine  (hotkey: ~)
/// /watch <path>     tail a host log file in HivemindSweeper
/// /watch pid <n>    attach HivemindSweeper to a PID's device fds + logs
/// /wrap <argv…>     spawn + capture a command's output (confirm: repeat it)
/// ```
///
/// Note: `/remote` is intentionally NOT handled here — connecting needs the live
/// backend, which this function doesn't receive, and it runs off the render
/// thread. It is dispatched in the event loop's Enter handler (see
/// `spawn_remote_worker`).
/// Returns `(message, is_error, should_quit)`.
fn execute_command(
    cmd: &str,
    display_mode: &mut DisplayMode,
    anim_poll: &mut Duration,
    data_poll: &mut Duration,
    _sensitivity: f32,
    overlay: &mut Option<OverlayPanel>,
    throttle_state: &mut ThrottleState,
) -> (String, bool, bool) {
    let parts: Vec<&str> = cmd.trim().splitn(2, ' ').collect();
    let verb = parts[0].trim_start_matches('/').to_lowercase();
    let arg = parts.get(1).map(|s| s.trim()).unwrap_or("");

    match verb.as_str() {
        "quit" | "q" | "exit" => ("".to_string(), false, true),
        "fps" => match arg.parse::<u64>() {
            Ok(n) if (1..=120).contains(&n) => {
                *anim_poll = Duration::from_secs_f64(1.0 / n as f64);
                (format!("animation fps set to {}", n), false, false)
            }
            _ => ("fps: expected 1–120".to_string(), true, false),
        },
        "datafps" => match arg.parse::<u64>() {
            Ok(n) if (1..=30).contains(&n) => {
                *data_poll = Duration::from_secs_f64(1.0 / n as f64);
                (format!("data fps set to {}", n), false, false)
            }
            _ => ("datafps: expected 1–30".to_string(), true, false),
        },
        "mode" => match arg {
            "insights" | "normal" => {
                *display_mode = DisplayMode::Insights;
                ("→ insights".to_string(), false, false)
            }
            "grid" => {
                *display_mode = DisplayMode::Grid;
                ("→ grid".to_string(), false, false)
            }
            "starfield" => {
                *display_mode = DisplayMode::Starfield;
                ("→ starfield".to_string(), false, false)
            }
            "castle" => {
                *display_mode = DisplayMode::MemoryCastle;
                ("→ castle".to_string(), false, false)
            }
            "flow" => {
                *display_mode = DisplayMode::MemoryFlow;
                ("→ flow".to_string(), false, false)
            }
            "arcade" => {
                *display_mode = DisplayMode::Arcade;
                ("→ arcade".to_string(), false, false)
            }
            "defrag" => {
                *display_mode = DisplayMode::Defrag;
                ("→ defrag".to_string(), false, false)
            }
            // Thin alias only: this function has no access to the loop's
            // `hivemind: Option<Hivemind>` slot, so it can't call `start()`.
            // The Enter key-handler intercepts `/mode hivemind` *before*
            // falling through to `execute_command` specifically so the
            // interactive path starts the engine (see the `hivemind`/`mode`
            // branch there) — this arm exists so "hivemind" is still a
            // recognized mode name (not an "unknown command" error) for any
            // other caller of `execute_command` directly. Reached that way,
            // the board renders but is empty/`[stopped]` until `~` or
            // `/hivemind` is used to actually start the collectors.
            "hivemind" => {
                *display_mode = DisplayMode::HivemindSweeper;
                (
                    "→ hivemindsweeper (engine not started — press ~ or /hivemind)".to_string(),
                    false,
                    false,
                )
            }
            // Training owns no threads (its monitor is polled inline), so
            // unlike hivemind there is nothing to start — setting the mode
            // is the whole job and this arm needs no loop-level counterpart.
            "training" | "train" => {
                *display_mode = DisplayMode::Training;
                ("→ training".to_string(), false, false)
            }
            // The view itself is made where the loop draws it, on the first
            // frame in the mode, as for the `3` key.
            "die3d" | crate::animation::DIE3D_MODE_ALIAS => {
                *display_mode = DisplayMode::Die3d;
                (
                    format!("→ {}", crate::animation::DIE3D_DISPLAY_NAME),
                    false,
                    false,
                )
            }
            // The story runs from start-up on the driver's thread, so
            // there is nothing to start: setting the mode is the whole job.
            saga_view::MODE_NAME => {
                *display_mode = DisplayMode::Saga;
                (format!("→ {}", saga_view::DISPLAY_NAME), false, false)
            }
            _ => (
                format!(
                    "mode: insights|grid|starfield|castle|flow|arcade|defrag|hivemind|training|die3d|{}|{}",
                    crate::animation::DIE3D_MODE_ALIAS,
                    saga_view::MODE_NAME
                ),
                true,
                false,
            ),
        },
        // App-wide color theme. `grayskull` collapses the rainbow to a thousand
        // shades of grey (+ cyan/purple accents), with hot pink the only hot
        // color; `default` restores full color; bare `/theme` toggles.
        "theme" => match arg {
            "grayskull" | "greyskull" | "grey" | "gray" | "grayscale" | "greyscale" => {
                colors::set_theme(colors::Theme::Grayskull);
                (
                    "theme: grayskull 🩶 — a thousand shades of grey (pink runs hot)".to_string(),
                    false,
                    false,
                )
            }
            "default" | "rainbow" | "color" | "colour" | "off" => {
                colors::set_theme(colors::Theme::Default);
                ("theme: default (full color)".to_string(), false, false)
            }
            "" => match colors::current_theme() {
                colors::Theme::Default => {
                    colors::set_theme(colors::Theme::Grayskull);
                    ("theme: grayskull 🩶".to_string(), false, false)
                }
                colors::Theme::Grayskull => {
                    colors::set_theme(colors::Theme::Default);
                    ("theme: default (full color)".to_string(), false, false)
                }
            },
            _ => (
                "theme: grayskull | rainbow  (or /theme to toggle)".to_string(),
                true,
                false,
            ),
        },
        // Shorthand for `/mode saga`, as `/waffler` is for the Waffler.
        saga_view::MODE_NAME => {
            *display_mode = DisplayMode::Saga;
            (format!("→ {}", saga_view::DISPLAY_NAME), false, false)
        }
        // Shorthand for `/mode die3d`, the way `/hivemind` opens its view.
        "die3d" | crate::animation::DIE3D_MODE_ALIAS => {
            *display_mode = DisplayMode::Die3d;
            (
                format!("→ {}", crate::animation::DIE3D_DISPLAY_NAME),
                false,
                false,
            )
        }
        "legend" | "l" => {
            *overlay = if *overlay == Some(OverlayPanel::Legend) {
                None
            } else {
                Some(OverlayPanel::Legend)
            };
            (
                "legend overlay toggled  (press l or /legend to hide)".to_string(),
                false,
                false,
            )
        }
        "explain" => {
            *overlay = if *overlay == Some(OverlayPanel::Explain) {
                None
            } else {
                Some(OverlayPanel::Explain)
            };
            (
                "explain overlay toggled  (press ! or /explain to hide)".to_string(),
                false,
                false,
            )
        }
        "help" | "?" | "" => {
            *overlay = if *overlay == Some(OverlayPanel::Help) {
                None
            } else {
                Some(OverlayPanel::Help)
            };
            ("".to_string(), false, false) // panel shows the full content
        }
        "throttle" => {
            throttle_state.throttle_on = !throttle_state.throttle_on;
            (
                format!(
                    "load throttle: {}",
                    if throttle_state.throttle_on {
                        "on"
                    } else {
                        "off"
                    }
                ),
                false,
                false,
            )
        }
        "idle-on-blur" | "idleonblur" => {
            throttle_state.idle_on_blur = !throttle_state.idle_on_blur;
            (
                format!(
                    "idle-on-blur: {}",
                    if throttle_state.idle_on_blur {
                        "on"
                    } else {
                        "off"
                    }
                ),
                false,
                false,
            )
        }
        _ => (
            format!("unknown command: {}  (try /help or press ?)", verb),
            true,
            false,
        ),
    }
}

/// Parsed intent of a `/serve` command's argument (the text after `/serve `).
///
/// Pure and testable without any I/O — binding a socket and mutating the
/// loop's `publisher` slot both need the live backend (for `snapshot_json()`)
/// and happen in the key-handler's special-cased `serve` dispatch (mirroring
/// `/remote`, which needs the live backend/config for the same reason —
/// `execute_command` never sees either).
#[cfg(feature = "remote")]
#[derive(Debug, Clone, PartialEq)]
enum ServeCmd {
    /// `/serve` (bare) → `None` (caller binds the default `0.0.0.0:{DEFAULT_SERVE_PORT}`).
    /// `/serve <spec>` → `Some(spec)`, a raw BIND\[:PORT\]/PORT/HOST string not
    /// yet validated — that's [`crate::cli::parse_serve_bind`]'s job, run only
    /// when the command actually dispatches (it can trigger DNS resolution
    /// for a bare hostname, so it deliberately doesn't happen in this pure
    /// parse).
    Start(Option<String>),
    /// `/serve off` | `/serve stop` (case-insensitive) — drop the publisher.
    Stop,
    /// Malformed input the dispatcher should report as an error without ever
    /// attempting to bind (e.g. trailing garbage after the bind spec).
    Bad(String),
}

/// Pure parse of a `/serve` command's argument into a [`ServeCmd`].
///
/// - Empty (or whitespace-only) → `Start(None)`.
/// - `off` / `stop` (case-insensitive) → `Stop`.
/// - A single token → `Start(Some(token))`; validity of that token as a bind
///   address is checked later by [`crate::cli::parse_serve_bind`], not here.
/// - More than one whitespace-separated token → `Bad(..)`, so `/serve 9000
///   oops` reports a clear error instead of silently binding on 9000 and
///   swallowing "oops".
#[cfg(feature = "remote")]
fn parse_serve_command(arg: &str) -> ServeCmd {
    let arg = arg.trim();
    if arg.is_empty() {
        return ServeCmd::Start(None);
    }
    if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("stop") {
        return ServeCmd::Stop;
    }
    if arg.split_whitespace().count() > 1 {
        return ServeCmd::Bad(format!("/serve: unexpected extra argument(s) in '{arg}'"));
    }
    ServeCmd::Start(Some(arg.to_string()))
}

/// Parsed intent of a HivemindSweeper `/watch` or `/wrap` command's argument
/// (the text after `/watch `/`/wrap `).
///
/// Pure and testable without any I/O — actually spawning a collector needs
/// the live `hivemind: Option<Hivemind>` loop slot, which `execute_command`
/// doesn't have, so (like `/remote`/`/serve`) the real dispatch lives in the
/// Enter key-handler's special-cased branches, not `execute_command`. This
/// only covers the pure argument→intent mapping.
#[derive(Debug, Clone, PartialEq)]
enum HmCmd {
    /// `/watch <path>` → tail a host log file.
    WatchPath(PathBuf),
    /// `/watch pid <n>` → attach to a PID's device fds + best-effort log files.
    WatchPid(i32),
    /// `/wrap <argv…>` → the parsed command to spawn (the one deliberate side
    /// effect in this subsystem — gated behind a confirmation, see the Enter
    /// handler's `wrap` branch).
    Wrap(Vec<String>),
    /// Malformed input the dispatcher should report as an error without
    /// touching the engine.
    Bad(String),
}

/// Pure parse of a `/watch` command's argument into an [`HmCmd`].
///
/// - `pid <n>` (case-insensitive `pid` token) → `WatchPid(n)`, or `Bad(..)`
///   if `<n>` doesn't parse as an `i32`.
/// - Anything else (non-empty) → `WatchPath(..)`, taken as a literal path —
///   validity (does it exist? is it readable?) is the collector's problem at
///   spawn time, not this parse's.
/// - Empty (or whitespace-only) → `Bad(..)`.
fn parse_hivemind_cmd(rest: &str) -> HmCmd {
    let rest = rest.trim();
    if rest.is_empty() {
        return HmCmd::Bad("watch: expected <path> or 'pid <n>'".to_string());
    }
    let mut parts = rest.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("");
    if first.eq_ignore_ascii_case("pid") {
        let pid_arg = parts.next().unwrap_or("").trim();
        return match pid_arg.parse::<i32>() {
            Ok(n) => HmCmd::WatchPid(n),
            Err(_) => HmCmd::Bad(format!("watch: invalid pid '{}'", pid_arg)),
        };
    }
    HmCmd::WatchPath(PathBuf::from(rest))
}

/// Pure parse of a `/wrap` command's argument into an [`HmCmd::Wrap`] argv
/// (or `Bad` if empty).
///
/// Splits on whitespace only — no shell quoting/escaping semantics, matching
/// `WrapCollector`'s own no-shell `Command::new(&argv[0]).args(&argv[1..])`
/// contract (see `workload::hivemind::collectors::wrap`), so what you type is
/// exactly the argv that gets spawned.
fn parse_hivemind_cmd_wrap(rest: &str) -> HmCmd {
    let argv: Vec<String> = rest.split_whitespace().map(|s| s.to_string()).collect();
    if argv.is_empty() {
        HmCmd::Bad("wrap: expected a command to run".to_string())
    } else {
        HmCmd::Wrap(argv)
    }
}

/// Resolve a `/remote <arg>` selection against the cached picker list.
///
/// Pure (no I/O) so it is unit-testable. Resolution order:
/// 1. A 1-based **index** into the last `/remote` listing (`/remote 2`).
/// 2. A **name** matching a listed box (`/remote qb2-lab`).
/// 3. An explicit **HOST:PORT** (`/remote 10.0.0.7:8765`) — passthrough.
///
/// Anything else is an error (the caller then tries a fresh discovery-by-name
/// so `/remote <name>` still works without a prior `/remote`).
#[cfg(feature = "remote")]
fn resolve_remote_pick(
    boxes: &[crate::backend::discovery::DiscoveredBox],
    arg: &str,
) -> Result<String, String> {
    let arg = arg.trim();
    // 1-based index into the shown list.
    if let Ok(n) = arg.parse::<usize>() {
        if (1..=boxes.len()).contains(&n) {
            return Ok(boxes[n - 1].host_port());
        }
        if !boxes.is_empty() {
            return Err(format!("pick 1–{} (got {})", boxes.len(), n));
        }
    }
    // Name match against the cached list.
    if let Some(b) = boxes.iter().find(|b| b.name == arg) {
        return Ok(b.host_port());
    }
    // Explicit HOST:PORT passthrough.
    if crate::backend::discovery::looks_like_host_port(arg) {
        return Ok(arg.to_string());
    }
    Err(format!("'{}' is not a listed box or HOST:PORT", arg))
}

/// Result of an off-thread `/remote` operation, handed back to the render loop
/// over an [`std::sync::mpsc`] channel.
///
/// Both `/remote` operations (discovery and connect) run on a worker thread so
/// the render loop never blocks on mDNS (seconds) or a WebSocket connect. The
/// worker performs all the impure/blocking work; the main thread only applies
/// the outcome (update the picker cache, or hot-swap the backend).
#[cfg(feature = "remote")]
enum RemoteOutcome {
    /// `/remote` (no arg) discovery finished with either a box list or an error.
    Discovered(Result<Vec<crate::backend::discovery::DiscoveredBox>, String>),
    /// `/remote <n|name|host:port>` connect finished. On `Ok` the [`WsBackend`]
    /// has already been constructed **and `init()`ed** on the worker (boxed to
    /// keep this enum small); the main thread just needs to hot-swap it in. On
    /// `Err` the string is a ready-to-display message. `target` is the resolved
    /// `HOST:PORT` (or the raw arg when resolution itself failed) for the status
    /// line.
    Connected {
        target: String,
        result: Result<Box<crate::backend::ws::WsBackend>, String>,
    },
}

/// Spawn the worker thread that services one `/remote` command off the render
/// thread, returning the receiver the loop polls with `try_recv()`.
///
/// * `arg` empty → discovery (`tt --json discover`, blocking mDNS).
/// * `arg` present → resolve to a `HOST:PORT` (against the cached `boxes`, with
///   a fresh discovery-by-name fallback) then build + `init()` a [`WsBackend`].
///
/// The worker owns clones of everything it needs (`boxes`, `config`) so it never
/// touches main-thread state. If the loop cancels (drops the receiver on Esc),
/// the final `send` fails harmlessly and the thread just exits.
#[cfg(feature = "remote")]
fn spawn_remote_worker(
    arg: String,
    boxes: Vec<crate::backend::discovery::DiscoveredBox>,
    config: BackendConfig,
) -> std::sync::mpsc::Receiver<RemoteOutcome> {
    use crate::backend::discovery;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = if arg.is_empty() {
            // No arg → discover and let the main thread present the picker.
            RemoteOutcome::Discovered(discovery::discover_boxes())
        } else {
            // Arg present → resolve to a HOST:PORT, then build + init the backend.
            let target = match resolve_remote_pick(&boxes, &arg) {
                Ok(t) => Ok(t),
                Err(pick_err) => {
                    // Not in the cached list — try a fresh discovery-by-name so
                    // `/remote <name>` works even without a prior `/remote`.
                    discovery::run_tt_discover()
                        .and_then(|json| discovery::resolve_remote_target(&json, &arg))
                        .map_err(|e| format!("{}; {}", pick_err, e))
                }
            };
            match target {
                Ok(target) => {
                    let result = build_ws_backend(&target, &config);
                    RemoteOutcome::Connected { target, result }
                }
                // Resolution failed — report against the raw arg.
                Err(e) => RemoteOutcome::Connected {
                    target: arg,
                    result: Err(e),
                },
            }
        };
        // Send may fail if the loop cancelled the wait (Esc) and dropped the
        // receiver. That's fine — the work is done and simply discarded.
        let _ = tx.send(outcome);
    });
    rx
}

/// Construct and initialize a [`WsBackend`] for `target` (`HOST:PORT`).
///
/// Runs entirely on the `/remote` worker thread (both `from_host_port` and the
/// blocking `init()` connect/first-frame wait). Returns the live backend on
/// success or a ready-to-display error string; the caller hot-swaps it in on
/// the main thread.
#[cfg(feature = "remote")]
fn build_ws_backend(
    target: &str,
    config: &BackendConfig,
) -> Result<Box<crate::backend::ws::WsBackend>, String> {
    use crate::backend::ws::WsBackend;
    match WsBackend::from_host_port(target, config.clone()) {
        Ok(mut ws) => match ws.init() {
            Ok(()) => Ok(Box::new(ws)),
            Err(e) => Err(format!("connect to {} failed: {}", target, e)),
        },
        Err(e) => Err(format!("bad remote target {}: {}", target, e)),
    }
}

/// Truncate a string to at most `max` characters (by char count, not bytes).
fn truncate(s: &str, max: usize) -> &str {
    let mut end = 0;
    let mut count = 0;
    for c in s.chars() {
        if count >= max {
            break;
        }
        end += c.len_utf8();
        count += 1;
    }
    &s[..end]
}

/// Flatten all processes into one stable-sorted Vec for cursor navigation.
/// Uses a HashSet to dedup by PID in O(n) instead of O(n²) scan.
#[cfg(all(target_os = "linux", feature = "linux-procfs"))]
fn flat_process_list<'a>(pm: &'a ProcessMonitor) -> Vec<&'a crate::workload::ProcessInfo> {
    use std::collections::HashSet;
    let mut seen: HashSet<i32> = HashSet::new();
    let mut all: Vec<&'a crate::workload::ProcessInfo> = Vec::new();

    // Iterate only over devices that actually have processes.
    let mut device_indices: Vec<usize> = pm.device_indices().collect();
    device_indices.sort_unstable(); // deterministic order
    for idx in device_indices {
        if let Some(procs) = pm.get_processes_for_device(idx) {
            for p in procs {
                if seen.insert(p.pid) {
                    all.push(p);
                }
            }
        }
    }
    for p in pm.get_shared_processes() {
        if seen.insert(p.pid) {
            all.push(p);
        }
    }
    all.sort_unstable_by_key(|p| p.pid);
    all
}

/// Merge TT device attribution into cross-platform `proc_rows` by PID.
///
/// For every process the Linux `/proc` monitor knows about, find the matching
/// `ProcRow` (same PID) and attach its TT device indices + hugepage counts.
/// A TT process that didn't rank into the top-N rows (and wasn't inference-
/// name-matched) simply isn't shown — acceptable, as TT processes are typically
/// high-CPU and rank in.
#[cfg(all(target_os = "linux", feature = "linux-procfs"))]
fn enrich_proc_rows_tt(rows: &mut [crate::workload::ProcRow], pm: &ProcessMonitor) {
    for info in flat_process_list(pm) {
        if let Some(r) = rows.iter_mut().find(|r| r.pid == info.pid) {
            r.tt = Some(crate::workload::TtProcInfo {
                device_indices: info.device_indices.clone(),
                hugepages_1g: info.hugepages_1g,
                hugepages_2m: info.hugepages_2m,
            });
        }
    }
}

/// Cell width used in fleet compact mode (see `render_device_panels`).
/// 3 chars: temperature block glyph (1) + space (1) + separator (1).
const FLEET_CELL_W: u16 = 3;

/// Column gap between adjacent device panel columns in the portrait grid.
/// Used by both `panel_layout` and `render_device_panels` — single source of truth.
const PANEL_INTER_COL_GAP: u16 = 1;

/// Total height of one Insights device panel: 1 header rule + interior + 1
/// footer hairline. Single source of truth for `render_device_panels` (layout)
/// and `device_panels_height` (the area reservation the Insights screen makes).
///
/// The interior (`DEVICE_PANEL_H - 2`) has to hold **both** the 12-row chip
/// portrait and the tallest possible stats sidebar. The sidebar is the binding
/// constraint: its worst realistic case on a Blackhole with tt-smi ≥ 6.3 is 13
/// rows (Power, ETH, GDDR T, GDDR, Temp, Fan, Current, Board, PCIe link, PCIe
/// bandwidth, ECC, Trips, FW), and `Paragraph` clips silently — at the height
/// of 14 (interior 12) a 13th row would have dropped the Firmware row with no
/// other symptom, and 15 (interior 13) was consumed exactly by the GDDR
/// per-channel summary row tt-smi 6.3.0 made possible. 16 restores a row of
/// headroom; `stats_sidebar_worst_case_fits_panel_interior` fails if a future
/// row eats it.
const DEVICE_PANEL_H: u16 = 16;

/// Fleet compact mode activates at this device count (matching the starfield galaxy mode).
/// At 32+ devices the full-portrait grid almost always overflows a standard terminal.
const FLEET_DEVICE_THRESHOLD: usize = 32;

/// How many devices to show per page in the portrait drill-down (zoom) view.
/// Kept well below FLEET_DEVICE_THRESHOLD so the zoomed slice always renders as portraits.
const FLEET_PAGE_SIZE: usize = 16;

/// Height cap for the panel area in fleet mode.
const FLEET_HEIGHT_THRESHOLD: u16 = 30; // lines; beyond this we switch to compact cells

/// Shared panel layout calculation used by both `device_panels_height` and
/// `render_device_panels`.  Returns `(stats_w, gap_col, cols_per_row)`.
///
/// Single source of truth so the two callers can never diverge on gap or
/// compact-mode threshold.
fn panel_layout(n: usize, portrait_w: u16, area_width: u16) -> (u16, u16, usize) {
    let balanced_cols = ((n as f64).sqrt().ceil() as usize).max(1);
    let full_panel_w = portrait_w + 1 + 31; // gap=1, stats_w=31
    let cols_u16 = balanced_cols as u16;
    let full_row_w = cols_u16 * full_panel_w + (cols_u16.saturating_sub(1)) * PANEL_INTER_COL_GAP;
    let (stats_w, gap_col) = if full_row_w <= area_width {
        (31_u16, 1_u16)
    } else {
        (19_u16, 0_u16)
    };
    let panel_w: u16 = portrait_w + gap_col + stats_w;
    let max_cols_fit =
        ((area_width + PANEL_INTER_COL_GAP) / (panel_w + PANEL_INTER_COL_GAP)).max(1) as usize;
    let cols_per_row = max_cols_fit.min(balanced_cols);
    (stats_w, gap_col, cols_per_row)
}

/// Compute the vertical space required for the device panel grid at the given terminal width.
///
/// When the device count is large enough that full portraits would overflow the screen
/// we switch to a compact fleet heat-map (one coloured cell per device).
fn device_panels_height(devices: &[crate::models::Device], area_width: u16) -> u16 {
    use crate::ui::tui::chip_portrait::portrait_dims;
    let n = devices.len().max(1);

    // Fleet mode at 32+ devices (same threshold as starfield galaxy mode).
    if n >= FLEET_DEVICE_THRESHOLD {
        let cells_per_row = (area_width / FLEET_CELL_W).max(1) as usize;
        let cell_rows = (n + cells_per_row - 1) / cells_per_row;
        // 2 rows per cell-row (cell line + label line), +1 for header
        return (cell_rows as u16 * 2 + 1).min(FLEET_HEIGHT_THRESHOLD);
    }

    let arch = devices
        .first()
        .map(|d| d.architecture)
        .unwrap_or(crate::models::Architecture::Blackhole);
    let (portrait_cols, _) = portrait_dims(arch);
    let portrait_w = portrait_cols as u16 + 1;

    let (_, _, cols_per_row) = panel_layout(n, portrait_w, area_width);
    let row_count = (n + cols_per_row - 1) / cols_per_row;
    (row_count as u16) * (DEVICE_PANEL_H + 1) // panel + inter-row gap(1)
}

/// Width of the Die 3D inset drawn beside the process table, in columns.
const INSET_W: u16 = 52;
/// The least height the process panel needs before an inset is shown.
const INSET_MIN_H: u16 = 16;
/// The least width the process table keeps when an inset is shown. The
/// inset appears only where the panel is at least `TABLE_MIN_W + INSET_W`
/// (122) columns wide.
const TABLE_MIN_W: u16 = 70;

/// The devices whose chip panels the Insights screen draws: all of them, or
/// the `FLEET_PAGE_SIZE` page that starts at `fleet_zoom_start` when zoomed.
///
/// The renderer and the host loop both size things from this slice (the
/// panel height here, the inset's size in the loop), so the logic lives in
/// one place.
fn insights_panel_devices(
    devices: &[crate::models::Device],
    fleet_zoom_start: Option<usize>,
) -> &[crate::models::Device] {
    if let Some(start) = fleet_zoom_start {
        // Clamp start: the device count can shrink beneath a stale zoom offset
        // (backend swap via `b`/`/remote`, or a remote fleet losing a device),
        // which would otherwise make `start > end` and panic on the slice.
        let start = start.min(devices.len());
        let end = (start + FLEET_PAGE_SIZE).min(devices.len());
        &devices[start..end]
    } else {
        devices
    }
}

/// The Insights screen's vertical split: header(3) | cards(exact height) |
/// process panel (remainder).
///
/// Cards use Constraint::Length so they always get the exact height needed to
/// show all chip panels (including a 2x2 grid when 4 chips don't fit in one row).
/// The process panel takes whatever remains; it may be zero on very short
/// terminals but the chip panels are never truncated.
///
/// The old toggle-able `[i]` Inference Servers strip that used to live here
/// has been retired in favor of the dedicated full-screen
/// `DisplayMode::InferenceMonitor` view (the unified serving snake - see
/// `render_snake_view`), entered via `i`/`I`.
fn insights_chunks(area: Rect, panel_devices: &[crate::models::Device]) -> [Rect; 3] {
    let cards_h = device_panels_height(panel_devices, area.width);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(cards_h),
            Constraint::Min(0),
        ])
        .split(area);
    [chunks[0], chunks[1], chunks[2]]
}

/// Where the Die 3D inset goes on the Insights screen, or `None` when there
/// is no room for it.
///
/// It takes the right `INSET_W` columns of the process panel, full height.
/// The global status bar is drawn over the screen's last row, so that row is
/// not counted. The panel (less the status row) must be at least
/// `TABLE_MIN_W + INSET_W` wide, so the table keeps `TABLE_MIN_W` columns,
/// and at least `INSET_MIN_H` tall.
fn insights_inset_rect(area: Rect, panel_devices: &[crate::models::Device]) -> Option<Rect> {
    let panel = insights_chunks(area, panel_devices)[2];
    let height = panel.height.saturating_sub(STATUS_BAR_ROWS as u16);
    if panel.width < TABLE_MIN_W + INSET_W || height < INSET_MIN_H {
        return None;
    }
    Some(Rect {
        x: panel.x + panel.width - INSET_W,
        y: panel.y,
        width: INSET_W,
        height,
    })
}

/// Render Insights screen (full layout: chip portraits + process panel).
///
/// `portrait_particles` maps device index → live particle list, threaded through
/// to `render_device_panels` → `render_chip_portrait` for the particle overlay.
fn render_insights(
    f: &mut Frame,
    backend: &dyn TelemetryBackend,
    rows: &[crate::workload::ProcRow],
    cursor: usize,
    kill_confirm: Option<&KillConfirmState>,
    _cli: &Cli,
    portrait_particles: &std::collections::HashMap<
        usize,
        Vec<crate::ui::tui::chip_portrait::Particle>,
    >,
    portrait_baseline: &crate::animation::baseline::AdaptiveBaseline,
    fleet_cursor: usize,
    fleet_zoom_start: Option<usize>,
    host_cpu_pct: f32,
    host_mem_used: u64,
    host_mem_total: u64,
    // True when `rows` was built by the TT-filtered path (Linux/procfs +
    // `backend_shows_only_tt`) — picks the process panel's empty-state
    // message. Always `false` off that path (nothing was filtered out).
    tt_filtered: bool,
    // See `remote_local_fallback_note`: `Some` under `--remote` while the
    // panel is still showing LOCAL processes rather than the remote box's.
    remote_note: Option<&'static str>,
    // The Die 3D inset to draw beside the process table, with the clock
    // (`inset_now`, seconds) its `render` takes. `render_insights` has no
    // clock of its own. `None`, or too little room (see
    // `insights_inset_rect`), leaves the screen as it was.
    inset: Option<&crate::animation::Die3dView>,
    // The bus, for the inset's fill and pulses (`None`: none drawn).
    inset_world: Option<&dyn tt_toplike_bus::WorldRead>,
    inset_now: f64,
    // The model on each chip, for the panels' bottom rules (`grid_bus`).
    chip_flags: &grid_bus::ChipFlags,
    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
    serving_metrics: &std::collections::HashMap<i32, ServingMetrics>,
) {
    let area = f.area();
    let devices = backend.devices();

    // When zoomed in, the panel height is based on the slice, not the full list.
    let panel_devices = insights_panel_devices(devices, fleet_zoom_start);

    let chunks = insights_chunks(area, panel_devices);

    render_header(f, chunks[0], backend);
    render_device_panels(
        f,
        chunks[1],
        backend,
        portrait_particles,
        &portrait_baseline,
        fleet_cursor,
        fleet_zoom_start,
        chip_flags,
    );
    // With an inset and room for it, the table gives up the rect's columns.
    let inset_rect = inset.and_then(|_| insights_inset_rect(area, panel_devices));
    let table_area = Rect {
        width: chunks[2].width - inset_rect.map_or(0, |r| r.width),
        ..chunks[2]
    };
    render_process_panel(
        f,
        table_area,
        rows,
        cursor,
        kill_confirm,
        host_cpu_pct,
        host_mem_used,
        host_mem_total,
        tt_filtered,
        remote_note,
        chip_flags,
        #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
        serving_metrics,
    );
    if let (Some(view), Some(rect)) = (inset, inset_rect) {
        // The fg and bg are Reset, as in `ui_die3d`, so the terminal's own
        // colour shows in the cells the view leaves unpainted.
        let widget = Paragraph::new(view.render(inset_world, inset_now)).style(
            Style::default()
                .fg(ratatui::style::Color::Reset)
                .bg(ratatui::style::Color::Reset),
        );
        f.render_widget(widget, rect);
    }
    // Kill modal overlays the full screen when active
    if let Some(ref kc) = kill_confirm {
        render_kill_dialog(f, area, kc);
    }
}

/// Full-screen render of the unified serving snake (see `crate::animation::Snake`).
fn render_snake_view(
    f: &mut Frame,
    snake: &crate::animation::Snake,
    roster: &[Line<'static>],
    band: &[Line<'static>],
) {
    let area = f.area();
    f.render_widget(
        Block::default().style(Style::default().bg(colors::canvas_bg())),
        area,
    );
    // Layout, top to bottom: the multi-model roster (0 rows when <2 services),
    // then the featured snake, then the education band (0 rows unless a
    // service is compiling/loading/alarming), then the reserved bottom row
    // for the global status bar (drawn on top afterwards — otherwise the
    // creature's footer lands on the absolute bottom row and is painted
    // over). The snake height here must match what `SnakeWorld` was built
    // with (same `1 + roster_h + band_h` subtraction) so the fixed-dim
    // loading/roaming renderers line up.
    let roster_h = (roster.len() as u16).min(area.height);
    if roster_h > 0 {
        f.render_widget(
            Paragraph::new(roster.to_vec()),
            Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: roster_h,
            },
        );
    }
    // Education band sits just above the bottom status row.
    let band_h = (band.len() as u16).min(area.height.saturating_sub(roster_h + 1));
    let body = Rect {
        x: area.x,
        y: area.y + roster_h,
        width: area.width,
        height: area.height.saturating_sub(1 + roster_h + band_h),
    };
    f.render_widget(
        Paragraph::new(snake.render(body.width as usize, body.height as usize)),
        body,
    );
    if band_h > 0 {
        f.render_widget(
            Paragraph::new(band.to_vec()),
            Rect {
                x: area.x,
                y: area.y + area.height.saturating_sub(1 + band_h),
                width: area.width,
                height: band_h,
            },
        );
    }
}

/// Under `--remote` the chips/telemetry on screen belong to the remote box,
/// but (until the real remote-data plumbing lands) the process panel and the
/// `[i]` inference view still read/probe *this* machine — so without a label
/// it looks like we're fully watching the remote box when we aren't. Returns
/// the honesty note to append to those panels' headers, or `None` when it
/// isn't needed (any backend other than Remote, or once real remote data
/// exists to display instead).
///
/// `has_remote_data` reflects whether the relevant sub-key of the
/// `tt_toplike` frame extension was actually decoded from the latest frame
/// (`WsBackend::remote_processes()`/`remote_inference()` — see call sites):
/// `true` once a `--serve` peer streams that data, at which point this note
/// naturally stops firing for that panel.
fn remote_local_fallback_note(
    backend_type: crate::cli::BackendType,
    has_remote_data: bool,
) -> Option<&'static str> {
    match (backend_type, has_remote_data) {
        (crate::cli::BackendType::Remote, false) => Some("LOCAL — remote not streamed"),
        _ => None,
    }
}

/// Parse a `tt_toplike` wire phase string back into
/// [`Phase`](crate::workload::inference_server::Phase). An unrecognized
/// string (future schema bump on the producer side, or a corrupt frame) maps
/// to `Down` rather than panicking or guessing — the safest "nothing is
/// happening" reading for an unknown state.
#[cfg(feature = "remote")]
fn phase_from_str(s: &str) -> crate::workload::inference_server::Phase {
    use crate::workload::inference_server::Phase;
    match s {
        "compiling" => Phase::Compiling,
        "loading" => Phase::Loading,
        "ready" => Phase::Ready,
        "alarm" => Phase::Alarm,
        // "down" and anything unrecognized both read as Down.
        _ => Phase::Down,
    }
}

/// Map one remote process (from the `tt_toplike` frame extension) to the
/// process panel's row type. `inference`/`active` are always `None`/`false`:
/// the remote producer doesn't classify inference runtimes the way the local
/// `HostProcessMonitor` heuristic does, and `tt` is `None` for the same
/// reason — `RemoteProc::uses_tt` is a bare bool, not the detailed
/// `TtProcInfo` (device indices / hugepage counts) the local scan produces,
/// so there is nothing honest to synthesize into that field.
#[cfg(feature = "remote")]
fn remote_proc_to_row(rp: &crate::backend::RemoteProc) -> crate::workload::ProcRow {
    crate::workload::ProcRow {
        pid: rp.pid as i32,
        name: rp.name.clone(),
        cpu_pct: rp.cpu_pct,
        mem_bytes: rp.mem_bytes,
        inference: None,
        active: false,
        tt: None,
    }
}

/// Map the wire [`RemoteServing`](crate::backend::RemoteServing) shape back
/// onto the local display struct
/// [`ServingStats`](crate::workload::inference_server::metrics::ServingStats).
/// `counters` (the raw vLLM counters used only to compute local deltas) has
/// no remote equivalent — deliberately excluded from the wire shape, see
/// `remote_ext`'s module docs — so it's always `Default::default()` here.
#[cfg(feature = "remote")]
fn remote_serving_to_stats(
    rs: &crate::backend::RemoteServing,
) -> crate::workload::inference_server::metrics::ServingStats {
    crate::workload::inference_server::metrics::ServingStats {
        generation_tps: rs.generation_tps,
        prompt_tps: rs.prompt_tps,
        completed_delta: rs.completed_delta,
        errored_delta: rs.errored_delta,
        requests_running: rs.requests_running,
        requests_waiting: rs.requests_waiting,
        kv_cache_usage: rs.kv_cache_usage,
        ttft_avg_s: rs.ttft_avg_s,
        queue_avg_s: rs.queue_avg_s,
        prefill_avg_s: rs.prefill_avg_s,
        decode_avg_s: rs.decode_avg_s,
        tpot_avg_s: rs.tpot_avg_s,
        prefix_hit_rate: rs.prefix_hit_rate,
        preemptions_delta: rs.preemptions_delta,
        counters: Default::default(),
    }
}

/// Map the wire [`RemoteMedia`](crate::backend::RemoteMedia) shape back onto
/// the local [`MediaStats`](crate::workload::inference_server::metrics::MediaStats)
/// display struct. The rate/latency fields carry over directly; the cumulative
/// `completed_total`/`errored_total` are restored into
/// `counters.requests_total`/`errored_total` (the fields the roster and media
/// panel read for "N done" / "errors N") so remote clients show real totals.
/// The remaining counters exist only to compute local deltas and have no wire
/// equivalent, so they stay `Default::default()`.
#[cfg(feature = "remote")]
fn remote_media_to_stats(
    rm: &crate::backend::RemoteMedia,
) -> crate::workload::inference_server::metrics::MediaStats {
    crate::workload::inference_server::metrics::MediaStats {
        generations_per_min: rm.generations_per_min,
        jobs_in_progress: rm.jobs_in_progress,
        completed_delta: rm.completed_delta,
        errored_delta: rm.errored_delta,
        duration_avg_s: rm.duration_avg_s,
        post_avg_s: rm.post_avg_s,
        pre_avg_s: rm.pre_avg_s,
        inference_avg_s: rm.inference_avg_s,
        warmup_avg_s: rm.warmup_avg_s,
        counters: crate::workload::inference_server::MediaCounters {
            requests_total: rm.completed_total,
            errored_total: rm.errored_total,
            ..Default::default()
        },
    }
}

/// Map one remote inference workload (from the `tt_toplike` frame extension)
/// to the local [`ServiceState`](crate::workload::inference_server::ServiceState)
/// the `[i]` view's snake/roster already know how to render.
///
/// Fields the wire shape doesn't carry (`cpu_pct`, `rss_bytes`/`rss_delta`,
/// `kernel_count`/`kernel_delta`, `safetensors_fds`, `top_proc`, `last_log`,
/// `flat_ticks`) are the *local* Docker-probe internals used to derive phase
/// transitions and the Alarm escalation on THIS box — meaningless for a
/// remote workload whose phase is already authoritative on the wire, so they
/// are zeroed/`None` rather than guessed. `readiness` is reconstructed from
/// `phase` (the wire's source of truth) since `Readiness` itself isn't part
/// of the wire shape: `Ready` -> `Ready { runner: None }` (no remote runner
/// name to carry), `Down` -> `Down`, anything else -> `NotReady` (matches
/// `Phase::derive`'s own Ready/Down/otherwise shape).
#[cfg(feature = "remote")]
fn remote_inference_to_service_state(
    ri: &crate::backend::RemoteInference,
) -> crate::workload::inference_server::ServiceState {
    use crate::workload::inference_server::{Phase, Readiness, ServiceState};

    let phase = phase_from_str(&ri.phase);
    let readiness = match phase {
        Phase::Ready => Readiness::Ready { runner: None },
        Phase::Down => Readiness::Down,
        Phase::Compiling | Phase::Loading | Phase::Alarm => Readiness::NotReady,
    };

    ServiceState {
        key: ri.key.clone(),
        label: ri.label.clone(),
        phase,
        cpu_pct: 0.0,
        rss_bytes: 0,
        rss_delta: 0,
        kernel_count: 0,
        kernel_delta: 0,
        // Not carried on the wire — a remote peer streams phase/serving, not the
        // container's raw compile/load file counts.
        loaded_count: 0,
        loaded_delta: 0,
        safetensors_fds: 0,
        readiness,
        top_proc: None,
        last_log: None,
        progress: ri.progress,
        flat_ticks: 0,
        serving: ri.serving.as_ref().map(remote_serving_to_stats),
        media: ri.media.as_ref().map(remote_media_to_stats),
        port: ri.port,
        chips: ri.chips.clone(),
    }
}

/// Max inference services listed in the `[i]` roster (see below).
const INFERENCE_ROSTER_MAX: usize = 8;

/// Recompose ticks between education-fact rotations (~8s at the ~2s inference
/// cadence). Keeps a long compile/load from showing one stale fact the whole time.
const BAND_ROTATE_EVERY: usize = 4;
/// Max rows the education band may claim in the [i] loading pane.
const INFERENCE_BAND_MAX_H: usize = 5;

/// Compact per-service roster for the `[i]` view, shown above the featured snake
/// when 2+ inference services are detected — so a multi-model box surfaces ALL
/// of them (the snake still *features* one; loading wins, else the first Ready).
/// Returns empty for 0/1 service (the single snake already says it) so the common
/// single-model view is uncluttered. One header line + up to
/// [`INFERENCE_ROSTER_MAX`] service lines; the featured row is marked `▸`.
fn inference_roster_lines(
    rows: &[crate::workload::inference_server::ServiceState],
    width: usize,
) -> Vec<Line<'static>> {
    use crate::workload::inference_server::Phase;
    // A row is marker (2) + tag (7) + gap (2) + at least 4 label characters.
    if rows.len() < 2 || width < 15 {
        return Vec::new();
    }
    // Which service the snake is showing (mirror choose_behavior's priority).
    let featured_key = inference_panel::featured_loading(rows)
        .map(|s| s.key.clone())
        .or_else(|| {
            rows.iter()
                .find(|s| s.phase == Phase::Ready)
                .map(|s| s.key.clone())
        });

    let shown = rows.len().min(INFERENCE_ROSTER_MAX);
    let hidden = rows.len() - shown;
    let header = if hidden > 0 {
        format!("inference services ({}, +{hidden} more)", rows.len())
    } else {
        format!("inference services ({})", rows.len())
    };
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(shown + 1);
    // Clipped to the width, so a narrow terminal does not clip it mid-word.
    let header: String = header.chars().take(width).collect();
    lines.push(Line::from(Span::styled(
        header,
        Style::default()
            .fg(colors::text_secondary())
            .add_modifier(Modifier::BOLD),
    )));

    for s in rows.iter().take(INFERENCE_ROSTER_MAX) {
        let featured = featured_key.as_ref() == Some(&s.key);
        let (tag, tag_color) = match s.phase {
            Phase::Down => ("down   ", colors::text_secondary()),
            Phase::Compiling => ("compile", colors::info()),
            Phase::Loading => ("loading", colors::info()),
            Phase::Ready => ("serving", colors::success()),
            Phase::Alarm => ("stalled", colors::error()),
        };
        // Per-service stat: live rate when serving (tok/s for vLLM, gen/min for
        // media/diffusion), else a load %, else nothing.
        let stat = match (&s.serving, &s.media) {
            (Some(sv), _) => format!(
                "{:.0} tok/s · {} run",
                sv.generation_tps, sv.requests_running
            ),
            (None, Some(m)) => format!(
                "{} in flight · {} done",
                m.jobs_in_progress, m.counters.requests_total
            ),
            (None, None) => match s.progress {
                Some(p) => format!("{:.0}%", (p * 100.0).clamp(0.0, 100.0)),
                None => String::new(),
            },
        };
        // Where it runs (`:8000 · chips 0,1`).
        let mut placement = crate::workload::inference_server::placement_text(s.port, &s.chips);
        let mut stat = stat;
        // Columns left for the label once the marker, tag, gaps, placement and
        // stat are placed. Negative means they do not fit at all.
        let room = |placement: &str, stat: &str| -> isize {
            let part = |t: &str| {
                if t.is_empty() {
                    0
                } else {
                    2 + t.chars().count()
                }
            };
            width as isize - (2 + 7 + 2 + part(placement) + part(stat)) as isize
        };
        // Drop what can go, least important first, so the label keeps at
        // least 4 characters: the placement when under 12 are left, then the
        // live stat. A row that still cannot fit is skipped rather than drawn
        // past the terminal edge, where it would be clipped.
        if room(&placement, &stat) < 12 {
            placement.clear();
        }
        if room(&placement, &stat) < 4 {
            stat.clear();
        }
        if room(&placement, &stat) < 4 {
            continue;
        }
        // Truncate the label (char-safe) so marker+tag+label+placement+stat fit `width`.
        let label_w = room(&placement, &stat) as usize;
        let label: String = s.label.chars().take(label_w).collect();

        let mut spans = vec![
            Span::styled(
                if featured { "▸ " } else { "  " }.to_string(),
                Style::default().fg(colors::primary()),
            ),
            Span::styled(
                tag.to_string(),
                Style::default().fg(tag_color).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                label,
                Style::default().fg(if featured {
                    colors::text_primary()
                } else {
                    colors::text_secondary()
                }),
            ),
        ];
        if !placement.is_empty() {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(placement, Style::default().fg(colors::info())));
        }
        if !stat.is_empty() {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                stat,
                Style::default().fg(colors::text_secondary()),
            ));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// One-line header for the `[i]` view when exactly one service is detected
/// (the roster stays hidden for a single service, so this is where its port and
/// chips show): `Model-Name  :8000 · chips 0,1`. Empty when the service has
/// neither a known port nor chips, or `width` is too small to be useful.
fn inference_single_service_line(
    rows: &[crate::workload::inference_server::ServiceState],
    width: usize,
) -> Vec<Line<'static>> {
    let [s] = rows else {
        return Vec::new();
    };
    let placement = crate::workload::inference_server::placement_text(s.port, &s.chips);
    if placement.is_empty() || width < 12 {
        return Vec::new();
    }
    // Room for at least four label characters, or the line would run past the
    // terminal width and clip the placement it exists to show.
    let Some(label_w) = width
        .checked_sub(2 + placement.chars().count())
        .filter(|w| *w >= 4)
    else {
        return Vec::new();
    };
    let label: String = s.label.chars().take(label_w).collect();
    vec![Line::from(vec![
        Span::styled(label, Style::default().fg(colors::text_primary())),
        Span::raw("  "),
        Span::styled(placement, Style::default().fg(colors::info())),
    ])]
}

/// Render a btop-style horizontal bar: `[████████░░░░░░░░]  42%`.
///
/// `filled` is a fraction in [0, 1]; `bar_width` is the inner glyph count.
/// Returns a `Vec<Span>` ready to append to a `Line`.
fn host_bar_spans(
    label: &str,
    filled: f32,
    bar_width: usize,
    value_str: &str,
    bar_color: ratatui::style::Color,
) -> Vec<Span<'static>> {
    use ratatui::style::{Color, Style};
    use ratatui::text::Span;

    let filled_count =
        ((filled.clamp(0.0, 1.0) * bar_width as f32).round() as usize).min(bar_width);
    let empty_count = bar_width - filled_count;

    let bar_filled = "█".repeat(filled_count);
    let bar_empty = "░".repeat(empty_count);

    vec![
        Span::styled(label.to_string(), Style::default().fg(Color::Gray)),
        Span::styled(" [".to_string(), Style::default().fg(Color::DarkGray)),
        Span::styled(bar_filled, Style::default().fg(bar_color)),
        Span::styled(bar_empty, Style::default().fg(Color::DarkGray)),
        Span::styled("] ".to_string(), Style::default().fg(Color::DarkGray)),
        Span::styled(value_str.to_string(), Style::default().fg(bar_color)),
    ]
}

/// Pick a color for a bar value in [0, 1]: teal → yellow → red.
fn bar_color(frac: f32) -> ratatui::style::Color {
    use ratatui::style::Color;
    if frac < 0.5 {
        Color::Rgb(80, 220, 200) // teal
    } else if frac < 0.8 {
        Color::Rgb(255, 200, 80) // yellow-orange
    } else {
        Color::Rgb(255, 80, 80) // red
    }
}

/// The process panel's note before the first process scan has landed. It
/// travels in the `remote_note` slot and is not added to the header. With no
/// rows, the panel shows it as the empty-state line, so the panel does not
/// say "No processes ..." before any scan has run.
const SCANNING_NOTE: &str = "scanning processes";

/// Render the process panel over cross-platform `ProcRow`s.
///
/// Always shows PID / CPU% / MEM / NAME and an inference tag. When a row carries
/// TT attribution (`row.tt`, Linux-only) it also shows the device-index column
/// and a hugepage hint. A process on chips that serve a model gets a serving
/// summary row under it: from the world's model on those chips when the TUI
/// is attached (`chip_flags`, see `grid_bus::ChipFlags::process_row`), so a
/// headless host's model shows; otherwise, on Linux, from a matching
/// `serving_metrics` entry (port / health / model / tok-s).
fn render_process_panel(
    f: &mut Frame,
    area: Rect,
    rows: &[crate::workload::ProcRow],
    cursor: usize,
    _kill_confirm: Option<&KillConfirmState>,
    host_cpu_pct: f32,
    host_mem_used: u64,
    host_mem_total: u64,
    tt_filtered: bool,
    // See `remote_local_fallback_note`: `Some` under `--remote` while this
    // panel is still showing LOCAL processes rather than the remote box's.
    remote_note: Option<&'static str>,
    // The model on each chip, from the bus.
    chip_flags: &grid_bus::ChipFlags,
    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
    serving_metrics: &std::collections::HashMap<i32, ServingMetrics>,
) {
    use ratatui::style::{Color, Style};
    use ratatui::text::{Line, Span};

    let mut lines: Vec<Line> = Vec::new();

    // Separator rule
    let rule_width = area.width.saturating_sub(4) as usize;
    lines.push(Line::from(vec![
        Span::raw("  "),
        Span::styled("─".repeat(rule_width), Style::default().fg(Color::DarkGray)),
    ]));

    // Host CPU / RAM bars — displayed above the process list so they're always visible
    // even when the list is empty.  Bar width is fixed at 20 glyphs to keep it compact.
    {
        const BAR_W: usize = 20;

        let cpu_frac = (host_cpu_pct / 100.0).clamp(0.0, 1.0);
        let cpu_val = format!("{:>4.1}%", host_cpu_pct.clamp(0.0, 100.0));
        let cpu_color = bar_color(cpu_frac);
        let mut cpu_spans = vec![Span::raw("  ")];
        cpu_spans.extend(host_bar_spans("CPU", cpu_frac, BAR_W, &cpu_val, cpu_color));

        let mem_frac = if host_mem_total > 0 {
            (host_mem_used as f64 / host_mem_total as f64) as f32
        } else {
            0.0
        };
        // Display in GiB with one decimal place.
        let gib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let mem_val = format!("{:.1}/{:.1}G", gib(host_mem_used), gib(host_mem_total));
        let mem_color = bar_color(mem_frac);
        let mut mem_spans: Vec<Span> = vec![Span::raw("  ")];
        mem_spans.extend(host_bar_spans("RAM", mem_frac, BAR_W, &mem_val, mem_color));

        // Lay CPU and RAM on the same row, separated by a few spaces,
        // if the area is wide enough; otherwise separate rows.
        let wide_enough = area.width >= 80;
        if wide_enough {
            let mut row_spans = vec![Span::raw("  ")];
            row_spans.extend(host_bar_spans("CPU", cpu_frac, BAR_W, &cpu_val, cpu_color));
            row_spans.push(Span::raw("     "));
            row_spans.extend(host_bar_spans("RAM", mem_frac, BAR_W, &mem_val, mem_color));
            lines.push(Line::from(row_spans));
        } else {
            lines.push(Line::from(cpu_spans));
            lines.push(Line::from(mem_spans));
        }
    }

    // Section label. Under `--remote` (until real remote data lands — see
    // `remote_local_fallback_note`) this list is still LOCAL processes, not
    // the remote box's, so the label says so — otherwise it reads as if the
    // remote box's processes were on screen.
    let mut header_spans = vec![
        Span::raw("  "),
        Span::styled("Processes", Style::default().fg(Color::Gray)),
    ];
    if let Some(note) = remote_note.filter(|n| *n != SCANNING_NOTE) {
        header_spans.push(Span::styled(
            format!(" · {note}"),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(ratatui::style::Modifier::DIM),
        ));
    }
    lines.push(Line::from(header_spans));

    if rows.is_empty() {
        let empty_msg = if remote_note == Some(SCANNING_NOTE) {
            SCANNING_NOTE
        } else if tt_filtered {
            "No processes using TT devices detected"
        } else {
            "nothing is feeding the chips right now"
        };
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(empty_msg, Style::default().fg(Color::DarkGray)),
        ]));
    } else {
        let clamped_cursor = cursor.min(rows.len().saturating_sub(1));

        // Human-readable memory: bytes → KMG with one decimal for ≥1 unit.
        let human_bytes = |bytes: u64| -> String {
            const KB: f64 = 1024.0;
            const MB: f64 = KB * 1024.0;
            const GB: f64 = MB * 1024.0;
            let b = bytes as f64;
            if b >= GB {
                format!("{:.1}G", b / GB)
            } else if b >= MB {
                format!("{:.1}M", b / MB)
            } else if b >= KB {
                format!("{:.1}K", b / KB)
            } else {
                format!("{}B", bytes)
            }
        };

        for (i, row) in rows.iter().enumerate() {
            let selected = i == clamped_cursor;
            // Use ">" (guaranteed 1-column width) rather than "▶" (ambiguous
            // Unicode width — some terminals render it as 2 columns, shifting
            // all subsequent spans on the selected row 1 char to the right).
            let cursor_char = if selected { ">" } else { " " };

            let pid = format!("{:>7}", row.pid);
            let cpu = format!("{:>5.1}%", row.cpu_pct);
            let mem = format!("{:>7}", human_bytes(row.mem_bytes));
            let name = format!("{:<16}", truncate(&row.name, 16));

            // Inference tag: `~ label` when actively working, `~ label idle` when
            // matched but parked (e.g. `ollama serve` with no model), else `-`.
            let inf_raw = match row.inference {
                Some(label) if row.active => format!("~ {}", label),
                Some(label) => format!("~ {} idle", label),
                None => "-".to_string(),
            };
            const INF_W: usize = 12;
            let inference = format!("{:<width$}", truncate(&inf_raw, INF_W), width = INF_W);

            let row_color = if selected { Color::White } else { Color::Gray };
            let cursor_color = if selected {
                Color::Yellow
            } else {
                Color::DarkGray
            };
            let inf_color = match row.inference {
                Some(_) if row.active => Color::Green, // actively serving
                Some(_) => Color::Yellow,              // matched but idle/parked
                None => Color::DarkGray,
            };

            let mut row_spans = vec![
                Span::raw("  "),
                Span::styled(cursor_char, Style::default().fg(cursor_color)),
                Span::raw(" "),
                Span::styled(pid, Style::default().fg(Color::Cyan)),
                Span::raw("  "),
                Span::styled(cpu, Style::default().fg(row_color)),
                Span::raw("  "),
                Span::styled(mem, Style::default().fg(row_color)),
                Span::raw("  "),
                Span::styled(name, Style::default().fg(row_color)),
                Span::raw("  "),
                Span::styled(inference, Style::default().fg(inf_color)),
            ];

            // TT attribution (Linux-only enrichment): device indices + hugepages.
            if let Some(ref tt) = row.tt {
                let dev_raw = if tt.device_indices.is_empty() {
                    "shared".to_string()
                } else {
                    format!(
                        "dev {}",
                        tt.device_indices
                            .iter()
                            .map(|d| d.to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                };
                const DEV_W: usize = 12;
                let dev = format!("{:<width$}", truncate(&dev_raw, DEV_W), width = DEV_W);
                row_spans.push(Span::raw("  "));
                row_spans.push(Span::styled(dev, Style::default().fg(Color::Blue)));

                let hp = tt.hugepages_1g + tt.hugepages_2m;
                if hp > 0 {
                    row_spans.push(Span::raw("  "));
                    row_spans.push(Span::styled(
                        format!("{}hp", hp),
                        Style::default().fg(Color::Magenta),
                    ));
                }
            }

            lines.push(Line::from(row_spans));

            // Attached: the world's model on this process's chips.
            let bus_row = row
                .tt
                .as_ref()
                .and_then(|tt| chip_flags.process_row(&tt.device_indices));
            let from_bus = bus_row.is_some();
            if let Some(line) = bus_row {
                lines.push(line);
            }

            // Otherwise, if this is a known TT inference server, append the
            // local monitor's metrics summary row.
            #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
            if let Some(sm) = serving_metrics.get(&row.pid).filter(|_| !from_bus) {
                let mut spans: Vec<Span> = vec![
                    Span::raw("       "),
                    Span::styled(
                        format!("[{}] ", sm.flavour.label()),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled(
                        if sm.swap_in_progress {
                            "loading"
                        } else if sm.is_ready {
                            "ready"
                        } else {
                            "init"
                        },
                        Style::default().fg(if sm.is_ready {
                            Color::Green
                        } else {
                            Color::Yellow
                        }),
                    ),
                ];

                // Collect the interesting metric snippets, space-separated.
                let mut parts: Vec<String> = Vec::new();

                if let Some(ref model) = sm.model_id {
                    let short = model.rsplit('/').next().unwrap_or(model.as_str());
                    parts.push(format!("model={}", truncate(short, 24)));
                }
                if let Some(tps) = sm.generation_tps {
                    parts.push(format!("{:.0}tok/s", tps));
                }
                if let Some(rif) = sm.requests_in_flight {
                    parts.push(format!("{}req", rif));
                }
                if let Some(kv) = sm.kv_cache_utilization {
                    parts.push(format!("kv={:.0}%", kv * 100.0));
                }
                if let Some(ttft) = sm.ttft_p50 {
                    parts.push(format!("ttft={:.0}ms", ttft * 1000.0));
                }
                if let Some(ref mesh) = sm.mesh_device {
                    parts.push(format!("mesh={}", mesh));
                }

                if !parts.is_empty() {
                    spans.push(Span::styled(
                        format!("  {}", parts.join("  ")),
                        Style::default().fg(Color::Gray),
                    ));
                }

                lines.push(Line::from(spans));
            }
            #[cfg(not(all(target_os = "linux", feature = "linux-procfs")))]
            let _ = from_bus;
        }
    }

    let para = Paragraph::new(lines);
    f.render_widget(para, area);
}

/// Render a centered kill-confirmation modal dialog over the current frame.
/// Uses `Clear` to erase the background, then draws a left-border-only dialog
/// (no right-side border characters per AGENTS.md).
///
/// Reachable from the cross-platform Insights path, but only ever invoked when
/// `kill_confirm` is `Some`, which happens solely through the Linux-gated kill
/// key handlers. Off-Linux it's compiled but never called.
fn render_kill_dialog(f: &mut Frame, area: Rect, kc: &KillConfirmState) {
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};

    const DIALOG_W: u16 = 42;
    const DIALOG_H: u16 = 8;

    let x = area
        .x
        .saturating_add((area.width.saturating_sub(DIALOG_W)) / 2);
    let y = area
        .y
        .saturating_add((area.height.saturating_sub(DIALOG_H)) / 2);
    let dialog_rect = Rect {
        x,
        y,
        width: DIALOG_W.min(area.width),
        height: DIALOG_H.min(area.height),
    };

    f.render_widget(Clear, dialog_rect);
    // A background of its own: the shared backdrop is laid after the view
    // and fills only blank cells (a space on the canvas black or Reset), so
    // a dialog left at Reset would take backdrop glyphs between its lines.
    f.render_widget(
        ratatui::widgets::Block::default()
            .style(Style::default().bg(crate::ui::colors::rgb(8, 14, 22))),
        dialog_rect,
    );

    let content_w = (DIALOG_W.saturating_sub(1)) as usize; // ║ takes 1 col
    let name_short = truncate(&kc.name, 14);
    let dev_label = format!("Dev {}", kc.device_idx);

    let title_pad = content_w.saturating_sub("╔ Kill process? ".chars().count());
    let bottom_pad = content_w;

    let lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(
                "╔ Kill process? ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("═".repeat(title_pad), Style::default().fg(Color::DarkGray)),
        ]),
        Line::from(vec![
            Span::styled("║  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                name_short.to_string(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" · PID {} · {}", kc.pid, dev_label),
                Style::default().fg(Color::Gray),
            ),
        ]),
        Line::from(Span::styled("║", Style::default().fg(Color::DarkGray))),
        Line::from(vec![
            Span::styled("║  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                "enter",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("    silence  (SIGTERM)", Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("║  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                "K",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "        destroy  (SIGKILL)",
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(vec![
            Span::styled("║  ", Style::default().fg(Color::DarkGray)),
            Span::styled("n · esc", Style::default().fg(Color::Gray)),
            Span::styled("  cancel", Style::default().fg(Color::DarkGray)),
        ]),
        Line::from(Span::styled("║", Style::default().fg(Color::DarkGray))),
        Line::from(Span::styled(
            format!("╚{}", "═".repeat(bottom_pad)),
            Style::default().fg(Color::DarkGray),
        )),
    ];

    f.render_widget(Paragraph::new(lines), dialog_rect);
}

/// Compact fleet heat-map for Insights when device count is large.
///
/// Each device is rendered as a single coloured block glyph (`░▒▓█`) with a
/// 2-line layout: top line = coloured blocks, bottom line = device index labels.
/// Colour encodes ASIC temperature via the same `tensix_temp_rgb` ramp used
/// by the full portrait; block density encodes relative power.
/// `cursor` is the currently highlighted device index — that cell is shown with
/// a bright white `◉` instead of the normal block glyph so the user can see
/// where Enter will zoom them in.  Press Enter to drill down to portrait view.
fn render_fleet_heatmap_panel(
    f: &mut Frame,
    area: Rect,
    backend: &dyn TelemetryBackend,
    cursor: usize,
) {
    use crate::ui::tui::chip_portrait::tensix_temp_rgb;
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::Paragraph;

    let devices = backend.devices();
    if devices.is_empty() {
        return;
    }

    let cells_per_row = (area.width / FLEET_CELL_W).max(1) as usize;
    let n = devices.len();

    // Clamp cursor to valid device range.
    let cursor = cursor.min(n.saturating_sub(1));
    // Which page (FLEET_PAGE_SIZE block) does the cursor land on?
    let cursor_page_start = (cursor / FLEET_PAGE_SIZE) * FLEET_PAGE_SIZE;

    // Header line — include hint for drill-down.
    let header = Line::from(vec![Span::styled(
        format!(
            " Fleet — {} devices · ←↑↓→ navigate · Enter zoom · temp=colour power=density ",
            n
        ),
        Style::default()
            .fg(colors::rgb(79, 209, 197))
            .add_modifier(Modifier::BOLD),
    )]);

    let mut lines: Vec<Line> = vec![header];
    let mut y: u16 = area.y + 1; // +1 for header

    // Highlight bar: which cells belong to the cursor's page?
    let page_end = (cursor_page_start + FLEET_PAGE_SIZE).min(n);

    let row_count = (n + cells_per_row - 1) / cells_per_row;
    for row in 0..row_count {
        if y + 1 >= area.y + area.height {
            break;
        }

        let mut block_spans: Vec<Span<'static>> = Vec::new();
        let mut label_spans: Vec<Span<'static>> = Vec::new();

        for col in 0..cells_per_row {
            let dev_idx = row * cells_per_row + col;
            if dev_idx >= n {
                break;
            }

            let device = &devices[dev_idx];
            let telem = backend.telemetry(device.index);

            let temp = telem.map(|t| t.temp_c()).unwrap_or(45.0);
            let power = telem.map(|t| t.power_w()).unwrap_or(0.0);

            let [r, g, b] = tensix_temp_rgb(temp);
            let base_color = Color::Rgb(r, g, b);

            let is_cursor = dev_idx == cursor;
            let in_page = dev_idx >= cursor_page_start && dev_idx < page_end;

            let (block_char, cell_style) = if is_cursor {
                // Cursor cell: bright marker
                (
                    '◉',
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED),
                )
            } else if in_page {
                // Page bracket: same glyph but dimmer highlight tint
                let power_frac = (power / 150.0).min(1.0);
                let ch = match (power_frac * 4.0) as u32 {
                    0 => '░',
                    1 => '▒',
                    2 => '▓',
                    _ => '█',
                };
                (
                    ch,
                    Style::default().fg(base_color).add_modifier(Modifier::BOLD),
                )
            } else {
                // Normal cell
                let power_frac = (power / 150.0).min(1.0);
                let ch = match (power_frac * 4.0) as u32 {
                    0 => '░',
                    1 => '▒',
                    2 => '▓',
                    _ => '█',
                };
                (ch, Style::default().fg(base_color))
            };

            // Cell = block + 2 spaces (FLEET_CELL_W = 3)
            block_spans.push(Span::styled(
                format!("{:width$}", block_char, width = FLEET_CELL_W as usize),
                cell_style,
            ));

            // Index label: bright for cursor/page, dim otherwise
            let label = format!("{:<width$}", device.index, width = FLEET_CELL_W as usize);
            let label_style = if is_cursor {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if in_page {
                Style::default().fg(colors::rgb(130, 130, 160))
            } else {
                Style::default().fg(colors::rgb(80, 80, 100))
            };
            label_spans.push(Span::styled(label, label_style));
        }

        lines.push(Line::from(block_spans));
        lines.push(Line::from(label_spans));
        y += 2;
    }

    let widget = Paragraph::new(lines);
    f.render_widget(widget, area);
}

/// Pure assembly of the Insights sidebar's PCIe row(s): link geometry (e.g.
/// "Gen4 x16", from board_info) and/or live bandwidth (e.g. "▼1.23 GB/s
/// ▲340 MB/s", from the kmd counters). Split out from rendering so the
/// width-budget decision below is unit-testable without a terminal.
///
/// The full-mode sidebar's content width is 30 cols; the label column is 8
/// (`format!("{:<8}", "PCIe")`), leaving 22 for content on a labeled row.
/// Link geometry alone (worst realistic case "Gen5 x16", 8 cols) fits that
/// budget easily solo. Bandwidth alone is bounded by `format_bandwidth`'s
/// own 9-char-per-direction cap (see its doc comment) to at most
/// `1 + 9 + 1 + 1 + 9 = 21` cols for "▼<=9 chars> ▲<=9 chars>" — also under
/// 22 solo. But concatenated on one row, link + bandwidth can still overflow
/// (e.g. "Gen4 x16 ▼99.5 GB/s ▲99.5 GB/s" is 8 + 1 + 21 = 30 cols of content
/// alone, 38 total with the label — a hard overflow that used to truncate
/// mid-number before `format_bandwidth` was capped and this split existed).
///
/// So: when both are present, they're split across two lines — link on the
/// labeled row, bandwidth on an unlabeled continuation row indented to the
/// label-column width (8 spaces) instead of repeating "PCIe". That gives the
/// continuation row the *full* 30-col budget instead of sharing 22 with the
/// link text; worst case bandwidth content is <= 21 cols (proven by
/// `format_bandwidth`'s cap, exercised in
/// `pcie_row_parts_worst_case_fits_budget` below with 99.5 GB/s both ways),
/// so `8 (indent) + 21 = 29 <= 30` — one column of margin. When only one
/// piece of data is present, it stays alone on the single labeled row
/// exactly as before — no continuation line is emitted.
///
/// Returns one entry per row to render, as `(is_continuation, content,
/// is_bandwidth)`:
/// - `is_continuation`: render an 8-space indent instead of the "PCIe" label.
/// - `is_bandwidth`: render in the teal accent color instead of white — lets
///   the render site style link geometry and bandwidth differently without
///   this helper knowing anything about `ratatui`.
fn pcie_row_parts(
    link: Option<String>,
    bw: Option<crate::backend::pcie_counters::PcieBandwidth>,
) -> Vec<(bool, String, bool)> {
    use crate::backend::pcie_counters::format_bandwidth;
    let bw_text = bw.map(|b| {
        format!(
            "▼{} ▲{}",
            format_bandwidth(b.rx_bytes_per_sec),
            format_bandwidth(b.tx_bytes_per_sec)
        )
    });
    match (link, bw_text) {
        // Both present: split across two rows (see doc comment above).
        (Some(l), Some(b)) => vec![(false, l, false), (true, b, true)],
        // Link only: single labeled row, unchanged from before this fix.
        (Some(l), None) => vec![(false, l, false)],
        // Bandwidth only: single labeled row. The leading space keeps the
        // same visual gap after the "PCIe" label that the link-present case
        // gets naturally from the space between link text and "▼".
        (None, Some(b)) => vec![(false, format!(" {}", b), true)],
        // Neither present: no row at all.
        (None, None) => vec![],
    }
}
/// Build the per-device stats sidebar rows for the Insights panel.
///
/// Pure: takes only what it renders, returns the rows in display order, and does
/// no padding or clipping — the caller pads to the panel interior. Extracted from
/// `render_device_panels` so the **row budget is testable**: `Paragraph` clips
/// silently, so a row set that outgrows the panel interior would just drop its
/// tail (the Firmware row) with no other symptom. See
/// `stats_sidebar_worst_case_fits_panel_interior`, which fails if a newly added
/// row pushes the worst case past `DEVICE_PANEL_H - 2`.
///
/// `compact` is the narrow-sidebar mode (`stats_w < 31`): core rows only, with
/// shortened labels — see `panel_layout`.
fn build_stats_sidebar_rows(
    device: &crate::models::Device,
    telemetry: Option<&crate::models::Telemetry>,
    smbus: Option<&crate::models::SmbusTelemetry>,
    pcie_bw: Option<crate::backend::pcie_counters::PcieBandwidth>,
    compact: bool,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::{Color, Style};
    use ratatui::text::{Line, Span};

    let mut stat_lines: Vec<Line> = Vec::new();
    // Arch name, device index, and temperature live in the header rule above.
    // Stats sidebar starts directly with telemetry data.

    // Power row
    let power_w_val = telemetry.map(|t| t.power_w()).unwrap_or(0.0);
    // Use device directly — avoid redundant backend.devices() lookup.
    let tdp = device
        .limits
        .as_ref()
        .and_then(|l| l.tdp_limit)
        .unwrap_or(300.0);
    let power_frac = (power_w_val / tdp).min(1.0);
    let power_color = if power_frac > 0.85 {
        Color::Rgb(255, 80, 80)
    } else if power_frac > 0.6 {
        Color::Rgb(236, 150, 184)
    } else if power_frac > 0.3 {
        Color::Rgb(160, 120, 255)
    } else {
        Color::Rgb(79, 209, 197)
    };
    if compact {
        // Compact: "⚡ bar(6) val" — fits in 18 chars total.
        let bar_filled = (power_frac * 6.0) as usize;
        let power_bar: String = (0..6)
            .map(|i| if i < bar_filled { '█' } else { '░' })
            .collect();
        stat_lines.push(Line::from(vec![
            Span::styled("⚡", Style::default().fg(Color::DarkGray)),
            Span::styled(power_bar, Style::default().fg(power_color)),
            Span::styled(
                format!(" {:5.0}W", power_w_val),
                Style::default().fg(Color::White),
            ),
        ]));
    } else {
        let bar_filled = (power_frac * 10.0) as usize;
        let power_bar: String = (0..10)
            .map(|i| if i < bar_filled { '█' } else { '░' })
            .collect();
        stat_lines.push(Line::from(vec![
            Span::styled(
                format!("{:<8}", "Power"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(power_bar, Style::default().fg(power_color)),
            Span::styled(
                format!(" {:5.0}W", power_w_val),
                Style::default().fg(Color::White),
            ),
        ]));
    }

    // ETH row — use ENABLED_ETH as the denominator (ports provisioned by
    // firmware) rather than the architectural maximum.  On p300c cards
    // ENABLED_ETH=0x3edf gives 12 enabled ports; showing 0/24 looks broken.
    //
    // Fallback hierarchy:
    //   1. SMBUS present + ENABLED_ETH > 0  → use enabled count (accurate)
    //   2. SMBUS present + ENABLED_ETH = 0  → show live/? (transient or no ports)
    //   3. SMBUS absent entirely             → fall back to arch max (no data yet)
    // `None` here means the liveness mask was never reported — which is NOT
    // the same fact as "no links are live", and must not render as one. A
    // tt-smi/firmware build that omits ETH_LIVE_STATUS while still reporting
    // ENABLED_ETH used to produce a confident `0/12 live` under twelve dark
    // dots on a card whose links were all up. The denominator has always
    // drawn this distinction (`0/?` when ENABLED_ETH is missing); the
    // numerator now draws it too.
    let eth_live = smbus.and_then(|s| s.eth_live_status);
    let eth_live_mask = eth_live.unwrap_or(0);
    let eth_enabled_mask = smbus.and_then(|s| s.enabled_eth).unwrap_or(0);
    // Count only ports that are both enabled and live to prevent impossible
    // displays like "15/14 live" if ETH_LIVE_STATUS has bits outside ENABLED_ETH.
    let eth_live_count: Option<u32> = eth_live.map(|live| {
        if eth_enabled_mask > 0 {
            (live & eth_enabled_mask as u64).count_ones()
        } else {
            live.count_ones()
        }
    });
    let eth_total: Option<u32> = if eth_enabled_mask > 0 {
        Some(eth_enabled_mask.count_ones())
    } else if smbus.is_some() {
        None // SMBUS present but ENABLED_ETH zero — don't invent a total
    } else {
        // No SMBUS data yet — show architectural max so the row isn't empty
        Some(match device.architecture {
            crate::models::Architecture::Blackhole => 24,
            crate::models::Architecture::Wormhole => 20,
            _ => 4,
        })
    };
    let eth_total_display = eth_total
        .map(|t| t.to_string())
        .unwrap_or_else(|| "?".to_string());
    let eth_live_display = eth_live_count
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_string());
    let eth_color = match (eth_live_count, eth_total) {
        (Some(c), Some(t)) if c == t && t > 0 => Color::Rgb(79, 209, 197), // teal — all live
        (Some(c), _) if c > 0 => Color::Rgb(244, 196, 113),                // yellow — partial
        // Muted gray covers both "measured zero" and "not measured" — an
        // unknown reading must never be louder than a real one.
        _ => Color::Rgb(96, 125, 139),
    };
    if compact {
        stat_lines.push(Line::from(vec![
            Span::styled("E ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}/{}", eth_live_display, eth_total_display),
                Style::default().fg(eth_color),
            ),
        ]));
    } else {
        // The row is label + dots(+overflow suffix) + count text, and the
        // sidebar clips rather than wraps — so size the dot map to whatever
        // the count text leaves free instead of a fixed cap. A fixed cap of 16
        // overflowed: 8 (label) + 12 dots + " 12/12 live" (11) = 31 columns in
        // a 30-column interior, which cost the "e" of "live".
        let eth_count_txt = format!(" {}/{} live", eth_live_display, eth_total_display);
        // A dot's entire meaning is live-or-not, so with no liveness mask there
        // is nothing to draw them from: drawing the enabled ports as dark dots
        // would state "these are down" on no evidence.
        let (dots_shown, eth_suffix) = if eth_live_count.is_none() {
            (0, String::new())
        } else {
            eth_dot_budget(
                eth_total,
                unicode_width::UnicodeWidthStr::width(eth_count_txt.as_str()),
            )
        };
        // Dot map: iterate enabled bits when available, else live bits.
        let enabled_bits: Vec<u32> = if eth_enabled_mask > 0 {
            (0..32)
                .filter(|&b| (eth_enabled_mask >> b) & 1 == 1)
                .collect()
        } else {
            (0..dots_shown).collect()
        };
        let eth_dots: String = enabled_bits
            .iter()
            .take(dots_shown as usize)
            .map(|&bit| {
                if (eth_live_mask >> bit) & 1 == 1 {
                    '●'
                } else {
                    '·'
                }
            })
            .collect();
        stat_lines.push(Line::from(vec![
            Span::styled(
                format!("{:<8}", "ETH"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("{}{}", eth_dots, eth_suffix),
                Style::default().fg(eth_color),
            ),
            Span::styled(
                format!(" {}/{} live", eth_live_display, eth_total_display),
                Style::default().fg(Color::White),
            ),
        ]));
    }

    // GDDR temp row (full mode only — too wide for compact)
    if !compact {
        if let Some(s) = smbus {
            let temps: Vec<f32> = s
                .gddr_telemetry
                .as_ref()
                .filter(|g| !g.channels.is_empty())
                .map(|g| {
                    g.channels
                        .iter()
                        .filter(|c| !c.harvested)
                        .flat_map(|c| [c.temp_top, c.temp_bottom])
                        .flatten()
                        .filter(|&t| t > 0.0)
                        .collect::<Vec<f32>>()
                })
                // A non-empty channel list whose temps all end up filtered
                // out (harvested/missing/non-positive) must still fall back
                // to the packed reading below -- Some(vec![]) is not the
                // same as "no real data", and dropping the row entirely
                // would be a regression versus the pre-gddr_telemetry
                // behavior for a partially-populated report.
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| {
                    s.gddr_temps
                        .iter()
                        .filter_map(|p| p.as_ref())
                        .flat_map(|p| p.0.iter().copied())
                        .filter(|&t| t > 0.0)
                        .collect()
                });
            if !temps.is_empty() {
                let t_min = temps.iter().copied().fold(f32::INFINITY, f32::min);
                let t_max = temps.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let max_color = if t_max > 70.0 {
                    Color::Rgb(255, 80, 80)
                } else if t_max > 50.0 {
                    Color::Rgb(236, 150, 184)
                } else {
                    Color::Rgb(79, 209, 197)
                };
                stat_lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:<8}", "GDDR T"),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(
                        format!("{:.0}°→{:.0}°C", t_min, t_max),
                        Style::default().fg(max_color),
                    ),
                ]));
            }

            if let Some(g) = s.gddr_telemetry.as_ref().filter(|g| !g.channels.is_empty()) {
                let total = g.channels.len();
                let harvested = g.channels.iter().filter(|c| c.harvested).count();
                let trained = g
                    .channels
                    .iter()
                    .filter(|c| !c.harvested && c.training_pass)
                    .count();
                let bist_failed = g
                    .channels
                    .iter()
                    .filter(|c| !c.harvested && !c.bist_pass)
                    .count();
                let color = if bist_failed > 0 {
                    Color::Rgb(255, 80, 80)
                } else if harvested > 0 {
                    Color::Rgb(244, 196, 113)
                } else {
                    Color::Rgb(79, 209, 197)
                };
                stat_lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:<8}", "GDDR"),
                        Style::default().fg(Color::DarkGray),
                    ),
                    // Abbreviated deliberately: the sidebar interior is
                    // `STATS_CONTENT_W` (30) columns and the 8-column label
                    // leaves only 22 for the value, with `Paragraph` clipping
                    // (not wrapping) the tail. The spelled-out
                    // "…trained · … harvested · … BIST-fail" measured 47
                    // columns on real hardware, silently dropping the
                    // BIST-fault count — the row's whole reason to exist.
                    // trn = trained, hv = harvested, flt = BIST fault; worst
                    // realistic case ("10/12 trn·2 hv·10 flt") is 21 columns.
                    Span::styled(
                        format!(
                            "{}/{} trn·{} hv·{} flt",
                            trained, total, harvested, bist_failed
                        ),
                        Style::default().fg(color),
                    ),
                ]));
            }
        }
    }

    // ASIC temp row
    let asic_temp = telemetry.map(|t| t.temp_c()).unwrap_or(0.0);
    // Use device directly — avoid redundant backend.devices() lookup.
    let thm_limit = device
        .limits
        .as_ref()
        .and_then(|l| l.thm_limit)
        .unwrap_or(105.0);
    let temp_color = crate::ui::colors::temp_color(asic_temp);
    if compact {
        // Compact: "T 42.1°C" — omit limit annotation.
        stat_lines.push(Line::from(vec![
            Span::styled("T ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:.1}°C", asic_temp),
                Style::default().fg(temp_color),
            ),
        ]));
    } else {
        stat_lines.push(Line::from(vec![
            Span::styled(
                format!("{:<8}", "Temp"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("{:.1}°C", asic_temp),
                Style::default().fg(temp_color),
            ),
            Span::styled(
                format!(" (lim {:.0}°C)", thm_limit),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }

    // Fan RPM row (full mode only). `fan_rpm()` returns None for the
    // firmware all-ones "no fan" sentinel (0xFFFF / 0xFFFFFFFF) and 0, so
    // fanless cards (e.g. p150 Blackhole) simply show no fan line instead
    // of a nonsensical "65535 RPM".
    if !compact {
        if let Some(rpm) = smbus.and_then(|s| s.fan_rpm()) {
            stat_lines.push(Line::from(vec![
                Span::styled(
                    format!("{:<8}", "Fan"),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(format!("{} RPM", rpm), Style::default().fg(Color::White)),
            ]));
        }
    }

    // Current row (full mode only): firmware-measured amps vs. the TDC
    // ceiling from the limits block / hwmon curr1_max.
    if !compact {
        if let Some(amps) = telemetry.and_then(|t| t.current) {
            let tdc = device.limits.as_ref().and_then(|l| l.tdc_limit);
            let lim_txt = tdc.map(|a| format!(" (lim {:.0}A)", a)).unwrap_or_default();
            stat_lines.push(Line::from(vec![
                Span::styled(
                    format!("{:<8}", "Current"),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(format!("{:.0}A", amps), Style::default().fg(Color::White)),
                Span::styled(lim_txt, Style::default().fg(Color::DarkGray)),
            ]));
        }
    }

    // Board power row (full mode only): whole-card input power (tt-smi ≥ 6,
    // dual-asic p300 boards). Shown whenever the backend reports it —
    // knowing total board draw is useful even when it sits close to the
    // asic figure above, and on p300 the two are meaningfully different.
    if !compact {
        if let Some(bw) = telemetry.and_then(|t| t.board_power) {
            stat_lines.push(Line::from(vec![
                Span::styled(
                    format!("{:<8}", "Board"),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(format!("{:.0}W", bw), Style::default().fg(Color::White)),
                Span::styled(" total", Style::default().fg(Color::DarkGray)),
            ]));
        }
    }

    // PCIe row (full mode only): link geometry from board_info plus live
    // bandwidth from the kmd counters (sysfs/hybrid backends only).
    //
    // Link geometry and bandwidth together can overflow the 30-col
    // sidebar content width (e.g. "Gen4 x16 ▼1.23 GB/s ▲1.23 GB/s" is
    // well past budget after the 8-col label), so `pcie_row_parts` — a
    // pure, unit-tested helper — decides whether they share one row or
    // split across two; see its doc comment for the exact width math.
    if !compact {
        let link = match (device.pcie_speed.as_deref(), device.pcie_width) {
            (Some(gen), Some(w)) => Some(format!("{} x{}", gen, w)),
            (Some(gen), None) => Some(gen.to_string()),
            _ => None,
        };
        let bw = pcie_bw;
        for (continuation, content, is_bandwidth) in pcie_row_parts(link, bw) {
            let label = if continuation {
                // Indent to the label-column width instead of repeating
                // "PCIe" — this is a continuation of the row above.
                Span::raw(" ".repeat(8))
            } else {
                Span::styled(
                    format!("{:<8}", "PCIe"),
                    Style::default().fg(Color::DarkGray),
                )
            };
            let value_color = if is_bandwidth {
                Color::Rgb(79, 209, 197)
            } else {
                Color::White
            };
            stat_lines.push(Line::from(vec![
                label,
                Span::styled(content, Style::default().fg(value_color)),
            ]));
        }
    }

    // GDDR ECC row (full mode only): shown only when any error counter is
    // non-zero — uncorrectable errors are the headline diagnostic and go red.
    //
    // Source preference mirrors the GDDR T row: tt-smi >= 6.3.0's per-channel
    // `gddr_telemetry` carries directional read/write counters per channel,
    // which is strictly better than the packed aggregate registers, so it wins
    // when present. Harvested channels are skipped — an unpowered module's
    // error counters aren't a measurement of anything.
    //
    // The packed-aggregate fallback is unchanged: accumulation is saturating
    // and drops the all-ones sentinel, because an unimplemented/unpowered GDDR
    // ECC register reads `REGISTER_NO_READING` (the crate-wide "no reading"
    // convention — see its doc comment) and four of those summed with `Iterator::sum` panics on
    // overflow in a debug build. Unlike the fan filter, 0 and 0xFFFF are NOT
    // filtered here — zero is the normal healthy count, and 65535 correctable
    // errors is a plausible real reading on a degrading module.
    //
    // Row width is `ecc_row_content`'s job: a million-count reading overflows
    // the 30-col sidebar in the naive `format!` form, and the sidebar clips —
    // truncating a corruption warning mid-number. See its doc comment.
    if !compact {
        if let Some(s) = smbus {
            use crate::models::telemetry::REGISTER_NO_READING;
            // Prefer the real per-channel sum, but only when it actually
            // found something: a non-empty channel list where every
            // non-harvested channel's counters happen to be zero (missing/
            // malformed fields default to 0 in the JSON parser, the same
            // gap the temp row above guards against) must still fall back
            // to the packed registers rather than silently reporting "no
            // errors" when the packed side may hold real, nonzero counts.
            // A genuinely healthy device reads (0, 0) on both sides, so
            // falling back changes nothing observable for that common case.
            let real_ecc: Option<(u64, u64)> = s
                .gddr_telemetry
                .as_ref()
                .filter(|g| !g.channels.is_empty())
                .map(|g| {
                    // A missing/malformed counter (None) contributes 0 to this
                    // sum -- the row-level fallback below (triggered when the
                    // *whole* real-data result is all-zero) is what actually
                    // guards against a parsing gap hiding real packed counts.
                    g.channels.iter().filter(|c| !c.harvested).fold(
                        (0u64, 0u64),
                        |(corr, uncorr), c| {
                            (
                                corr.saturating_add(c.corr_rd.unwrap_or(0))
                                    .saturating_add(c.corr_wr.unwrap_or(0)),
                                uncorr
                                    .saturating_add(c.uncorr_rd.unwrap_or(0))
                                    .saturating_add(c.uncorr_wr.unwrap_or(0)),
                            )
                        },
                    )
                })
                .filter(|&(c, u)| c > 0 || u > 0);
            let (corr, uncorr): (u64, u64) = real_ecc.unwrap_or_else(|| {
                let corr: u32 = s
                    .gddr_corr_errs
                    .iter()
                    .flatten()
                    .copied()
                    .filter(|&v| v != REGISTER_NO_READING)
                    .fold(0u32, u32::saturating_add);
                let uncorr = s
                    .gddr_uncorr_errs
                    .filter(|&v| v != REGISTER_NO_READING)
                    .unwrap_or(0);
                (corr as u64, uncorr as u64)
            });
            if corr > 0 || uncorr > 0 {
                let color = if uncorr > 0 {
                    Color::Rgb(255, 80, 80) // uncorrectable — data corruption risk
                } else {
                    Color::Rgb(244, 196, 113) // correctable only — watch it
                };
                stat_lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:<8}", "ECC"),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(ecc_row_content(uncorr, corr), Style::default().fg(color)),
                ]));
            }
        }
    }

    // Thermal-trip row (full mode only): lifetime trip counter — any
    // non-zero value means the card hit hardware thermal shutdown at least
    // once and deserves attention.
    //
    // `REGISTER_NO_READING` is filtered for the same reason as in the ECC row
    // above, and it matters more here: a card whose firmware doesn't implement
    // THERM_TRIP_COUNT leaves it at all-ones, which this row would otherwise
    // render as `Trips 4294967295 thermal` in alarm red — a fabricated
    // "this card has thermally shut down" on hardware that is perfectly fine.
    if !compact {
        if let Some(trips) = smbus
            .and_then(|s| s.therm_trip_count.as_deref())
            .and_then(crate::models::telemetry::parse_hex_or_dec)
            .filter(|&v| v != crate::models::telemetry::REGISTER_NO_READING)
        {
            if trips > 0 {
                stat_lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:<8}", "Trips"),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(
                        format!("{} thermal", trips),
                        Style::default().fg(Color::Rgb(255, 80, 80)),
                    ),
                ]));
            }
        }
    }

    // Firmware row — shown in both full and compact mode.
    {
        let fw_ver = device
            .firmwares
            .as_ref()
            .and_then(|fw| fw.fw_bundle_version.as_deref())
            .unwrap_or("—");
        let fw_short = fw_ver.trim_start_matches("fw_pack-");
        if compact {
            // Compact: "F " + up to 16 chars (content_w=18). Truncate by
            // chars, not bytes — a byte slice would panic mid-UTF-8 (fw
            // strings are ASCII today, but this matches the rest of the UI).
            let fw_display: String = fw_short.chars().take(16).collect();
            stat_lines.push(Line::from(vec![
                Span::styled("F ", Style::default().fg(Color::DarkGray)),
                Span::styled(fw_display, Style::default().fg(Color::White)),
            ]));
        } else {
            // content_w is 30; "FW" label takes 8 chars, leaving 22 for the version string.
            let fw_display: String = fw_short.chars().take(22).collect();
            stat_lines.push(Line::from(vec![
                Span::styled(format!("{:<8}", "FW"), Style::default().fg(Color::DarkGray)),
                Span::styled(fw_display, Style::default().fg(Color::White)),
            ]));
        }
    }

    stat_lines
}

/// Render Insights device panels — one per device, each with a chip portrait on the
/// left and a stats sidebar on the right.
///
/// Width math (Blackhole):
///   Portrait outer (left border ║ + 17 content) = 18 chars
///   Gap = 1 char
///   Stats outer  (left border ║ + 30 content)  = 31 chars
///   Total per device = 18 + 1 + 31 = 50 chars
///
/// Width math (Wormhole):
///   Total = (1 + 10) + 1 + 31 = 43 chars
///
/// `portrait_particles` maps device index → live particle list.  Passed down to
/// `render_chip_portrait` so the particle overlay appears on each portrait.
/// The border color is derived from ASIC temperature via `tensix_temp_rgb`.
/// When device count is large enough that full portraits would overflow the terminal,
/// dispatches to `render_fleet_heatmap_panel` instead.
/// `fleet_cursor` and `fleet_zoom_start` control galaxy-overview cursor highlighting
/// and portrait drill-down zoom respectively.
fn render_device_panels(
    f: &mut Frame,
    area: Rect,
    backend: &dyn TelemetryBackend,
    portrait_particles: &std::collections::HashMap<
        usize,
        Vec<crate::ui::tui::chip_portrait::Particle>,
    >,
    portrait_baseline: &crate::animation::baseline::AdaptiveBaseline,
    fleet_cursor: usize,
    fleet_zoom_start: Option<usize>,
    chip_flags: &grid_bus::ChipFlags,
) {
    use crate::ui::tui::chip_portrait::{portrait_dims, render_chip_portrait, tensix_temp_rgb};
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::Paragraph;

    let all_devices = backend.devices();
    if all_devices.is_empty() {
        return;
    }

    let panel_h: u16 = DEVICE_PANEL_H;
    let inter_row_gap: u16 = 1;

    // Fleet galaxy mode at 32+ devices (matching starfield threshold).
    // Skip this when a zoom slice is active — zoomed view always shows portraits.
    if all_devices.len() >= FLEET_DEVICE_THRESHOLD && fleet_zoom_start.is_none() {
        render_fleet_heatmap_panel(f, area, backend, fleet_cursor);
        return;
    }

    // Determine which slice of devices to render.
    // Zoomed view: FLEET_PAGE_SIZE devices starting at fleet_zoom_start.
    // Normal view: all devices (< FLEET_DEVICE_THRESHOLD).
    let devices: &[crate::models::Device] = if let Some(start) = fleet_zoom_start {
        // Clamp start: the device count can shrink beneath a stale zoom offset
        // (backend swap via `b`/`/remote`, or a remote fleet losing a device),
        // which would otherwise make `start > end` and panic on the slice.
        let start = start.min(all_devices.len());
        let end = (start + FLEET_PAGE_SIZE).min(all_devices.len());
        &all_devices[start..end]
    } else {
        all_devices
    };

    // Zoom banner — shown above the portrait grid when a subset is displayed.
    let (area, zoom_used_rows) = if fleet_zoom_start.is_some() {
        let banner_h: u16 = 1;
        let start = fleet_zoom_start.unwrap();
        let end = (start + FLEET_PAGE_SIZE)
            .min(all_devices.len())
            .saturating_sub(1);
        let total = all_devices.len();
        let banner_text = format!(
            " ▶ Zoomed: chips {}–{} of {}   ← → page   Esc to zoom out ",
            start, end, total,
        );
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                banner_text,
                Style::default()
                    .fg(Color::Rgb(79, 209, 197))
                    .add_modifier(Modifier::BOLD),
            ))),
            Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: banner_h,
            },
        );
        (
            Rect {
                x: area.x,
                y: area.y + banner_h,
                width: area.width,
                height: area.height.saturating_sub(banner_h),
            },
            banner_h,
        )
    } else {
        (area, 0)
    };
    let _ = zoom_used_rows;

    // Compute panel width from first device's architecture (uniform grid).
    // All panels get the same allocated width so grid columns align.
    //
    // Compact mode: when the full-width layout (stats_w=31, gap=1) would require
    let (portrait_cols_first, _) = portrait_dims(devices[0].architecture);
    let portrait_w_first = portrait_cols_first as u16 + 1; // +1 for left border ║
    let n_usize = devices.len();

    let (stats_w, gap_col, cols_per_row) = panel_layout(n_usize, portrait_w_first, area.width);
    let compact = stats_w < 31;
    let panel_w = portrait_w_first + gap_col + stats_w;

    for (panel_idx, device) in devices.iter().enumerate() {
        let col_idx = (panel_idx % cols_per_row) as u16;
        let row_idx = (panel_idx / cols_per_row) as u16;

        let x_offset = area.x + col_idx * (panel_w + PANEL_INTER_COL_GAP);
        let y_offset = area.y + row_idx * (panel_h + inter_row_gap);

        // Skip panels that overflow the allocated area vertically or horizontally
        if y_offset + panel_h > area.y + area.height {
            break;
        }
        if x_offset + panel_w > area.x + area.width {
            continue;
        }

        let idx = device.index;
        let telemetry = backend.telemetry(idx);
        let smbus = backend.smbus_telemetry(idx);

        // Per-device portrait dims (may differ in mixed-arch systems)
        let (portrait_cols, _portrait_rows) = portrait_dims(device.architecture);
        let portrait_w = portrait_cols as u16 + 1; // +1 for left border ║

        let panel_rect = Rect {
            x: x_offset,
            y: y_offset,
            width: panel_w,
            height: panel_h,
        };

        // Derive border color from ASIC temperature — teal when cool, gold when
        // warm, red when hot — using the same `tensix_temp_rgb` heatmap as the
        // Tensix cells in the portrait itself, giving visual continuity.
        let border_color = if let Some(telem) = telemetry {
            let [r, g, b] = tensix_temp_rgb(telem.temp_c());
            Color::Rgb(r, g, b)
        } else {
            Color::DarkGray
        };

        // ── Header rule: arch name + dev index + fixed-width temp ────────────
        // {:>3} right-justifies the temperature to exactly 3 chars, so the rule
        // never changes width when temp crosses 99→100°C.
        // board_type is omitted when it duplicates the architecture name (e.g.
        // sysfs backend sets board_type="blackhole" from the hwmon driver name).
        // It is shown when it carries distinct product info (e.g. "p300c" from JSON).
        let arch_name = device.architecture.name().to_uppercase();
        let temp_i = telemetry.map(|t| t.temp_c() as i32).unwrap_or(0);
        let board_raw = device.board_type.to_lowercase();
        let arch_lower = device.architecture.name().to_lowercase();
        let label = if !board_raw.is_empty() && board_raw != arch_lower && board_raw != "unknown" {
            let board_trim = truncate(&device.board_type, 7);
            format!(
                "── {} · D{} · {} ·{:>3}°C ",
                arch_name, idx, board_trim, temp_i
            )
        } else {
            format!("── {} · D{} ·{:>3}°C ", arch_name, idx, temp_i)
        };
        let trail = (panel_w as usize).saturating_sub(label.chars().count());
        let header_text = format!("{}{}", label, "─".repeat(trail));
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                header_text,
                Style::default()
                    .fg(border_color)
                    .add_modifier(Modifier::BOLD),
            ))),
            Rect {
                x: panel_rect.x,
                y: panel_rect.y,
                width: panel_w,
                height: 1,
            },
        );

        // ── Portrait (1-col left margin, no box border) ───────────────────────
        let portrait_rect = Rect {
            x: panel_rect.x + 1,
            y: panel_rect.y + 1,
            width: portrait_cols as u16,
            height: panel_h.saturating_sub(2),
        };
        if let Some(telem) = telemetry {
            let particles = portrait_particles
                .get(&idx)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let power_change = portrait_baseline
                .power_change(idx, telem.power_w())
                .max(0.0);
            render_chip_portrait(
                f,
                portrait_rect,
                device,
                telem,
                smbus,
                particles,
                power_change,
            );
        }

        // ── Footer hairline (the model on the chip, from the bus, when one is) ─
        let footer = chip_flags
            .footer_line(idx, panel_w as usize)
            .unwrap_or_else(|| {
                Line::from(Span::styled(
                    "─".repeat(panel_w as usize),
                    Style::default().fg(Color::DarkGray),
                ))
            });
        f.render_widget(
            Paragraph::new(footer),
            Rect {
                x: panel_rect.x,
                y: panel_rect.y + panel_h - 1,
                width: panel_w,
                height: 1,
            },
        );

        // ── Right: stats sidebar (║ for interior rows; header/footer are rules) ─
        // When compact=true the sidebar is narrower (stats_w=19) so all panels
        // fit in a single row.  Core rows (power, ETH, temp, FW) are always shown;
        // secondary rows (GDDR temps, fan RPM) are omitted and label prefixes/bars
        // are shortened to fit the reduced width.
        let stats_x = panel_rect.x + portrait_w + gap_col;
        let interior_h = panel_h.saturating_sub(2); // rows between header and footer
        let stats_border_rect = Rect {
            x: stats_x,
            y: panel_rect.y + 1,
            width: 1,
            height: interior_h,
        };
        let stats_border: Vec<Line> = (0..interior_h as usize)
            .map(|_| Line::from(Span::styled("║", Style::default().fg(border_color))))
            .collect();
        f.render_widget(Paragraph::new(stats_border), stats_border_rect);

        let content_x = stats_x + 1;
        let content_w = stats_w.saturating_sub(1);
        let content_rect = Rect {
            x: content_x,
            y: panel_rect.y + 1,
            width: content_w,
            height: interior_h,
        };

        let mut stat_lines = build_stats_sidebar_rows(
            device,
            telemetry,
            smbus,
            backend.pcie_bandwidth(idx),
            compact,
        );
        // Overflow is silent in `Paragraph` (it clips, it doesn't wrap or
        // scroll), so say something loud rather than quietly losing the last
        // row(s). `stats_sidebar_worst_case_fits_panel_interior` is the real
        // guard — this is the belt to its braces for a row set no test foresaw.
        if stat_lines.len() > interior_h as usize {
            log::warn!(
                "Insights sidebar for device {} needs {} rows but the panel \
                 interior is {} — the last {} row(s) will be clipped; \
                 raise DEVICE_PANEL_H",
                idx,
                stat_lines.len(),
                interior_h,
                stat_lines.len() - interior_h as usize
            );
        }
        // Pad to fill all interior rows (footer hairline is the visual bottom).
        while stat_lines.len() < interior_h as usize {
            stat_lines.push(Line::raw(""));
        }

        f.render_widget(Paragraph::new(stat_lines), content_rect);
    }
}

/// Render Grid mode: all chip portraits tiled across the terminal.
///
/// Cell width = portrait_cols + 2 (left-border + 1 gap).
/// Only fully fitting cells are rendered — no partial cells or right overflow.
fn render_grid_mode(f: &mut Frame, backend: &dyn TelemetryBackend) {
    use crate::ui::tui::chip_portrait::{portrait_dims, render_chip_portrait};
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::Paragraph;

    let area = f.area();
    let devices = backend.devices();
    if devices.is_empty() {
        return;
    }

    // Title bar
    let title = format!(
        "tt-toplike  [Grid]  {} device{}  │  g or v to cycle views  │  q to quit",
        devices.len(),
        if devices.len() == 1 { "" } else { "s" }
    );
    let title_rect = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(
                "{:<w$}",
                // Char-safe: the title contains a multibyte `│`, so a byte
                // slice could land mid-character and panic on a narrow grid.
                truncate(&title, area.width as usize),
                w = area.width as usize
            ),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ))),
        title_rect,
    );

    let grid_area = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height.saturating_sub(1),
    };

    // Use first device's arch for uniform grid layout math. All cells must have
    // the same width and height so the tiled grid lines up correctly. Mixed-arch
    // systems will use per-device dims only for the inner rendering (label, portrait,
    // bottom border) while the grid stride stays based on the first device.
    let (grid_cell_cols, grid_cell_rows) = portrait_dims(devices[0].architecture);
    let cell_w = (grid_cell_cols as u16) + 2; // left-border + content + 1-char gap
    let cell_h = (grid_cell_rows as u16) + 2; // label row + content + bottom-border row

    let cols_per_row = (grid_area.width / cell_w).max(1) as usize;
    let rows_visible = (grid_area.height / cell_h).max(1) as usize;
    let max_cells = cols_per_row * rows_visible;

    for (cell_idx, device) in devices.iter().enumerate().take(max_cells) {
        let grid_col = (cell_idx % cols_per_row) as u16;
        let grid_row = (cell_idx / cols_per_row) as u16;

        let cell_x = grid_area.x + grid_col * cell_w;
        let cell_y = grid_area.y + grid_row * cell_h;

        let idx = device.index;
        let telemetry = backend.telemetry(idx);
        let smbus = backend.smbus_telemetry(idx);

        // Per-device portrait dimensions — may differ in mixed-arch fleets.
        // These drive the inner label, portrait, and bottom-border geometry.
        let (p_cols, p_rows) = portrait_dims(device.architecture);

        // Left border
        let border_rect = Rect {
            x: cell_x,
            y: cell_y,
            width: 1,
            height: cell_h,
        };
        let border_lines: Vec<Line> = (0..cell_h as usize)
            .map(|r| {
                let ch = if r == 0 {
                    "╔"
                } else if r == cell_h as usize - 1 {
                    "╚"
                } else {
                    "║"
                };
                Line::from(Span::styled(ch, Style::default().fg(Color::DarkGray)))
            })
            .collect();
        f.render_widget(Paragraph::new(border_lines), border_rect);

        // Device label
        let label = format!(
            "{} {}",
            device.architecture.abbrev(),
            truncate(&device.board_type, 6)
        );
        let label_rect = Rect {
            x: cell_x + 1,
            y: cell_y,
            width: p_cols as u16,
            height: 1,
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("{:<w$}", truncate(&label, p_cols), w = p_cols),
                Style::default().fg(Color::Gray),
            ))),
            label_rect,
        );

        // Portrait (Grid mode does not have portrait particle state — pass empty slice)
        let portrait_rect = Rect {
            x: cell_x + 1,
            y: cell_y + 1,
            width: p_cols as u16,
            height: p_rows as u16,
        };
        if let Some(telem) = telemetry {
            render_chip_portrait(f, portrait_rect, device, telem, smbus, &[], 0.0);
        }

        // Bottom border (left-side only: ╚ + ═ repeated, no right-cap ╝)
        let bottom_rect = Rect {
            x: cell_x,
            y: cell_y + cell_h - 1,
            width: p_cols as u16 + 1,
            height: 1,
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("╚{}", "═".repeat(p_cols)),
                Style::default().fg(Color::DarkGray),
            ))),
            bottom_rect,
        );
    }
}

#[cfg(test)]
mod cmd_tests {
    use super::*;

    fn fresh() -> (
        DisplayMode,
        Duration,
        Duration,
        Option<OverlayPanel>,
        ThrottleState,
    ) {
        (
            DisplayMode::Insights,
            Duration::from_millis(16),
            Duration::from_millis(250),
            None,
            ThrottleState::new(false, false),
        )
    }

    #[test]
    fn quit_verbs_set_should_quit() {
        for verb in &["quit", "q", "exit", "/quit", "/q", "/exit"] {
            let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
            let (msg, is_err, should_quit) =
                execute_command(verb, &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts);
            assert!(should_quit, "{verb} should set should_quit");
            assert!(!is_err, "{verb} should not be an error");
            assert!(msg.is_empty(), "{verb} message should be empty");
        }
    }

    #[test]
    fn mode_command_switches_display_mode() {
        let cases = [
            ("mode insights", DisplayMode::Insights),
            ("mode grid", DisplayMode::Grid),
            ("mode starfield", DisplayMode::Starfield),
            ("mode castle", DisplayMode::MemoryCastle),
            ("mode flow", DisplayMode::MemoryFlow),
            ("mode arcade", DisplayMode::Arcade),
            ("mode defrag", DisplayMode::Defrag),
            // The Wafer Waffler keeps its code name and takes the new one,
            // as `/mode` and as a bare verb.
            ("mode die3d", DisplayMode::Die3d),
            ("mode waffler", DisplayMode::Die3d),
            ("/die3d", DisplayMode::Die3d),
            ("/waffler", DisplayMode::Die3d),
            ("mode saga", DisplayMode::Saga),
            ("/saga", DisplayMode::Saga),
        ];
        for (cmd, expected) in cases {
            let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
            let (_, is_err, should_quit) =
                execute_command(cmd, &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts);
            assert_eq!(mode, expected, "/{cmd}");
            assert!(!is_err);
            assert!(!should_quit);
        }
    }

    #[test]
    fn mode_command_unknown_arg_returns_error() {
        let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
        let (_, is_err, should_quit) = execute_command(
            "mode bogus",
            &mut mode,
            &mut ap,
            &mut dp,
            1.0,
            &mut ov,
            &mut ts,
        );
        assert!(is_err);
        assert!(!should_quit);
        assert_eq!(mode, DisplayMode::Insights, "mode unchanged on bad arg");
    }

    #[test]
    fn legend_help_explain_toggle_overlays() {
        for (cmd, expected_panel) in &[
            ("legend", OverlayPanel::Legend),
            ("l", OverlayPanel::Legend),
            ("help", OverlayPanel::Help),
            ("?", OverlayPanel::Help),
            ("", OverlayPanel::Help),
            ("explain", OverlayPanel::Explain),
        ] {
            let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
            // First call: panel should appear.
            execute_command(cmd, &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts);
            assert_eq!(
                ov,
                Some(*expected_panel),
                "/{cmd} should open {expected_panel:?}"
            );
            // Second call: panel should dismiss (toggle).
            execute_command(cmd, &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts);
            assert_eq!(ov, None, "/{cmd} second call should close panel");
        }
    }

    #[test]
    fn fps_and_datafps_commands() {
        let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
        let (msg, is_err, _) =
            execute_command("fps 30", &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts);
        assert!(!is_err, "fps 30 should succeed");
        assert!(msg.contains("30"));
        assert_eq!(ap, Duration::from_secs_f64(1.0 / 30.0));

        let (_, is_err, _) =
            execute_command("fps 0", &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts);
        assert!(is_err, "fps 0 out of range");

        let (msg, is_err, _) = execute_command(
            "datafps 10",
            &mut mode,
            &mut ap,
            &mut dp,
            1.0,
            &mut ov,
            &mut ts,
        );
        assert!(!is_err);
        assert!(msg.contains("10"));
        assert_eq!(dp, Duration::from_secs_f64(1.0 / 10.0));
    }

    #[test]
    fn unknown_command_returns_error() {
        let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
        let (msg, is_err, should_quit) = execute_command(
            "boguscommand",
            &mut mode,
            &mut ap,
            &mut dp,
            1.0,
            &mut ov,
            &mut ts,
        );
        assert!(is_err);
        assert!(!should_quit);
        assert!(
            msg.contains("boguscommand"),
            "error message should echo the verb"
        );
    }

    #[test]
    fn slash_prefix_is_stripped() {
        // "/quit" should work identically to "quit" — the verb parser strips leading '/'.
        let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
        let (_, _, should_quit) =
            execute_command("/quit", &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts);
        assert!(should_quit);
    }

    #[test]
    fn throttle_command_toggles() {
        let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
        assert!(!ts.throttle_on, "starts off");
        let (msg, is_err, _) = execute_command(
            "throttle", &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts,
        );
        assert!(!is_err);
        assert!(ts.throttle_on, "toggled on");
        assert!(msg.contains("on"));
        // Toggle again
        execute_command(
            "throttle", &mut mode, &mut ap, &mut dp, 1.0, &mut ov, &mut ts,
        );
        assert!(!ts.throttle_on, "toggled off");
    }

    #[test]
    fn idle_on_blur_command_toggles() {
        let (mut mode, mut ap, mut dp, mut ov, mut ts) = fresh();
        assert!(!ts.idle_on_blur, "starts off");
        let (msg, is_err, _) = execute_command(
            "idle-on-blur",
            &mut mode,
            &mut ap,
            &mut dp,
            1.0,
            &mut ov,
            &mut ts,
        );
        assert!(!is_err);
        assert!(ts.idle_on_blur, "toggled on");
        assert!(msg.contains("on"));
        // Alias also works
        execute_command(
            "idleonblur",
            &mut mode,
            &mut ap,
            &mut dp,
            1.0,
            &mut ov,
            &mut ts,
        );
        assert!(!ts.idle_on_blur, "toggled off via alias");
    }

    // ── /remote picker-selection logic (pure) ───────────────────────────────
    //
    // The full runtime hot-swap / connect path spawns a WsBackend against a live
    // socket, so it is verified manually (see REMOTE_UX_REPORT.md). Here we cover
    // the pure selection logic that decides *what* to connect to.

    #[cfg(feature = "remote")]
    mod remote {
        use super::super::resolve_remote_pick;
        use crate::backend::discovery::DiscoveredBox;

        fn boxes() -> Vec<DiscoveredBox> {
            vec![
                DiscoveredBox {
                    name: "qb2-lab".into(),
                    host: "192.168.1.42".into(),
                    ctrl_port: 8899,
                    chips: "4xBH".into(),
                    status: "idle".into(),
                    apiver: 1,
                },
                DiscoveredBox {
                    name: "qb-serving".into(),
                    host: "10.0.0.7".into(),
                    ctrl_port: 8765,
                    chips: "8xWH".into(),
                    status: "serving:llama3".into(),
                    apiver: 1,
                },
            ]
        }

        #[test]
        fn picks_by_one_based_index() {
            let b = boxes();
            assert_eq!(resolve_remote_pick(&b, "1").unwrap(), "192.168.1.42:8899");
            assert_eq!(resolve_remote_pick(&b, "2").unwrap(), "10.0.0.7:8765");
        }

        #[test]
        fn out_of_range_index_errors() {
            let b = boxes();
            assert!(resolve_remote_pick(&b, "0").is_err());
            assert!(resolve_remote_pick(&b, "3").is_err());
        }

        #[test]
        fn picks_by_name() {
            let b = boxes();
            assert_eq!(
                resolve_remote_pick(&b, "qb-serving").unwrap(),
                "10.0.0.7:8765"
            );
        }

        #[test]
        fn host_port_passes_through() {
            let b = boxes();
            assert_eq!(
                resolve_remote_pick(&b, "1.2.3.4:9000").unwrap(),
                "1.2.3.4:9000"
            );
            // Works with no cached list too (e.g. `/remote host:port` cold).
            assert_eq!(
                resolve_remote_pick(&[], "1.2.3.4:9000").unwrap(),
                "1.2.3.4:9000"
            );
        }

        #[test]
        fn unknown_name_without_list_errors() {
            // Not an index, not a listed name, not host:port → error (the caller
            // then falls back to a fresh discovery-by-name).
            assert!(resolve_remote_pick(&[], "mystery-box").is_err());
        }
    }

    // ── /serve command parsing (pure) ───────────────────────────────────────
    //
    // Binding/spawning the publisher needs the live backend (for
    // `snapshot_json()`) and mutates the loop's `publisher` slot, so — like
    // `/remote` — the actual dispatch lives in the key-handler match, not
    // `execute_command`. This only covers the pure argument→intent mapping.

    #[cfg(feature = "remote")]
    mod parse_serve_command_tests {
        use super::super::{parse_serve_command, ServeCmd};

        #[test]
        fn bare_serve_starts_with_default_bind() {
            assert_eq!(parse_serve_command(""), ServeCmd::Start(None));
        }

        #[test]
        fn whitespace_only_is_also_default_start() {
            assert_eq!(parse_serve_command("   "), ServeCmd::Start(None));
        }

        #[test]
        fn bare_port_is_a_start_spec() {
            assert_eq!(
                parse_serve_command("9000"),
                ServeCmd::Start(Some("9000".to_string()))
            );
        }

        #[test]
        fn host_port_is_a_start_spec() {
            assert_eq!(
                parse_serve_command("1.2.3.4:9000"),
                ServeCmd::Start(Some("1.2.3.4:9000".to_string()))
            );
        }

        #[test]
        fn off_stops() {
            assert_eq!(parse_serve_command("off"), ServeCmd::Stop);
        }

        #[test]
        fn stop_stops() {
            assert_eq!(parse_serve_command("stop"), ServeCmd::Stop);
        }

        #[test]
        fn stop_is_case_insensitive() {
            assert_eq!(parse_serve_command("OFF"), ServeCmd::Stop);
            assert_eq!(parse_serve_command("Stop"), ServeCmd::Stop);
        }

        #[test]
        fn unresolvable_host_is_still_a_start_spec() {
            // `parse_serve_command` is a pure string-shape parse — it never
            // does DNS resolution (that's `cli::parse_serve_bind`'s job, run
            // only once the command actually dispatches), so a bogus host
            // still comes back as a `Start` spec for the caller to validate
            // and reject.
            assert_eq!(
                parse_serve_command("wat"),
                ServeCmd::Start(Some("wat".to_string()))
            );
        }

        #[test]
        fn trailing_garbage_is_bad() {
            assert!(matches!(
                parse_serve_command("9000 extra"),
                ServeCmd::Bad(_)
            ));
        }
    }
}

// ── HivemindSweeper `/watch` and `/wrap` command parsing (pure) ────────────
//
// Spawning the collector needs the live `hivemind: Option<Hivemind>` loop
// slot, so — like `/remote`/`/serve` — the actual dispatch lives in the Enter
// key-handler's special-cased branches, not `execute_command`. This only
// covers the pure argument→intent mapping.
#[cfg(test)]
mod hm_cmd_tests {
    use super::*;

    #[test]
    fn parses_watch_and_wrap() {
        assert!(matches!(parse_hivemind_cmd("pid 42"), HmCmd::WatchPid(42)));
        assert!(matches!(
            parse_hivemind_cmd("/var/log/run.log"),
            HmCmd::WatchPath(_)
        ));
        match parse_hivemind_cmd_wrap("ttl export k.py") {
            HmCmd::Wrap(v) => assert_eq!(v, vec!["ttl", "export", "k.py"]),
            _ => panic!(),
        }
    }

    #[test]
    fn watch_path_captures_the_literal_path() {
        match parse_hivemind_cmd("/var/log/run.log") {
            HmCmd::WatchPath(p) => assert_eq!(p, PathBuf::from("/var/log/run.log")),
            other => panic!("expected WatchPath, got {other:?}"),
        }
    }

    #[test]
    fn watch_pid_is_case_insensitive_and_trims() {
        assert!(matches!(parse_hivemind_cmd("PID 7"), HmCmd::WatchPid(7)));
        assert!(matches!(
            parse_hivemind_cmd("  pid   9  "),
            HmCmd::WatchPid(9)
        ));
    }

    #[test]
    fn watch_invalid_pid_is_bad() {
        assert!(matches!(
            parse_hivemind_cmd("pid notanumber"),
            HmCmd::Bad(_)
        ));
    }

    #[test]
    fn watch_empty_is_bad() {
        assert!(matches!(parse_hivemind_cmd(""), HmCmd::Bad(_)));
        assert!(matches!(parse_hivemind_cmd("   "), HmCmd::Bad(_)));
    }

    #[test]
    fn wrap_empty_is_bad() {
        assert!(matches!(parse_hivemind_cmd_wrap(""), HmCmd::Bad(_)));
        assert!(matches!(parse_hivemind_cmd_wrap("   "), HmCmd::Bad(_)));
    }

    #[test]
    fn wrap_single_token() {
        match parse_hivemind_cmd_wrap("echo") {
            HmCmd::Wrap(v) => assert_eq!(v, vec!["echo"]),
            other => panic!("expected Wrap, got {other:?}"),
        }
    }
}

#[cfg(all(target_os = "linux", feature = "linux-procfs"))]
#[cfg(test)]
mod tests {
    use super::panel_layout;

    // BH portrait_w = 17 cols + 1 border = 18.
    const BH_PORTRAIT_W: u16 = 18;

    #[test]
    fn panel_layout_4_chips_full_mode_at_160_cols() {
        // 160-wide terminal: balanced=2, full 2-col row = 2*50+1 = 101 ≤ 160 → full mode.
        let (stats_w, gap_col, cols_per_row) = panel_layout(4, BH_PORTRAIT_W, 160);
        assert_eq!(stats_w, 31, "should be full mode");
        assert_eq!(gap_col, 1);
        assert_eq!(cols_per_row, 2, "4 chips → 2×2 grid");
    }

    #[test]
    fn panel_layout_4_chips_compact_mode_at_80_cols() {
        // 80-wide terminal: full 2-col row = 101 > 80 → compact mode.
        let (stats_w, gap_col, cols_per_row) = panel_layout(4, BH_PORTRAIT_W, 80);
        assert_eq!(stats_w, 19, "should be compact mode");
        assert_eq!(gap_col, 0);
        assert_eq!(
            cols_per_row, 2,
            "compact panels (37 cols) still fit 2 per row"
        );
    }

    #[test]
    fn panel_layout_4_chips_very_narrow_single_column() {
        // 37-wide terminal: compact panel = 37 cols; cols_per_row must be 1 (not 0).
        let (stats_w, _, cols_per_row) = panel_layout(4, BH_PORTRAIT_W, 37);
        assert_eq!(stats_w, 19, "compact at very narrow width");
        assert_eq!(cols_per_row, 1, "only one panel fits at 37 cols");
    }

    #[test]
    fn panel_layout_1_chip_always_full() {
        // Single chip: balanced=1, full row = 1*50 = 50; fits at most terminals.
        let (stats_w, _, cols_per_row) = panel_layout(1, BH_PORTRAIT_W, 120);
        assert_eq!(stats_w, 31);
        assert_eq!(cols_per_row, 1);
    }

    #[test]
    fn panel_layout_9_chips_3x3_grid() {
        // 9 chips: balanced=ceil(sqrt(9))=3; full 3-col row = 3*50+2 = 152.
        let (stats_w, _, cols_per_row) = panel_layout(9, BH_PORTRAIT_W, 160);
        assert_eq!(stats_w, 31);
        assert_eq!(cols_per_row, 3, "9 chips → 3×3 grid");
    }
}

/// Tests for the Training view's `t`-key entry/exit and its exclusion from
/// the `v`-cycle rotation.
#[cfg(test)]
mod display_mode_tests {
    use super::{
        back_target, die3d_area, die3d_key_for, die3d_pan_for, die3d_toggle, display_mode_for,
        leaves_die3d, linger_for, next_display_mode, next_rotation_mode, resize_die3d, saga_toggle,
        statusbar_mode_name, DisplayMode, ROTATE_LINGER, ROTATION,
    };

    /// `S` enters Saga remembering the mode it came from, and `S` again
    /// leaves to it; from a saved mode of Saga itself it leaves to Insights
    /// (`back_target`, which Esc uses too).
    #[test]
    fn key_s_enters_saga_and_leaves_to_where_it_came_from() {
        let (mode, prev) = saga_toggle(DisplayMode::Grid, DisplayMode::Insights);
        assert_eq!((mode, prev), (DisplayMode::Saga, DisplayMode::Grid));
        let (mode, prev) = saga_toggle(mode, prev);
        assert_eq!((mode, prev), (DisplayMode::Grid, DisplayMode::Grid));
        let (mode, _) = saga_toggle(DisplayMode::Saga, DisplayMode::Saga);
        assert_eq!(mode, DisplayMode::Insights);
        assert_eq!(
            back_target(DisplayMode::Saga, DisplayMode::Training),
            DisplayMode::Training
        );
    }

    /// Saga is outside the `v` cycle and, until phase 3 decides, outside
    /// `--rotate`; `v` from it goes to Insights. The status bar names it.
    #[test]
    fn saga_is_out_of_the_v_cycle_and_the_rotation() {
        assert_eq!(next_display_mode(DisplayMode::Saga), DisplayMode::Insights);
        let mut m = DisplayMode::Insights;
        for _ in 0..30 {
            assert_ne!(m, DisplayMode::Saga, "`v` must not cycle into Saga");
            m = next_display_mode(m);
        }
        assert!(!ROTATION.contains(&DisplayMode::Saga));
        assert_eq!(statusbar_mode_name(DisplayMode::Saga), "Saga");
        // The `v` key goes through `viz_host::next_mode_in`; with no plugin
        // enabled it is this same table for every mode.
        for m in super::ALL_DISPLAY_MODES {
            assert_eq!(super::viz_host::next_mode_in(m, &[]), next_display_mode(m));
        }
    }

    #[test]
    fn t_key_enters_training_mode_and_esc_leaves_it() {
        // Mirrors the existing mode-transition tests: `t` is a dedicated entry
        // key like `~`/`i`, not part of the `v` cycle.
        let mut mode = DisplayMode::Insights;
        let prev = mode;
        mode = DisplayMode::Training;
        assert_eq!(mode, DisplayMode::Training);
        mode = prev;
        assert_eq!(mode, DisplayMode::Insights);
    }

    /// Both the unattended rotation (`--rotate`, `R`) and the `v` cycle visit
    /// Die 3D, and `v` from Die 3D wraps to Insights.
    #[test]
    fn die3d_is_in_the_unattended_rotation_and_the_v_cycle() {
        assert!(ROTATION.contains(&DisplayMode::Die3d));
        let mut m = DisplayMode::Insights;
        let mut seen = false;
        for _ in 0..12 {
            m = next_display_mode(m);
            seen |= m == DisplayMode::Die3d;
        }
        assert!(seen, "`v` must cycle into Die3d");
        assert_eq!(
            next_display_mode(DisplayMode::InferenceMonitor),
            DisplayMode::Die3d
        );
    }

    #[test]
    fn v_from_die3d_leaves_to_insights() {
        assert_eq!(next_display_mode(DisplayMode::Die3d), DisplayMode::Insights);
        // Also through the plugin-aware cycle, when no plugin is enabled.
        assert_eq!(
            super::viz_host::next_mode_in(DisplayMode::Die3d, &[]),
            DisplayMode::Insights
        );
    }

    #[test]
    fn die3d_has_a_status_bar_name() {
        let name = statusbar_mode_name(DisplayMode::Die3d);
        assert!(!name.is_empty());
        assert_eq!(name, crate::animation::DIE3D_DISPLAY_NAME);
    }

    #[test]
    fn every_exit_from_die3d_drops_the_view_and_nothing_else_does() {
        for m in [
            DisplayMode::Insights,
            DisplayMode::Grid,
            DisplayMode::Training,
            DisplayMode::Arcade,
        ] {
            assert!(leaves_die3d(DisplayMode::Die3d, m), "{m:?}");
            assert!(!leaves_die3d(m, DisplayMode::Die3d), "entering {m:?}");
            assert!(!leaves_die3d(m, DisplayMode::Insights), "{m:?}");
        }
        assert!(!leaves_die3d(DisplayMode::Die3d, DisplayMode::Die3d));
    }

    #[test]
    fn die3d_dwells_for_the_default_linger() {
        assert_eq!(linger_for(DisplayMode::Die3d, false), ROTATE_LINGER);
        assert_eq!(linger_for(DisplayMode::Die3d, true), ROTATE_LINGER);
    }

    #[test]
    fn key_3_enters_die3d_remembering_the_mode_and_leaves_to_it() {
        // Entering from Grid remembers Grid; pressing `3` again goes back.
        let (mode, prev) = die3d_toggle(DisplayMode::Grid, DisplayMode::Insights);
        assert_eq!((mode, prev), (DisplayMode::Die3d, DisplayMode::Grid));
        let (mode, prev) = die3d_toggle(mode, prev);
        assert_eq!((mode, prev), (DisplayMode::Grid, DisplayMode::Grid));
    }

    #[test]
    fn three_esc_and_v_leave_die3d_after_a_detour_through_another_view() {
        // Grid, `3` into Die 3D, `i` into the inference monitor (which saves
        // Die3d as the previous mode), Esc back into Die 3D. The previous
        // mode is now Die3d itself.
        let (mode, _) = die3d_toggle(DisplayMode::Grid, DisplayMode::Insights);
        assert_eq!(mode, DisplayMode::Die3d);
        // `i`: the handler saves the mode it leaves as the previous one.
        let (mode, prev) = (DisplayMode::InferenceMonitor, mode);
        // Esc: back to Die 3D; the previous mode stays Die3d.
        let mode = back_target(mode, prev);
        assert_eq!(mode, DisplayMode::Die3d);
        // `3`, Esc and `v` must each still leave, to Insights.
        let (m, p) = die3d_toggle(mode, prev);
        assert_eq!((m, p), (DisplayMode::Insights, DisplayMode::Insights), "3");
        assert_eq!(back_target(mode, prev), DisplayMode::Insights, "Esc");
        assert_eq!(next_display_mode(mode), DisplayMode::Insights, "v");
    }

    #[test]
    fn esc_goes_back_to_the_previous_mode_unless_that_is_the_mode_itself() {
        // The usual case: back to where the user came from.
        assert_eq!(
            back_target(DisplayMode::Die3d, DisplayMode::Grid),
            DisplayMode::Grid
        );
        assert_eq!(
            back_target(DisplayMode::Training, DisplayMode::Starfield),
            DisplayMode::Starfield
        );
        // A previous mode equal to the current one would go nowhere: every
        // entry-key view leaves to Insights then.
        for m in [
            DisplayMode::Die3d,
            DisplayMode::Training,
            DisplayMode::InferenceMonitor,
            DisplayMode::HivemindSweeper,
        ] {
            assert_eq!(back_target(m, m), DisplayMode::Insights, "{m:?}");
        }
    }

    #[test]
    fn a_terminal_resize_keeps_the_die3d_view_and_its_switches() {
        use crate::animation::die3d::Die3dKey;
        use crate::animation::Die3dView;
        use crate::backend::TelemetryBackend;
        let (c, r, reserved) = die3d_area(150, 43);
        assert_eq!((c, r, reserved), (150, 42, 1));
        let mut die3d = Some(Die3dView::with_reserved_rows(c, r, reserved));
        let view = die3d.as_mut().unwrap();
        view.handle_key(Die3dKey::ToggleBraille, 0.0);
        view.handle_key(Die3dKey::ToggleClouds, 0.0);
        let switches = view.switches();
        resize_die3d(&mut die3d, 120, 40);
        let view = die3d.as_ref().expect("the view survives a resize");
        assert_eq!(view.switches(), switches);
        // Drawn at the new size: once a Blackhole chip has been read (the
        // mock's third device), the view gives one line per row of its area,
        // the terminal less the status bar's row. 90 x 25 is below the full
        // layout, so this also shows the smaller layout follows a resize.
        let mut mock = crate::backend::mock::MockBackend::new(3);
        mock.init().expect("mock init");
        mock.update().expect("mock update");
        die3d.as_mut().unwrap().update(&mock, None, 0.0);
        assert_eq!(die3d.as_ref().unwrap().render(None, 0.0).len(), 39);
        resize_die3d(&mut die3d, 90, 25);
        assert_eq!(die3d.as_ref().unwrap().render(None, 0.1).len(), 24);
        // No view (Die 3D not open): nothing is made.
        let mut none: Option<Die3dView> = None;
        resize_die3d(&mut none, 120, 40);
        assert!(none.is_none());
    }

    /// The views the app makes take their background from the canvas setting.
    /// The view's own default is transparent, so a creation site that skips
    /// the helper leaves a view that shows the terminal's colour on an
    /// otherwise black screen.
    #[test]
    fn the_die3d_views_the_app_makes_follow_the_canvas_background() {
        let want = crate::ui::colors::canvas_transparent();
        assert_eq!(
            super::new_die3d_view(100, 30, 0).is_transparent(),
            want,
            "full view"
        );
        assert_eq!(
            super::new_inset_view(52, 16).is_transparent(),
            want,
            "inset"
        );
    }

    /// The full view follows the hardware for its cell style. The inset holds
    /// braille: half blocks halve its pixel width and a two-die board would no
    /// longer fit it.
    #[test]
    fn the_app_makes_the_full_view_auto_and_the_inset_braille() {
        use crate::animation::die3d::cellmode::CellMode;
        use crate::animation::die3d::cells::CellStyle;
        assert_eq!(
            super::new_die3d_view(100, 30, 0).cell_mode(),
            CellMode::Auto
        );
        let inset = super::new_inset_view(52, 16);
        assert_eq!(inset.cell_mode(), CellMode::Fixed(CellStyle::Braille));
    }

    /// The views the app makes carry the theme in force, so `/theme` reaches
    /// Die 3D. The theme is process-wide and other tests change it, so this
    /// reads it before and after and accepts either.
    #[test]
    fn the_die3d_views_the_app_makes_carry_the_current_theme() {
        use crate::ui::colors::current_theme;
        let before = current_theme();
        let (full, inset) = (
            super::new_die3d_view(100, 30, 0).theme(),
            super::new_inset_view(52, 16).theme(),
        );
        let after = current_theme();
        for (what, got) in [("full view", full), ("inset", inset)] {
            assert!(got == before || got == after, "{what}: {got:?}");
        }
    }

    #[test]
    fn die3d_keys_are_routed_only_while_in_the_mode() {
        use crate::animation::die3d::Die3dKey;
        for (c, want) in [
            (']', Die3dKey::NextBoard),
            ('[', Die3dKey::PrevBoard),
            (' ', Die3dKey::CutNow),
        ] {
            assert_eq!(die3d_key_for(DisplayMode::Die3d, c), Some(want), "{c}");
            // Out of the mode the same keys are not taken.
            for m in [
                DisplayMode::Insights,
                DisplayMode::Training,
                DisplayMode::Grid,
            ] {
                assert_eq!(die3d_key_for(m, c), None, "{c} in {m:?}");
            }
        }
        // In the mode, keys with no Die 3D meaning fall through. The letters
        // that used to be this view's keys are slash commands now, so they
        // reach the app's own meaning for them (or none).
        for c in [
            '3', 'v', 'q', 'l', 'b', 'h', 'm', 'c', 'C', 'B', 'T', 'X', 'L', 'W', 'H',
        ] {
            assert_eq!(die3d_key_for(DisplayMode::Die3d, c), None, "{c}");
        }
    }

    /// The `{` `}` key arm and `/arcade` both run `arcade_switch`. A switch
    /// lays the arcade out from the new rows,
    /// and updates it once, so the first frame after it shows the devices
    /// and services (review S1 and S4). Outside Arcade the keys change
    /// nothing.
    #[test]
    fn a_layout_switch_updates_the_new_arcade_before_it_is_drawn() {
        use super::{arcade_switch, ArcadeInput, ArcadeSwitch};
        use crate::animation::arcade_layout::ArcadeConfig;
        use crate::animation::arcade_presets::{preset, LayoutCycle};
        use crate::animation::bus_test_support::Fixed;
        use crate::animation::ArcadeVisualization;
        use crate::backend::TelemetryBackend;
        let b = Fixed::new(2);
        let mut cycle = LayoutCycle::new(&[], None);
        let mut config = ArcadeConfig::default();
        let mut a = ArcadeVisualization::with_config(120, 40, &config);
        a.initialize_from_devices(b.devices());
        a.initialize_topology(&b);
        for i in 0..3 {
            a.set_services(crate::workload::inference_server::mock::mock_services(
                100.0 + i as f32,
            ));
            a.update(&b);
        }
        let mut arcade = Some(a);
        let text = |a: &ArcadeVisualization| {
            a.render(&b)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Outside Arcade: no change.
        let none = arcade_switch(
            ArcadeInput::Key('}'),
            DisplayMode::Grid,
            ArcadeSwitch {
                arcade: &mut arcade,
                config: &mut config,
                cycle: &mut cycle,
            },
            &b,
        );
        assert_eq!(none, None);
        assert_eq!(cycle.current().name, "classic");
        // `}` in Arcade: now-serving, its rows, a real frame.
        let (msg, err) = arcade_switch(
            ArcadeInput::Key('}'),
            DisplayMode::Arcade,
            ArcadeSwitch {
                arcade: &mut arcade,
                config: &mut config,
                cycle: &mut cycle,
            },
            &b,
        )
        .expect("a layout key");
        assert!(
            !err && msg.starts_with("layout: now-serving (2/8)"),
            "{msg}"
        );
        let ns = preset("now-serving").unwrap();
        let a = arcade.as_ref().unwrap();
        assert_eq!(config.rows, ns.rows);
        assert_eq!(a.config().rows, ns.rows);
        let t = text(a);
        assert!(!t.contains("no Tenstorrent device found"), "{t}");
        assert!(!t.contains("0 of 0 models"), "{t}");
        // `/arcade layout classic` goes back.
        let (msg, err) = arcade_switch(
            ArcadeInput::Command("layout classic"),
            DisplayMode::Arcade,
            ArcadeSwitch {
                arcade: &mut arcade,
                config: &mut config,
                cycle: &mut cycle,
            },
            &b,
        )
        .unwrap();
        assert!(!err && msg.starts_with("layout: classic (1/8)"), "{msg}");
        assert_eq!(arcade.as_ref().unwrap().config().rows, cycle.current().rows);
    }

    /// The shared backdrop does not show inside the Insights kill dialog,
    /// which the view draws itself, nor to the right of a multi-line
    /// command-bar message, which is drawn after the backdrop (review S3).
    #[test]
    fn the_backdrop_stays_out_of_the_kill_dialog_and_the_command_bar() {
        use super::{render_command_bar, render_kill_dialog, KillConfirmState};
        use crate::animation::backdrop::{Backdrop, BackdropKind, BackdropSignals};
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let mut b = Backdrop::new(Some(BackdropKind::Clouds));
        for i in 0..40 {
            b.observe(&BackdropSignals {
                now_s: i as f64 / 4.0,
                pcie_bps: Some(4e9),
                load: Some(1.0),
                ..Default::default()
            });
        }
        let glyph = |c: &str| ["░", "▒", "▓"].contains(&c);
        let (w, h) = (100u16, 40u16);
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        let kc = KillConfirmState {
            pid: 42,
            name: "python".into(),
            device_idx: 0,
        };
        t.draw(|f| {
            let area = f.area();
            render_kill_dialog(f, area, &kc);
            b.layer_buffer(f.buffer_mut(), area);
        })
        .unwrap();
        let buf = t.backend().buffer().clone();
        // The dialog is 42x8, centred.
        let d = Rect::new((w - 42) / 2, (h - 8) / 2, 42, 8);
        let mut outside = 0;
        for y in 0..h {
            for x in 0..w {
                let inside = d.contains((x, y).into());
                let g = glyph(buf[(x, y)].symbol());
                assert!(
                    !(inside && g),
                    "a backdrop glyph at ({x},{y}) in the dialog"
                );
                outside += usize::from(g && !inside);
            }
        }
        assert!(outside > 0, "the backdrop draws around the dialog");
        // A three-line message over a laid backdrop.
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| {
            let area = f.area();
            b.layer_buffer(f.buffer_mut(), area);
            render_command_bar(f, "", Some(("one\ntwo lines\nthree", false)));
        })
        .unwrap();
        let buf = t.backend().buffer().clone();
        for y in h - 3..h {
            for x in 0..w {
                assert!(
                    !glyph(buf[(x, y)].symbol()),
                    "a backdrop glyph at ({x},{y}) in the command bar"
                );
            }
        }
    }

    /// A layout message belongs to the arcade: it goes when the arcade is
    /// left and after its lifetime; a global message stays; an error in its
    /// own view stays until the next command. The clock is a number, so no
    /// wall time is read.
    #[test]
    fn a_view_message_goes_with_its_view_and_its_lifetime() {
        use super::{
            arcade_switch, tidy_view_message, ArcadeInput, ArcadeSwitch, ViewMessage,
            VIEW_MESSAGE_SECS,
        };
        use crate::animation::arcade_layout::ArcadeConfig;
        use crate::animation::arcade_presets::LayoutCycle;
        use crate::animation::bus_test_support::Fixed;
        let b = Fixed::new(2);
        let mut cycle = LayoutCycle::new(&[], None);
        let mut config = ArcadeConfig::default();
        let mut arcade = None;
        let mut msg = arcade_switch(
            ArcadeInput::Key('}'),
            DisplayMode::Arcade,
            ArcadeSwitch {
                arcade: &mut arcade,
                config: &mut config,
                cycle: &mut cycle,
            },
            &b,
        );
        let mut tag = ViewMessage::tag(&msg, DisplayMode::Arcade, 10.0);
        // Still in the arcade, inside the lifetime: it stays.
        tidy_view_message(&mut msg, &mut tag, DisplayMode::Arcade, 11.0);
        assert!(msg.as_ref().unwrap().0.starts_with("layout: now-serving"));
        // Another view: it goes.
        tidy_view_message(&mut msg, &mut tag, DisplayMode::Grid, 11.0);
        assert_eq!(msg, None);
        // A global message (no tag) survives a view change.
        let mut global = Some(("rotation: on".to_string(), false));
        let mut none = None;
        tidy_view_message(&mut global, &mut none, DisplayMode::Grid, 99.0);
        assert!(global.is_some());
        // A tag left by an older message does not clear a newer global one.
        let mut stale = ViewMessage::tag(
            &Some(("backdrop (grid): sky".to_string(), false)),
            DisplayMode::Grid,
            0.0,
        );
        tidy_view_message(&mut global, &mut stale, DisplayMode::Arcade, 99.0);
        assert!(global.is_some() && stale.is_none());
        // The lifetime clears an informational message and keeps an error.
        let mut info = Some(("backdrop (grid): sky".to_string(), false));
        let mut t = ViewMessage::tag(&info, DisplayMode::Grid, 1.0);
        tidy_view_message(
            &mut info,
            &mut t,
            DisplayMode::Grid,
            1.0 + VIEW_MESSAGE_SECS - 0.1,
        );
        assert!(info.is_some());
        tidy_view_message(
            &mut info,
            &mut t,
            DisplayMode::Grid,
            1.0 + VIEW_MESSAGE_SECS,
        );
        assert_eq!(info, None);
        let mut err = Some((
            "/backdrop: expected off, scene, sky or clouds".to_string(),
            true,
        ));
        let mut t = ViewMessage::tag(&err, DisplayMode::Grid, 1.0);
        tidy_view_message(&mut err, &mut t, DisplayMode::Grid, 1000.0);
        assert!(err.is_some(), "an error stays in its view");
        tidy_view_message(&mut err, &mut t, DisplayMode::Starfield, 1000.0);
        assert_eq!(err, None, "and goes with it");
    }

    /// `}` and `{` step the arcade's layout in Arcade and do nothing in any
    /// other view.
    #[test]
    fn the_layout_keys_work_only_in_the_arcade() {
        use super::arcade_step_for;
        use crate::animation::arcade_presets::Step;
        assert_eq!(arcade_step_for(DisplayMode::Arcade, '}'), Some(Step::Next));
        assert_eq!(arcade_step_for(DisplayMode::Arcade, '{'), Some(Step::Prev));
        for c in ['[', ']', 'c', 'a', '(', ')'] {
            assert_eq!(arcade_step_for(DisplayMode::Arcade, c), None, "{c}");
        }
        for m in [
            DisplayMode::Insights,
            DisplayMode::Grid,
            DisplayMode::Starfield,
            DisplayMode::MemoryCastle,
            DisplayMode::MemoryFlow,
            DisplayMode::Defrag,
            DisplayMode::InferenceMonitor,
            DisplayMode::HivemindSweeper,
            DisplayMode::Training,
            DisplayMode::Die3d,
        ] {
            for c in ['{', '}'] {
                assert_eq!(arcade_step_for(m, c), None, "{c} in {m:?}");
            }
        }
    }

    #[test]
    fn the_arrows_pan_the_die3d_view_and_nothing_else() {
        use crate::animation::die3d::Die3dKey;
        use crossterm::event::KeyCode;
        for (code, want) in [
            (KeyCode::Left, Die3dKey::PanLeft),
            (KeyCode::Right, Die3dKey::PanRight),
            (KeyCode::Up, Die3dKey::PanUp),
            (KeyCode::Down, Die3dKey::PanDown),
        ] {
            assert_eq!(die3d_pan_for(DisplayMode::Die3d, code), Some(want));
            for m in [
                DisplayMode::Insights,
                DisplayMode::HivemindSweeper,
                DisplayMode::Grid,
            ] {
                assert_eq!(die3d_pan_for(m, code), None, "{code:?} in {m:?}");
            }
        }
        assert_eq!(die3d_pan_for(DisplayMode::Die3d, KeyCode::Enter), None);
        assert_eq!(die3d_pan_for(DisplayMode::Die3d, KeyCode::Char('j')), None);
    }

    #[test]
    fn training_is_excluded_from_the_v_cycle() {
        // Walk the whole `v` rotation; Training must never appear (it is
        // entered with `t` only, like InferenceMonitor and HivemindSweeper).
        let mut m = DisplayMode::Insights;
        for _ in 0..12 {
            m = next_display_mode(m);
            assert_ne!(m, DisplayMode::Training, "`v` must not cycle into Training");
        }
    }

    /// The whole point of `--rotate` is that it surfaces the views a
    /// passer-by would never press a key for, so "every view appears" is the
    /// requirement — not just the ones `v` already cycles.
    #[test]
    fn rotation_visits_every_view_including_the_hidden_ones() {
        // Grid is deliberately absent: it draws the same chip portraits as
        // Insights in a different layout, so rotating through both shows the
        // same data twice running. See `rotation_skips_grid`.
        let all = [
            DisplayMode::Insights,
            DisplayMode::Starfield,
            DisplayMode::MemoryCastle,
            DisplayMode::MemoryFlow,
            DisplayMode::Arcade,
            DisplayMode::Die3d,
            DisplayMode::Defrag,
            DisplayMode::InferenceMonitor,
            DisplayMode::HivemindSweeper,
            DisplayMode::Training,
        ];
        let mut m = DisplayMode::Insights;
        let mut seen = Vec::new();
        // Exactly one lap: `all.len()` advances must visit every view and
        // land back on the starting one, which is what proves it wraps
        // rather than stalling or running long.
        for _ in 0..all.len() {
            if !seen.contains(&m) {
                seen.push(m);
            }
            m = next_rotation_mode(m);
        }
        assert_eq!(
            seen.len(),
            all.len(),
            "a lap must visit each view exactly once, saw {seen:?}"
        );
        for want in all {
            assert!(
                seen.contains(&want),
                "{want:?} is never reached by the rotation"
            );
        }
        assert_eq!(m, DisplayMode::Insights, "the rotation must wrap around");
    }

    /// Training and the Inference Monitor are visited only while a workload
    /// exists. With neither, a lap visits every other view and never lands on
    /// them; with one, only that one comes back.
    #[test]
    fn the_rotation_skips_the_workload_views_unless_one_is_going() {
        use super::next_rotation_mode_for;
        let lap = |training: bool, inference: bool| -> Vec<DisplayMode> {
            // One lap: from Insights until the rotation comes back to it.
            let mut seen = vec![DisplayMode::Insights];
            let mut m = next_rotation_mode_for(DisplayMode::Insights, training, inference, true);
            while m != DisplayMode::Insights {
                seen.push(m);
                assert!(seen.len() <= ROTATION.len(), "a lap never ends: {seen:?}");
                m = next_rotation_mode_for(m, training, inference, true);
            }
            seen
        };
        let idle = lap(false, false);
        assert!(!idle.contains(&DisplayMode::Training), "{idle:?}");
        assert!(!idle.contains(&DisplayMode::InferenceMonitor), "{idle:?}");
        // Everything else still comes up exactly once.
        for want in [
            DisplayMode::Insights,
            DisplayMode::MemoryFlow,
            DisplayMode::Starfield,
            DisplayMode::MemoryCastle,
            DisplayMode::Arcade,
            DisplayMode::Die3d,
            DisplayMode::Defrag,
            DisplayMode::HivemindSweeper,
        ] {
            assert_eq!(idle.iter().filter(|&&m| m == want).count(), 1, "{want:?}");
        }
        let training_only = lap(true, false);
        assert!(training_only.contains(&DisplayMode::Training));
        assert!(!training_only.contains(&DisplayMode::InferenceMonitor));
        let inference_only = lap(false, true);
        assert!(inference_only.contains(&DisplayMode::InferenceMonitor));
        assert!(!inference_only.contains(&DisplayMode::Training));
        // With both going, the whole rotation is visited.
        assert_eq!(lap(true, true).len(), ROTATION.len());
    }

    /// The rotation learns about training from the background scan, and asks
    /// for that search only when it is going to use it.
    #[test]
    fn the_rotation_reads_training_from_the_scan_and_asks_for_the_search() {
        use super::{scan_wants_trainer, RotationActivity};
        use crate::cli::BackendType as B;
        use crate::workload::train::TrainProcess;
        let run = TrainProcess {
            pid: 1,
            binary: "nano_gpt".into(),
            config_path: Some("train.yaml".into()),
            start_time: None,
        };
        let mut a = RotationActivity::default();
        assert!(!a.training);
        a.note_trainer(&None);
        assert!(!a.training, "a scan that did not search says nothing");
        a.note_trainer(&Some(Some(run)));
        assert!(a.training, "a trainer was found");
        a.note_trainer(&None);
        assert!(a.training, "and a scan that did not search leaves it");
        a.note_trainer(&Some(None));
        assert!(!a.training, "a search that found none: the run ended");

        // Arcade asks on a real local box; the rotation asks on any real
        // backend (the Training view scans locally whatever the backend); a
        // mock backend never asks; nothing else asks.
        for (mode, rotating, backend, want) in [
            (DisplayMode::Arcade, false, B::Json, true),
            (DisplayMode::Arcade, false, B::Mock, false),
            (DisplayMode::Arcade, false, B::Remote, false),
            (DisplayMode::Insights, true, B::Json, true),
            (DisplayMode::Insights, true, B::Remote, true),
            (DisplayMode::Insights, true, B::Mock, false),
            (DisplayMode::Insights, false, B::Json, false),
            (DisplayMode::Training, false, B::Json, false),
        ] {
            assert_eq!(
                scan_wants_trainer(mode, rotating, backend),
                want,
                "{mode:?} rotating={rotating} {backend:?}"
            );
        }
    }

    /// Group D S1: an attached TUI with `--rotate` on a box with no trainer of
    /// its own. The local scan finds nothing, but the host's run is in the
    /// bus's world, so the probe taken from another view sends the rotation
    /// to Training. A run whose step reading went stale does not.
    #[test]
    fn the_rotation_visits_training_for_a_run_seen_on_the_bus() {
        use super::{next_rotation_mode_for, RotationActivity, ROTATION};
        use tt_toplike_bus::{
            EntityKey, HeaderKind, LocalView, Payload, Provenance, Record, Sample, Value, World,
        };
        const SEC: u64 = 1_000_000_000;
        let mut world = World::new();
        world.apply(&Record {
            seq: 1,
            t_mono_ns: 10 * SEC,
            t_wall_ms: 1_790_000_000_000,
            source: "test".into(),
            payload: Payload::Sample(Sample {
                entity: EntityKey::training_run("nano_gpt:4242@99"),
                signal: crate::bus::signals::TRAIN_STEP.into(),
                value: Value::U64(7),
                prov: Provenance::Measured,
            }),
        });
        let view = |now: u64| LocalView {
            seq: world.seq(),
            world: world.clone(),
            now_mono_ns: now,
            header_kind: HeaderKind::Live,
        };
        // The view before Training in the rotation.
        let before = ROTATION[ROTATION.len() - 2];
        assert_eq!(ROTATION[ROTATION.len() - 1], DisplayMode::Training);

        let mut a = RotationActivity::default();
        a.probe(before, &view(11 * SEC), || false);
        assert!(!a.training, "the local scan found nothing");
        assert_eq!(
            next_rotation_mode_for(before, a.wants_training(), a.inference, true),
            DisplayMode::Training,
            "the host's run earns Training a visit"
        );

        // The same world a minute later: the run's step reading is stale.
        a.probe(before, &view(71 * SEC), || false);
        assert_ne!(
            next_rotation_mode_for(before, a.wants_training(), a.inference, true),
            DisplayMode::Training
        );
    }

    /// A service that is `Down` is not something to look at: only a row that is
    /// compiling, loading, ready or in alarm earns the Inference Monitor a visit.
    #[test]
    fn a_down_service_is_not_an_active_inference_workload() {
        use super::inference_rows_active;
        use crate::workload::inference_server::mock::mock_services;
        use crate::workload::inference_server::Phase;
        let template = mock_services(0.0).remove(0);
        let with = |phases: &[Phase]| -> Vec<_> {
            phases
                .iter()
                .map(|&p| {
                    let mut s = template.clone();
                    s.phase = p;
                    s
                })
                .collect()
        };
        assert!(!inference_rows_active(&[]), "no service, nothing to see");
        assert!(
            !inference_rows_active(&with(&[Phase::Down])),
            "one down service"
        );
        assert!(!inference_rows_active(&with(&[Phase::Down, Phase::Down])));
        for live in [Phase::Compiling, Phase::Loading, Phase::Ready, Phase::Alarm] {
            assert!(inference_rows_active(&with(&[live])), "{live:?}");
            // One live service among dead ones is enough.
            assert!(
                inference_rows_active(&with(&[Phase::Down, live])),
                "{live:?}"
            );
        }
    }

    /// Landing positions never wedge: from the workload views themselves (a run
    /// that ended while it was on screen), from an unlisted view, and from the
    /// view just before a skipped one.
    #[test]
    fn skipping_never_leaves_the_rotation_on_a_view_or_stuck() {
        use super::{next_rotation_mode_for, rotation_visits};
        for m in [
            DisplayMode::Training,
            DisplayMode::InferenceMonitor,
            DisplayMode::Die3d,
            DisplayMode::Grid,
            DisplayMode::Defrag,
            DisplayMode::HivemindSweeper,
        ] {
            let next = next_rotation_mode_for(m, false, false, true);
            assert_ne!(next, m, "{m:?} must advance");
            assert!(
                rotation_visits(next, false, false, true),
                "{m:?} -> {next:?}"
            );
            assert!(
                ROTATION.contains(&next),
                "{m:?} -> {next:?} is in the rotation"
            );
        }
        // Every other view is always visited, whatever is going on.
        for &m in ROTATION {
            if !matches!(m, DisplayMode::Training | DisplayMode::InferenceMonitor) {
                assert!(rotation_visits(m, false, false, true), "{m:?}");
            }
        }
    }

    /// The rotation stops at Die 3D only when the box has a device it draws.
    /// On any other box it would show a hint line.
    #[test]
    fn the_rotation_visits_die3d_only_with_a_drawable_chip() {
        use super::next_rotation_mode_for;
        let lap = |die3d: bool| -> Vec<DisplayMode> {
            let mut seen = vec![DisplayMode::Insights];
            let mut m = next_rotation_mode_for(DisplayMode::Insights, true, true, die3d);
            while m != DisplayMode::Insights {
                seen.push(m);
                assert!(seen.len() <= ROTATION.len(), "a lap never ends: {seen:?}");
                m = next_rotation_mode_for(m, true, true, die3d);
            }
            seen
        };
        assert!(lap(true).contains(&DisplayMode::Die3d));
        assert!(!lap(false).contains(&DisplayMode::Die3d));
        // It follows the Arcade and precedes Defrag.
        assert_eq!(
            next_rotation_mode_for(DisplayMode::Arcade, true, true, true),
            DisplayMode::Die3d
        );
        assert_eq!(
            next_rotation_mode_for(DisplayMode::Arcade, true, true, false),
            DisplayMode::Defrag
        );
    }

    /// A view missing from `ROTATION` must restart the cycle, never wedge.
    #[test]
    fn rotation_never_gets_stuck_on_an_unlisted_view() {
        for m in [DisplayMode::Insights, DisplayMode::Training] {
            let next = next_rotation_mode(m);
            assert_ne!(next, m, "{m:?} must advance, not repeat");
        }
    }

    /// Grid is an alternate layout of the chip portraits Insights already
    /// draws, not a view of its own — rotating through both would show the
    /// same data twice running. `next_display_mode` takes the same position,
    /// treating `Insights | Grid` as a single stop in the `v` cycle.
    #[test]
    fn rotation_skips_grid() {
        let mut m = DisplayMode::Insights;
        for _ in 0..ROTATION.len() * 2 {
            m = next_rotation_mode(m);
            assert_ne!(
                m,
                DisplayMode::Grid,
                "Grid re-shows Insights' data and must stay out of the rotation"
            );
        }

        // Someone who pressed `g` and then started the rotation must still
        // move on rather than wedging on an unlisted view.
        let next = next_rotation_mode(DisplayMode::Grid);
        assert_ne!(next, DisplayMode::Grid, "a rotation from Grid must advance");
        assert!(
            ROTATION.contains(&next),
            "leaving Grid must land inside the rotation, got {next:?}"
        );
    }

    #[test]
    fn linger_is_longer_for_arcade_and_shorter_for_idle_workload_views() {
        use super::{ROTATE_LINGER, ROTATE_LINGER_ARCADE, ROTATE_LINGER_IDLE};

        // Arcade stacks three visualizations, so it earns the long dwell —
        // and does so whether or not any workload is running.
        for active in [true, false] {
            assert_eq!(
                linger_for(DisplayMode::Arcade, active),
                ROTATE_LINGER_ARCADE
            );
        }

        // The two workload views are the only ones that can be empty.
        for m in [DisplayMode::Training, DisplayMode::InferenceMonitor] {
            assert_eq!(
                linger_for(m, false),
                ROTATE_LINGER_IDLE,
                "{m:?} with nothing to show must get the short glance"
            );
            assert_eq!(
                linger_for(m, true),
                ROTATE_LINGER,
                "{m:?} with live activity must get the full dwell"
            );
        }

        // Everything else draws live telemetry and is never empty, so the
        // activity flag must not shorten it.
        for m in [
            DisplayMode::Insights,
            DisplayMode::Grid,
            DisplayMode::Starfield,
            DisplayMode::MemoryCastle,
            DisplayMode::MemoryFlow,
            DisplayMode::Defrag,
            DisplayMode::HivemindSweeper,
        ] {
            for active in [true, false] {
                assert_eq!(
                    linger_for(m, active),
                    ROTATE_LINGER,
                    "{m:?} must always get the full dwell"
                );
            }
        }

        // The ordering is the actual requirement; pin it so retuning the
        // constants can't silently invert them.
        assert!(ROTATE_LINGER_IDLE < ROTATE_LINGER);
        assert!(ROTATE_LINGER < ROTATE_LINGER_ARCADE);
    }

    /// Every `--mode` value must launch the view it names. A missing arm is a
    /// compile error, but a wrong one — pointing Training at Arcade, say —
    /// compiles fine and only surfaces as the wrong screen at launch.
    #[test]
    fn every_cli_mode_launches_its_own_view() {
        use crate::cli::VisualizationMode as V;
        let pairs = [
            (V::Normal, DisplayMode::Insights),
            (V::Starfield, DisplayMode::Starfield),
            (V::Castle, DisplayMode::MemoryCastle),
            (V::Flow, DisplayMode::MemoryFlow),
            (V::Arcade, DisplayMode::Arcade),
            (V::Hivemind, DisplayMode::HivemindSweeper),
            (V::Training, DisplayMode::Training),
            (V::Die3d, DisplayMode::Die3d),
            (V::Saga, DisplayMode::Saga),
        ];
        for (cli_mode, want) in pairs {
            assert_eq!(
                display_mode_for(cli_mode),
                want,
                "--mode {cli_mode:?} launched the wrong view"
            );
        }
        // Distinct inputs must stay distinct outputs, so a copy-paste slip
        // that maps two modes to one view can't pass the pairs above.
        // Compared pairwise rather than via a set: `DisplayMode` is
        // deliberately only `PartialEq`, and widening a production derive to
        // suit a test is the wrong trade.
        for (i, (a, _)) in pairs.iter().enumerate() {
            for (b, _) in pairs.iter().skip(i + 1) {
                assert_ne!(
                    display_mode_for(*a),
                    display_mode_for(*b),
                    "--mode {a:?} and --mode {b:?} launch the same view"
                );
            }
        }
    }
}

/// Tests for `pcie_row_parts` — the pure width-budget decision behind the
/// Insights sidebar's PCIe row(s). Fixes a real overflow: the previous
/// single-row layout truncated mid-number once both link geometry and live
/// bandwidth were populated (which the companion hybrid-backend fix in this
/// same change makes the common case, not a rare one).
#[cfg(test)]
mod pcie_row_parts_tests {
    use super::pcie_row_parts;
    use crate::backend::pcie_counters::PcieBandwidth;
    use unicode_width::UnicodeWidthStr;

    /// Full-mode sidebar content width; the label column reserves 8 of it.
    const CONTENT_W: usize = 30;
    const LABEL_W: usize = 8;

    #[test]
    fn neither_present_yields_no_rows() {
        assert_eq!(pcie_row_parts(None, None), Vec::new());
    }

    #[test]
    fn link_only_stays_on_one_labeled_row() {
        let rows = pcie_row_parts(Some("Gen4 x4".to_string()), None);
        assert_eq!(rows, vec![(false, "Gen4 x4".to_string(), false)]);
    }

    #[test]
    fn bandwidth_only_stays_on_one_labeled_row() {
        let bw = PcieBandwidth {
            rx_bytes_per_sec: 590.0,
            tx_bytes_per_sec: 1400.0,
        };
        let rows = pcie_row_parts(None, Some(bw));
        assert_eq!(rows.len(), 1);
        let (continuation, content, is_bandwidth) = &rows[0];
        assert!(!continuation);
        assert!(is_bandwidth);
        // "1.40 kB/s" (2 decimals), not "1.4 kB/s" — the fix-round-2
        // `format_bandwidth` tries the highest precision that still fits
        // its 4-char mantissa budget, and "1.40" (4 chars) fits, so it's
        // preferred over the coarser "1.4". Still well under this row's
        // budget either way.
        assert_eq!(content, " ▼590 B/s ▲1.40 kB/s");
    }

    #[test]
    fn both_present_split_into_link_row_and_continuation_row() {
        let bw = PcieBandwidth {
            rx_bytes_per_sec: 1_230_000_000.0,
            tx_bytes_per_sec: 1_230_000_000.0,
        };
        let rows = pcie_row_parts(Some("Gen4 x16".to_string()), Some(bw));
        assert_eq!(
            rows,
            vec![
                (false, "Gen4 x16".to_string(), false),
                (true, "▼1.23 GB/s ▲1.23 GB/s".to_string(), true),
            ],
            "both present must split: link on the labeled row, bandwidth on \
             an indented continuation row — sharing one row overflows (see \
             pcie_row_parts_worst_case_fits_budget)"
        );
    }

    /// The regression this whole fix is about: at Task 8's original single-row
    /// width, link geometry + bandwidth silently overflowed the 30-col
    /// sidebar and got clipped mid-number. This uses a *true* worst case —
    /// 99.5 GB/s in both directions — rather than the earlier round's
    /// 1.23 GB/s fixture, which happened to format to the same length as a
    /// small value and so never exercised the >= 10 GB/s / 2-integer-digit
    /// growth that `format_bandwidth`'s rounding-boundary fix (see
    /// `pcie_counters::format_bandwidth_new_tier_boundary_pins`) targets.
    /// Verify the two-row split actually fits — every row's rendered width
    /// (label/indent + content) must be <= the 30-col content budget.
    #[test]
    fn pcie_row_parts_worst_case_fits_budget() {
        let bw = PcieBandwidth {
            rx_bytes_per_sec: 99_500_000_000.0,
            tx_bytes_per_sec: 99_500_000_000.0,
        };
        let rows = pcie_row_parts(Some("Gen4 x16".to_string()), Some(bw));
        assert_eq!(rows.len(), 2, "worst case must produce the two-row split");
        for (continuation, content, _) in &rows {
            // Every row — labeled ("PCIe    ") or continuation (8 spaces) —
            // reserves the same 8-col prefix before its content.
            let total_w = LABEL_W + UnicodeWidthStr::width(content.as_str());
            assert!(
                total_w <= CONTENT_W,
                "row {:?} (continuation={continuation}) is {total_w} display \
                 cols, over the {CONTENT_W}-col sidebar budget",
                content
            );
        }
        // The continuation row's content is "▼<=9 chars> ▲<=9 chars>" —
        // format_bandwidth guarantees each mantissa+unit is <= 9 chars (see
        // its doc comment), so the combined worst case is
        // 1 + 9 + 1 + 1 + 9 = 21 cols, not the 22 an earlier draft of this
        // comment estimated. 8 (indent) + 21 = 29 <= 30: one column of
        // margin, not an exact fit.
        let (_, bw_content, _) = &rows[1];
        assert!(
            UnicodeWidthStr::width(bw_content.as_str()) <= 21,
            "bandwidth continuation content {:?} exceeds the proven 21-col budget",
            bw_content
        );
    }
}

/// Cross-platform tests for the default (Insights) screen fallback.
///
/// Unlike the Linux-gated `tests` module above, these run on every platform —
/// they guard the behaviour that matters off-Linux (e.g. `--host` on macOS).
#[cfg(test)]
mod inference_roster_tests {
    use super::inference_roster_lines;
    use crate::workload::inference_server::{Phase, Readiness, ServiceState};

    fn svc(key: &str, label: &str, phase: Phase) -> ServiceState {
        ServiceState {
            key: key.into(),
            label: label.into(),
            phase,
            cpu_pct: 0.0,
            rss_bytes: 0,
            rss_delta: 0,
            kernel_count: 0,
            kernel_delta: 0,
            loaded_count: 0,
            loaded_delta: 0,
            safetensors_fds: 0,
            readiness: Readiness::Down,
            top_proc: None,
            last_log: None,
            progress: None,
            flat_ticks: 0,
            serving: None,
            media: None,
            port: None,
            chips: Vec::new(),
        }
    }

    fn text(line: &ratatui::text::Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn roster_rows_show_port_and_chips() {
        let mut a = svc("a", "Model-A", Phase::Ready);
        a.port = Some(8000);
        a.chips = vec![0, 1];
        let mut b = svc("b", "Model-B", Phase::Loading);
        b.port = Some(8002);
        b.chips = vec![2];
        let lines = inference_roster_lines(&[a, b], 80);
        assert!(
            text(&lines[1]).contains(":8000 · chips 0,1"),
            "{}",
            text(&lines[1])
        );
        assert!(
            text(&lines[2]).contains(":8002 · chip 2"),
            "{}",
            text(&lines[2])
        );
    }

    /// No roster line may be wider than the terminal at any width: a line
    /// that is would be clipped by ratatui, silently losing the placement or
    /// stat it exists to show. A row that cannot fit is skipped instead.
    #[test]
    fn roster_lines_never_exceed_the_width() {
        let mut a = svc("a", "Model-With-A-Long-Name", Phase::Ready);
        a.port = Some(8000);
        a.chips = vec![0, 1, 2, 3];
        a.serving = Some(serving_zero());
        let mut b = svc("b", "B", Phase::Loading);
        b.port = Some(8002);
        b.chips = vec![4];
        b.progress = Some(0.5);
        let c = svc("c", "Third-Model", Phase::Down);
        for width in 0..=120 {
            for l in inference_roster_lines(&[a.clone(), b.clone(), c.clone()], width) {
                assert!(
                    l.width() <= width,
                    "width {width}: {:?} is {} wide",
                    text(&l),
                    l.width()
                );
            }
        }
        // Below the narrowest useful width there is no roster at all.
        assert!(inference_roster_lines(&[a.clone(), b.clone()], 14).is_empty());
        // Just above it, every row has a label of at least four characters.
        let rows = inference_roster_lines(&[a, b], 15);
        assert!(rows.len() >= 2, "{rows:?}");
    }

    #[test]
    fn roster_drops_placement_before_squeezing_the_label() {
        let mut a = svc("a", "Model-A", Phase::Ready);
        a.port = Some(8000);
        a.chips = vec![0, 1, 2, 3];
        let lines = inference_roster_lines(&[a, svc("b", "B", Phase::Down)], 24);
        assert!(!text(&lines[1]).contains("chips"), "{}", text(&lines[1]));
        assert!(text(&lines[1]).contains("Model-A"));
    }

    #[test]
    fn single_service_gets_a_placement_line() {
        use super::inference_single_service_line;
        let mut a = svc("a", "Model-A", Phase::Ready);
        assert!(inference_single_service_line(&[a.clone()], 80).is_empty());
        a.port = Some(8000);
        a.chips = vec![0, 1];
        let l = inference_single_service_line(&[a.clone()], 80);
        assert_eq!(text(&l[0]), "Model-A  :8000 · chips 0,1");
        // Two services use the roster, not this line.
        assert!(inference_single_service_line(&[a.clone(), a], 80).is_empty());
    }

    /// The line must never be wider than the terminal: a width that cannot
    /// hold four label characters plus the placement gets no line at all,
    /// rather than a line the terminal clips.
    #[test]
    fn single_service_line_never_exceeds_the_width() {
        use super::inference_single_service_line;
        let mut a = svc("a", "Model-With-A-Long-Name", Phase::Ready);
        a.port = Some(8000);
        a.chips = vec![0, 1];
        for width in 0..=60 {
            for l in inference_single_service_line(&[a.clone()], width) {
                assert!(
                    l.width() <= width,
                    "width {width}: {:?} is {} wide",
                    text(&l),
                    l.width()
                );
            }
        }
        // 12 columns cannot hold ":8000 · chips 0,1" (17) and a label.
        assert!(inference_single_service_line(&[a.clone()], 12).is_empty());
        // 17 + 2 + 4 = 23 is the narrowest that fits.
        assert!(inference_single_service_line(&[a.clone()], 22).is_empty());
        assert_eq!(inference_single_service_line(&[a], 23).len(), 1);
    }

    #[test]
    fn roster_empty_for_zero_or_one_service() {
        assert!(inference_roster_lines(&[], 80).is_empty());
        assert!(inference_roster_lines(&[svc("a", "A", Phase::Ready)], 80).is_empty());
    }

    #[test]
    fn roster_lists_all_with_header_and_marks_the_featured_one() {
        let rows = vec![
            svc("a", "Model-A", Phase::Ready),   // serving
            svc("b", "Model-B", Phase::Loading), // loading — featured (loading wins)
            svc("c", "Model-C", Phase::Ready),
            svc("d", "Model-D", Phase::Down),
        ];
        let lines = inference_roster_lines(&rows, 80);
        assert_eq!(lines.len(), 5, "header + 4 service rows");
        assert!(
            text(&lines[0]).contains("inference services (4)"),
            "header: {}",
            text(&lines[0])
        );
        let featured: Vec<usize> = (1..5).filter(|&i| text(&lines[i]).contains('▸')).collect();
        assert_eq!(featured.len(), 1, "exactly one featured row");
        assert!(
            text(&lines[featured[0]]).contains("Model-B"),
            "the loading model is featured"
        );
    }

    #[test]
    fn roster_caps_and_notes_hidden_count() {
        let rows: Vec<ServiceState> = (0..12)
            .map(|i| svc(&format!("k{i}"), &format!("M{i}"), Phase::Ready))
            .collect();
        let lines = inference_roster_lines(&rows, 80);
        assert_eq!(lines.len(), 1 + 8, "header + capped 8 rows");
        assert!(
            text(&lines[0]).contains("+4 more"),
            "header notes the hidden services: {}",
            text(&lines[0])
        );
    }

    #[test]
    fn roster_stat_is_gen_in_flight_for_media_tok_s_for_vllm() {
        use crate::workload::inference_server::metrics::{MediaStats, ServingStats};

        // A vLLM service reports tok/s + running; a media service reports the
        // in-flight/done generations (never tok/s, which is meaningless for it).
        let mut vllm = svc("v", "Qwen3-32B", Phase::Ready);
        vllm.serving = Some(ServingStats {
            generation_tps: 842.0,
            requests_running: 3,
            ..serving_zero()
        });
        let mut media = svc("m", "SkyReels-V2-I2V", Phase::Ready);
        media.media = Some(MediaStats {
            jobs_in_progress: 2,
            counters: crate::workload::inference_server::MediaCounters {
                requests_total: 43,
                ..Default::default()
            },
            ..media_zero()
        });

        let lines = inference_roster_lines(&[vllm, media], 100);
        let joined: String = lines.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("842 tok/s · 3 run"), "vLLM row: {joined}");
        assert!(
            joined.contains("2 in flight · 43 done"),
            "media row: {joined}"
        );
        assert!(
            !joined.contains("tok/s · 43") && !joined.contains("SkyReels-V2-I2V  842"),
            "media row must not borrow the vLLM tok/s formatting"
        );
    }

    /// All-zero `ServingStats` so a test overrides only the fields it cares about.
    fn serving_zero() -> crate::workload::inference_server::metrics::ServingStats {
        crate::workload::inference_server::metrics::ServingStats {
            generation_tps: 0.0,
            prompt_tps: 0.0,
            requests_running: 0,
            requests_waiting: 0,
            kv_cache_usage: 0.0,
            ttft_avg_s: 0.0,
            queue_avg_s: 0.0,
            prefill_avg_s: 0.0,
            decode_avg_s: 0.0,
            tpot_avg_s: 0.0,
            completed_delta: 0,
            errored_delta: 0,
            prefix_hit_rate: 0.0,
            preemptions_delta: 0,
            counters: Default::default(),
        }
    }

    /// All-zero `MediaStats` so a test overrides only the fields it cares about.
    fn media_zero() -> crate::workload::inference_server::metrics::MediaStats {
        crate::workload::inference_server::metrics::MediaStats {
            generations_per_min: 0.0,
            jobs_in_progress: 0,
            completed_delta: 0,
            errored_delta: 0,
            duration_avg_s: 0.0,
            post_avg_s: 0.0,
            pre_avg_s: 0.0,
            inference_avg_s: 0.0,
            warmup_avg_s: 0.0,
            counters: Default::default(),
        }
    }
}

/// Tests for the `--remote` "LOCAL, not streamed" honesty note (see
/// `remote_local_fallback_note`) — cross-platform since the helper is pure.
#[cfg(test)]
mod remote_fallback_note_tests {
    use super::remote_local_fallback_note;
    use crate::cli::BackendType;

    #[test]
    fn remote_fallback_note_only_for_remote_without_data() {
        assert_eq!(
            remote_local_fallback_note(BackendType::Remote, false),
            Some("LOCAL — remote not streamed")
        );
        assert_eq!(remote_local_fallback_note(BackendType::Remote, true), None); // remote data present
        assert_eq!(remote_local_fallback_note(BackendType::Json, false), None); // local backend, no note
    }
}

/// Tests for the pure `RemoteProc`/`RemoteInference` -> local-type mapper
/// helpers that back the `--remote` process panel and `[i]` view (see the
/// call sites in the main loop).
#[cfg(all(test, feature = "remote"))]
mod remote_mapper_tests {
    use super::{phase_from_str, remote_inference_to_service_state, remote_proc_to_row};
    use crate::backend::{RemoteInference, RemoteProc, RemoteServing};
    use crate::workload::inference_server::{Phase, Readiness};

    #[test]
    fn phase_from_str_maps_every_known_wire_value() {
        assert_eq!(phase_from_str("down"), Phase::Down);
        assert_eq!(phase_from_str("compiling"), Phase::Compiling);
        assert_eq!(phase_from_str("loading"), Phase::Loading);
        assert_eq!(phase_from_str("ready"), Phase::Ready);
        assert_eq!(phase_from_str("alarm"), Phase::Alarm);
    }

    #[test]
    fn phase_from_str_unknown_reads_as_down() {
        // A future schema's new phase name, or a corrupt frame, must degrade
        // to the safest "nothing happening" reading rather than panic/guess.
        assert_eq!(phase_from_str("quiescent"), Phase::Down);
        assert_eq!(phase_from_str(""), Phase::Down);
        assert_eq!(phase_from_str("READY"), Phase::Down); // case-sensitive by wire contract
    }

    #[test]
    fn remote_proc_to_row_maps_fields_and_never_synthesizes_tt_info() {
        let rp = RemoteProc {
            pid: 4242,
            name: "tt-inference-server".to_string(),
            cmd: "/usr/bin/tt-inference-server --port 8080".to_string(),
            uses_tt: true,
            cpu_pct: 87.5,
            mem_bytes: 12_884_901_888,
        };
        let row = remote_proc_to_row(&rp);
        assert_eq!(row.pid, 4242);
        assert_eq!(row.name, "tt-inference-server");
        assert_eq!(row.cpu_pct, 87.5);
        assert_eq!(row.mem_bytes, 12_884_901_888);
        // Deliberately not carried: the remote wire shape has no detailed
        // TtProcInfo (device indices / hugepages), and no inference-runtime
        // classification.
        assert!(row.tt.is_none());
        assert!(row.inference.is_none());
        assert!(!row.active);
    }

    #[test]
    fn remote_inference_to_service_state_maps_ready_with_serving() {
        let serving = RemoteServing {
            generation_tps: 842.0,
            prompt_tps: 20.0,
            requests_running: 1,
            requests_waiting: 2,
            kv_cache_usage: 0.04,
            ttft_avg_s: 0.18,
            queue_avg_s: 0.01,
            prefill_avg_s: 1.0,
            decode_avg_s: 3.0,
            tpot_avg_s: 0.02,
            completed_delta: 2,
            errored_delta: 0,
            prefix_hit_rate: 0.75,
            preemptions_delta: 1,
        };
        let ri = RemoteInference {
            key: "vllm-llama3-70b".to_string(),
            label: "Llama-3 70B (vLLM)".to_string(),
            phase: "ready".to_string(),
            progress: Some(1.0),
            serving: Some(serving),
            media: None,
            port: None,
            chips: Vec::new(),
        };
        let state = remote_inference_to_service_state(&ri);
        assert_eq!(state.key, "vllm-llama3-70b");
        assert_eq!(state.label, "Llama-3 70B (vLLM)");
        assert_eq!(state.phase, Phase::Ready);
        assert_eq!(state.progress, Some(1.0));
        assert_eq!(state.readiness, Readiness::Ready { runner: None });
        // No remote equivalent for these locally-derived probe internals.
        assert_eq!(state.cpu_pct, 0.0);
        assert_eq!(state.rss_bytes, 0);
        assert_eq!(state.kernel_count, 0);
        assert_eq!(state.flat_ticks, 0);
        assert!(state.top_proc.is_none());
        let stats = state.serving.expect("serving should map through");
        assert_eq!(stats.generation_tps, 842.0);
        assert_eq!(stats.prompt_tps, 20.0);
        assert_eq!(stats.requests_running, 1);
        assert_eq!(stats.requests_waiting, 2);
        assert_eq!(stats.kv_cache_usage, 0.04);
        assert_eq!(stats.ttft_avg_s, 0.18);
        assert_eq!(stats.queue_avg_s, 0.01);
        assert_eq!(stats.prefill_avg_s, 1.0);
        assert_eq!(stats.decode_avg_s, 3.0);
        assert_eq!(stats.tpot_avg_s, 0.02);
        assert_eq!(stats.completed_delta, 2);
        assert_eq!(stats.errored_delta, 0);
        assert_eq!(stats.prefix_hit_rate, 0.75);
        assert_eq!(stats.preemptions_delta, 1);
        // No remote equivalent for the raw vLLM counters (deltas are computed
        // locally only) — always the zeroed default.
        assert_eq!(stats.counters, Default::default());
    }

    #[test]
    fn remote_inference_to_service_state_maps_down_and_loading_readiness() {
        let down = RemoteInference {
            key: "k".into(),
            label: "L".into(),
            phase: "down".into(),
            progress: None,
            serving: None,
            media: None,
            port: None,
            chips: Vec::new(),
        };
        let state = remote_inference_to_service_state(&down);
        assert_eq!(state.phase, Phase::Down);
        assert_eq!(state.readiness, Readiness::Down);
        assert!(state.serving.is_none());
        assert!(state.progress.is_none());

        let loading = RemoteInference {
            key: "k".into(),
            label: "L".into(),
            phase: "loading".into(),
            progress: Some(0.4),
            serving: None,
            media: None,
            port: None,
            chips: Vec::new(),
        };
        let state = remote_inference_to_service_state(&loading);
        assert_eq!(state.phase, Phase::Loading);
        assert_eq!(state.readiness, Readiness::NotReady);
        assert_eq!(state.progress, Some(0.4));
    }

    #[test]
    fn remote_inference_to_service_state_unknown_phase_reads_as_down() {
        let ri = RemoteInference {
            key: "k".into(),
            label: "L".into(),
            phase: "totally-unknown".into(),
            progress: None,
            serving: None,
            media: None,
            port: None,
            chips: Vec::new(),
        };
        let state = remote_inference_to_service_state(&ri);
        assert_eq!(state.phase, Phase::Down);
        assert_eq!(state.readiness, Readiness::Down);
    }

    #[test]
    fn remote_media_maps_through_with_completed_total_for_done_count() {
        // Regression (PR #21 review): a remote media workload must NOT read
        // "0 done". `completed_total` crosses the wire and is restored into
        // `counters.requests_total` (the field the roster/panel show as "done").
        let ri = RemoteInference {
            key: "sky".into(),
            label: "SkyReels-V2-I2V".into(),
            phase: "ready".into(),
            progress: None,
            serving: None,
            media: Some(crate::backend::RemoteMedia {
                generations_per_min: 2.1,
                jobs_in_progress: 2,
                completed_total: 43,
                errored_total: 2,
                completed_delta: 1,
                errored_delta: 0,
                duration_avg_s: 612.0,
                post_avg_s: 0.32,
                pre_avg_s: 0.0,
                inference_avg_s: 0.0,
                warmup_avg_s: 0.0,
            }),
            port: None,
            chips: Vec::new(),
        };
        let state = remote_inference_to_service_state(&ri);
        assert!(state.serving.is_none());
        let m = state.media.expect("media maps through");
        assert_eq!(m.jobs_in_progress, 2);
        assert_eq!(
            m.counters.requests_total, 43,
            "completed_total restored into counters → roster shows '43 done', not 0"
        );
        assert_eq!(
            m.counters.errored_total, 2,
            "errored_total restored into counters → media panel shows 'errors 2', not 0"
        );
    }
}

#[cfg(test)]
mod host_default_screen_tests {
    use super::render_grid_mode;
    use crate::backend::host::HostBackend;
    use crate::backend::TelemetryBackend;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// Regression: the default Insights screen used to render nothing off-Linux
    /// (the `render_insights_no_procfs` stub was a no-op), so `--host` on macOS
    /// showed a blank screen. The fallback now paints the chip-portrait grid;
    /// assert it produces a non-empty buffer with the host device's telemetry.
    #[test]
    fn default_screen_paints_host_device() {
        let mut backend = HostBackend::new();
        backend.init().expect("host init");
        backend.update().expect("host update");

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("test terminal");
        terminal
            .draw(|f| render_grid_mode(f, &backend))
            .expect("draw");

        let painted: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();

        let glyphs = painted.chars().filter(|c| !c.is_whitespace()).count();
        assert!(
            glyphs > 20,
            "host default screen must not be blank (only {glyphs} non-space glyphs)"
        );
    }

    /// The Training `l` overlay must document every glyph the view's own
    /// bottom legend row lists (`train_view::legend_channels`), every row of
    /// the step band, and nothing the view no longer draws. The old overlay
    /// described a transformer node grid with forward and gradient sweeps that
    /// had been replaced by the starfield, and the test that was meant to guard
    /// it only checked the overlay against its own previous wording.
    #[test]
    fn train_legend_documents_every_glyph_the_view_draws() {
        use super::{colors, train_legend_lines};

        let lines = train_legend_lines(
            colors::rgb(80, 80, 80),
            colors::rgb(0, 0, 0),
            colors::rgb(120, 120, 120),
        );
        let all: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let lower = all.to_lowercase();

        // 1. Every glyph in the view's own legend row is explained here.
        for (glyph, label, _) in crate::animation::train_view::legend_channels(colors::rgb(1, 2, 3))
        {
            assert!(
                all.contains(glyph),
                "overlay never shows {glyph:?} ({label}), which the view's legend row lists:\n{all}"
            );
        }
        // 2. The band's own vocabulary: star glyph, median horizon, the three
        //    kinds of row and the two lines under them.
        for needle in [
            "⠂",
            "┈",
            "star height",
            "median",
            "(from bar)",
            "chipn",
            "tdp",
            "aiclk",
            "pcie",
            "host",
            "compute-bound",
            "host-bound",
            "compiling",
            "per 100 logs",
            "mountains",
            "aurora",
            "checkpoint",
        ] {
            assert!(
                lower.contains(needle),
                "legend is missing {needle:?}:\n{all}"
            );
        }
        // 3. Nothing the view no longer draws.
        for gone in [
            "forward pass",
            "gradients",
            "attention head",
            "transformer block",
        ] {
            assert!(
                !lower.contains(gone),
                "legend still describes {gone:?}:\n{all}"
            );
        }
    }

    /// Plain text of an overlay, one string per line, border prefix included.
    fn overlay_text(panel: super::OverlayPanel, mode: super::DisplayMode) -> String {
        super::overlay_lines(panel, mode, 80)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The `l` and `!` text must say what each view draws now. Each check ties
    /// the text to the thing it describes (the real formatter or glyph
    /// constant) where one exists, so a rename in the view breaks the test
    /// instead of leaving the text behind.
    #[test]
    fn legend_and_explain_text_names_what_the_views_draw() {
        use super::{DisplayMode as M, OverlayPanel as P};

        // Training: the step band, and nothing from the removed node grid.
        let explain = overlay_text(P::Explain, M::Training);
        for needle in ["STEP ANATOMY", "(from bar)", "verdict", "convergence strip"] {
            assert!(
                explain.contains(needle),
                "Training ! lacks {needle:?}:\n{explain}"
            );
        }
        for gone in ["transformer block", "attention head", "gradients flow"] {
            assert!(
                !explain.contains(gone),
                "Training ! still says {gone:?}:\n{explain}"
            );
        }

        // Inference: the port and chips text, in the form the view prints it.
        let placement = crate::workload::inference_server::placement_text(Some(8000), &[0, 1]);
        for panel in [P::Legend, P::Explain] {
            let text = overlay_text(panel, M::InferenceMonitor).to_lowercase();
            for needle in ["roster", "chips", "port"] {
                assert!(
                    text.contains(needle),
                    "Inference {panel:?} does not mention {needle:?}:\n{text}"
                );
            }
        }
        let legend = overlay_text(P::Legend, M::InferenceMonitor);
        assert!(
            legend.contains(&placement),
            "Inference legend does not show {placement:?}:\n{legend}"
        );

        // HivemindSweeper: the reset row glyph the feed actually prefixes.
        let glyph = crate::ui::tui::hivemind_view::RESET_GLYPH;
        for panel in [P::Legend, P::Explain] {
            let text = overlay_text(panel, M::HivemindSweeper);
            assert!(
                text.contains(glyph),
                "Hivemind {panel:?} lacks {glyph:?}:\n{text}"
            );
        }

        // Inference: every atmosphere scene the view can show, by name, plus the
        // effects that carry a signal.
        {
            use crate::animation::atmosphere::Scene;
            let text = overlay_text(P::Legend, M::InferenceMonitor).to_lowercase();
            for scene in Scene::ALL {
                assert!(scene.name().len() >= 4, "{scene:?} needs a real name");
                assert!(
                    text.contains(scene.name()),
                    "Inference legend lacks the {} scene:\n{text}",
                    scene.name()
                );
            }
            let explain = overlay_text(P::Explain, M::InferenceMonitor).to_lowercase();
            for needle in ["comet", "tide", "aurora", "forge", "storm", "kv cache"] {
                assert!(
                    explain.contains(needle),
                    "Inference ! lacks {needle:?}:\n{explain}"
                );
            }
        }

        // Arcade: the activity lanes, their tags, key hints and tints.
        for panel in [P::Legend, P::Explain] {
            let text = overlay_text(panel, M::Arcade);
            for needle in ["TRAIN", "LOAD", "SERVE", "[t]", "[i]"] {
                assert!(
                    text.contains(needle),
                    "Arcade {panel:?} lacks {needle:?}:\n{text}"
                );
            }
        }
        // The legend tags are the ones the lane renderer draws.
        let legend = overlay_text(P::Legend, M::Arcade);
        for (_, word) in [
            ("▶", "TRAIN"),
            ("◐", "LOAD"),
            ("●", "SERVE"),
            ("✗", "STALLED"),
        ] {
            assert!(
                legend.contains(word),
                "{word} missing from the Arcade legend"
            );
        }

        // Defrag and Memory Castle: the bad-sector / gate markers their
        // legends already list.
        for mode in [M::Defrag, M::MemoryCastle] {
            for panel in [P::Legend, P::Explain] {
                let text = overlay_text(panel, mode);
                assert!(
                    text.contains("BIST"),
                    "{mode:?} {panel:?} lacks BIST:\n{text}"
                );
            }
        }

        // Insights: the GDDR channel counts shown on every panel.
        let insights =
            overlay_text(P::Legend, M::Insights) + &overlay_text(P::Explain, M::Insights);
        for needle in ["trn", "hv", "flt", "BIST"] {
            assert!(
                insights.contains(needle),
                "Insights lacks {needle:?}:\n{insights}"
            );
        }

        // Help: the status-bar segment and the flag that controls it.
        let help = overlay_text(P::Help, M::Insights);
        for needle in ["⟳ tt-smi -r", "✓ tt-smi -r", "--tt-smi-reset-behavior"] {
            assert!(help.contains(needle), "Help lacks {needle:?}:\n{help}");
        }
    }

    /// The planets' orbit radius is set once from the layout
    /// (`starfield.rs`, where the planets are built) and never changes;
    /// activity moves their speed and brightness. The text said the radius
    /// tracked bandwidth.
    #[test]
    fn the_starfield_text_says_what_moves_the_planets() {
        use super::{DisplayMode as M, OverlayPanel as P};
        for panel in [P::Legend, P::Explain] {
            let text = overlay_text(panel, M::Starfield).to_lowercase();
            assert!(!text.contains("radius"), "Starfield {panel:?}:\n{text}");
        }
        let explain = overlay_text(P::Explain, M::Starfield);
        let flat = explain
            .replace('║', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(flat.contains("orbit faster and glow brighter"), "{flat}");
    }

    /// The ECC sentence (red for uncorrectable, the row absent at zero
    /// because zero is healthy) was lost below row 44 once. It must be in
    /// the Insights `!` text and inside the 20 content lines an 80 x 24
    /// terminal shows (24 rows less two borders, the command bar and the
    /// margin).
    #[test]
    fn the_insights_ecc_sentence_shows_on_a_24_row_terminal() {
        use super::{overlay_lines, overlay_wrap_cols, DisplayMode, OverlayPanel};
        let shown: String = overlay_lines(
            OverlayPanel::Explain,
            DisplayMode::Insights,
            overlay_wrap_cols(80),
        )
        .iter()
        .take(24 - 4)
        .map(|l| {
            l.spans
                .iter()
                .skip(1)
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
        for phrase in [
            "zero is healthy",
            "red once any is uncorrectable",
            "corrupted data",
        ] {
            assert!(
                shown.contains(phrase),
                "{phrase:?} not in rows 1-20: {shown}"
            );
        }
    }

    #[test]
    fn the_help_card_lists_key_3() {
        let help = overlay_text(super::OverlayPanel::Help, super::DisplayMode::Insights);
        let row = help
            .lines()
            .find(|l| l.contains(crate::animation::DIE3D_DISPLAY_NAME))
            .unwrap_or_else(|| panic!("no row names the view:\n{help}"));
        assert!(row.contains(" 3 "), "{row}");
    }

    /// A Help row's label must never run into its description: every row that
    /// has a description has at least one space between them.
    #[test]
    fn help_rows_keep_a_gap_between_label_and_description() {
        use super::{DisplayMode as M, OverlayPanel as P};
        let help = overlay_text(P::Help, M::Insights);
        for (label, desc) in [
            ("/serve [bind:port]", "share"),
            ("/remote [n|box]", "join"),
            ("⟳ tt-smi -r", "a reset"),
            ("--tt-smi-reset-behavior", "ignore"),
        ] {
            // The label, then at least one space, then its description.
            let at = help
                .find(label)
                .unwrap_or_else(|| panic!("{label:?} missing:\n{help}"));
            let rest = &help[at + label.len()..];
            assert!(
                rest.starts_with(' ') && rest.trim_start().starts_with(desc),
                "{label:?} has no gap before {desc:?}:\n{help}"
            );
        }
    }

    /// The explain panels are prose. They used to be hand-broken to a width
    /// chosen by eye, so the panel's size was really set by whichever
    /// literal happened to be longest — and one edit that ran long pushed a
    /// line past the panel, where `Paragraph` clips instead of wrapping and
    /// silently ate the tail. This pins the property for every mode at
    /// several widths, so the next long sentence cannot reintroduce it.
    #[test]
    fn explain_text_never_exceeds_its_wrap_budget() {
        use super::{line_cols, overlay_lines, wrap_overlay_text, DisplayMode, OverlayPanel};
        for mode in ALL_MODES {
            for cols in [24usize, 40, 56] {
                for line in overlay_lines(OverlayPanel::Explain, mode, cols) {
                    // +2 for the "║ " border prefix each line carries.
                    let w = line_cols(&line);
                    assert!(
                        w <= cols + 2,
                        "{mode:?} explain line is {w} cols at a {cols}-col budget"
                    );
                }
            }
        }

        // Wrapping must break on word boundaries, not mid-word.
        let wrapped = wrap_overlay_text(&["alpha bravo charlie delta echo foxtrot"], 16);
        for l in &wrapped {
            assert!(l.len() <= 16, "{l:?} exceeds the budget");
        }
        assert_eq!(
            wrapped.join(" ").split_whitespace().collect::<Vec<_>>(),
            vec!["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"],
            "no word may be split or lost"
        );
    }

    /// Every mode, for the overlay size tests.
    const ALL_MODES: [super::DisplayMode; 12] = super::ALL_DISPLAY_MODES;

    /// The overlays do not scroll, so a panel taller than the terminal loses
    /// its last lines. Every overlay for every mode must fit its row target
    /// (Help 24 rows, Legend and Explain 30) at 80 columns, and no line may be
    /// wider than the panel can draw there.
    ///
    /// Two checks, because the count alone could pass while the renderer cut
    /// something: the content's line count against the target, then a real
    /// render at 80 x target that must show the panel's last line and its
    /// bottom border.
    #[test]
    fn every_overlay_fits_its_row_target_at_80_columns() {
        use super::{
            line_cols, overlay_lines, overlay_row_target, overlay_rows_needed, overlay_wrap_cols,
            render_overlay_panel, OverlayPanel,
        };
        use ratatui::{backend::TestBackend, Terminal};
        let width = 80u16;
        let mut over = Vec::new();
        for kind in [
            OverlayPanel::Help,
            OverlayPanel::Legend,
            OverlayPanel::Explain,
        ] {
            let target = overlay_row_target(kind);
            for mode in ALL_MODES {
                let lines = overlay_lines(kind, mode, overlay_wrap_cols(width));
                let needed = overlay_rows_needed(lines.len());
                if needed > target {
                    over.push(format!("{kind:?}/{mode:?} needs {needed} rows of {target}"));
                    continue;
                }
                for l in &lines {
                    let w = line_cols(l);
                    // The panel is at most width - 2 columns wide.
                    if w > width as usize - 2 {
                        over.push(format!("{kind:?}/{mode:?} has a {w}-col line"));
                    }
                }
                // The last line with text, as the renderer must paint it.
                let last: String = lines
                    .iter()
                    .rev()
                    .map(|l| {
                        l.spans
                            .iter()
                            .map(|s| s.content.to_string())
                            .collect::<String>()
                    })
                    .map(|s| s.trim_start_matches('║').trim().to_string())
                    .find(|s| !s.is_empty())
                    .unwrap_or_default();
                let mut terminal =
                    Terminal::new(TestBackend::new(width, target as u16)).expect("test terminal");
                terminal
                    .draw(|f| render_overlay_panel(f, kind, mode))
                    .expect("draw");
                let buf = terminal.backend().buffer().clone();
                let painted: String = (0..buf.area.height)
                    .map(|y| {
                        (0..buf.area.width)
                            .map(|x| buf[(x, y)].symbol().to_string())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !painted.contains(&last) || !painted.contains('╚') {
                    over.push(format!("{kind:?}/{mode:?}: last line {last:?} not drawn"));
                }
            }
        }
        assert!(
            over.is_empty(),
            "overlays over their target:\n{}",
            over.join("\n")
        );
    }

    /// Help, the Arcade legend and the Arcade explain text name the layout
    /// keys `{ }`.
    #[test]
    fn the_overlays_name_the_layout_keys() {
        use super::{overlay_lines, overlay_wrap_cols, DisplayMode, OverlayPanel};
        for kind in [
            OverlayPanel::Help,
            OverlayPanel::Legend,
            OverlayPanel::Explain,
        ] {
            let text: String = overlay_lines(kind, DisplayMode::Arcade, overlay_wrap_cols(80))
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("{ }"), "{kind:?}: {text}");
            // The arcade carries no backdrop: no `c` key, and no backdrop
            // line or key in its own legend and explain text. Help lists
            // `w` with the global keys.
            let words: Vec<&str> = text.split_whitespace().collect();
            let pair = |a: &str, b: &str| words.windows(2).any(|p| p[0] == a && p[1] == b);
            assert!(
                !pair("c", "{") && !pair("c", "backdrop"),
                "{kind:?}: c: {text}"
            );
            assert!(!text.contains("Backdrop:"), "{kind:?}: {text}");
            if kind != OverlayPanel::Help {
                assert!(!text.contains("backdrop"), "{kind:?}: {text}");
            }
        }
    }

    /// Prints each overlay's line count and the rows it needs at 80 columns.
    /// For the copy review's inventory. Run with
    /// `cargo test --lib --features tui overlay_inventory -- --ignored --nocapture`.
    #[test]
    #[ignore = "prints a table for a person to read"]
    fn overlay_inventory() {
        use super::{overlay_lines, overlay_rows_needed, overlay_wrap_cols, OverlayPanel};
        for kind in [
            OverlayPanel::Help,
            OverlayPanel::Legend,
            OverlayPanel::Explain,
        ] {
            for mode in ALL_MODES {
                let n = overlay_lines(kind, mode, overlay_wrap_cols(80)).len();
                let widest = overlay_lines(kind, mode, overlay_wrap_cols(80))
                    .iter()
                    .map(super::line_cols)
                    .max()
                    .unwrap_or(0);
                println!(
                    "{kind:?}\t{mode:?}\t{n}\trows {}\twidest {widest}",
                    overlay_rows_needed(n)
                );
                // With OVERLAY_TEXT set, the panel's text too.
                if std::env::var_os("OVERLAY_TEXT").is_some() {
                    for l in overlay_lines(kind, mode, overlay_wrap_cols(80)) {
                        println!(
                            "{}",
                            l.spans
                                .iter()
                                .map(|s| s.content.as_ref())
                                .collect::<String>()
                        );
                    }
                }
            }
        }
    }

    /// A `Block` with a background style recolours cells but leaves their
    /// symbols, so whatever the view drew underneath showed through every
    /// short overlay line. Cosmetic on sparse views; on the Training view,
    /// whose loss river is a solid wall of block glyphs, the panel was
    /// unreadable. Caught in review.
    #[test]
    fn an_overlay_blanks_whatever_it_covers() {
        use super::{render_overlay_panel, DisplayMode, OverlayPanel};
        use ratatui::{backend::TestBackend, Terminal};

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("test terminal");
        terminal
            .draw(|f| {
                // Fill the whole screen the way a dense view does...
                let area = f.area();
                let wall: Vec<ratatui::text::Line> = (0..area.height)
                    .map(|_| ratatui::text::Line::from("█".repeat(area.width as usize)))
                    .collect();
                f.render_widget(ratatui::widgets::Paragraph::new(wall), area);
                // ...then drop an overlay on top of it.
                render_overlay_panel(f, OverlayPanel::Explain, DisplayMode::Training);
            })
            .expect("draw");

        // Locate the panel by its own top-left corner glyph rather than by
        // heuristic: the first version of this test guessed at the rect,
        // never matched a cell, and passed with `Clear` removed.
        let buf = terminal.backend().buffer();
        let mut corner = None;
        for y in 0..40u16 {
            for x in 0..120u16 {
                if buf[(x, y)].symbol() == "╔" {
                    corner = Some((x, y));
                }
            }
        }
        let (px, py) = corner.expect("the overlay draws a top-left corner");

        // Bound the scan by the panel's own bottom border: the panel is
        // anchored one row above the command bar, so scanning to the screen
        // edge counts that uncovered row and reports a false 47.
        let bottom = (py..40u16)
            .find(|&y| buf[(px, y)].symbol() == "╚")
            .expect("the overlay draws a bottom-left corner");
        let mut bled = 0;
        for y in py..=bottom {
            for x in px..120u16 {
                if buf[(x, y)].symbol() == "█" {
                    bled += 1;
                }
            }
        }
        assert_eq!(bled, 0, "{bled} cells of the view bled through the overlay");
    }

    /// Author line breaks carry meaning in these panels — they are mostly
    /// lists, and several align their columns deliberately. An earlier
    /// re-flowing wrapper joined consecutive items into run-on prose across
    /// four panels, in the worst case separating a glyph from its own
    /// definition (`◇` / `diamond — cache hit`). Caught in review.
    #[test]
    fn wrapping_never_joins_authored_lines() {
        use super::wrap_overlay_text;

        // The Memory Castle symbol key, verbatim.
        let castle = [
            "◦ open circle  — read access",
            "· dot          — write access",
            "◇ diamond      — cache hit",
            "• filled dot   — cache miss",
        ];
        let got = wrap_overlay_text(&castle, 56);
        assert_eq!(got.len(), 4, "each legend item keeps its own line: {got:?}");
        assert_eq!(got[0], castle[0], "a line that fits is emitted untouched");

        // Deliberate column alignment must survive — `split_whitespace`
        // would collapse the double spaces that line these up.
        let defrag = ["░  empty     ▒  loading", "▓  resident  █  peak"];
        let got = wrap_overlay_text(&defrag, 56);
        assert_eq!(got, vec![defrag[0].to_string(), defrag[1].to_string()]);

        // An unindented list whose items are ordinary prose must not merge
        // either — the rule is "never join", not "never join glyphs".
        let bands = [
            "Top band: Starfield — Tensix cores",
            "Middle-left: Memory Castle — hierarchy",
            "Bottom band: Memory Flow — NoC traffic",
        ];
        assert_eq!(wrap_overlay_text(&bands, 56).len(), 3);
    }

    /// Splitting still has to happen — that is the overflow this wrapper
    /// exists for — and a blank separator must survive it.
    #[test]
    fn wrapping_still_splits_an_overlong_line_and_keeps_blanks() {
        use super::wrap_overlay_text;
        let long = "The FOCUS pane names the busiest cell and describes it, tracking that \
                    cell on its own so the screen explains itself without being driven.";
        let out = wrap_overlay_text(
            &[
                "Heading",
                "",
                long,
                "  indented item that is quite long and will not fit in the budget",
            ],
            40,
        );
        assert_eq!(out[0], "Heading");
        assert_eq!(out[1], "", "the blank separator survives");
        assert!(
            out.len() > 4,
            "the long lines must have been split: {out:?}"
        );
        for l in &out {
            assert!(
                unicode_width::UnicodeWidthStr::width(l.as_str()) <= 40,
                "{l:?} exceeds the budget"
            );
        }
        // A wrapped indented line hangs at its own indent.
        let cont: Vec<&String> = out.iter().filter(|l| l.starts_with("  ")).collect();
        assert!(
            cont.len() >= 2,
            "indent preserved on continuations: {out:?}"
        );
    }

    #[test]
    fn training_overlays_do_not_truncate_wide_content() {
        use super::{line_cols, overlay_lines, render_overlay_panel, DisplayMode, OverlayPanel};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        // Mirrors `overlay_panel_does_not_truncate_wide_content` but scoped to
        // the new Training mode: assert the panel sizes to its widest line
        // rather than merely asserting the content list is non-empty.
        let (w, h) = (140u16, 44u16);
        for kind in [OverlayPanel::Legend, OverlayPanel::Explain] {
            let mode = DisplayMode::Training;
            let lines = overlay_lines(kind, mode, 56);
            assert!(!lines.is_empty(), "{kind:?} must render for Training");

            let widest: String = lines
                .iter()
                .max_by_key(|l| line_cols(l))
                .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
                .unwrap_or_default();
            let needle: String = widest.trim_start_matches('║').trim().to_string();

            let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test terminal");
            terminal
                .draw(|f| render_overlay_panel(f, kind, mode))
                .expect("draw");

            let buf = terminal.backend().buffer().clone();
            let mut rows: Vec<String> = Vec::new();
            for y in 0..buf.area.height {
                let mut row = String::new();
                for x in 0..buf.area.width {
                    row.push_str(buf[(x, y)].symbol());
                }
                rows.push(row);
            }
            let painted = rows.join("\n");

            assert!(
                painted.contains(&needle),
                "{kind:?}/{mode:?}: widest Training line was truncated.\n\
                 expected to find: {needle:?}\nrendered:\n{painted}"
            );
        }
    }

    /// Regression: the legend/help/explain overlay panel was a fixed 42 columns
    /// wide while its content lines are 50–66 display columns, so `Paragraph`
    /// (which clips, not wraps) silently truncated the tail of every long line
    /// — e.g. the `/serve` help line lost "(plaintext, trusted-LAN)". The panel
    /// now sizes itself to the widest content line. Render each overlay on a
    /// roomy terminal and assert the full text of the widest line survives.
    /// `/help` in the Die 3D view lists every one of its commands, from the
    /// view's own table, so a command cannot be added without being listed.
    #[test]
    fn help_in_the_die3d_view_lists_every_die3d_command() {
        use super::{overlay_lines, DisplayMode, OverlayPanel};
        let text = |mode| -> String {
            overlay_lines(OverlayPanel::Help, mode, 56)
                .iter()
                .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Saga's help lists its keys, and every other help lists `S`.
        let saga = text(DisplayMode::Saga);
        assert!(saga.contains("why: what set each line off"), "{saga}");
        assert!(text(DisplayMode::Insights).contains("Saga"));
        let in_view = text(DisplayMode::Die3d);
        for c in crate::animation::die3d::commands::COMMANDS {
            let usage = crate::animation::die3d::commands::usage(c);
            assert!(
                in_view.contains(&usage),
                "{usage} missing from /help in the die3d view"
            );
        }
        assert!(in_view.contains("Space"), "the nudge key is listed");
        // Elsewhere the panel stays short: one pointer line, not the list.
        let elsewhere = text(DisplayMode::Insights);
        let pointer = format!("{} settings", crate::animation::DIE3D_DISPLAY_NAME);
        assert!(elsewhere.contains(&pointer), "{elsewhere}");
        assert!(
            !elsewhere.contains("/clouds [on|off]"),
            "the list is the view's own"
        );
    }

    #[test]
    fn overlay_panel_does_not_truncate_wide_content() {
        use super::{line_cols, overlay_lines, render_overlay_panel, DisplayMode, OverlayPanel};

        // Terminal wide enough that the panel is never terminal-clamped.
        let (w, h) = (140u16, 44u16);
        let cases = [
            (OverlayPanel::Help, DisplayMode::Insights),
            (OverlayPanel::Legend, DisplayMode::Insights),
            (OverlayPanel::Legend, DisplayMode::InferenceMonitor),
            // Multi-glyph line (DDR gate states) makes this legend's widest
            // line noticeably wider than its per-particle lines.
            (OverlayPanel::Legend, DisplayMode::MemoryCastle),
            (OverlayPanel::Explain, DisplayMode::Insights),
        ];
        for (kind, mode) in cases {
            // The widest content line for this panel, as plain text.
            let widest: String = overlay_lines(kind, mode, 56)
                .into_iter()
                .max_by_key(|l| line_cols(l))
                .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
                .unwrap_or_default();
            // Trim the "║ " border prefix and surrounding whitespace for the search.
            let needle: String = widest.trim_start_matches('║').trim().to_string();

            let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test terminal");
            terminal
                .draw(|f| render_overlay_panel(f, kind, mode))
                .expect("draw");

            // Flatten the buffer row-by-row so a single on-screen line stays contiguous.
            let buf = terminal.backend().buffer().clone();
            let mut rows: Vec<String> = Vec::new();
            for y in 0..buf.area.height {
                let mut row = String::new();
                for x in 0..buf.area.width {
                    row.push_str(buf[(x, y)].symbol());
                }
                rows.push(row);
            }
            let painted = rows.join("\n");

            assert!(
                painted.contains(&needle),
                "{kind:?}/{mode:?}: widest legend line was truncated.\n\
                 expected to find: {needle:?}\nrendered:\n{painted}"
            );
        }
    }

    /// Regression: the Grid title / device labels contain a multibyte `│`, so a
    /// byte-offset truncation could land mid-character and panic on a narrow
    /// terminal. Render across small widths (including ones that would slice
    /// inside the `│`) and assert no panic.
    #[test]
    fn grid_mode_narrow_terminal_does_not_panic() {
        let mut backend = HostBackend::new();
        backend.init().expect("host init");
        backend.update().expect("host update");
        for (w, h) in [(1, 4), (5, 6), (12, 8), (40, 3), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test terminal");
            terminal
                .draw(|f| render_grid_mode(f, &backend))
                .expect("draw must not panic");
        }
    }
}

/// Regression: `render_snake_view` gained a 4th `band` param (the education
/// footer). A tiny terminal where the band + status row would exceed the
/// available height must shrink/clip gracefully rather than panic.
#[cfg(test)]
mod snake_band_tests {
    use ratatui::backend::TestBackend;
    use ratatui::text::Line;
    use ratatui::Terminal;

    #[test]
    fn render_snake_view_with_band_does_not_panic() {
        let snake = crate::animation::Snake::new();
        let roster: Vec<Line<'static>> = Vec::new();
        let band = crate::workload::inference_server::education::compose_band(
            "Llama-3.1-8B-Instruct",
            crate::workload::inference_server::Phase::Loading,
            80,
            5,
            0,
        );
        // A tiny terminal must also not panic (band + status exceed height).
        for (w, h) in [(80u16, 24u16), (40, 8), (20, 3)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| super::render_snake_view(f, &snake, &roster, &band))
                .unwrap();
        }
    }
}

/// Headless render benchmark: render each screen into a `TestBackend` for
/// `frames` frames, timing the per-frame update+draw, and return per-mode cost.
/// No raw mode, no TTY — safe to call from `--bench` or tests.
pub fn run_render_bench(
    backend: &dyn TelemetryBackend,
    frames: usize,
    width: u16,
    height: u16,
) -> Vec<bench::BenchResult> {
    use crate::animation::{
        ArcadeVisualization, DefragVis, HardwareStarfield, MemoryCastle, MemoryFlowVis,
    };
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::Instant;

    let mut results = Vec::new();

    // Helper: run `frames` timed iterations of a per-frame closure, build a result.
    fn measure<F: FnMut()>(
        mode: &'static str,
        target_fps: u32,
        frames: usize,
        mut frame: F,
    ) -> bench::BenchResult {
        let mut times = Vec::with_capacity(frames);
        for _ in 0..frames {
            let t = Instant::now();
            frame();
            times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        let avg = if times.is_empty() {
            0.0
        } else {
            times.iter().sum::<f64>() / times.len() as f64
        };
        let p95 = bench::percentile_ms(&mut times, 95.0);
        bench::BenchResult {
            mode,
            frames,
            avg_ms: avg,
            p95_ms: p95,
            target_fps,
            est_cpu_pct: bench::est_cpu_pct(avg, target_fps),
        }
    }

    let mk_term = || Terminal::new(TestBackend::new(width, height)).unwrap();

    // Insights (data, 10 fps)
    {
        let mut term = mk_term();
        let mut hpm = crate::workload::HostProcessMonitor::new();
        hpm.update(); // one scan, not timed
        let rows = hpm.rows(12, &std::collections::HashMap::new()); // snapshot, not timed
        let particles: std::collections::HashMap<
            usize,
            Vec<crate::ui::tui::chip_portrait::Particle>,
        > = std::collections::HashMap::new();
        let baseline = crate::animation::baseline::AdaptiveBaseline::new();
        // Built once outside the timed loop — render_insights ignores it (`_cli`),
        // but constructing it per frame would add noise to the insights timing.
        let bench_cli = crate::cli::Cli::bench_default();
        results.push(measure("insights", 10, frames, || {
            term.draw(|f| {
                render_insights(
                    f,
                    backend,
                    &rows,
                    0,
                    None,
                    &bench_cli,
                    &particles,
                    &baseline,
                    0,
                    None,
                    0.0,
                    0,
                    0,
                    false,
                    None,
                    None,
                    None,
                    0.0,
                    &grid_bus::ChipFlags::default(),
                    #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                    &std::collections::HashMap::new(),
                );
            })
            .unwrap();
        }));
    }

    // Grid (data, 10 fps)
    {
        let mut term = mk_term();
        results.push(measure("grid", 10, frames, || {
            term.draw(|f| render_grid_mode(f, backend)).unwrap();
        }));
    }

    // Inference Monitor (anim, 60 fps — the `[i]` view is in is_anim_mode). The
    // live view is the unified serving snake (`render_snake_view`). We bench two
    // states: `inference-monitor` = the cheap Roaming screensaver (empty
    // snapshot, as on non-Linux or with no containers), and `inference-serving`
    // = the heaviest realistic frame — a 4-model roster above the featured
    // serving dashboard (timeline + swimlanes + silicon strip).
    let arch = backend
        .devices()
        .first()
        .map(|d| d.architecture.name())
        .unwrap_or("Unknown");
    {
        let mut term = mk_term();
        let mut snake = crate::animation::Snake::new();
        results.push(measure("inference-monitor", 60, frames, || {
            snake.update(&crate::animation::SnakeWorld {
                rows: &[],
                catalog: &[],
                arch,
                chips: &[],
                cadence_secs: 5,
                width: width as usize,
                height: height as usize,
            });
            term.draw(|f| render_snake_view(f, &snake, &[], &[]))
                .unwrap();
        }));
    }
    {
        use crate::workload::inference_server::{
            Phase, Readiness, ServiceState, ServingStats, VllmCounters,
        };
        let counters = VllmCounters {
            generation_tokens_total: 100_000,
            prompt_tokens_total: 20_000,
            requests_running: 6,
            requests_waiting: 2,
            kv_cache_usage: 0.42,
            ttft_sum: 3.0,
            ttft_count: 20,
            ..Default::default()
        };
        let stats = ServingStats::fold(None, &counters, 5);
        let mk = |key: &str, label: &str, serving| ServiceState {
            key: key.into(),
            label: label.into(),
            phase: Phase::Ready,
            cpu_pct: 30.0,
            rss_bytes: 8_000_000_000,
            rss_delta: 0,
            kernel_count: 500,
            kernel_delta: 0,
            loaded_count: 1400,
            loaded_delta: 0,
            safetensors_fds: 0,
            readiness: Readiness::Ready { runner: None },
            top_proc: Some("python3".into()),
            last_log: None,
            progress: None,
            flat_ticks: 0,
            serving,
            media: None,
            port: None,
            chips: Vec::new(),
        };
        // 4 models → the featured one Feeds the full serving dashboard, and the
        // roster lists all four (the multi-model case the view now handles).
        let rows = vec![
            mk("a", "Llama-3.1-8B", Some(stats)),
            mk("b", "Qwen3-32B", Some(stats)),
            mk("c", "Mistral-7B-Instruct", None),
            mk("d", "gemma-3-1b-it", None),
        ];
        let chips: Vec<crate::animation::ChipReading> = (0..4)
            .map(|i| crate::animation::ChipReading {
                index: i,
                arch,
                power_w: Some(64.0),
                temp_c: Some(59.0),
                aiclk_mhz: Some(1000),
            })
            .collect();
        let roster = inference_roster_lines(&rows, width as usize);
        let roster_h = roster.len();
        let mut term = mk_term();
        let mut snake = crate::animation::Snake::new();
        results.push(measure("inference-serving", 60, frames, || {
            snake.update(&crate::animation::SnakeWorld {
                rows: &rows,
                catalog: &[],
                arch,
                chips: &chips,
                cadence_secs: 5,
                width: width as usize,
                height: (height as usize).saturating_sub(1 + roster_h),
            });
            term.draw(|f| render_snake_view(f, &snake, &roster, &[]))
                .unwrap();
        }));
    }

    // Starfield (anim, 60 fps)
    {
        let mut term = mk_term();
        let mut sf = HardwareStarfield::new(width as usize, height as usize);
        sf.initialize_from_devices(backend.devices());
        results.push(measure("starfield", 60, frames, || {
            sf.update_from_telemetry(backend);
            term.draw(|f| ui_visualization(f, &sf, backend)).unwrap();
        }));
    }

    // Memory Castle (anim, 60 fps)
    {
        let mut term = mk_term();
        let mut mc = MemoryCastle::new(width as usize, height as usize);
        results.push(measure("memory-castle", 60, frames, || {
            mc.update(backend);
            term.draw(|f| ui_memory_castle(f, &mc, backend)).unwrap();
        }));
    }

    // Memory Flow (anim, 60 fps)
    {
        let mut term = mk_term();
        let mut mf = MemoryFlowVis::new(width as usize, height as usize);
        results.push(measure("memory-flow", 60, frames, || {
            mf.update(backend);
            term.draw(|f| ui_memory_flow(f, &mf, backend)).unwrap();
        }));
    }

    // Arcade (anim, 60 fps)
    {
        let mut term = mk_term();
        let mut arc = ArcadeVisualization::new(width as usize, height as usize);
        arc.initialize_from_devices(backend.devices());
        arc.initialize_topology(backend);
        results.push(measure("arcade", 60, frames, || {
            arc.update(backend);
            term.draw(|f| ui_arcade(f, &arc, backend)).unwrap();
        }));
    }

    // Arcade with every panel kind, Die 3D among them (the example layout in
    // docs/arcade-layout.md). The Die 3D panel's clock runs at 60 frames a
    // second, so its scene is rasterised every third frame, as on screen.
    {
        let mut term = mk_term();
        let cfg = crate::animation::arcade_layout::ArcadeConfig {
            rows: crate::animation::arcade_layout::example_rows(),
        };
        let mut arc = ArcadeVisualization::with_config(width as usize, height as usize, &cfg);
        arc.initialize_from_devices(backend.devices());
        arc.initialize_topology(backend);
        let mut i = 0u32;
        results.push(measure("arcade-panels", 60, frames, || {
            i += 1;
            arc.set_clock(f64::from(i) / 60.0);
            arc.update(backend);
            term.draw(|f| ui_arcade(f, &arc, backend)).unwrap();
        }));
    }

    // Defrag (60 fps when active)
    {
        let mut term = mk_term();
        let mut dv = DefragVis::new(width as usize, height as usize);
        results.push(measure("defrag", 60, frames, || {
            dv.update(backend);
            term.draw(|f| ui_defrag(f, &dv, backend)).unwrap();
        }));
    }

    results
}

/// Tests for the Insights per-device stats sidebar's **row budget**.
///
/// `Paragraph` clips silently, so a sidebar that outgrows the panel interior
/// loses its last row(s) with no other symptom — v0.8.0's new Board / PCIe
/// bandwidth / ECC rows brought the worst realistic case to exactly the old
/// interior height of 12, i.e. zero headroom, one row away from silently
/// dropping the Firmware line. These tests fail instead.
#[cfg(test)]
mod stats_sidebar_tests {
    use super::{
        build_stats_sidebar_rows, ecc_row_content, eth_dot_budget, format_err_count, line_cols,
        DEVICE_PANEL_H, STATS_CONTENT_W, STATS_LABEL_W,
    };
    use crate::backend::pcie_counters::PcieBandwidth;
    use crate::models::telemetry::{
        DeviceLimits, FirmwaresInfo, GddrChannel, GddrTelemetry, GddrTempPair,
    };
    use crate::models::{Device, SmbusTelemetry, Telemetry};

    /// Rows available between the header rule and the footer hairline.
    const INTERIOR_H: usize = (DEVICE_PANEL_H - 2) as usize;

    /// A Blackhole card with **every** optional row populated: a fan, a live
    /// PCIe link *and* live bandwidth (two rows), non-zero GDDR temps, non-zero
    /// ECC counters, a past thermal trip, board power from tt-smi ≥ 6, a current
    /// reading, firmware version and limits. All of this co-occurs on a real
    /// p300c under load — it is not a synthetic maximum.
    ///
    /// The ECC counters are deliberately a *degrading module's* reading
    /// (1 uncorrectable, ~1.2M correctable across the channels) rather than the
    /// single-digit counts this fixture originally carried. Those single digits
    /// are why the ECC row's 31-column overflow shipped in v0.8.0:
    /// `stats_sidebar_rows_fit_content_width` measured a row that happened to
    /// fit and reported the whole sidebar sound. A realistic bad reading is now
    /// part of the "worst case" the width test measures — see also
    /// `ecc_row_fits_content_width_at_the_u32_maximum` for the absolute bound.
    fn worst_case() -> (Device, Telemetry, SmbusTelemetry, Option<PcieBandwidth>) {
        let mut device = Device::new(
            0,
            "p300c".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );
        device.limits = Some(DeviceLimits {
            tdp_limit: Some(125.0),
            tdc_limit: Some(500.0),
            asic_fmax: Some(1350),
            thm_limit: Some(90.0),
        });
        device.firmwares = Some(FirmwaresInfo {
            fw_bundle_version: Some("fw_pack-19.11.0.0".to_string()),
            ..Default::default()
        });
        device.pcie_speed = Some("Gen4".to_string());
        device.pcie_width = Some(16);

        let telemetry = Telemetry {
            voltage: Some(0.72),
            current: Some(88.0),
            power: Some(96.0),
            asic_temperature: Some(63.5),
            aiclk: Some(1000),
            heartbeat: Some(43874),
            timestamp: chrono::Utc::now(),
            board_power: Some(118.0),
        };

        let mut smbus = SmbusTelemetry::new();
        smbus.eth_live_status = Some(0x3edf);
        smbus.enabled_eth = Some(0x3edf);
        smbus.gddr_temps[0] = Some(GddrTempPair([54.0, 56.0, 55.0, 57.0]));
        smbus.gddr_temps[1] = Some(GddrTempPair([58.0, 59.0, 60.0, 61.0]));
        smbus.max_gddr_temp = Some(61.0);
        // Four channels summing to 1,234,567 correctable — the reviewer's
        // real-world degrading-GDDR figure, which overflowed the row by exactly
        // one column before `ecc_row_content` existed.
        smbus.gddr_corr_errs = [Some(1_000_000), Some(200_000), Some(34_000), Some(567)];
        smbus.gddr_uncorr_errs = Some(1);
        smbus.fan_speed = Some("2400".to_string());
        smbus.therm_trip_count = Some("2".to_string());
        // tt-smi ≥ 6.3.0's per-channel GDDR block. Present on exactly the
        // hardware this worst case models, and it drives *two* rows: the
        // GDDR T temp row takes its real per-channel path (not the packed-pair
        // fallback above) and the GDDR summary row renders at all. Same
        // three-channel shape as
        // `gddr_summary_row_shows_trained_harvested_bist_fail_counts_when_present`
        // — one healthy+trained, one harvested, one BIST-failed — plus non-zero
        // per-channel ECC counters so the ECC row keeps rendering off the
        // per-channel sums.
        smbus.gddr_telemetry = Some(GddrTelemetry {
            channels: vec![
                GddrChannel {
                    channel: 0,
                    harvested: false,
                    enabled: true,
                    training_pass: true,
                    bist_pass: true,
                    temp_top: Some(54.0),
                    temp_bottom: Some(56.0),
                    corr_rd: Some(2),
                    corr_wr: Some(1),
                    ..Default::default()
                },
                GddrChannel {
                    channel: 1,
                    harvested: true,
                    enabled: false,
                    training_pass: false,
                    bist_pass: false,
                    ..Default::default()
                },
                GddrChannel {
                    channel: 2,
                    harvested: false,
                    enabled: true,
                    training_pass: true,
                    bist_pass: false,
                    temp_top: Some(60.0),
                    temp_bottom: Some(61.0),
                    corr_rd: Some(0),
                    corr_wr: Some(3),
                    uncorr_rd: Some(1),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });

        let bw = Some(PcieBandwidth {
            rx_bytes_per_sec: 1.23e9,
            tx_bytes_per_sec: 4.56e8,
        });
        (device, telemetry, smbus, bw)
    }

    /// The worst case must fit the panel interior — with headroom to spare, so a
    /// single future row can be added without a layout change.
    #[test]
    fn stats_sidebar_worst_case_fits_panel_interior() {
        let (device, telem, smbus, bw) = worst_case();
        let rows = build_stats_sidebar_rows(&device, Some(&telem), Some(&smbus), bw, false);

        // Sanity-check that the fixture really is the worst case, so this test
        // can't quietly stop measuring anything: 13 rows = Power, ETH, GDDR T,
        // GDDR, Temp, Fan, Current, Board, PCIe link, PCIe bandwidth, ECC,
        // Trips, FW.
        assert_eq!(
            rows.len(),
            13,
            "fixture must exercise every optional row; got {} rows",
            rows.len()
        );
        // Strictly less, not `<=`: the worst case must leave headroom. Before
        // the v0.8.0 fix the interior was exactly 12 rows for exactly 12
        // worst-case rows, so the very next row added anywhere in the sidebar
        // would have been clipped away silently — which is precisely what the
        // GDDR summary row then did. Requiring a spare row is what turns that
        // into a test failure instead.
        assert!(
            rows.len() < INTERIOR_H,
            "worst-case sidebar needs {} rows and the panel interior is {} — \
             Paragraph clips silently, so raise DEVICE_PANEL_H to keep headroom",
            rows.len(),
            INTERIOR_H
        );
    }

    /// Every worst-case row must also fit the sidebar *horizontally*. The panel
    /// clips instead of wrapping, so an over-wide row silently loses its tail —
    /// which is exactly what the ETH row did before `eth_dot_budget` existed:
    /// 8 (label) + 12 dots + " 12/12 live" (11) = 31 columns in a 30-column
    /// interior, rendering "12/12 liv" on real hardware.
    #[test]
    fn stats_sidebar_rows_fit_content_width() {
        let (device, telem, smbus, bw) = worst_case();
        for row in build_stats_sidebar_rows(&device, Some(&telem), Some(&smbus), bw, false) {
            let cols = line_cols(&row);
            let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                cols <= STATS_CONTENT_W,
                "row {:?} is {} columns; the sidebar interior is {} and clips silently",
                text,
                cols,
                STATS_CONTENT_W
            );
        }
    }

    /// The dot map yields columns to the count text, never the other way round.
    #[test]
    fn eth_dot_budget_keeps_the_row_inside_the_interior() {
        // p300c: 12 enabled ports, all live → " 12/12 live" is 11 columns, so
        // 30 - 8 - 11 = 11 columns are left. All 12 ports can't fit, so one dot
        // is traded for the "+1" suffix (10 dots + "+2" also fits 11, and the
        // loop keeps the most dots whose suffix still fits).
        let (dots, suffix) = eth_dot_budget(Some(12), " 12/12 live".len());
        assert!(
            dots as usize + suffix.chars().count() <= 11,
            "dots {} + suffix {:?} must fit the 11 free columns",
            dots,
            suffix
        );
        assert!(dots < 12, "12 dots cannot fit — some must be traded away");

        // A narrow port count leaves room for every dot and needs no suffix.
        let (dots, suffix) = eth_dot_budget(Some(4), " 4/4 live".len());
        assert_eq!((dots, suffix.as_str()), (4, ""));

        // Wormhole's 20 ports: still fits, still never overflows.
        let (dots, suffix) = eth_dot_budget(Some(20), " 20/20 live".len());
        assert!(dots as usize + suffix.chars().count() <= 30 - 8 - " 20/20 live".len());

        // No ENABLED_ETH mask → nothing to size against, so no dots.
        assert_eq!(eth_dot_budget(None, " 0/? live".len()), (0, String::new()));
    }

    /// Low counts — the common real reading — keep every digit, and only large
    /// ones get abbreviated.
    #[test]
    fn format_err_count_renders_small_counts_exactly() {
        // Exact below 1000: an operator distinguishing 1 error from 3 must not
        // be shown a rounded figure.
        assert_eq!(format_err_count(0), "0");
        assert_eq!(format_err_count(1), "1");
        assert_eq!(format_err_count(3), "3");
        assert_eq!(format_err_count(42), "42");
        assert_eq!(format_err_count(999), "999");
        // First abbreviated value, and the reviewer's real-world figure.
        assert_eq!(format_err_count(1_000), "1.0K");
        assert_eq!(format_err_count(1_234_567), "1.2M");
        // Two-digit mantissas drop the decimal to stay inside the budget.
        assert_eq!(format_err_count(65_535), "66K");
        assert_eq!(format_err_count(999_400), "999K");
        // Rounding cliffs: `{:.0}` of 999.6 would be the 4-column "1000", so
        // the value is promoted a tier instead of growing the string.
        assert_eq!(format_err_count(999_600), "1.0M");
        assert_eq!(format_err_count(999_950), "1.0M");
        // Top of the type.
        assert_eq!(format_err_count(u32::MAX as u64), "4.3G");
    }

    /// Width proof for [`format_err_count`]: **no** `u32` may render wider than
    /// 4 display columns, because that width is what makes the ECC row's budget
    /// provable rather than merely plausible.
    ///
    /// The sweep is deliberately shaped like `format_bandwidth`'s (which had two
    /// separate rounding-boundary regressions during v0.8.0, both of the "a
    /// value just under the tier boundary rounds *up* and gains a digit" kind):
    ///
    /// * every value in `0..=20_000` densely, covering the exact/abbreviated
    ///   transition and the first `9.95` decimal cliff;
    /// * a ±64 window around every decade and every rounding cliff of every unit
    ///   tier (`1`, `9.95`, `10`, `99.95`, `100`, `999.5`, `999.95` × K/M/G);
    /// * a multiplicative stride sweep across the *whole* `u32` range, so no
    ///   magnitude is unvisited;
    /// * the two largest `u32` values explicitly.
    #[test]
    fn format_err_count_is_never_wider_than_four_columns() {
        use unicode_width::UnicodeWidthStr;

        /// The bound stated in `format_err_count`'s doc comment.
        const MAX_COLS: usize = 4;

        let check = |n: u64| {
            let s = format_err_count(n);
            assert!(
                UnicodeWidthStr::width(s.as_str()) <= MAX_COLS,
                "format_err_count({}) = {:?} is {} columns; the bound is {}",
                n,
                s,
                UnicodeWidthStr::width(s.as_str()),
                MAX_COLS
            );
        };

        // Dense low range.
        for n in 0..=20_000u64 {
            check(n);
        }

        // Tier boundaries and rounding cliffs, ±64 columns of slack each. The
        // cliff multipliers are scaled by 100 to stay in integer arithmetic.
        for base in [1_000u64, 1_000_000, 1_000_000_000, 1_000_000_000_000] {
            for cliff_x100 in [100u64, 995, 1_000, 9_995, 10_000, 99_950, 99_995] {
                let center = base * cliff_x100 / 100;
                for n in center.saturating_sub(64)..=center + 64 {
                    check(n);
                }
            }
        }

        // Multiplicative stride: ~1% steps visit every magnitude in the range
        // in a couple of thousand iterations.
        let mut n: u64 = 1;
        while n <= u32::MAX as u64 {
            check(n);
            n += (n / 97).max(1);
        }

        check(u32::MAX as u64);
        check(u32::MAX as u64 - 1);
        // The counters are u64, so the bound has to hold at the top of that
        // type as well, not just where the old u32 signature stopped.
        check(u64::MAX);
        check(u64::MAX - 1);
    }

    /// The ECC row content must fit its 22-column budget for **every** pair of
    /// `u64` counts, and must keep the uncorrectable count first.
    ///
    /// Regression: this row was a bare `format!("{} uncorr · {} corr", ..)` with
    /// no budget, so `1 uncorr / 1_234_567 corr` produced 23 columns of content
    /// (31 with the label) in a 30-column sidebar that clips — the operator read
    /// `1 uncorr · 1234567 cor`.
    #[test]
    fn ecc_row_content_fits_the_row_budget() {
        use unicode_width::UnicodeWidthStr;

        /// Columns a labeled sidebar row leaves for its content.
        const BUDGET: usize = STATS_CONTENT_W - STATS_LABEL_W;

        // Small counts keep the original, precise wording untouched — this is
        // the reading on a healthy-but-not-perfect card.
        assert_eq!(ecc_row_content(1, 3), "1 uncorr · 3 corr");
        // Precise counts are kept for as long as they fit (21 of 22 columns).
        assert_eq!(ecc_row_content(1, 65_535), "1 uncorr · 65535 corr");
        // The overflow case: counts abbreviate rather than truncate.
        assert_eq!(ecc_row_content(1, 1_234_567), "1 uncorr · 1.2M corr");
        // Both counts wide: the `·` is spent on digits (candidate 3).
        assert_eq!(
            ecc_row_content(u32::MAX as u64, u32::MAX as u64),
            "4.3G uncorr 4.3G corr"
        );

        let interesting: [u64; 19] = [
            0u64,
            1,
            3,
            9,
            999,
            1_000,
            9_999,
            65_535,
            999_499,
            999_500,
            999_999,
            1_234_567,
            123_456_789,
            u32::MAX as u64 - 1,
            u32::MAX as u64,
            // The type is u64 now, so the 4-column bound has to hold there
            // too — a table stopping at "G" would render these as eleven.
            1_000_000_000_000,
            1_000_000_000_000_000,
            u64::MAX / 2,
            u64::MAX,
        ];
        for &uncorr in &interesting {
            for &corr in &interesting {
                let s = ecc_row_content(uncorr, corr);
                assert!(
                    UnicodeWidthStr::width(s.as_str()) <= BUDGET,
                    "ecc_row_content({}, {}) = {:?} is {} columns; budget is {} \
                     and the sidebar clips silently",
                    uncorr,
                    corr,
                    s,
                    UnicodeWidthStr::width(s.as_str()),
                    BUDGET
                );
                // Meaning must survive the width squeeze: uncorrectable first,
                // both counts still labeled.
                assert!(
                    s.find("uncorr").unwrap() < s.rfind("corr").unwrap(),
                    "uncorrectable count must read first: {:?}",
                    s
                );
                assert!(
                    s.ends_with(" corr"),
                    "correctable count must be labeled: {:?}",
                    s
                );
            }
        }
    }

    /// End-to-end companion to the two proofs above: the assembled ECC row fits
    /// the sidebar even when the counters are pinned at the largest values the
    /// hardware registers can report.
    ///
    /// `worst_case()` carries a *realistic* degrading-module reading, which is
    /// what a regression would most likely look like; this pins the absolute
    /// ceiling so no future wording change can be safe only for realistic
    /// inputs. `u32::MAX` itself is the "no reading" sentinel the row filters,
    /// so the largest reportable count is `u32::MAX - 1` per channel — which the
    /// saturating fold turns into `u32::MAX` correctable.
    #[test]
    fn ecc_row_fits_content_width_at_the_u32_maximum() {
        let (device, telem, mut smbus, bw) = worst_case();
        smbus.gddr_corr_errs = [Some(u32::MAX - 1); 4];
        smbus.gddr_uncorr_errs = Some(u32::MAX - 1);

        let rows = build_stats_sidebar_rows(&device, Some(&telem), Some(&smbus), bw, false);
        let ecc: Vec<_> = rows
            .iter()
            .filter(|r| {
                r.spans
                    .first()
                    .is_some_and(|s| s.content.starts_with("ECC"))
            })
            .collect();
        assert_eq!(ecc.len(), 1, "the ECC row must still render at max counts");
        for row in &rows {
            let cols = line_cols(row);
            let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                cols <= STATS_CONTENT_W,
                "row {:?} is {} columns; the sidebar interior is {} and clips silently",
                text,
                cols,
                STATS_CONTENT_W
            );
        }
    }

    /// The thermal-trip row must apply the same "no reading" filter its
    /// neighbours do.
    ///
    /// A card whose firmware doesn't implement THERM_TRIP_COUNT leaves the
    /// register at all-ones, and this row renders any non-zero count in alarm
    /// red — so without the filter a perfectly healthy p150/p300 shows
    /// `Trips 4294967295 thermal`, i.e. a fabricated report that the card has
    /// thermally shut down. That is worse than a missing row by a wide margin:
    /// it is the single most alarming thing the sidebar can say.
    ///
    /// Both spellings the sources use are covered: sysfs hands us the raw
    /// decimal, tt-smi's JSON hands us the hex.
    #[test]
    fn trips_row_is_absent_for_the_no_reading_sentinel() {
        let (device, telem, smbus, bw) = worst_case();

        let trips_rows = |s: &SmbusTelemetry| -> Vec<String> {
            build_stats_sidebar_rows(&device, Some(&telem), Some(s), bw, false)
                .iter()
                .filter(|r| {
                    r.spans
                        .first()
                        .is_some_and(|sp| sp.content.starts_with("Trips"))
                })
                .map(|r| r.spans.iter().map(|sp| sp.content.as_ref()).collect())
                .collect()
        };

        for sentinel in ["4294967295", "0xFFFFFFFF", "0xffffffff"] {
            let mut s = smbus.clone();
            s.therm_trip_count = Some(sentinel.to_string());
            assert!(
                trips_rows(&s).is_empty(),
                "{sentinel} is 'no reading', not 4.3 billion thermal shutdowns; \
                 got rows {:?}",
                trips_rows(&s)
            );
        }

        // …and a real trip count must still raise the alarm. `worst_case()`
        // carries 2 trips; without this half the test would pass by deleting
        // the row entirely.
        let real = trips_rows(&smbus);
        assert_eq!(real.len(), 1, "a real trip count must still render");
        assert!(
            real[0].contains('2'),
            "the count itself must survive: {:?}",
            real[0]
        );
    }

    /// Compact mode drops the secondary rows and must stay well inside budget.
    #[test]
    fn compact_sidebar_fits_panel_interior() {
        let (device, telem, smbus, bw) = worst_case();
        let rows = build_stats_sidebar_rows(&device, Some(&telem), Some(&smbus), bw, true);
        // Compact keeps only Power, ETH, Temp and FW.
        assert_eq!(rows.len(), 4);
        assert!(rows.len() <= INTERIOR_H);
    }

    /// A device with no telemetry and no SMBUS yet (first frame, or a backend
    /// that has nothing for it) still renders its core rows and nothing more.
    #[test]
    fn sidebar_with_no_data_renders_core_rows_only() {
        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );
        let rows = build_stats_sidebar_rows(&device, None, None, None, false);
        // Power, ETH (architectural-max fallback), Temp and FW — the four rows
        // that render unconditionally; no optional rows.
        assert_eq!(rows.len(), 4);
        assert!(rows.len() <= INTERIOR_H);
    }

    /// The numerators here read `?`, not `0`: with no SMBUS block (or none
    /// carrying ETH_LIVE_STATUS) the liveness of those ports is simply not
    /// measured, and this row must not report a measurement it never made —
    /// see `eth_row_says_unknown_not_zero_when_liveness_is_not_reported`. What
    /// this test is actually about, the *denominator's* fallback, is unchanged.
    ///
    /// The ETH row's "SMBUS absent entirely → architectural maximum" fallback
    /// must be reachable.
    ///
    /// Regression companion to the sysfs `Some(all-None)` fix: while
    /// `smbus_telemetry()` returned an empty block for every device, this branch
    /// was dead and the row rendered `0/? live` instead of `0/24 live` on
    /// Blackhole. Asserted here on the row text because that branch is chosen by
    /// `smbus.is_some()`.
    #[test]
    fn eth_row_falls_back_to_arch_max_when_smbus_absent() {
        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );
        assert_eq!(
            device.architecture,
            crate::models::Architecture::Blackhole,
            "fixture must be a Blackhole for the 24-port maximum"
        );

        let rows = build_stats_sidebar_rows(&device, None, None, None, false);
        let eth = rows[1]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>();
        assert!(
            eth.contains("?/24 live"),
            "no SMBUS → architectural max denominator; got {eth:?}"
        );

        // With an SMBUS block present but ENABLED_ETH = 0, the row must NOT
        // invent a total (this is the branch that was masking the one above).
        let smbus = SmbusTelemetry::new();
        let rows = build_stats_sidebar_rows(&device, None, Some(&smbus), None, false);
        let eth = rows[1]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>();
        assert!(
            eth.contains("?/? live"),
            "SMBUS present but no enabled mask → unknown total; got {eth:?}"
        );
    }

    /// An unreported liveness mask must read as unknown, not as "all links
    /// down". The denominator already distinguishes these (`0/?` when
    /// ENABLED_ETH is missing); the numerator did not, so a firmware or tt-smi
    /// build that omits ETH_LIVE_STATUS while still reporting ENABLED_ETH
    /// rendered a confident `0/12 live` under twelve dark dots — on a card
    /// whose links were all up.
    ///
    /// Reproduced end-to-end before this test existed: a real `tt-smi -s`
    /// snapshot off this box with only ETH_LIVE_STATUS deleted, served back
    /// through `--tt-smi-path`, printed exactly `ETH ············ 0/12 live`.
    #[test]
    fn eth_row_says_unknown_not_zero_when_liveness_is_not_reported() {
        let device = Device::new(0, "p300c".into(), "0000:01:00.0".into(), "N/A".into());

        let mut unknown = SmbusTelemetry::new();
        unknown.enabled_eth = Some(0x3edf); // 12 ports provisioned
        unknown.eth_live_status = None; // ...but liveness not reported
        let row = |s: &SmbusTelemetry| {
            build_stats_sidebar_rows(&device, None, Some(s), None, false)[1]
                .spans
                .iter()
                .map(|sp| sp.content.as_ref())
                .collect::<String>()
        };

        let eth = row(&unknown);
        assert!(
            eth.contains("?/12 live"),
            "unreported liveness must read as unknown against a known total; got {eth:?}"
        );
        assert!(
            !eth.contains("0/12"),
            "must not claim a measurement of zero it never made; got {eth:?}"
        );
        assert!(
            !eth.contains('\u{00b7}') && !eth.contains('\u{25cf}'),
            "a dot means live-or-not; with no liveness data there is nothing \
             to draw dots from, so none may be drawn; got {eth:?}"
        );

        // The discriminating half: a real measurement of zero is a genuine
        // all-links-down alarm and must stay exactly as loud as it was.
        let mut all_down = SmbusTelemetry::new();
        all_down.enabled_eth = Some(0x3edf);
        all_down.eth_live_status = Some(0);
        let eth = row(&all_down);
        assert!(
            eth.contains("0/12 live"),
            "a measured zero is a real fault and must still read 0/12; got {eth:?}"
        );
        assert!(
            eth.contains('\u{00b7}'),
            "measured-down ports still draw their dark dots; got {eth:?}"
        );
    }

    /// The new GDDR summary row must report real per-channel trained/harvested/
    /// BIST-fail counts when `gddr_telemetry` is present — not just render
    /// *some* row, and not fall back to the old packed-pair-only behavior.
    #[test]
    fn gddr_summary_row_shows_trained_harvested_bist_fail_counts_when_present() {
        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );

        let mut smbus = SmbusTelemetry::new();
        smbus.gddr_telemetry = Some(GddrTelemetry {
            channels: vec![
                // Healthy, trained channel.
                GddrChannel {
                    channel: 0,
                    harvested: false,
                    enabled: true,
                    training_pass: true,
                    bist_pass: true,
                    temp_top: Some(50.0),
                    temp_bottom: Some(52.0),
                    ..Default::default()
                },
                // Harvested channel — excluded from trained/BIST-fail counts.
                GddrChannel {
                    channel: 1,
                    harvested: true,
                    enabled: false,
                    training_pass: false,
                    bist_pass: false,
                    ..Default::default()
                },
                // BIST-failed, non-harvested channel.
                GddrChannel {
                    channel: 2,
                    harvested: false,
                    enabled: true,
                    training_pass: true,
                    bist_pass: false,
                    temp_top: Some(55.0),
                    temp_bottom: Some(57.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });

        let rows = build_stats_sidebar_rows(&device, None, Some(&smbus), None, false);
        let gddr_row = rows
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .find(|text| text.contains(" hv·") && text.contains(" flt"));

        let text = gddr_row.expect(
            "expected a GDDR summary row mentioning harvested/BIST counts when \
             gddr_telemetry is present",
        );
        assert!(
            text.contains("2/3 trn"),
            "expected 2 of 3 non-harvested channels to have training_pass set \
             (BIST failure is independent of training); got {text:?}"
        );
        assert!(
            text.contains("1 hv"),
            "expected exactly 1 harvested channel; got {text:?}"
        );
        assert!(
            text.contains("1 flt"),
            "expected exactly 1 BIST-failed channel; got {text:?}"
        );
    }

    /// With no `gddr_telemetry` at all (older tt-smi / sysfs / luwen), the
    /// summary row must not appear — distinguishing "real per-channel counts
    /// shown" from "generic/absent behavior" is the whole point of this row.
    #[test]
    fn gddr_summary_row_absent_when_gddr_telemetry_missing() {
        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );
        let smbus = SmbusTelemetry::new();

        let rows = build_stats_sidebar_rows(&device, None, Some(&smbus), None, false);
        let has_gddr_summary = rows.iter().any(|l| {
            let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
            text.contains(" trn·") && text.contains(" hv·") && text.contains(" flt")
        });
        assert!(
            !has_gddr_summary,
            "no gddr_telemetry present → summary row must not render"
        );
    }

    /// Pull the ECC row's rendered text out of a sidebar, if it rendered.
    fn ecc_row_text(rows: &[ratatui::text::Line<'static>]) -> Option<String> {
        rows.iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .find(|t| t.contains("uncorr"))
    }

    /// The ECC row must sum tt-smi ≥ 6.3.0's **per-channel directional**
    /// counters when `gddr_telemetry` is present, not the packed aggregate
    /// registers.
    ///
    /// The two sources deliberately disagree in this fixture (packed = 0/0,
    /// per-channel = 12 corr / 5 uncorr) — otherwise the test could not tell
    /// which path produced the numbers. Harvested channels carry non-zero
    /// counters that must NOT be counted: an unpowered module's counters
    /// aren't a measurement.
    #[test]
    fn ecc_row_sums_per_channel_counters_when_gddr_telemetry_present() {
        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );

        let mut smbus = SmbusTelemetry::new();
        // Packed aggregates say "no errors" — if the row reads these, it will
        // not render at all and the assertions below fail.
        smbus.gddr_corr_errs = [Some(0), Some(0), Some(0), Some(0)];
        smbus.gddr_uncorr_errs = Some(0);
        smbus.gddr_telemetry = Some(GddrTelemetry {
            channels: vec![
                GddrChannel {
                    channel: 0,
                    harvested: false,
                    enabled: true,
                    training_pass: true,
                    bist_pass: true,
                    corr_rd: Some(4),
                    corr_wr: Some(3),
                    uncorr_rd: Some(2),
                    uncorr_wr: Some(1),
                    ..Default::default()
                },
                GddrChannel {
                    channel: 1,
                    harvested: false,
                    enabled: true,
                    training_pass: true,
                    bist_pass: true,
                    corr_rd: Some(5),
                    corr_wr: Some(0),
                    uncorr_rd: Some(0),
                    uncorr_wr: Some(2),
                    ..Default::default()
                },
                // Harvested: counters present but must be excluded.
                GddrChannel {
                    channel: 2,
                    harvested: true,
                    enabled: false,
                    corr_rd: Some(900),
                    corr_wr: Some(900),
                    uncorr_rd: Some(900),
                    uncorr_wr: Some(900),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });

        let rows = build_stats_sidebar_rows(&device, None, Some(&smbus), None, false);
        let text = ecc_row_text(&rows).expect(
            "ECC row must render off the per-channel sums even though the packed \
             aggregate registers read zero",
        );
        // 4+3+5+0 = 12 correctable, 2+1+0+2 = 5 uncorrectable; the harvested
        // channel's 1800 correctable and 1800 uncorrectable are excluded.
        assert!(
            text.contains("5 uncorr") && text.contains("12 corr"),
            "expected the per-channel sums (5 uncorr · 12 corr); got {text:?}"
        );
    }

    /// …and with no `gddr_telemetry`, the packed-aggregate path is unchanged.
    #[test]
    fn ecc_row_falls_back_to_packed_aggregate_when_gddr_telemetry_missing() {
        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );

        let mut smbus = SmbusTelemetry::new();
        smbus.gddr_corr_errs = [Some(3), Some(0), Some(1), Some(u32::MAX)];
        smbus.gddr_uncorr_errs = Some(1);
        assert!(smbus.gddr_telemetry.is_none());

        let rows = build_stats_sidebar_rows(&device, None, Some(&smbus), None, false);
        let text = ecc_row_text(&rows).expect("packed-aggregate ECC row must still render");
        assert!(
            text.contains("1 uncorr") && text.contains("4 corr"),
            "expected the packed sums with the 0xFFFFFFFF sentinel dropped \
             (1 uncorr · 4 corr); got {text:?}"
        );
    }

    /// Pull the "GDDR T" temp row's rendered text out of a sidebar, if it rendered.
    fn gddr_temp_row_text(rows: &[ratatui::text::Line<'static>]) -> Option<String> {
        rows.iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .find(|t| t.starts_with("GDDR T"))
    }

    /// Regression test: a non-empty `gddr_telemetry.channels` whose every
    /// non-harvested channel's temp fields are `None` (missing/malformed
    /// field — the same gap `json.rs`'s `str_u64(...).unwrap_or(0)` leaves
    /// for ECC counters) must still fall back to the packed `gddr_temps`
    /// reading, not silently drop the row. `Some(vec![])` is not the same
    /// as "no real data present".
    #[test]
    fn gddr_temp_row_falls_back_to_packed_when_real_channels_have_no_temps() {
        use crate::models::telemetry::{GddrChannel, GddrTelemetry, GddrTempPair};

        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );

        let mut smbus = SmbusTelemetry::new();
        // Packed pair temps: real, nonzero readings.
        smbus.gddr_temps[0] = Some(GddrTempPair([54.0, 56.0, 55.0, 57.0]));
        // Real gddr_telemetry present and non-empty, but every channel's
        // temp fields are None -- exactly what a malformed/missing field
        // looks like after json.rs's tolerant parsing.
        smbus.gddr_telemetry = Some(GddrTelemetry {
            speed: Some("16G".to_string()),
            max_temp: None,
            enabled_mask: Some(0xff),
            channels: vec![GddrChannel {
                channel: 0,
                harvested: false,
                enabled: true,
                training_pass: true,
                bist_pass: true,
                temp_top: None,
                temp_bottom: None,
                ..Default::default()
            }],
        });

        let rows = build_stats_sidebar_rows(&device, None, Some(&smbus), None, false);
        let text = gddr_temp_row_text(&rows).expect(
            "GDDR T row must fall back to the packed reading when the real \
             channel list yields no usable temps, not disappear entirely",
        );
        assert!(
            text.contains("54") && text.contains("57"),
            "expected the packed pair reading (54°→57°C); got {text:?}"
        );
    }

    /// Same gap, ECC row: a non-empty `gddr_telemetry.channels` whose every
    /// non-harvested channel's counters happen to be zero (a missing field
    /// defaults to 0 in the parser, indistinguishable from a real zero
    /// reading) must still fall back to the packed aggregate when it holds
    /// real, nonzero counts — not silently report "no errors".
    #[test]
    fn ecc_row_falls_back_to_packed_when_real_channels_read_all_zero() {
        use crate::models::telemetry::{GddrChannel, GddrTelemetry};

        let device = Device::new(
            0,
            "p150a".to_string(),
            "0000:01:00.0".to_string(),
            String::new(),
        );

        let mut smbus = SmbusTelemetry::new();
        smbus.gddr_corr_errs = [Some(3), Some(0), Some(1), Some(0)];
        smbus.gddr_uncorr_errs = Some(1);
        smbus.gddr_telemetry = Some(GddrTelemetry {
            speed: Some("16G".to_string()),
            max_temp: None,
            enabled_mask: Some(0xff),
            channels: vec![GddrChannel {
                channel: 0,
                harvested: false,
                enabled: true,
                training_pass: true,
                bist_pass: true,
                corr_rd: Some(0),
                corr_wr: Some(0),
                uncorr_rd: Some(0),
                uncorr_wr: Some(0),
                ..Default::default()
            }],
        });

        let rows = build_stats_sidebar_rows(&device, None, Some(&smbus), None, false);
        let text = ecc_row_text(&rows).expect(
            "ECC row must fall back to the packed aggregate when the real \
             channel list reads all-zero but the packed registers hold real \
             counts, not silently report no errors",
        );
        assert!(
            text.contains("1 uncorr") && text.contains("4 corr"),
            "expected the packed sums (1 uncorr · 4 corr); got {text:?}"
        );
    }
}

/// Rendering tests for the global status bar's `tt-smi -r` segment: where it
/// sits, how it shares the row with the hotkeys and chip telemetry, and that
/// nothing is ever cut mid-label.
#[cfg(test)]
mod reset_statusbar_tests {
    use super::reset_status::ResetSegment;
    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::backend::TelemetryBackend;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// Hotkey groups as `(key, label)`, in draw order (non-Insights modes).
    const GROUPS: [(&str, &str); 8] = [
        ("v", "cycle"),
        ("a", "arcade"),
        ("d", "defrag"),
        ("l", "legend"),
        ("?", "help"),
        ("!", "explain"),
        ("/", "cmd"),
        ("q", "quit"),
    ];

    fn seg(done: bool) -> ResetSegment {
        if done {
            ResetSegment {
                text: "✓ tt-smi -r done".into(),
                short: "✓ tt-smi -r done".into(),
                done: true,
            }
        } else {
            ResetSegment {
                text: "⟳ tt-smi -r · all chips · resetting".into(),
                short: "⟳ tt-smi -r · resetting".into(),
                done: false,
            }
        }
    }

    fn backend() -> MockBackend {
        let mut b = MockBackend::new(2);
        b.init().expect("mock init");
        b.update().expect("mock update");
        b
    }

    /// Draws the bar into a `width` x 3 terminal and returns the bottom row
    /// as text plus the foreground colour of its first non-space cell.
    fn draw_bar(
        b: &MockBackend,
        width: u16,
        seg: Option<&ResetSegment>,
        hints: bool,
    ) -> (String, Option<ratatui::style::Color>) {
        let mut term = Terminal::new(TestBackend::new(width, 3)).expect("terminal");
        term.draw(|f| {
            render_global_statusbar(
                f,
                b,
                DisplayMode::Grid,
                hints.then_some("12.0fps"),
                hints.then_some("⏷30"),
                hints.then_some("◉ serving :8080 · 2 clients"),
                None,
                seg,
            )
        })
        .expect("draw");
        let buf = term.backend().buffer();
        let row = u16::try_from(buf.area.height - 1).unwrap();
        let mut text = String::new();
        let mut fg = None;
        for x in 0..buf.area.width {
            let c = &buf[(x, row)];
            if fg.is_none() && c.symbol() != " " {
                fg = Some(c.fg);
            }
            text.push_str(c.symbol());
        }
        (text, fg)
    }

    /// The chip telemetry as drawn on a very wide bar (everything fits).
    fn telemetry(b: &MockBackend) -> String {
        let (wide, _) = draw_bar(b, 400, None, false);
        let d = &b.devices()[0];
        let label = format!("{}{}", d.architecture.abbrev(), d.index);
        let at = wide.find(&label).expect("chip label on a wide bar");
        wide[at..].trim_end().to_string()
    }

    fn collapse(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    const WIDTHS: [u16; 6] = [20, 40, 60, 80, 100, 134];

    #[test]
    fn segment_is_whole_or_absent_at_every_width() {
        let b = backend();
        for hints in [false, true] {
            for done in [false, true] {
                for w in WIDTHS {
                    let s = seg(done);
                    let (row, _) = draw_bar(&b, w, Some(&s), hints);
                    if row.contains("tt-smi") {
                        assert!(
                            row.contains(&s.text) || row.contains(&s.short),
                            "w={w} hints={hints} done={done}: partial segment in {row:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn segment_appears_first_and_shows_in_full_when_there_is_room() {
        let b = backend();
        let s = seg(false);
        let (row, _) = draw_bar(&b, 134, Some(&s), false);
        let at_seg = row.find(&s.text).expect("full segment at 134");
        let at_first_key = row.find(" cycle").unwrap_or(usize::MAX);
        assert!(
            at_seg < at_first_key,
            "segment must precede the hotkeys: {row:?}"
        );
        assert!(row.trim_start().starts_with("⟳ tt-smi -r"), "{row:?}");
    }

    #[test]
    fn segment_is_drawn_in_teal_while_resetting_and_green_when_done() {
        let b = backend();
        let (_, fg) = draw_bar(&b, 134, Some(&seg(false)), false);
        assert_eq!(fg, Some(colors::rgb(0x74, 0xC5, 0xDF)));
        let (_, fg) = draw_bar(&b, 134, Some(&seg(true)), false);
        assert_eq!(fg, Some(colors::rgb(0x6F, 0xAB, 0xA0)));
    }

    #[test]
    fn hotkey_groups_are_dropped_whole_never_cut() {
        let b = backend();
        for seg_on in [false, true] {
            for hints in [false, true] {
                for w in WIDTHS {
                    let s = seg(false);
                    let (row, _) = draw_bar(&b, w, seg_on.then_some(&s), hints);
                    for chunk in row.split('│') {
                        let words: Vec<&str> = chunk.split_whitespace().collect();
                        if let Some((k, l)) = GROUPS.iter().find(|(k, _)| words.first() == Some(k))
                        {
                            assert_eq!(
                                collapse(chunk),
                                format!("{k} {l}"),
                                "w={w} seg={seg_on} hints={hints}: cut group in {row:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn segment_displaces_hotkeys_from_the_right() {
        // Pick the exact width at which hotkeys plus telemetry just fit; the
        // segment then has to push the last hotkey groups out.
        let b = backend();
        let (wide, _) = draw_bar(&b, 400, None, false);
        let w = u16::try_from(wide.trim_end().chars().count() + 1).unwrap();
        let (without, _) = draw_bar(&b, w, None, false);
        assert!(without.contains(" quit"), "{without:?}");
        let (with, _) = draw_bar(&b, w, Some(&seg(false)), false);
        assert!(
            with.contains("⟳ tt-smi -r · all chips · resetting"),
            "{with:?}"
        );
        assert!(
            !with.contains(" quit"),
            "quit should have been dropped: {with:?}"
        );
        assert!(with.contains(" cycle"), "leftmost group stays: {with:?}");
    }

    #[test]
    fn chip_telemetry_is_unchanged_by_the_segment() {
        let b = backend();
        let tele = telemetry(&b);
        for w in [100u16, 134] {
            let (plain, _) = draw_bar(&b, w, None, false);
            let (with, _) = draw_bar(&b, w, Some(&seg(false)), false);
            assert!(plain.contains(&tele), "w={w} plain {plain:?}");
            assert!(with.contains(&tele), "w={w} with {with:?}");
        }
    }

    #[test]
    fn telemetry_survives_whenever_it_fits_at_all() {
        let b = backend();
        let tele = telemetry(&b);
        let tele_w = reset_status::text_width(&tele);
        for hints in [false, true] {
            for w in WIDTHS {
                if (w as usize) < tele_w + 1 {
                    continue;
                }
                let (row, _) = draw_bar(&b, w, Some(&seg(false)), hints);
                assert!(row.contains(&tele), "w={w} hints={hints}: {row:?}");
            }
        }
    }

    #[test]
    fn very_narrow_widths_do_not_panic() {
        let b = backend();
        for w in [1u16, 2, 3, 5, 8, 12] {
            for hints in [false, true] {
                draw_bar(&b, w, Some(&seg(false)), hints);
                draw_bar(&b, w, Some(&seg(true)), hints);
                draw_bar(&b, w, None, hints);
            }
        }
    }
}

/// Tests for the Insights layout helpers and the inset drawn beside the
/// process table.
#[cfg(test)]
mod insights_inset_tests {
    use super::*;
    use crate::models::{Device, SmbusTelemetry, Telemetry};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::widgets::Widget;
    use ratatui::Terminal;
    use std::hash::{Hash, Hasher};

    /// A backend with fixed values. The mock backend draws OS-seeded noise,
    /// which would change a pinned buffer hash from run to run.
    struct Fixed {
        devices: Vec<Device>,
        telem: Vec<Telemetry>,
        smbus: SmbusTelemetry,
    }

    impl Fixed {
        /// `n` p300 boards at a steady 80 W.
        fn new(n: usize) -> Fixed {
            let devices: Vec<Device> = (0..n)
                .map(|i| {
                    Device::new(
                        i,
                        "p300".to_string(),
                        format!("0000:{:02x}:00.0", i + 1),
                        format!("(0,{i})"),
                    )
                })
                .collect();
            let telem = devices
                .iter()
                .map(|_| {
                    let mut t = Telemetry::new();
                    t.power = Some(80.0);
                    t
                })
                .collect();
            Fixed {
                devices,
                telem,
                smbus: SmbusTelemetry::new(),
            }
        }
    }

    impl TelemetryBackend for Fixed {
        fn init(&mut self) -> crate::error::BackendResult<()> {
            Ok(())
        }
        fn update(&mut self) -> crate::error::BackendResult<()> {
            Ok(())
        }
        fn devices(&self) -> &[Device] {
            &self.devices
        }
        fn telemetry(&self, i: usize) -> Option<&Telemetry> {
            self.telem.get(i)
        }
        fn smbus_telemetry(&self, _i: usize) -> Option<&SmbusTelemetry> {
            Some(&self.smbus)
        }
        fn backend_info(&self) -> String {
            "fixed".into()
        }
    }

    /// A few fixed process rows.
    fn proc_rows() -> Vec<crate::workload::ProcRow> {
        (0..4)
            .map(|i| crate::workload::ProcRow {
                pid: 1000 + i,
                name: format!("proc-{i}"),
                cpu_pct: 10.0 * i as f32,
                mem_bytes: 1 << 28,
                inference: None,
                active: false,
                tt: None,
            })
            .collect()
    }

    /// Hash of every cell's symbol and style.
    fn buffer_hash(buf: &Buffer) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for c in buf.content() {
            c.symbol().hash(&mut h);
            format!("{:?}{:?}{:?}", c.fg, c.bg, c.modifier).hash(&mut h);
        }
        h.finish()
    }

    /// Draw Insights for `n` devices into a `w` x `h` terminal, zoomed to
    /// the page at `zoom`, with `inset` beside the process table when given.
    fn draw(
        w: u16,
        h: u16,
        n: usize,
        zoom: Option<usize>,
        inset: Option<&crate::animation::Die3dView>,
    ) -> Buffer {
        let backend = Fixed::new(n);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let rows = proc_rows();
        let cli = crate::cli::Cli::bench_default();
        let particles = std::collections::HashMap::new();
        let baseline = crate::animation::baseline::AdaptiveBaseline::new();
        term.draw(|f| {
            render_insights(
                f,
                &backend,
                &rows,
                0,
                None,
                &cli,
                &particles,
                &baseline,
                0,
                zoom,
                12.5,
                1 << 30,
                1 << 33,
                false,
                None,
                inset,
                None,
                0.0,
                &grid_bus::ChipFlags::default(),
                #[cfg(all(target_os = "linux", feature = "linux-procfs"))]
                &std::collections::HashMap::new(),
            );
        })
        .unwrap();
        term.backend().buffer().clone()
    }

    /// The inset rect for `n` devices at `w` x `h`, as the helper gives it.
    fn rect_for(w: u16, h: u16, n: usize, zoom: Option<usize>) -> Option<Rect> {
        let backend = Fixed::new(n);
        let panel = insights_panel_devices(&backend.devices, zoom);
        insights_inset_rect(Rect::new(0, 0, w, h), panel)
    }

    /// The row of `buf` at `y` as text, over columns `x0..x1`.
    fn row_text(buf: &Buffer, y: u16, x0: u16, x1: u16) -> String {
        (x0..x1).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn the_inset_rect_needs_122_by_16() {
        let r = rect_for(150, 42, 2, None).expect("two chips at 150 x 42 fit an inset");
        assert_eq!(r.width, 52);
        assert_eq!(r.width, INSET_W);
        assert_eq!(r.x + r.width, 150, "the rect sits on the right edge");
        assert!(r.height >= INSET_MIN_H);
        assert!(
            rect_for(150, 42, 4, None).is_none(),
            "four chips leave the table under 16 rows"
        );
        assert!(
            rect_for(121, 42, 2, None).is_none(),
            "121 columns leave the table under 70"
        );
        assert!(rect_for(122, 42, 2, None).is_some());
        // Height: find the shortest screen that has an inset for two chips;
        // the process area there is exactly 16 rows (after the status row).
        let min_h = (10..=60u16)
            .find(|&h| rect_for(150, h, 2, None).is_some())
            .expect("some height has an inset");
        let r = rect_for(150, min_h, 2, None).unwrap();
        assert_eq!(r.height, 16, "the least inset height is 16");
        assert!(
            rect_for(150, min_h - 1, 2, None).is_none(),
            "15 rows give no inset"
        );
    }

    #[test]
    fn the_process_table_keeps_70_columns() {
        let backend = Fixed::new(2);
        for w in 122..=200u16 {
            let area = Rect::new(0, 0, w, 42);
            let chunks = insights_chunks(area, &backend.devices);
            let inset = insights_inset_rect(area, &backend.devices)
                .unwrap_or_else(|| panic!("no inset at width {w}"));
            assert!(
                chunks[2].width - inset.width >= TABLE_MIN_W,
                "table is {} wide at width {w}",
                chunks[2].width - inset.width
            );
        }
    }

    /// Check one state: the inset's glyphs lie in the helper's rect, and the
    /// process table's text does not.
    fn check_rect_matches(w: u16, h: u16, n: usize, zoom: Option<usize>) {
        let backend = Fixed::new(n);
        let r = rect_for(w, h, n, zoom).expect("this state has an inset");
        let mut view = crate::animation::Die3dView::inset(r.width as usize, r.height as usize);
        view.update(&backend, None, 0.0);
        let with = draw(w, h, n, zoom, Some(&view));
        let without = draw(w, h, n, zoom, None);

        // The cards and header above the process panel are unchanged.
        for y in 0..r.y {
            assert_eq!(
                row_text(&with, y, 0, w),
                row_text(&without, y, 0, w),
                "row {y} above the panel"
            );
        }
        // Inside the rect, every cell is what the inset's lines draw there.
        let mut expect = Buffer::empty(Rect::new(0, 0, r.width, r.height));
        Paragraph::new(view.render(None, 0.0)).render(expect.area, &mut expect);
        let mut any_glyph = false;
        for dy in 0..r.height {
            for dx in 0..r.width {
                let got = with[(r.x + dx, r.y + dy)].symbol();
                assert_eq!(got, expect[(dx, dy)].symbol(), "inset cell ({dx},{dy})");
                any_glyph |= got.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c));
            }
        }
        assert!(any_glyph, "the inset drew a braille scene");
        // The process table is left of the rect and its text stays there.
        let mut found = false;
        for y in r.y..r.y + r.height {
            let left = row_text(&with, y, 0, r.x);
            let right = row_text(&with, y, r.x, w);
            found |= left.contains("proc-0");
            assert!(!right.contains("proc-") && !right.contains("Processes"));
        }
        assert!(found, "process rows draw left of the rect");
    }

    /// The inset's width and minimum height are the size a two-die board
    /// needs for its scene: the rows above the caption hold braille glyphs,
    /// and the text summary does not take their place.
    #[test]
    fn the_inset_size_draws_a_two_die_board_scene() {
        let backend = Fixed::new(2);
        let mut view = crate::animation::Die3dView::inset(INSET_W as usize, INSET_MIN_H as usize);
        view.update(&backend, None, 0.0);
        let rows = view.render(None, 0.0);
        assert_eq!(rows.len(), INSET_MIN_H as usize);
        let scene_rows = &rows[..rows.len() - 1];
        let braille = scene_rows
            .iter()
            .flat_map(|line| line.spans.iter())
            .flat_map(|span| span.content.chars())
            .filter(|c| ('\u{2800}'..='\u{28FF}').contains(c))
            .count();
        assert!(braille > 0, "the scene rows hold braille glyphs");
    }

    #[test]
    fn the_rect_matches_the_renderer() {
        check_rect_matches(150, 42, 2, None);
        check_rect_matches(122, 42, 2, None);
        check_rect_matches(200, 50, 1, None);
    }

    #[test]
    fn a_zoomed_slice_uses_the_slice_for_the_rect() {
        // 40 devices zoomed to the last page of 2: the card height comes from
        // the slice of devices shown.
        assert!(rect_for(150, 42, 40, Some(38)).is_some());
        check_rect_matches(150, 42, 40, Some(38));
        let backend = Fixed::new(40);
        assert_eq!(insights_panel_devices(&backend.devices, Some(38)).len(), 2);
        assert_eq!(insights_panel_devices(&backend.devices, Some(99)).len(), 0);
        assert_eq!(insights_panel_devices(&backend.devices, None).len(), 40);
    }

    #[test]
    fn the_fleet_view_gets_the_rect_the_renderer_uses() {
        // 40 devices unzoomed draw the heat map, which is short, so the
        // panel has room and the renderer must use the helper's rect.
        assert!(rect_for(150, 42, 40, None).is_some());
        check_rect_matches(150, 42, 40, None);
        // Where the helper says there is no room, a view changes nothing.
        assert!(rect_for(150, 42, 4, None).is_none());
        let view = crate::animation::Die3dView::inset(52, 16);
        assert_eq!(
            buffer_hash(&draw(150, 42, 4, None, Some(&view))),
            buffer_hash(&draw(150, 42, 4, None, None))
        );
    }

    /// Buffer hashes taken on the code before `render_insights` was changed.
    ///
    /// The hashes were taken in a truecolor terminal, and colours are written
    /// differently without truecolor (`colors::rgb`), so the test says so
    /// instead of inheriting `COLORTERM` from whoever runs it. Without this it
    /// passed on a machine with `COLORTERM=truecolor` and failed on CI.
    #[test]
    fn no_inset_view_means_the_old_layout() {
        colors::with_truecolor(true, || {
            assert_eq!(
                buffer_hash(&draw(150, 42, 2, None, None)),
                363425789546536760
            );
            assert_eq!(
                buffer_hash(&draw(120, 40, 4, None, None)),
                12509307249848498318
            );
        });
    }

    /// Chips of a Wormhole board (no Blackhole among them).
    fn wormhole_devices(n: usize) -> Vec<Device> {
        (0..n)
            .map(|i| {
                Device::new(
                    i,
                    "n150".to_string(),
                    format!("0000:{:02x}:00.0", i + 1),
                    format!("(0,{i})"),
                )
            })
            .collect()
    }

    #[test]
    fn the_inset_is_created_when_there_is_room_and_a_blackhole_chip() {
        let backend = Fixed::new(2);
        let rect = inset_rect_for(150, 42, &backend.devices, None);
        assert!(rect.is_some());
        let mut inset = None;
        assert!(sync_inset(
            &mut inset,
            rect,
            has_drawable_chip(&backend.devices)
        ));
        let r = rect.unwrap();
        assert_eq!(
            inset.as_ref().expect("made").size(),
            (r.width as usize, r.height as usize)
        );
        // Not made where there is no room.
        let mut none = None;
        let small = inset_rect_for(100, 42, &backend.devices, None);
        assert!(!sync_inset(&mut none, small, true));
        assert!(none.is_none());
    }

    #[test]
    fn a_resize_below_the_threshold_hides_it_and_keeps_the_view() {
        let mut backend = Fixed::new(2);
        backend.telem[0].power = Some(120.0);
        let blackhole = has_drawable_chip(&backend.devices);
        let mut inset = None;
        let rect = inset_rect_for(150, 42, &backend.devices, None);
        assert!(sync_inset(&mut inset, rect, blackhole));
        // Feed it so it has load calibration and a camera worth keeping.
        for k in 0..20 {
            inset
                .as_mut()
                .unwrap()
                .update(&backend, None, k as f64 * 0.1);
        }
        let before = inset.as_ref().unwrap().kept_state();
        // Too narrow: hidden (not updated) but kept.
        let small = inset_rect_for(100, 42, &backend.devices, None);
        assert!(small.is_none());
        assert!(!sync_inset(&mut inset, small, blackhole));
        resize_inset(&mut inset, small);
        assert!(inset.is_some(), "the view survives being hidden");
        // Back above the threshold, at another size: resized, state intact.
        let big = inset_rect_for(160, 44, &backend.devices, None);
        assert!(sync_inset(&mut inset, big, blackhole));
        let view = inset.as_ref().unwrap();
        let b = big.unwrap();
        assert_eq!(view.size(), (b.width as usize, b.height as usize));
        assert_eq!(view.kept_state(), before);
    }

    #[test]
    fn leaving_insights_drops_the_inset() {
        assert!(leaves_insights(DisplayMode::Insights, DisplayMode::Grid));
        assert!(leaves_insights(DisplayMode::Insights, DisplayMode::Die3d));
        assert!(!leaves_insights(DisplayMode::Grid, DisplayMode::Insights));
        assert!(!leaves_insights(
            DisplayMode::Insights,
            DisplayMode::Insights
        ));
        // The loop's hook, as written there.
        let mut inset = Some(crate::animation::Die3dView::inset(52, 20));
        if leaves_insights(DisplayMode::Insights, DisplayMode::Grid) {
            inset = None;
        }
        assert!(inset.is_none());
    }

    #[test]
    fn no_drawable_chip_means_no_inset() {
        // Grayskull has no die in the view; Blackhole and Wormhole do, and so
        // does a host device with a unit grid.
        let mut devices = wormhole_devices(2);
        assert!(has_drawable_chip(&devices));
        for d in &mut devices {
            d.board_type = "e75".to_string();
            d.architecture = crate::models::Architecture::Grayskull;
        }
        assert!(!has_drawable_chip(&devices));
        assert!(has_drawable_chip(&Fixed::new(1).devices));
        let mut cpu = Device::new(0, "cpu-0".to_string(), "socket:0".to_string(), "".into());
        assert!(!has_drawable_chip(std::slice::from_ref(&cpu)));
        cpu.grid_override = Some((4, 4));
        assert!(has_drawable_chip(std::slice::from_ref(&cpu)));
        let rect = inset_rect_for(150, 42, &devices, None);
        assert!(rect.is_some(), "there is room; only the chip is missing");
        let mut none = None;
        assert!(!sync_inset(&mut none, rect, false));
        assert!(none.is_none());
        // An existing view is dropped when the chips go (backend swap).
        let mut inset = Some(crate::animation::Die3dView::inset(52, 20));
        assert!(!sync_inset(&mut inset, rect, false));
        assert!(inset.is_none());
    }
}

/// The bus wiring that lives in this module: the view names and the
/// status-bar hint.
#[cfg(test)]
mod bus_wiring_tests {
    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::bus::tui_bus::{Attach, TuiBus, TuiBusOptions};
    use ratatui::backend::TestBackend;

    /// Every mode has its stable lowercase name, and no two share one.
    #[test]
    fn every_mode_has_a_stable_view_name() {
        let all = [
            (DisplayMode::Insights, "insights"),
            (DisplayMode::Grid, "grid"),
            (DisplayMode::Starfield, "starfield"),
            (DisplayMode::MemoryCastle, "castle"),
            (DisplayMode::MemoryFlow, "flow"),
            (DisplayMode::Arcade, "arcade"),
            (DisplayMode::Defrag, "defrag"),
            (DisplayMode::InferenceMonitor, "inference"),
            (DisplayMode::HivemindSweeper, "hivemind"),
            (DisplayMode::Training, "training"),
            (DisplayMode::Die3d, "die3d"),
            (DisplayMode::Saga, "saga"),
        ];
        for (m, name) in all {
            assert_eq!(view_name(m), name);
        }
        // The `v` cycle visits only modes named above.
        let mut m = DisplayMode::Insights;
        for _ in 0..20 {
            assert!(all.iter().any(|(k, _)| *k == m));
            m = next_display_mode(m);
        }
    }

    fn mock() -> MockBackend {
        let mut b = MockBackend::new(2);
        b.init().unwrap();
        b.update().unwrap();
        b
    }

    fn bar(b: &MockBackend, bus_hint: Option<&str>) -> String {
        let mut term = Terminal::new(TestBackend::new(400, 3)).unwrap();
        term.draw(|f| {
            render_global_statusbar(f, b, DisplayMode::Grid, None, None, None, bus_hint, None)
        })
        .unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.width).map(|x| buf[(x, 2)].symbol()).collect()
    }

    /// A chip whose ARC heartbeat reads 0 shows `ARC!` after its readings; a
    /// healthy chip, and one that reports no heartbeat, show nothing.
    #[test]
    fn the_status_bar_flags_a_stalled_arc() {
        let mut b = mock();
        assert!(!bar(&b, None).contains("ARC!"));
        b.set_heartbeat_for_test(1, Some(0));
        let stalled = bar(&b, None);
        assert!(stalled.contains("ARC!"), "{stalled}");
        // Only the chip that stalled: one marker, after the second chip.
        assert_eq!(stalled.matches("ARC!").count(), 1, "{stalled}");
        b.set_heartbeat_for_test(1, None);
        assert!(
            !bar(&b, None).contains("ARC!"),
            "no heartbeat is not a stall"
        );
    }

    /// Past four chips the bar shows one average column, and the stalls are
    /// counted after it.
    #[test]
    fn the_averaged_status_bar_counts_stalled_arcs() {
        let mut b = MockBackend::new(6);
        b.init().unwrap();
        b.update().unwrap();
        b.set_heartbeat_for_test(0, Some(0));
        b.set_heartbeat_for_test(3, Some(0));
        let s = bar(&b, None);
        assert!(s.contains("ARC!×2"), "{s}");
    }

    /// A local bus adds nothing to the status bar, so a default run's bar is
    /// unchanged; an attached one names its socket.
    #[cfg(unix)]
    #[test]
    fn the_status_bar_names_an_attached_bus_and_not_a_local_one() {
        let b = mock();
        let opts = TuiBusOptions::from_cli(
            &<Cli as clap::Parser>::try_parse_from(["t", "--mock", "2"]).unwrap(),
            BackendType::Mock,
            "Mock",
        );
        let local = TuiBus::start(&opts, &b).unwrap();
        assert_eq!(bus_status_hint(&local), None);
        assert_eq!(bar(&b, bus_status_hint(&local).as_deref()), bar(&b, None));

        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("run").join("bus.sock");
        let _server =
            tt_toplike_bus::SocketServer::spawn(local.host().unwrap().bus().clone(), &sock)
                .unwrap();
        let attached = TuiBus::start(
            &TuiBusOptions {
                attach: Attach::Required(sock.clone()),
                ..opts
            },
            &b,
        )
        .unwrap();
        let hint = bus_status_hint(&attached).unwrap();
        // The served bus is a mock run, so the attached label says so.
        assert_eq!(hint, format!("bus: {} (mock)", sock.display()));
        assert!(bar(&b, Some(&hint)).contains(&hint));
    }
}

#[cfg(test)]
mod season_tag_tests {
    /// The TUI writes the saga's season into its bus header before it opens
    /// the bus, and the headless host does too (final review finding I4).
    /// `run_tui` needs a terminal, so the wiring is pinned by its source,
    /// as `config_read_tests` pins the config read; the tag itself is
    /// tested in `crate::saga::config` and end to end in the driver tests.
    #[test]
    fn both_hosts_record_the_season_before_the_bus_opens() {
        let src = include_str!("mod.rs");
        let run_tui = src.find("\npub fn run_tui(").expect("run_tui");
        let run_app = src.find("\nfn run_app(").expect("run_app");
        let body = &src[run_tui..run_app];
        let tag = body
            .find("write_season_tag(\n        &mut bus_opts.bus.header_tags,")
            .expect("run_tui writes the season tag into its bus options");
        let open = body
            .find("start_bus_after_panic_hook(&bus_opts")
            .expect("run_tui opens its bus");
        assert!(tag < open, "the tag is written before the bus opens");

        let bin = include_str!("../../bin/tui.rs");
        let main = bin
            .find("\nfn run_headless_main(")
            .expect("run_headless_main");
        let body = &bin[main..];
        let tag = body
            .find("write_season_tag(")
            .expect("the headless host writes the season tag");
        // Both the replay and the live host take their bus config after it.
        for user in ["let bus = bus_for(false);", "let bus = bus_for(synthetic);"] {
            let at = body.find(user).expect(user);
            assert!(tag < at, "{user} comes after the tag is written");
        }
    }
}

#[cfg(test)]
mod config_read_tests {
    /// The config file is read in `run_tui` before the terminal enters raw
    /// mode, and `run_app` (which runs in raw mode) reads no config file.
    #[test]
    fn the_config_is_read_before_raw_mode() {
        let src = include_str!("mod.rs");
        let run_tui = src.find("\npub fn run_tui(").expect("run_tui");
        let run_app = src.find("\nfn run_app(").expect("run_app");
        let read = "loaded_config = crate::config::load_config();";
        let raw = "enable_raw_mode().map_err(";
        let read_at = src[run_tui..run_app]
            .find(read)
            .expect("run_tui reads the config");
        let raw_at = src[run_tui..run_app]
            .find(raw)
            .expect("run_tui enables raw mode");
        assert!(read_at < raw_at, "the config is read before raw mode");
        // The test module (which quotes these names) comes after `run_app`.
        let app_end = src[run_app..]
            .find("\n}\n")
            .map_or(src.len(), |i| run_app + i);
        assert!(
            !src[run_app..app_end].contains("config::load_config"),
            "run_app reads no config file"
        );
    }

    /// The plugin host is built and `--viz` resolved in `run_tui`, before
    /// the backend, the bus, the saga and raw mode start, so an unknown id
    /// exits on an untouched terminal with nothing begun; `run_app` builds
    /// no host.
    #[test]
    fn plugins_are_resolved_before_anything_starts() {
        let src = include_str!("mod.rs");
        let run_tui = src.find("\npub fn run_tui(").expect("run_tui");
        let run_app = src.find("\nfn run_app(").expect("run_app");
        let body = &src[run_tui..run_app];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("run_tui has no `{needle}`"))
        };
        let host = at("viz_host::VizHost::new(");
        let start = at("viz.start_mode(cli)");
        assert!(host < start, "the host exists before --viz is resolved");
        // Stderr logging stays on until after the backend is made, as it
        // always was, so a backend start-up warning (no hardware, using the
        // mock) still reaches the terminal; the plugin scan logs before it.
        let quiet = at("crate::logging::disable_stderr();");
        assert!(
            at("factory::create_backend(") < quiet,
            "disable_stderr stays after create_backend"
        );
        assert!(host < quiet, "the plugin scan logs to stderr");
        for later in [
            "splash::start()",
            "factory::create_backend(",
            "start_bus_after_panic_hook(&",
            "crate::saga::start_for_tui(",
            "enable_raw_mode().map_err(",
        ] {
            assert!(start < at(later), "--viz is resolved before `{later}`");
        }
        let app_end = src[run_app..]
            .find("\n}\n")
            .map_or(src.len(), |i| run_app + i);
        assert!(
            !src[run_app..app_end].contains("VizHost::new"),
            "run_app builds no plugin host"
        );
    }
}
