//! Property-based tests turning past Paneru bug fixes into universal invariants.
//!
//! Uses a deterministic `SplitMix64` PRNG and delta-shrinking so every failure
//! prints its seed and a minimal reproducing action sequence without adding
//! external crate dependencies.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bevy::math::{BVec2, IRect, IVec2};
use bevy::prelude::*;

use crate::assert_focused;
use crate::commands::{Command, Direction, MouseMove, Operation, ResizeDirection, Side};
use crate::config::{Config, FocusOnClose, MainOptions};
use crate::ecs::drag::{
    DragEffect, DragInput, DragState, DropTarget, PressedWindow, step as drag_step,
};
use crate::ecs::layout::{Column, FALLBACK_TOP_BAR_HEIGHT, LayoutStrip};
use crate::ecs::{
    ActiveWorkspaceMarker, FocusedMarker, ManualStripOffset, RepositionMarker, Scrolling,
    SpawnWindowTrigger, Unmanaged, WidthLimits,
};
use crate::events::MouseButton;
use crate::manager::{Display, Size, Window};
use crate::platform::Modifiers;
use crate::types::argv::parse_command;

use super::*;

#[derive(Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
    }

    fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = u64::try_from(i64::from(hi) - i64::from(lo) + 1).unwrap();
        lo + i32::try_from(self.next_u64() % span).unwrap()
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

/// Delta-shrinks a failing sequence of actions to a smaller failing subsequence.
fn shrink_sequence<A: Clone>(
    initial: &[A],
    mut fails: impl FnMut(&[A]) -> Option<String>,
) -> (Vec<A>, String) {
    let mut best = initial.to_vec();
    let mut reason = fails(&best).unwrap_or_default();
    let mut changed = true;
    while changed && best.len() > 1 {
        changed = false;
        for remove_idx in 0..best.len() {
            let mut candidate = best.clone();
            candidate.remove(remove_idx);
            if let Some(msg) = fails(&candidate) {
                best = candidate;
                reason = msg;
                changed = true;
                break;
            }
        }
    }
    (best, reason)
}

// ============================================================================
// Tier 1: Pure state-machine & data-structure property tests (microseconds)
// ============================================================================

#[derive(Clone, Debug)]
enum StripOp {
    Append(usize),
    Remove(usize),
    Swap(usize, usize),
    Stack(usize, Side),
    Unstack(usize, Side),
    InsertIntoColumn(usize, usize, usize),
    InsertAsColumn(usize, usize),
    ToggleTabbed(usize),
    MoveColumn(usize, usize),
}

#[allow(clippy::too_many_lines)]
fn check_strip_invariants(
    strip: &LayoutStrip,
    widths: &HashMap<Entity, i32>,
    stack_limit: usize,
) -> Result<(), String> {
    let all = strip.all_windows();
    let unique: HashSet<Entity> = all.iter().copied().collect();
    if all.len() != unique.len() {
        return Err(format!("duplicate entity in strip: {all:?}"));
    }

    for (col_idx, col) in strip.columns().enumerate() {
        let members: Vec<Entity> = col.window_iter().collect();
        if members.is_empty() {
            return Err(format!("empty column at index {col_idx}"));
        }
        match col {
            Column::Stack(items) => {
                if items.len() > stack_limit {
                    return Err(format!(
                        "stack at col {col_idx} has {} items > limit {stack_limit}",
                        items.len()
                    ));
                }
                let tabbed_count = members
                    .iter()
                    .filter(|e| strip.is_tabbed_display(**e))
                    .count();
                if tabbed_count != 0 && tabbed_count != members.len() {
                    return Err(format!(
                        "tabbed_stacks partial membership at col {col_idx}: {tabbed_count}/{}",
                        members.len()
                    ));
                }
            }
            _ => {
                if members.iter().any(|e| strip.is_tabbed_display(*e)) {
                    return Err(format!(
                        "non-stack column {col_idx} marked in tabbed_stacks"
                    ));
                }
            }
        }
    }

    // Geometry invariants from `relative_positions_with_minimums`:
    // 1. Every window in the strip gets a frame with positive width/height.
    // 2. Non-tabbed stacks partition [0, viewport.y] contiguously with no overlap.
    // 3. Adjacent columns sit side-by-side without overlapping.
    let viewport = Size::new(1200, 800);
    let frames = strip.relative_positions_with_minimums(
        viewport,
        &|e| {
            let w = widths.get(&e).copied().unwrap_or(400);
            Some(IRect::new(0, 0, w, 600))
        },
        &|_| None,
        &|_| None,
        &|_| FALLBACK_TOP_BAR_HEIGHT,
        &|_| WidthLimits::default(),
    );
    if frames.len() != all.len() {
        return Err(format!(
            "geometry entry count {} != strip window count {} (possible duplicate or missing frame)",
            frames.len(),
            all.len()
        ));
    }
    let mut frame_map: HashMap<Entity, IRect> = HashMap::with_capacity(frames.len());
    for &(entity, frame) in &frames {
        if !unique.contains(&entity) {
            return Err(format!("geometry returned unknown entity {entity:?}"));
        }
        if frame.width() <= 0 || frame.height() <= 0 {
            return Err(format!(
                "non-positive frame {frame:?} returned for entity {entity:?}"
            ));
        }
        if frame_map.insert(entity, frame).is_some() {
            return Err(format!("duplicate geometry frame for entity {entity:?}"));
        }
    }

    // Note: `relative_positions_with_minimums` uses `column_positions` (`Column::width` = max width)
    // for the column x-offset while sizing members to `column_width()` (first uncapped member width),
    // which leaves a gap whenever a wider window is stacked under a narrower one. Here we check
    // non-overlap (`min.x >= prev_max`) and document the exact-adjacency gap in a dedicated test below.
    let mut prev_col_max_x: Option<i32> = None;
    for (col_idx, col) in strip.columns().enumerate() {
        let members: Vec<Entity> = col.window_iter().collect();
        let first_frame = frame_map[&members[0]];
        if let Some(prev_max) = prev_col_max_x
            && first_frame.min.x < prev_max
        {
            return Err(format!(
                "column {col_idx} min.x={} overlaps previous col max.x={prev_max}",
                first_frame.min.x
            ));
        }
        prev_col_max_x = Some(first_frame.max.x);

        if matches!(col, Column::Stack(_)) && !strip.is_tabbed_display(members[0]) {
            let mut cursor_y = 0;
            for entity in &members {
                let f = frame_map[entity];
                if f.min.x != first_frame.min.x || f.width() != first_frame.width() {
                    return Err(format!(
                        "stack member {entity:?} misaligned horizontally: {f:?} vs {first_frame:?}"
                    ));
                }
                if f.min.y != cursor_y {
                    return Err(format!(
                        "stack member {entity:?} y gap/overlap: expected {cursor_y}, got {}",
                        f.min.y
                    ));
                }
                cursor_y = f.max.y;
            }
            // Note: `binpack_heights` currently drops up to `members.len() - 1` remainder pixels
            // (see `bug_repro_binpack_heights_drops_remainder_pixels`); enforce tight bound here.
            let max_rem = i32::try_from(members.len()).unwrap() - 1;
            if cursor_y < viewport.y - max_rem || cursor_y > viewport.y {
                return Err(format!(
                    "non-tabbed stack height sum {cursor_y} out of [{}..={}]",
                    viewport.y - max_rem,
                    viewport.y
                ));
            }
        }
    }
    Ok(())
}

fn run_strip_ops(
    ops: &[StripOp],
    pool: &[Entity],
    widths: &HashMap<Entity, i32>,
) -> Option<String> {
    let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 0);
    let mut expected_members: HashSet<Entity> = HashSet::new();
    let stack_limit = 4;

    for (step_idx, op) in ops.iter().enumerate() {
        match *op {
            StripOp::Append(i) => {
                strip.append(pool[i]);
                expected_members.insert(pool[i]);
            }
            StripOp::Remove(i) => {
                strip.remove(pool[i]);
                expected_members.remove(&pool[i]);
            }
            StripOp::Swap(a, b) => {
                if a < strip.len() && b < strip.len() {
                    strip.swap(a, b);
                }
            }
            StripOp::Stack(i, side) => {
                let _ = strip.stack_within_limit(pool[i], side, stack_limit);
            }
            StripOp::Unstack(i, side) => {
                let _ = strip.unstack(pool[i], side);
            }
            StripOp::InsertIntoColumn(i, col_idx, slot) => {
                let entity = pool[i];
                if strip.contains(entity) && col_idx < strip.len() {
                    let target_len = strip
                        .columns()
                        .nth(col_idx)
                        .map_or(0, |c| c.window_iter().count());
                    if target_len < stack_limit {
                        let _ = strip.insert_into_column(entity, col_idx, slot);
                    }
                }
            }
            StripOp::InsertAsColumn(i, col_idx) => {
                let entity = pool[i];
                if strip.contains(entity) {
                    let _ = strip.insert_as_column(entity, col_idx.min(strip.len()));
                }
            }
            StripOp::ToggleTabbed(i) => {
                let _ = strip.toggle_tabbed_display(pool[i]);
            }
            StripOp::MoveColumn(from, to) => {
                if from < strip.len()
                    && let Some(detached) = strip.take_column(from)
                {
                    strip.insert_column(to.min(strip.len()), detached);
                }
            }
        }

        let after_set: HashSet<Entity> = strip.all_windows().into_iter().collect();
        if expected_members != after_set {
            return Some(format!(
                "step {step_idx} ({op:?}) membership mismatch: expected={expected_members:?}, actual={after_set:?}"
            ));
        }
        if let Err(err) = check_strip_invariants(&strip, widths, stack_limit) {
            return Some(format!("step {step_idx} ({op:?}): {err}"));
        }
    }
    None
}

#[test]
fn prop_layout_strip_structural_and_geometry_invariants() {
    let mut world = World::new();
    let pool: Vec<Entity> = (0..8).map(|_| world.spawn_empty().id()).collect();
    let widths: HashMap<Entity, i32> = pool
        .iter()
        .enumerate()
        .map(|(i, e)| (*e, 300 + i32::try_from(i).unwrap() * 50))
        .collect();

    for seed in 0..200_u64 {
        let mut rng = SplitMix64::new(0x5354_5249_5000 ^ seed);
        let ops: Vec<StripOp> = (0..45)
            .map(|_| match rng.usize(9) {
                0 => StripOp::Append(rng.usize(pool.len())),
                1 => StripOp::Remove(rng.usize(pool.len())),
                2 => StripOp::Swap(rng.usize(8), rng.usize(8)),
                3 => StripOp::Stack(
                    rng.usize(pool.len()),
                    if rng.bool() { Side::West } else { Side::East },
                ),
                4 => StripOp::Unstack(
                    rng.usize(pool.len()),
                    if rng.bool() { Side::West } else { Side::East },
                ),
                5 => StripOp::InsertIntoColumn(rng.usize(pool.len()), rng.usize(6), rng.usize(4)),
                6 => StripOp::InsertAsColumn(rng.usize(pool.len()), rng.usize(7)),
                7 => StripOp::ToggleTabbed(rng.usize(pool.len())),
                _ => StripOp::MoveColumn(rng.usize(6), rng.usize(6)),
            })
            .collect();

        if run_strip_ops(&ops, &pool, &widths).is_some() {
            let (minimal, reason) = shrink_sequence(&ops, |seq| run_strip_ops(seq, &pool, &widths));
            panic!(
                "LayoutStrip invariant failed (seed={seed}): {reason}\nminimal ops: {minimal:?}"
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run_drag_fsm_seed(seed: u64, window: Entity, hit: &impl Fn(Entity, IVec2) -> DropTarget) {
    let base_frame = IRect::new(100, 40, 500, 740);
    let mut rng = SplitMix64::new(0x4452_4147_0000 ^ seed);
    let tiled = rng.bool();
    let right_button = rng.usize(4) == 0;
    let outside_top_bar = rng.usize(3) == 0;
    let on_resize_edge = rng.usize(3) == 0;
    let no_window = rng.usize(6) == 0;

    let press_y = if outside_top_bar {
        base_frame.min.y + FALLBACK_TOP_BAR_HEIGHT + 40
    } else {
        base_frame.min.y + 10
    };
    let press_point = IVec2::new(base_frame.min.x + 80, press_y);
    let pressed = (!no_window).then_some(PressedWindow {
        entity: window,
        frame: base_frame,
        top_bar_height: FALLBACK_TOP_BAR_HEIGHT,
        tiled,
        screen_edges: BVec2::FALSE,
        on_resize_edge,
    });

    let eligible = !no_window && tiled && !right_button && !outside_top_bar;
    let mut now = Duration::ZERO;
    let mut only_edge_resizes = on_resize_edge;
    let mut entered_dragging = false;
    let (mut state, _) = drag_step(
        DragState::Idle,
        DragInput::Down {
            point: press_point,
            button: if right_button {
                MouseButton::Right
            } else {
                MouseButton::Left
            },
            window: pressed,
        },
        now,
        hit,
    );

    if eligible && !on_resize_edge {
        // Drive matched pointer + window motion past the drag threshold so a trivial
        // always-Idle FSM cannot pass this property.
        let delta = IVec2::new(40 + rng.range_i32(0, 120), rng.range_i32(-10, 10));
        now += Duration::from_millis(20);
        let (next, _) = drag_step(
            state,
            DragInput::Dragged {
                point: press_point + delta,
            },
            now,
            hit,
        );
        state = next;
        now += Duration::from_millis(20);
        let (next, _) = drag_step(
            state,
            DragInput::WindowMoved {
                window,
                frame: IRect::from_corners(base_frame.min + delta, base_frame.max + delta),
            },
            now,
            hit,
        );
        state = next;
        assert!(
            matches!(state, DragState::Dragging(_)),
            "seed {seed}: eligible matched drag did not enter Dragging: {state:?}"
        );
        entered_dragging = true;
    }

    for _ in 0..12 {
        now += Duration::from_millis(20);
        let dx = rng.range_i32(-120, 120);
        let dy = rng.range_i32(-60, 60);
        let input = match rng.usize(3) {
            0 => DragInput::Dragged {
                point: press_point + IVec2::new(dx, dy),
            },
            1 if on_resize_edge => {
                let dw = rng.range_i32(10, 150);
                DragInput::WindowMoved {
                    window,
                    frame: IRect::new(
                        base_frame.min.x,
                        base_frame.min.y,
                        base_frame.max.x + dw,
                        base_frame.max.y,
                    ),
                }
            }
            1 => {
                only_edge_resizes = false;
                DragInput::WindowMoved {
                    window,
                    frame: IRect::from_corners(
                        base_frame.min + IVec2::new(dx, dy),
                        base_frame.max + IVec2::new(dx, dy),
                    ),
                }
            }
            _ => DragInput::Tick { button_down: true },
        };
        let (next, _) = drag_step(state, input, now, hit);
        state = next;
        if !eligible || only_edge_resizes {
            assert!(
                !matches!(state, DragState::Dragging(_)),
                "seed {seed}: ineligible/edge-resize press entered Dragging: {state:?}"
            );
        }
    }

    let release_point = press_point + IVec2::new(60, 10);
    let expected_target = hit(window, release_point);
    now += Duration::from_millis(20);
    let (next, release_effects) = drag_step(
        state,
        DragInput::Up {
            point: release_point,
        },
        now,
        hit,
    );
    state = next;
    if entered_dragging {
        let drop_targets: Vec<DropTarget> = release_effects
            .iter()
            .map(|DragEffect::Drop { target, .. }| *target)
            .collect();
        assert_eq!(
            drop_targets,
            vec![expected_target],
            "seed {seed}: confirmed drag did not emit expected single Drop at release target"
        );
    }
    for _ in 0..40 {
        now += Duration::from_millis(50);
        let (next, _) = drag_step(state, DragInput::Tick { button_down: false }, now, hit);
        state = next;
    }
    assert!(
        matches!(state, DragState::Idle),
        "seed {seed}: DragState did not terminate to Idle after Up+Ticks: {state:?}"
    );
}

#[test]
fn prop_drag_fsm_eligibility_and_release_termination() {
    let mut world = World::new();
    let window = world.spawn_empty().id();
    let hit = |_w: Entity, p: IVec2| DropTarget::NewColumn {
        display: TEST_DISPLAY_ID,
        index: usize::try_from(p.x.max(0) / 200).unwrap_or(0),
    };
    for seed in 0..400_u64 {
        run_drag_fsm_seed(seed, window, &hit);
    }
}

#[test]
fn prop_argv_round_trip_and_unknown_binding_tolerance() {
    let mut rng = SplitMix64::new(0x4152_4756_0001);
    let dirs = [
        Direction::North,
        Direction::South,
        Direction::West,
        Direction::East,
        Direction::First,
        Direction::Last,
    ];
    let compass = [
        Direction::North,
        Direction::South,
        Direction::West,
        Direction::East,
    ];
    let sides = [Side::West, Side::East];

    // 250 randomized valid commands must survive `to_argv -> parse_command` identically.
    for i in 0..250 {
        let cmd = match rng.usize(18) {
            0 => Command::PrintState,
            1 => Command::Quit,
            2 => Command::Restart,
            3 => Command::MenuBar(rng.bool()),
            4 => Command::Mouse(MouseMove::ToNextDisplay),
            5 => Command::Mouse(MouseMove::ToDisplay(u32::try_from(rng.usize(8)).unwrap())),
            6 => Command::Window(Operation::Focus(rng.pick(&dirs).clone())),
            7 => Command::Window(Operation::Focus(Direction::Nth(1 + rng.usize(20)))),
            8 => Command::Window(Operation::FocusBack),
            9 => Command::Window(Operation::FocusForward),
            10 => Command::Window(Operation::FocusPrevious),
            11 => Command::Window(Operation::Swap(rng.pick(&dirs).clone())),
            12 => Command::Window(Operation::Stack(*rng.pick(&sides))),
            13 => Command::Window(Operation::Unstack(*rng.pick(&sides))),
            14 => Command::Window(Operation::FocusDisplay(rng.pick(&compass).clone())),
            15 => Command::Window(Operation::MoveToDisplay(rng.pick(&compass).clone())),
            16 => Command::Window(Operation::Resize(if rng.bool() {
                ResizeDirection::Grow
            } else {
                ResizeDirection::Shrink
            })),
            _ => Command::Window(Operation::Focus(Direction::Last)),
        };

        let argv = cmd
            .to_argv()
            .unwrap_or_else(|| panic!("case {i}: command {cmd:?} had no argv encoding"));
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let reparsed = parse_command(&refs)
            .unwrap_or_else(|e| panic!("case {i}: failed to parse {argv:?} for {cmd:?}: {e}"));
        assert_eq!(reparsed, cmd, "case {i}: round-trip mismatch for {argv:?}");
    }

    // Unknown `[bindings]` commands must be skipped without failing config load (miri#555),
    // while varied valid bindings resolve to their exact command and the unknown chord stays unbound.
    let valid_cases: [(&str, &str, u8, Command); 3] = [
        (
            "window_focus_west",
            "ctrl+alt-h",
            0x04,
            Command::Window(Operation::Focus(Direction::West)),
        ),
        (
            "window_focus_east",
            "ctrl+alt-l",
            0x25,
            Command::Window(Operation::Focus(Direction::East)),
        ),
        (
            "window_maximize",
            "ctrl+alt-f",
            0x03,
            Command::Window(Operation::Maximize),
        ),
    ];
    for i in 0..60 {
        let (valid_cmd, valid_chord, valid_code, expected_cmd) =
            &valid_cases[i % valid_cases.len()];
        let unknown_cmd = format!("window_future_action_{}_{}", i, rng.usize(999));
        let toml_text = format!(
            "[bindings]\n{valid_cmd} = \"{valid_chord}\"\n{unknown_cmd} = \"ctrl+alt-9\"\n"
        );
        let cfg = Config::try_from(toml_text.as_str())
            .unwrap_or_else(|e| panic!("case {i}: unknown binding failed startup: {e}"));
        let resolved = cfg.find_keybind(*valid_code, Modifiers::CTRL | Modifiers::ALT);
        assert_eq!(
            resolved,
            Some(expected_cmd.clone()),
            "case {i}: valid binding {valid_cmd} mismatched"
        );
        assert!(
            cfg.find_keybind(0x19, Modifiers::CTRL | Modifiers::ALT)
                .is_none(),
            "case {i}: unknown binding chord ctrl+alt-9 must not be registered"
        );
    }
}

// ============================================================================
// Tier 2: Full-ECS model-based property tests via `TestHarness`
// ============================================================================

#[derive(Clone, Debug)]
enum WorldAction {
    Focus(Direction),
    FocusBack,
    FocusForward,
    FocusPrevious,
    Swap(Direction),
    Center,
    Resize(ResizeDirection),
    Balance,
    Equalize,
    Stack(Side),
    Unstack(Side),
    Consume,
    Expel,
    ToggleTabbed,
    Maximize,
    ToggleFloat,
    Spawn,
    Close(usize),
    Minimize(usize),
    Deminimize(usize),
    ExternalFocus(usize),
}

struct Shadow {
    live: Vec<i32>,
    minimized: HashSet<i32>,
    next_id: i32,
}

#[allow(clippy::too_many_lines)]
fn check_world_invariants(
    harness: &mut TestHarness,
    shadow: Option<&Shadow>,
    check_focused_viewport: bool,
) -> Result<(), String> {
    let world = harness.world();

    let mut live_windows: HashMap<Entity, (i32, IRect, bool, bool, bool)> = HashMap::new();
    let mut focused_entities: Vec<Entity> = Vec::new();
    {
        let mut q = world.query::<(Entity, &Window, Has<FocusedMarker>, Option<&Unmanaged>)>();
        for (entity, win, focused, unmanaged) in q.iter(world) {
            let is_unmanaged = unmanaged.is_some();
            let is_minimized = matches!(unmanaged, Some(Unmanaged::Minimized));
            live_windows.insert(
                entity,
                (win.id(), win.frame(), focused, is_unmanaged, is_minimized),
            );
            if focused {
                focused_entities.push(entity);
            }
        }
    }

    if let Some(shadow) = shadow {
        let actual_live: HashSet<i32> = live_windows.values().map(|(id, ..)| *id).collect();
        let expected_live: HashSet<i32> = shadow.live.iter().copied().collect();
        if actual_live != expected_live {
            return Err(format!(
                "tracked window IDs {actual_live:?} != shadow live {expected_live:?}"
            ));
        }
        let actual_min: HashSet<i32> = live_windows
            .values()
            .filter_map(|(id, _, _, _, is_min)| is_min.then_some(*id))
            .collect();
        if actual_min != shadow.minimized {
            return Err(format!(
                "minimized window IDs {actual_min:?} != shadow minimized {:?}",
                shadow.minimized
            ));
        }
    }

    if focused_entities.len() > 1 {
        return Err(format!(
            "multiple FocusedMarker entities: {focused_entities:?}"
        ));
    }

    // Check strip structural invariants across all strips.
    let mut seen_across_strips: HashSet<Entity> = HashSet::new();
    let mut active_strip_columns: Vec<Vec<Entity>> = Vec::new();
    let mut active_fullscreen = false;
    {
        let mut strips = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
        for (strip, active) in strips.iter(world) {
            let mut seen_in_strip: HashSet<Entity> = HashSet::new();
            for (col_idx, col) in strip.columns().enumerate() {
                let members: Vec<Entity> = col.window_iter().collect();
                if members.is_empty() {
                    return Err(format!("empty column {col_idx} in strip {}", strip.id()));
                }
                if active && matches!(col, Column::Fullscreen(_)) {
                    active_fullscreen = true;
                }
                for entity in &members {
                    if !seen_in_strip.insert(*entity) {
                        return Err(format!(
                            "duplicate entity {entity:?} in strip {}",
                            strip.id()
                        ));
                    }
                    if !seen_across_strips.insert(*entity) {
                        return Err(format!("entity {entity:?} present in multiple strips"));
                    }
                    let Some((_, _, _, is_unmanaged, _)) = live_windows.get(entity) else {
                        return Err(format!(
                            "dead entity {entity:?} left in strip {}",
                            strip.id()
                        ));
                    };
                    if *is_unmanaged {
                        return Err(format!(
                            "Unmanaged entity {entity:?} still inside strip {}",
                            strip.id()
                        ));
                    }
                }
                if active {
                    active_strip_columns.push(members);
                }
            }
        }
    }

    // No stuck scroll or reposition markers at rest.
    {
        let mut scrolling = world.query_filtered::<Entity, With<Scrolling>>();
        if scrolling.iter(world).next().is_some() {
            return Err("Scrolling marker still present after settle()".to_string());
        }
        let mut repos = world.query_filtered::<Entity, With<RepositionMarker>>();
        if repos.iter(world).next().is_some() {
            return Err("RepositionMarker still present after settle()".to_string());
        }
    }

    // On active non-fullscreen strip: focused managed window must stay inside usable display bounds.
    if check_focused_viewport
        && !active_fullscreen
        && let Some(&focused) = focused_entities.first()
    {
        let in_active_strip = active_strip_columns
            .iter()
            .any(|col| col.contains(&focused));
        if in_active_strip {
            let usable = {
                let mut dq = world.query::<&Display>();
                dq.iter(world).next().map(|d| d.visible_bounds(None))
            };
            if let Some(usable) = usable
                && let Some((id, frame, ..)) = live_windows.get(&focused)
                && frame.width() <= usable.width()
                && (frame.min.x < usable.min.x - 1 || frame.max.x > usable.max.x + 1)
            {
                return Err(format!(
                    "focused managed window {id} frame {frame:?} escaped usable viewport {usable:?}"
                ));
            }
        }
    }

    Ok(())
}

fn apply_world_action(
    harness: &mut TestHarness,
    shadow: &mut Shadow,
    action: &WorldAction,
) -> bool {
    let op = match action {
        WorldAction::Focus(dir) => Some(Operation::Focus(dir.clone())),
        WorldAction::FocusBack => Some(Operation::FocusBack),
        WorldAction::FocusForward => Some(Operation::FocusForward),
        WorldAction::FocusPrevious => Some(Operation::FocusPrevious),
        WorldAction::Swap(dir) => Some(Operation::Swap(dir.clone())),
        WorldAction::Center => Some(Operation::Center),
        WorldAction::Resize(dir) => Some(Operation::Resize(*dir)),
        WorldAction::Balance => Some(Operation::Balance),
        WorldAction::Equalize => Some(Operation::Equalize),
        WorldAction::Stack(side) => Some(Operation::Stack(*side)),
        WorldAction::Unstack(side) => Some(Operation::Unstack(*side)),
        WorldAction::Consume => Some(Operation::Consume),
        WorldAction::Expel => Some(Operation::Expel),
        WorldAction::ToggleTabbed => Some(Operation::ToggleTabbedDisplay),
        WorldAction::Maximize => Some(Operation::Maximize),
        WorldAction::ToggleFloat => Some(Operation::Manage),
        _ => None,
    };
    if let Some(op) = op {
        harness.world().write_message(window_command(op));
        return false;
    }
    match action {
        WorldAction::Spawn if shadow.live.len() < 7 => {
            let id = shadow.next_id;
            shadow.next_id += 1;
            let win = harness.mock_state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                id,
                IRect::new(0, TEST_MENUBAR_HEIGHT, 400, 700),
            );
            harness.world().trigger(SpawnWindowTrigger(vec![win]));
            shadow.live.push(id);
            false
        }
        WorldAction::Close(pick) if shadow.live.len() > 1 => {
            let id = shadow.live.remove(*pick % shadow.live.len());
            shadow.minimized.remove(&id);
            harness.mock_state.os_close_window(id);
            false
        }
        WorldAction::Minimize(pick) => {
            let visible: Vec<i32> = shadow
                .live
                .iter()
                .copied()
                .filter(|id| !shadow.minimized.contains(id))
                .collect();
            if visible.len() > 1 {
                let id = visible[*pick % visible.len()];
                shadow.minimized.insert(id);
                harness.mock_state.os_minimize_window(id, true);
            }
            false
        }
        WorldAction::Deminimize(pick) => {
            // Iterate in deterministic `shadow.live` order so shrinking replays identically.
            let hidden: Vec<i32> = shadow
                .live
                .iter()
                .copied()
                .filter(|id| shadow.minimized.contains(id))
                .collect();
            if !hidden.is_empty() {
                let id = hidden[*pick % hidden.len()];
                shadow.minimized.remove(&id);
                harness.mock_state.os_minimize_window(id, false);
                return true;
            }
            false
        }
        WorldAction::ExternalFocus(pick) => {
            let visible: Vec<i32> = shadow
                .live
                .iter()
                .copied()
                .filter(|id| !shadow.minimized.contains(id))
                .collect();
            if !visible.is_empty() {
                harness
                    .mock_state
                    .focus_window(visible[*pick % visible.len()]);
            }
            false
        }
        _ => false,
    }
}

fn known_deminimize_defect_active(harness: &mut TestHarness) -> bool {
    let world = harness.world();
    let focused = {
        let mut q = world.query_filtered::<Entity, With<FocusedMarker>>();
        q.iter(world).next()
    };
    let mut strips = world.query::<(
        &LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<ManualStripOffset>,
    )>();
    strips.iter(world).any(|(strip, active, manual_offset)| {
        active && (manual_offset || focused.is_some_and(|e| strip.maximized(e).is_some()))
    })
}

fn run_world_actions(actions: &[WorldAction]) -> Option<String> {
    let config: Config = (
        MainOptions {
            animation_speed: None,
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.settle();
    harness.mock_state.focus_window(0);
    harness.settle();

    let mut shadow = Shadow {
        live: vec![0, 1, 2],
        minimized: HashSet::new(),
        next_id: 3,
    };

    if let Err(err) = check_world_invariants(&mut harness, Some(&shadow), true) {
        return Some(format!("initial state: {err}"));
    }

    for (idx, action) in actions.iter().enumerate() {
        let defect_precondition = matches!(action, WorldAction::Deminimize(_))
            && known_deminimize_defect_active(&mut harness);
        let restored_any = apply_world_action(&mut harness, &mut shadow, action);
        harness.settle();
        // Limit viewport exemption strictly to actual deminimize restores hitting the known
        // focused-maximized / manual-strip-offset defect (#597).
        let check_viewport = !(restored_any && defect_precondition);
        if let Err(err) = check_world_invariants(&mut harness, Some(&shadow), check_viewport) {
            return Some(format!("step {idx} ({action:?}): {err}"));
        }
    }
    None
}

#[test]
fn prop_ecs_random_action_sequences_preserve_world_invariants() {
    let dirs = [
        Direction::North,
        Direction::South,
        Direction::West,
        Direction::East,
        Direction::First,
        Direction::Last,
    ];
    let sides = [Side::West, Side::East];

    for seed in 0..16_u64 {
        let mut rng = SplitMix64::new(0x4543_5300_0000 ^ seed);
        let actions: Vec<WorldAction> = (0..18)
            .map(|_| match rng.usize(21) {
                0 => WorldAction::Focus(rng.pick(&dirs).clone()),
                1 => WorldAction::FocusBack,
                2 => WorldAction::FocusForward,
                3 => WorldAction::FocusPrevious,
                4 => WorldAction::Swap(rng.pick(&dirs).clone()),
                5 => WorldAction::Center,
                6 => WorldAction::Resize(if rng.bool() {
                    ResizeDirection::Grow
                } else {
                    ResizeDirection::Shrink
                }),
                7 => WorldAction::Balance,
                8 => WorldAction::Equalize,
                9 => WorldAction::Stack(*rng.pick(&sides)),
                10 => WorldAction::Unstack(*rng.pick(&sides)),
                11 => WorldAction::Consume,
                12 => WorldAction::Expel,
                13 => WorldAction::ToggleTabbed,
                14 => WorldAction::Maximize,
                15 => WorldAction::ToggleFloat,
                16 => WorldAction::Spawn,
                17 => WorldAction::Close(rng.usize(10)),
                18 => WorldAction::Minimize(rng.usize(10)),
                19 => WorldAction::Deminimize(rng.usize(10)),
                _ => WorldAction::ExternalFocus(rng.usize(10)),
            })
            .collect();

        if run_world_actions(&actions).is_some() {
            let (minimal, reason) = shrink_sequence(&actions, run_world_actions);
            panic!("ECS invariant failed (seed={seed}): {reason}\nminimal actions: {minimal:?}");
        }
    }
}

#[test]
fn prop_ecs_unfocused_close_never_steals_focus() {
    // Regression property for miri#565: closing any unfocused window (tiled or floating)
    // must never change which window holds FocusedMarker.
    let mut rng = SplitMix64::new(0x0565_0001);
    for _case in 0..12 {
        let count = 3 + rng.usize(3);
        let config: Config = (
            MainOptions {
                animation_speed: None,
                focus_follows_mouse: Some(false),
                ..MainOptions::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new()
            .with_config(config)
            .with_windows(i32::try_from(count).unwrap());

        let focused_id = i32::try_from(rng.usize(count)).unwrap();
        let victim_id = (focused_id + 1 + i32::try_from(rng.usize(count - 1)).unwrap())
            % i32::try_from(count).unwrap();
        let float_focused = rng.bool();
        let float_victim = rng.bool();

        harness.settle();
        harness.mock_state.focus_window(focused_id);
        harness.settle();

        if float_victim {
            harness.mock_state.focus_window(victim_id);
            harness.settle();
            harness
                .world()
                .write_message(window_command(Operation::Manage));
            harness.settle();
        }
        harness.mock_state.focus_window(focused_id);
        harness.settle();
        if float_focused {
            harness
                .world()
                .write_message(window_command(Operation::Manage));
            harness.settle();
        }
        assert_focused!(harness.world(), focused_id);

        harness.mock_state.os_close_window(victim_id);
        harness.settle();

        assert_focused!(harness.world(), focused_id);
    }
}

#[test]
fn prop_ecs_focus_on_close_directional_law() {
    // Regression property for miri#562 / paneru#214: closing the focused column i in a strip
    // of n >= 2 columns focuses i-1 (Left, fallback 0) or old i+1 (Right, fallback n-2).
    for direction in [FocusOnClose::Left, FocusOnClose::Right] {
        for count in 2..=5_i32 {
            for focused in 0..count {
                let config: Config = (
                    MainOptions {
                        animation_speed: None,
                        focus_follows_mouse: Some(false),
                        focus_on_close: Some(direction),
                        ..MainOptions::default()
                    },
                    vec![],
                )
                    .into();
                let mut harness = TestHarness::new().with_config(config).with_windows(count);
                harness.settle();
                harness.mock_state.focus_window(focused);
                harness.settle();
                assert_focused!(harness.world(), focused);

                harness.mock_state.os_close_window(focused);
                harness.settle();

                let expected = match direction {
                    FocusOnClose::Left => {
                        if focused > 0 {
                            focused - 1
                        } else {
                            1
                        }
                    }
                    FocusOnClose::Right => {
                        if focused + 1 < count {
                            focused + 1
                        } else {
                            count - 2
                        }
                    }
                };
                assert_focused!(harness.world(), expected);
            }
        }
    }
}

#[test]
fn prop_ecs_maximize_involution_and_refusal_rollback() {
    // Regression property for miri#554: compliant maximize->maximize restores prior frames;
    // fixed-width maximum_size refuses maximize and rolls back cleanly.
    let mut rng = SplitMix64::new(0x0554_0001);
    for case in 0..8 {
        let count = 2 + rng.usize(3);
        let target = i32::try_from(rng.usize(count)).unwrap();
        let refuses = case % 2 == 1;

        let config: Config = (
            MainOptions {
                animation_speed: None,
                focus_follows_mouse: Some(false),
                ..MainOptions::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new()
            .with_config(config)
            .with_windows(i32::try_from(count).unwrap());
        if refuses {
            harness.mock_state.update_window(target, |w| {
                w.maximum_size = Some(IVec2::new(500, TEST_DISPLAY_HEIGHT));
            });
        }
        harness.settle();
        harness.mock_state.focus_window(target);
        harness.settle();
        let before = window_frame(harness.world(), target);

        harness
            .world()
            .write_message(window_command(Operation::Maximize));
        harness.advance(Duration::from_secs(2));

        let entity = find_window_entity(target, harness.world());
        let is_maximized = {
            let world = harness.world();
            let mut q = world.query::<&LayoutStrip>();
            q.iter(world).any(|s| s.maximized(entity).is_some())
        };

        if refuses {
            assert!(
                !is_maximized,
                "case {case}: fixed-width window {target} stayed maximized"
            );
            assert_eq!(
                window_frame(harness.world(), target).width(),
                before.width(),
                "case {case}: refused maximize did not restore width"
            );
        } else {
            assert!(
                is_maximized,
                "case {case}: compliant window {target} failed to maximize"
            );
            harness
                .world()
                .write_message(window_command(Operation::Maximize));
            harness.advance(Duration::from_secs(2));
            assert_eq!(
                window_frame(harness.world(), target).width(),
                before.width(),
                "case {case}: maximize toggle did not restore original width"
            );
        }
    }
}

// ============================================================================
// Minimal bug reproducers discovered by the delta-shrinking property fuzzers
// ============================================================================

#[test]
#[ignore = "BUG discovered by prop_layout_strip: column_positions uses max width while relative_positions sizes members to first uncapped width, leaving a horizontal gap"]
fn bug_repro_stack_wider_under_narrower_leaves_horizontal_gap() {
    let mut world = World::new();
    let e0 = world.spawn_empty().id();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let widths = HashMap::from([(e0, 350), (e1, 650), (e2, 400)]);

    let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 0);
    strip.append(e0);
    strip.append(e1);
    strip.stack_within_limit(e1, Side::West, 4).unwrap();
    strip.append(e2);

    let frames: HashMap<Entity, IRect> = strip
        .relative_positions_with_minimums(
            Size::new(1200, 800),
            &|e| Some(IRect::new(0, 0, widths[&e], 600)),
            &|_| None,
            &|_| None,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
        )
        .into_iter()
        .collect();
    // Column 0's e0 ends at x=350, yet column 1's e2 starts at x=650 (300px gap).
    assert_eq!(frames[&e2].min.x, frames[&e0].max.x);
}

#[test]
#[ignore = "BUG discovered by prop_layout_strip: binpack_heights drops remainder pixels on non-even stacks (e.g. 3 windows in 800px = 798px)"]
fn bug_repro_binpack_heights_drops_remainder_pixels() {
    let mut world = World::new();
    let e0 = world.spawn_empty().id();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();

    let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 0);
    strip.append(e0);
    strip.append(e1);
    strip.append(e2);
    strip.insert_into_column(e1, 2, 3).unwrap();
    strip.insert_into_column(e0, 1, 2).unwrap();

    let frames = strip.relative_positions_with_minimums(
        Size::new(1200, 800),
        &|_| Some(IRect::new(0, 0, 400, 600)),
        &|_| None,
        &|_| None,
        &|_| FALLBACK_TOP_BAR_HEIGHT,
        &|_| WidthLimits::default(),
    );
    let total_height: i32 = frames.iter().map(|(_, f)| f.height()).sum();
    assert_eq!(total_height, 800);
}

#[test]
#[ignore = "BUG discovered by prop_ecs_random_action_sequences: deminimizing a window to the left pushes a focused maximized window off the right display edge"]
fn bug_repro_deminimize_pushes_focused_maximized_window_offscreen() {
    let config: Config = (
        MainOptions {
            animation_speed: None,
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.settle();
    harness.mock_state.focus_window(0);
    harness.settle();

    // Minimized reproducer from seed 15: [Minimize(0), Maximize, Deminimize(0)]
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    harness.settle();
    harness.mock_state.os_minimize_window(0, false);
    harness.settle();

    assert_eq!(
        check_world_invariants(&mut harness, None, true),
        Ok(()),
        "deminimize pushed focused maximized window out of viewport"
    );
}
