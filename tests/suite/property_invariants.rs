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
use crate::config::{Config, FocusOnClose, InitialWindowWidth, MainOptions, WindowParams};
use crate::ecs::drag::{
    DragEffect, DragInput, DragState, DropTarget, PressedWindow, step as drag_step,
};
use crate::ecs::layout::{Column, FALLBACK_TOP_BAR_HEIGHT, LayoutStrip};
use crate::ecs::{
    ActiveWorkspaceMarker, FocusedMarker, LayoutPosition, Position, RepositionMarker, Scrolling,
    SpawnWindowTrigger, Unmanaged, WidthLimits,
};
use crate::events::MouseButton;
use crate::manager::{Display, Size, Window};
use crate::platform::Modifiers;
use crate::types::argv::parse_command;

use super::*;

#[derive(Clone)]
pub(super) struct SplitMix64(u64);

impl SplitMix64 {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(super) fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    pub(super) fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
    }

    pub(super) fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = u64::try_from(i64::from(hi) - i64::from(lo) + 1).unwrap();
        lo + i32::try_from(self.next_u64() % span).unwrap()
    }

    pub(super) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

/// Delta-shrinks a failing sequence of actions to a smaller failing subsequence.
pub(super) fn shrink_sequence<A: Clone>(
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

#[expect(
    clippy::too_many_lines,
    reason = "sequential state-machine or test logic kept cohesive in one function"
)]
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
        &|_| false,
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

    let mut prev_col_max_x: Option<i32> = None;
    for (col_idx, col) in strip.columns().enumerate() {
        let members: Vec<Entity> = col.window_iter().collect();
        let first_frame = frame_map[&members[0]];
        if let Some(prev_max) = prev_col_max_x
            && first_frame.min.x != prev_max
        {
            return Err(format!(
                "column {col_idx} min.x={} not adjacent to previous col max.x={prev_max}",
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
            if cursor_y != viewport.y {
                return Err(format!(
                    "non-tabbed stack height sum {cursor_y} != viewport height {}",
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

    for seed in prop_seeds(200) {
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

#[expect(
    clippy::too_many_lines,
    reason = "sequential state-machine or test logic kept cohesive in one function"
)]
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
    for seed in prop_seeds(400) {
        run_drag_fsm_seed(seed, window, &hit);
    }
}

#[test]
fn prop_argv_round_trip_and_unknown_binding_tolerance() {
    let mut rng = SplitMix64::new(0x4152_4756_0001 ^ prop_seed());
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

    let mult = usize::try_from(prop_multiplier()).unwrap_or(1);
    // Randomized valid commands must survive `to_argv -> parse_command` identically.
    for i in 0..(250 * mult) {
        let cmd = match rng.usize(19) {
            0 => Command::PrintState,
            17 => Command::Overview,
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

#[expect(
    clippy::too_many_lines,
    reason = "sequential state-machine or test logic kept cohesive in one function"
)]
fn check_world_invariants(
    harness: &mut TestHarness,
    shadow: Option<&Shadow>,
) -> Result<(), String> {
    let world = harness.world();

    let mut live_windows: HashMap<Entity, (i32, IRect, bool, bool, bool, bool)> = HashMap::new();
    let mut focused_entities: Vec<Entity> = Vec::new();
    {
        let mut q = world.query::<(Entity, &Window, Has<FocusedMarker>, Option<&Unmanaged>)>();
        for (entity, win, focused, unmanaged) in q.iter(world) {
            let is_unmanaged = unmanaged.is_some();
            let is_minimized = matches!(unmanaged, Some(Unmanaged::Minimized));
            let is_hidden = matches!(unmanaged, Some(Unmanaged::Hidden));
            live_windows.insert(
                entity,
                (
                    win.id(),
                    win.frame(),
                    focused,
                    is_unmanaged,
                    is_minimized,
                    is_hidden,
                ),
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
            .filter_map(|(id, _, _, _, is_min, _)| is_min.then_some(*id))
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
    if let Some(&focused) = focused_entities.first()
        && let Some((id, _, _, _, is_min, is_hidden)) = live_windows.get(&focused)
        && (*is_min || *is_hidden)
    {
        return Err(format!(
            "FocusedMarker left on minimized or hidden window {id} ({focused:?})"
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
                    let Some((_, _, _, is_unmanaged, _, _)) = live_windows.get(entity) else {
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
    if !active_fullscreen && let Some(&focused) = focused_entities.first() {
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

fn apply_world_action(harness: &mut TestHarness, shadow: &mut Shadow, action: &WorldAction) {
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
        return;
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
        }
        WorldAction::Close(pick) if shadow.live.len() > 1 => {
            let id = shadow.live.remove(*pick % shadow.live.len());
            shadow.minimized.remove(&id);
            harness.mock_state.os_close_window(id);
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
            }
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
        }
        _ => {}
    }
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

    if let Err(err) = check_world_invariants(&mut harness, Some(&shadow)) {
        return Some(format!("initial state: {err}"));
    }

    for (idx, action) in actions.iter().enumerate() {
        apply_world_action(&mut harness, &mut shadow, action);
        harness.settle();
        if let Err(err) = check_world_invariants(&mut harness, Some(&shadow)) {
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

    for seed in prop_seeds(16) {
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

/// Regression test for miri#692 (nightly seed 47): minimizing a focused floating
/// window transitions `Unmanaged::Floating` -> `Unmanaged::Minimized`, which
/// must trigger focus handoff away from the minimized window and prevent a
/// subsequent `Operation::Manage` (`ToggleFloat`) from stripping `Minimized`
/// and reinserting the minimized window into the strip.
#[test]
fn bug_repro_minimizing_focused_floating_window_hands_off_focus_and_toggle_float_preserves_minimized()
 {
    let actions = [
        WorldAction::Minimize(3),
        WorldAction::ToggleFloat,
        WorldAction::Minimize(4),
        WorldAction::ToggleFloat,
    ];
    assert_eq!(
        run_world_actions(&actions),
        None,
        "nightly seed-47 sequence must preserve all ECS and minimized invariants"
    );

    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();
    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Manage));
    harness.settle();
    assert_focused!(harness.world(), 1);

    harness.mock_state.os_minimize_window(1, true);
    harness.settle();

    let focused_id = |world: &mut World| -> Option<i32> {
        let mut q = world.query_filtered::<&Window, With<FocusedMarker>>();
        q.iter(world).next().map(|w| w.id())
    };

    // Focus must have moved off minimized floating window 1 to a visible survivor.
    assert_ne!(
        focused_id(harness.world()),
        Some(1),
        "minimizing a focused floating window must hand off FocusedMarker"
    );
    assert!(
        focused_id(harness.world()).is_some(),
        "visible surviving window should receive focus when focused floating window minimizes"
    );

    // Deminimizing must restore window 1 as floating (not tiled).
    harness.mock_state.os_minimize_window(1, false);
    harness.settle();
    let world = harness.world();
    let mut q = world.query::<(&Window, Option<&Unmanaged>)>();
    let is_floating = q
        .iter(world)
        .any(|(w, u)| w.id() == 1 && matches!(u, Some(Unmanaged::Floating)));
    assert!(
        is_floating,
        "deminimizing a previously floating window must restore Unmanaged::Floating"
    );
}

/// Regression test for miri#692: when the only visible window is floating and
/// gets minimized, `FocusedMarker` must be cleared and `Operation::Manage` must
/// leave the minimized window unmanaged.
#[test]
fn bug_repro_minimizing_only_visible_floating_window_clears_focus() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.settle();
    harness.mock_state.focus_window(0);
    harness.settle();
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    assert_focused!(harness.world(), 1);

    // Float the sole remaining visible window, then minimize it.
    harness
        .world()
        .write_message(window_command(Operation::Manage));
    harness.settle();
    harness.mock_state.os_minimize_window(1, true);
    harness.settle();

    let focused_after: Option<i32> = {
        let world = harness.world();
        let mut q = world.query_filtered::<&Window, With<FocusedMarker>>();
        q.iter(world).next().map(|w| w.id())
    };
    assert_eq!(
        focused_after, None,
        "minimizing the sole visible floating window must clear FocusedMarker"
    );

    harness
        .world()
        .write_message(window_command(Operation::Manage));
    harness.settle();

    let world = harness.world();
    let mut q = world.query::<(&Window, Option<&Unmanaged>)>();
    let is_minimized = q
        .iter(world)
        .any(|(w, u)| w.id() == 1 && matches!(u, Some(Unmanaged::Minimized)));
    assert!(
        is_minimized,
        "ToggleFloat with no visible focus must keep minimized window Minimized"
    );
}

/// Regression test for miri#692: if `Operation::Manage` arrives in the same
/// frame as `Event::WindowMinimized` while the OS window is already minimized,
/// `manage_window` must not strip `Unmanaged::Minimized` or tile it.
#[test]
fn bug_repro_toggle_float_same_frame_as_minimize_preserves_minimized() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.settle();
    harness.mock_state.focus_window(0);
    harness.settle();

    // Float window 0 first so it already carries `Unmanaged::Floating`.
    harness
        .world()
        .write_message(window_command(Operation::Manage));
    harness.settle();
    assert_focused!(harness.world(), 0);

    // Queue minimize + ToggleFloat in the same frame before settling.
    harness.mock_state.os_minimize_window(0, true);
    harness
        .world()
        .write_message(window_command(Operation::Manage));
    harness.settle();

    let world = harness.world();
    let mut q = world.query::<(Entity, &Window, Option<&Unmanaged>)>();
    let (e0, is_minimized) = q
        .iter(world)
        .find_map(|(e, w, u)| (w.id() == 0).then_some((e, matches!(u, Some(Unmanaged::Minimized)))))
        .unwrap();
    assert!(
        is_minimized,
        "same-frame minimize + ToggleFloat must keep window 0 Minimized"
    );
    let mut strips = world.query::<&LayoutStrip>();
    assert!(
        !strips.iter(world).any(|strip| strip.contains(e0)),
        "minimized window 0 must never be inserted into a LayoutStrip"
    );

    // Deminimizing must still restore window 0 as floating because the
    // same-frame ToggleFloat on an already-minimized window must be ignored.
    harness.mock_state.os_minimize_window(0, false);
    harness.settle();
    let world = harness.world();
    let mut q = world.query::<(&Window, Option<&Unmanaged>)>();
    let is_floating = q
        .iter(world)
        .any(|(w, u)| w.id() == 0 && matches!(u, Some(Unmanaged::Floating)));
    assert!(
        is_floating,
        "deminimizing after ignored same-frame ToggleFloat must preserve Unmanaged::Floating"
    );
}

/// Regression test for miri#692 (nightly seed 70): when two off-screen siblings
/// of the same app sit at the same sliver edge behind a focused maximized
/// window and one closes, `regroup_stray_native_tabs` must not mistake the dead
/// closing window for a background native tab or yank the strip off the focused
/// window.
#[test]
fn bug_repro_seed_70_close_column_keeps_focused_maximized_window_in_viewport() {
    let actions = [
        WorldAction::FocusBack,
        WorldAction::Maximize,
        WorldAction::Deminimize(1),
        WorldAction::FocusBack,
        WorldAction::Close(1),
    ];
    assert_eq!(
        run_world_actions(&actions),
        None,
        "nightly seed-70 sequence must keep focused maximized window inside viewport"
    );
}

#[test]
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
            &|_| false,
        )
        .into_iter()
        .collect();
    // Column 0's e0 ends at x=350, yet column 1's e2 starts at x=650 (300px gap).
    assert_eq!(frames[&e2].min.x, frames[&e0].max.x);
}

#[test]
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
        &|_| false,
    );
    let total_height: i32 = frames.iter().map(|(_, f)| f.height()).sum();
    assert_eq!(total_height, 800);
}

#[test]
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
        check_world_invariants(&mut harness, None),
        Ok(()),
        "deminimize pushed focused maximized window out of viewport"
    );
}

#[test]
fn bug_repro_deminimize_preserves_centered_focused_window_in_viewport() {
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

    // Reproducer: [Consume, Minimize(1), Center, Deminimize(1)]
    harness
        .world()
        .write_message(window_command(Operation::Consume));
    harness.settle();
    harness.mock_state.os_minimize_window(1, true);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Center));
    harness.settle();
    let centered_frame = window_frame(harness.world(), 0);

    harness.mock_state.os_minimize_window(1, false);
    harness.settle();

    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "deminimize pushed centered focused window out of viewport"
    );
    assert_focused!(harness.world(), 0);
    assert_eq!(
        window_frame(harness.world(), 0),
        centered_frame,
        "centered focused window must remain in place after deminimizing left of it"
    );
}

#[test]
fn bug_repro_deminimize_right_of_focused_maximized_window_keeps_it_in_viewport() {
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

    harness.mock_state.os_minimize_window(1, true);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    harness.settle();
    let maximized_frame = window_frame(harness.world(), 0);

    harness.mock_state.os_minimize_window(1, false);
    harness.settle();

    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "deminimize right of focused maximized window pushed it out of viewport"
    );
    assert_focused!(harness.world(), 0);
    assert_eq!(
        window_frame(harness.world(), 0),
        maximized_frame,
        "focused maximized window must remain filling the viewport"
    );
}

/// #597 (Sol R1 S1): Restoring a window left of a focused maximized window
/// under a narrow width rule when the app refuses that width (e.g. minimum 400 px
/// vs requested 256 px) must adopt the accepted width delta so relayout keeps
/// the focused maximized window inside the viewport.
#[test]
fn bug_repro_deminimize_refused_width_keeps_focused_maximized_window_in_viewport() {
    let config = Config::try_from(
        r#"
[options]
focus_follows_mouse = false

[bindings]

[windows.narrow]
title = "NarrowZero"
width = 0.25
"#,
    )
    .expect("config parses");
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, |window| {
            window.title = "NarrowZero".to_string();
        })
        .with_window(1, |_| {})
        .with_window(2, |_| {});
    harness.settle();
    harness.mock_state.focus_window(0);
    harness.settle();

    // First-time refusal: window 0 starts without WidthLimits, acquires a
    // minimum size while minimized, and deminimizes left of focused maximized window 1.
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    harness.settle();
    let maximized_frame = window_frame(harness.world(), 1);
    harness.mock_state.update_window(0, |window| {
        window.minimum_size = Some(Size::new(400, 100));
    });

    harness.mock_state.os_minimize_window(0, false);
    harness.settle();
    harness.advance(Duration::from_secs(1));

    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "first-time refused width on deminimized left column must not push focused maximized window offscreen"
    );
    assert_focused!(harness.world(), 1);
    assert_eq!(
        window_frame(harness.world(), 1),
        maximized_frame,
        "focused maximized window must remain filling the viewport after first-time refusal"
    );

    // Repeat refusal: window 0 now already carries WidthLimits { min: Some(400) }.
    // Frame 1 and post-verification must both keep window 1 at maximized_frame
    // with zero transient jump and zero double shift.
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    harness.mock_state.os_minimize_window(0, false);
    harness.advance(Duration::from_millis(50));

    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "repeat deminimize with recorded WidthLimits.min must keep focused maximized window in viewport on frame 1"
    );
    assert_eq!(
        window_frame(harness.world(), 1),
        maximized_frame,
        "focused maximized window must not transiently jump on frame 1 of repeat deminimize"
    );

    harness.settle();
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "repeat deminimize must not double-shift after resize verification"
    );
    assert_focused!(harness.world(), 1);
    assert_eq!(
        window_frame(harness.world(), 1),
        maximized_frame,
        "focused maximized window must remain filling the viewport after repeat deminimize settles"
    );
}

/// #597 (Sol R1 S2): Restoring a minimized window between the currently focused
/// column B and an active window-landing swipe's destination column C must shift
/// C's settle target and retarget the ease without shifting B's slot.
#[test]
fn bug_repro_deminimize_between_focused_and_swipe_landing_retargets_settle() {
    let config = Config::try_from(
        r"
[options]
auto_center = false
animation_speed = 8.0
focus_follows_mouse = false

[bindings]
",
    )
    .expect("config parses");
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.settle();
    harness.mock_state.focus_window(0);
    harness.settle();

    // Window 1 sits at column index 1 between column 0 (B) and column 2 (C).
    harness.mock_state.os_minimize_window(1, true);
    harness.settle();

    let (strip_entity, before_x, col_c, c_slot_x) = {
        let world = harness.world();
        let (strip_entity, before_x) = world
            .query_filtered::<(Entity, &Position), With<ActiveWorkspaceMarker>>()
            .single(world)
            .map(|(entity, pos)| (entity, pos.0.x))
            .expect("active strip");
        let col_c = find_window_entity(2, world);
        let c_slot_x = world.get::<LayoutPosition>(col_c).map_or(0, |pos| pos.0.x);
        (strip_entity, before_x, col_c, c_slot_x)
    };

    // Start a settle ease from column 0 toward column 2 (`target = -c_slot_x`),
    // while column 0 still holds FocusedMarker until landing.
    let now = harness.world().resource::<Time>().elapsed();
    harness
        .world()
        .entity_mut(strip_entity)
        .insert(crate::ecs::Scrolling {
            velocity: 0.0,
            position: f64::from(before_x),
            is_user_swiping: false,
            last_event: now,
            moved_at: now,
            input: crate::ecs::ScrollInput::Gesture,
            anchor: f64::from(before_x),
            settle: Some(-f64::from(c_slot_x)),
            ease: Some(crate::ecs::SettleEase {
                from: f64::from(before_x),
                start: 0.0,
                elapsed: 0.05,
                animation_speed: 8.0,
                flick: None,
            }),
            detent: None,
            origin: f64::from(before_x),
            landing_focus: Some(col_c),
            focus_at_start: None,
            start: None,
            fingers_down: false,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        });

    // Unminimize window 1 mid-ease so it inserts between 0 and 2.
    harness.mock_state.os_minimize_window(1, false);
    harness.settle();
    harness.advance(Duration::from_secs(1));

    assert_focused!(harness.world(), 2);
    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "retargeted swipe landing C must finish inside the display viewport"
    );
}

/// #597 (Sol R2 S3): Restoring a minimized window with a fixed width rule larger
/// than its recorded `WidthLimits.max` must apply the maximum cap when shifting
/// the strip on frame 1 so the focused maximized window stays in the viewport.
#[test]
fn bug_repro_deminimize_max_width_cap_keeps_focused_maximized_window_in_viewport() {
    let config = Config::try_from(
        r#"
[options]
focus_follows_mouse = false

[bindings]

[windows.capped]
title = "MaxCapped"
width = 0.75
"#,
    )
    .expect("config parses");
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, |window| {
            window.title = "MaxCapped".to_string();
            window.maximum_size = Some(Size::new(400, TEST_DISPLAY_HEIGHT));
        })
        .with_window(1, |_| {})
        .with_window(2, |_| {});
    harness.settle();
    harness.advance(Duration::from_secs(1));

    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    harness.settle();
    let maximized_frame = window_frame(harness.world(), 1);

    harness.mock_state.os_minimize_window(0, false);
    harness.advance(Duration::from_millis(50));

    assert_focused!(harness.world(), 1);
    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "frame 1 of deminimize with recorded max width cap must keep focused maximized window in viewport"
    );
    assert_eq!(
        window_frame(harness.world(), 1),
        maximized_frame,
        "focused maximized window must not jump left when restored window is capped at WidthLimits.max"
    );

    harness.settle();
    harness.advance(Duration::from_secs(1));
    assert_focused!(harness.world(), 1);
    assert_eq!(
        window_frame(harness.world(), 1),
        maximized_frame,
        "focused maximized window must remain filling the viewport after verification settles"
    );
}

/// #597 (Sol R2 S4): In a stack whose lower row is already capped below the
/// shared column width, the top row refusing a wider resize must shift the
/// strip by the full `Column::effective_width` drop rather than stopping at
/// the lower row's cap.
#[test]
fn bug_repro_refused_top_stack_member_compensates_effective_width_delta() {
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
        .with_window(0, |_| {})
        .with_window(1, |window| {
            window.maximum_size = Some(Size::new(500, TEST_DISPLAY_HEIGHT));
        })
        .with_window(2, |_| {});
    harness.settle();
    harness.advance(Duration::from_secs(1));

    // Stack window 1 (max 500 pt) under window 0 (512 pt).
    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Stack(Side::West)));
    harness.settle();
    harness.advance(Duration::from_secs(1));

    // Ask the stack for 600 pt (`0.5859375 * 1024`) while top row refuses to 400 pt,
    // and move focus to window 2 before `LATE_RESIZE_GRACE` (500 ms) reconciles window 0.
    harness.mock_state.focus_window(0);
    harness.settle();
    harness.mock_state.update_window(0, |window| {
        window.maximum_size = Some(Size::new(400, TEST_DISPLAY_HEIGHT));
    });
    harness
        .world()
        .write_message(window_command(Operation::SetWidth(0.585_937_5)));
    harness.advance(Duration::from_millis(50));
    harness.mock_state.focus_window(2);
    harness.advance(Duration::from_millis(100));
    let before_right = window_frame(harness.world(), 2);

    harness.advance(Duration::from_secs(1));
    harness.settle();

    assert_focused!(harness.world(), 2);
    assert_eq!(
        window_frame(harness.world(), 0).width(),
        400,
        "top stack member should settle at its 400 pt maximum"
    );
    assert_eq!(
        window_frame(harness.world(), 2),
        before_right,
        "focused right column must stay anchored by compensating the full 600 -> 400 effective width delta"
    );
    assert_eq!(check_world_invariants(&mut harness, None), Ok(()));
}

/// #597 (Sol R3 S5): A width rule that rounds to zero on the viewport must not
/// shadow the retained frame width fallback on deminimize.
#[test]
fn bug_repro_deminimize_zero_rounding_width_rule_keeps_focused_maximized_window_in_viewport() {
    let config = Config::try_from(
        r#"
[options]
focus_follows_mouse = false

[bindings]

[windows.tiny]
title = "TinyWidth"
width = 0.0001
"#,
    )
    .expect("config parses");
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, |window| {
            window.title = "TinyWidth".to_string();
        })
        .with_window(1, |_| {})
        .with_window(2, |_| {});
    harness.settle();
    harness.advance(Duration::from_secs(1));

    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    harness.settle();
    let maximized_frame = window_frame(harness.world(), 1);

    harness.mock_state.os_minimize_window(0, false);
    harness.advance(Duration::from_millis(50));

    assert_focused!(harness.world(), 1);
    assert_eq!(
        check_world_invariants(&mut harness, None),
        Ok(()),
        "frame 1 of deminimize with sub-pixel width rule must keep focused maximized window in viewport"
    );
    assert_eq!(
        window_frame(harness.world(), 1),
        maximized_frame,
        "focused maximized window must stay at maximized_frame when zero-rounding rule falls back to retained width"
    );

    harness.settle();
    harness.advance(Duration::from_secs(1));
    assert_focused!(harness.world(), 1);
    assert_eq!(
        window_frame(harness.world(), 1),
        maximized_frame,
        "focused maximized window must remain filling the viewport after settle"
    );
}

fn setup_pending_resize_refusal_harness() -> (TestHarness, IRect) {
    let mut target_rule = WindowParams::new("^target$", None);
    target_rule.width = Some(InitialWindowWidth::Ratio(0.585_937_5));
    let config: Config = (
        MainOptions {
            animation_speed: Some(0.5),
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![target_rule],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, |window| window.title = "target".to_string())
        .with_window(1, |_| {})
        .with_window(2, |_| {});
    for _ in 0..40 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }

    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    for _ in 0..40 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    let maximized_frame = window_frame(harness.world(), 1);
    assert_eq!(
        maximized_frame,
        IRect::new(0, TEST_MENUBAR_HEIGHT, 1024, 768)
    );
    (harness, maximized_frame)
}

/// #597 (Sol R3 S4): When `NativeFrame::Refused` removes a window's active
/// `ResizeMarker` while `Bounds` is still animating toward that target width,
/// refusal compensation must diff from the layout-reserved `ResizeMarker` width
/// (not `Bounds`) so a focused column to the right stays anchored in the viewport.
#[test]
fn bug_repro_native_refusal_with_pending_resize_marker_compensates_target_width() {
    let (mut harness, maximized_frame) = setup_pending_resize_refusal_harness();

    // Minimize window 0 from its settled offscreen slot, shrink its frame and cached Bounds to
    // 300 pt with `maximum_size = 400`, then deminimize so restore sets `ResizeMarker(600)` at
    // the settled origin while `Bounds` animates slowly upward from 300 pt at `animation_speed = 0.5`.
    let e0 = find_window_entity(0, harness.world());
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    harness.mock_state.update_window(0, |window| {
        window.frame.max.x = window.frame.min.x + 300;
        window.maximum_size = Some(Size::new(400, TEST_DISPLAY_HEIGHT));
    });
    harness
        .world()
        .get_mut::<crate::ecs::Bounds>(e0)
        .expect("e0 has Bounds")
        .0
        .x = 300;
    harness.mock_state.os_minimize_window(0, false);
    harness.advance(Duration::from_millis(50));

    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e0)
            .map(|marker| marker.0.x),
        Some(600),
        "deminimize must queue ResizeMarker(600) while Bounds animates upward"
    );
    let animated_bounds_x = harness
        .world()
        .get::<crate::ecs::Bounds>(e0)
        .map(|bounds| bounds.0.x)
        .unwrap_or_default();
    assert!(
        animated_bounds_x < 500,
        "Bounds ({animated_bounds_x}) must still trail ResizeMarker(600)"
    );
    assert_eq!(window_frame(harness.world(), 1), maximized_frame);

    // Native tile event while ResizeMarker(600) is active puts NativeResizeStart in Holding(slot=600).
    let slot = window_frame(harness.world(), 0);
    let tile = IRect::new(0, TEST_MENUBAR_HEIGHT, 512, slot.max.y);
    harness.mock_state.update_window(0, |window| {
        window.frame = tile;
    });
    harness
        .world()
        .write_message(crate::events::Event::WindowMoved { window_id: 0 });
    harness
        .world()
        .write_message(crate::events::Event::WindowResized { window_id: 0 });
    harness.advance(Duration::from_millis(50));
    for _ in 0..11 {
        harness.advance(Duration::from_millis(100));
    }
    assert!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e0)
            .is_some(),
        "ResizeMarker(600) must still be active right before refusal fires"
    );
    let pre_refusal_bounds_x = harness
        .world()
        .get::<crate::ecs::Bounds>(e0)
        .map(|bounds| bounds.0.x)
        .unwrap_or_default();
    assert!(
        pre_refusal_bounds_x < 550,
        "Bounds ({pre_refusal_bounds_x}) must still trail ResizeMarker(600) right before refusal"
    );

    // Advance past catching_up (200 ms): native refusal removes ResizeMarker(600) and adopts 400 pt.
    for _ in 0..4 {
        harness.advance(Duration::from_millis(100));
    }
    harness.settle();

    assert_focused!(harness.world(), 1);
    assert!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e0)
            .is_none(),
        "NativeFrame::Refused must have removed ResizeMarker(600)"
    );
    assert_eq!(window_frame(harness.world(), 0).width(), 400);
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::WidthLimits>(e0)
            .and_then(|limits| limits.max),
        Some(400),
        "refusal against ResizeMarker(600) must record max = 400"
    );
    assert_eq!(window_frame(harness.world(), 1), maximized_frame);
    for _ in 0..40 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    assert_eq!(window_frame(harness.world(), 1), maximized_frame);
    assert_eq!(check_world_invariants(&mut harness, None), Ok(()));
}

fn setup_stacked_left_of_maximized_harness() -> (TestHarness, IRect) {
    let config: Config = (
        MainOptions {
            animation_speed: Some(0.2),
            auto_center: Some(crate::config::AutoCenter::Off),
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, |_| {})
        .with_window(1, |_| {})
        .with_window(2, |_| {});
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }

    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Stack(Side::West)));
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }

    harness.mock_state.focus_window(0);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::SetWidth(500.0 / 1024.0)));
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }

    harness.mock_state.focus_window(2);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }

    let maximized_frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 1024, 768);
    assert_eq!(window_frame(harness.world(), 2), maximized_frame);
    assert_eq!(window_frame(harness.world(), 0).width(), 500);
    assert_eq!(window_frame(harness.world(), 1).width(), 500);
    (harness, maximized_frame)
}

fn settle_and_assert_stack_width(
    harness: &mut TestHarness,
    expected_width: i32,
    maximized_frame: IRect,
) {
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    assert_focused!(harness.world(), 2);
    assert_eq!(window_frame(harness.world(), 0).width(), expected_width);
    assert_eq!(window_frame(harness.world(), 1).width(), expected_width);
    assert_eq!(window_frame(harness.world(), 2), maximized_frame);
    assert_eq!(check_world_invariants(harness, None), Ok(()));
}

/// #597 (Sol R4 S4): When a lower stack row refuses a resize wider while the
/// top row is animating toward a larger pending `ResizeMarker` target,
/// `widen_column_siblings` must inspect pending widths so it preserves the
/// larger target rather than overwriting it and shifting the neighboring column.
#[test]
fn bug_repro_widening_column_siblings_preserves_pending_resize_target() {
    let (mut harness, maximized_frame) = setup_stacked_left_of_maximized_harness();

    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let h0 = harness
        .world()
        .get::<crate::ecs::Bounds>(e0)
        .expect("e0 has Bounds")
        .0
        .y;
    let h1 = harness
        .world()
        .get::<crate::ecs::Bounds>(e1)
        .expect("e1 has Bounds")
        .0
        .y;

    // Phase 1 (`adopt_refused_frame` -> `widen_column_siblings`): lower row has minimum 650
    // while resizing toward 600 and top row animates 500 -> 700 with strip shifted 200 left.
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(Size::new(650, 0));
    });
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::ResizeMarker(Size::new(700, h0)));
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::ResizeMarker(Size::new(600, h1)));
    harness
        .world()
        .get_mut::<Position>(e1)
        .expect("e1 has Position")
        .0
        .x = -595;
    let strip_entity = harness
        .world()
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(harness.world())
        .next()
        .expect("active strip exists");
    harness
        .world()
        .get_mut::<Position>(strip_entity)
        .expect("strip has Position")
        .0
        .x -= 200;
    harness.advance(Duration::from_millis(50));

    // Trigger a native half-screen tile event on e1 so restore holding -> catching_up
    // hits `NativeFrame::Refused` at 650 while e0 is still animating below 650.
    harness.mock_state.update_window(1, |window| {
        window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 512, 768);
    });
    harness
        .world()
        .write_message(crate::events::Event::WindowMoved { window_id: 1 });
    harness
        .world()
        .write_message(crate::events::Event::WindowResized { window_id: 1 });
    harness.advance(Duration::from_millis(50));
    for _ in 0..15 {
        harness.advance(Duration::from_millis(100));
    }

    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e1)
            .and_then(|limits| limits.min),
        Some(650),
        "lower row refusal must record min = 650"
    );
    let e0_bounds_x = harness
        .world()
        .get::<crate::ecs::Bounds>(e0)
        .expect("e0 has Bounds")
        .0
        .x;
    assert!(
        e0_bounds_x < 650,
        "e0 must still be animating below 650 ({e0_bounds_x}) when refusal fires"
    );
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e0)
            .map(|marker| marker.0.x),
        Some(700),
        "widen_column_siblings must preserve top row's 700 pt ResizeMarker target"
    );

    settle_and_assert_stack_width(&mut harness, 700, maximized_frame);

    // Phase 2: Settled `VerifyWindowSize` widening + strip compensation from 700 to 750.
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(Size::new(750, 0));
        window.frame.max.x = window.frame.min.x + 750;
    });
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::VerifyWindowSize::default());

    settle_and_assert_stack_width(&mut harness, 750, maximized_frame);
}

/// #597 (Sol R4 S6): An ordinary `VerifyWindowSize` readback within tolerance
/// (e.g. 601 pt when 600 pt was reserved) must preserve `Bounds` instead of
/// nudging the neighboring maximized column by 1 pt without strip compensation.
#[test]
fn bug_repro_ordinary_tolerance_readback_preserves_bounds_and_maximized_viewport() {
    let (mut harness, maximized_frame) = setup_pending_resize_refusal_harness();
    let e0 = find_window_entity(0, harness.world());
    assert_eq!(window_frame(harness.world(), 0).width(), 600);

    harness.mock_state.update_window(0, |window| {
        window.frame.max.x = window.frame.min.x + 601;
    });
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::VerifyWindowSize::default());
    harness.advance(Duration::from_millis(800));
    harness.settle();

    assert_focused!(harness.world(), 1);
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::Bounds>(e0)
            .map(|bounds| bounds.0.x),
        Some(600),
        "ordinary tolerance readback must preserve Bounds at 600 pt"
    );
    assert_eq!(window_frame(harness.world(), 1), maximized_frame);
    assert_eq!(check_world_invariants(&mut harness, None), Ok(()));
}

fn trigger_native_tile_events(harness: &mut TestHarness, ids: &[crate::platform::WinID]) {
    for &id in ids {
        harness.mock_state.update_window(id, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 512, 768);
        });
        harness
            .world()
            .write_message(crate::events::Event::WindowMoved { window_id: id });
        harness
            .world()
            .write_message(crate::events::Event::WindowResized { window_id: id });
    }
}

fn setup_three_stacked_left_of_maximized_harness() -> (TestHarness, IRect) {
    let config: Config = (
        MainOptions {
            animation_speed: Some(0.2),
            auto_center: Some(crate::config::AutoCenter::Off),
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(4);
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    for id in [1, 2] {
        harness.mock_state.focus_window(id);
        harness.settle();
        harness
            .world()
            .write_message(window_command(Operation::Stack(Side::West)));
        for _ in 0..80 {
            harness.advance(Duration::from_millis(200));
            harness.settle();
        }
    }
    harness.mock_state.focus_window(0);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::SetWidth(500.0 / 1024.0)));
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    harness.mock_state.focus_window(3);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Maximize));
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    let maximized_frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 1024, 768);
    assert_eq!(window_frame(harness.world(), 3), maximized_frame);
    (harness, maximized_frame)
}

/// #597 (Sol R5 S4): When sibling B already received a queued widening from A's
/// same-pass refusal and B then refuses its own earlier 600 pt restore at 650 pt,
/// B must classify refusal against 600 pt (recording `min = 650`, no false `max`)
/// and preserve the queued widening to 750 pt.
#[test]
fn bug_repro_same_pass_refusal_classifies_against_restore_target_and_keeps_widening() {
    let (mut harness, maximized_frame) = setup_stacked_left_of_maximized_harness();
    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let h0 = harness
        .world()
        .get::<crate::ecs::Bounds>(e0)
        .expect("e0 Bounds")
        .0
        .y;
    let h1 = harness
        .world()
        .get::<crate::ecs::Bounds>(e1)
        .expect("e1 Bounds")
        .0
        .y;

    harness
        .mock_state
        .update_window(0, |w| w.minimum_size = Some(Size::new(750, 0)));
    harness
        .mock_state
        .update_window(1, |w| w.minimum_size = Some(Size::new(650, 0)));
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::ResizeMarker(Size::new(600, h0)));
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::ResizeMarker(Size::new(600, h1)));
    harness
        .world()
        .get_mut::<Position>(e0)
        .expect("e0 Position")
        .0
        .x = -595;
    harness
        .world()
        .get_mut::<Position>(e1)
        .expect("e1 Position")
        .0
        .x = -595;
    let strip = harness
        .world()
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(harness.world())
        .next()
        .expect("active strip exists");
    harness
        .world()
        .get_mut::<Position>(strip)
        .expect("strip Position")
        .0
        .x -= 100;
    harness.advance(Duration::from_millis(50));

    trigger_native_tile_events(&mut harness, &[0, 1]);
    harness.advance(Duration::from_millis(50));
    for _ in 0..15 {
        harness.advance(Duration::from_millis(100));
    }

    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e0)
            .map(|l| (l.min, l.max)),
        Some((Some(750), None))
    );
    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e1)
            .map(|l| (l.min, l.max)),
        Some((Some(650), None))
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e1)
            .map(|m| m.0.x)
            == Some(750)
            || harness.world().get::<crate::ecs::Bounds>(e1).map(|b| b.0.x) == Some(750),
        "e1 must keep or complete queued widening to 750 pt"
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(e1)
            .is_none()
    );

    settle_and_assert_stack_width(&mut harness, 750, maximized_frame);
}

/// #597 (Sol R5 S7): A second same-pass widening (from C after B) on row A
/// must preserve the height A just adopted from a height refusal rather than
/// reading A's cancelled pre-flush `ResizeMarker` height.
#[test]
fn bug_repro_second_same_pass_widening_preserves_adopted_height() {
    let (mut harness, maximized_frame) = setup_three_stacked_left_of_maximized_harness();
    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let e2 = find_window_entity(2, harness.world());
    let h1 = harness
        .world()
        .get::<crate::ecs::Bounds>(e1)
        .expect("e1 Bounds")
        .0
        .y;
    let h2 = harness
        .world()
        .get::<crate::ecs::Bounds>(e2)
        .expect("e2 Bounds")
        .0
        .y;

    harness
        .mock_state
        .update_window(0, |w| w.minimum_size = Some(Size::new(550, 290)));
    harness
        .mock_state
        .update_window(1, |w| w.minimum_size = Some(Size::new(650, 0)));
    harness
        .mock_state
        .update_window(2, |w| w.minimum_size = Some(Size::new(750, 0)));
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::ResizeMarker(Size::new(500, 220)));
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::ResizeMarker(Size::new(500, h1)));
    harness
        .world()
        .entity_mut(e2)
        .insert(crate::ecs::ResizeMarker(Size::new(500, h2)));
    harness.advance(Duration::from_millis(50));

    trigger_native_tile_events(&mut harness, &[0, 1, 2]);
    harness.advance(Duration::from_millis(50));
    for _ in 0..15 {
        harness.advance(Duration::from_millis(100));
    }

    assert!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e0)
            .map(|m| m.0)
            == Some(Size::new(750, 290))
            || harness.world().get::<crate::ecs::Bounds>(e0).map(|b| b.0)
                == Some(Size::new(750, 290)),
        "second widening on e0 must preserve adopted height 290"
    );
    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e1)
            .map(|l| (l.min, l.max)),
        Some((Some(650), None))
    );
    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e2)
            .map(|l| (l.min, l.max)),
        Some((Some(750), None))
    );

    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    assert_focused!(harness.world(), 3);
    for id in [0, 1, 2] {
        assert_eq!(window_frame(harness.world(), id).width(), 750);
    }
    assert!(window_frame(harness.world(), 0).height() >= 290);
    assert_eq!(window_frame(harness.world(), 3), maximized_frame);
    assert_eq!(check_world_invariants(&mut harness, None), Ok(()));
}

fn prepare_600_restore_pair(harness: &mut TestHarness) -> (Entity, Entity) {
    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let h0 = harness
        .world()
        .get::<crate::ecs::Bounds>(e0)
        .expect("e0")
        .0
        .y;
    let h1 = harness
        .world()
        .get::<crate::ecs::Bounds>(e1)
        .expect("e1")
        .0
        .y;
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::ResizeMarker(Size::new(600, h0)));
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::ResizeMarker(Size::new(600, h1)));
    harness
        .world()
        .get_mut::<Position>(e0)
        .expect("e0 Position")
        .0
        .x = -595;
    harness
        .world()
        .get_mut::<Position>(e1)
        .expect("e1 Position")
        .0
        .x = -595;
    let strip = harness
        .world()
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(harness.world())
        .next()
        .expect("active strip exists");
    harness
        .world()
        .get_mut::<Position>(strip)
        .expect("strip Position")
        .0
        .x -= 100;
    harness.advance(Duration::from_millis(50));
    (e0, e1)
}

/// #597 (Sol R6 S4): When widening commits for a sibling whose 600 pt tile
/// restore is waiting in `Phase::Settling` to retry a failed AX frame read,
/// the superseded `NativeResizeStart` must be retired so accepting 750 pt does
/// not later record a false `WidthLimits.min = 750`.
#[test]
fn bug_repro_widening_retires_pending_native_resize_retry() {
    let (mut harness, maximized_frame) = setup_stacked_left_of_maximized_harness();
    harness
        .mock_state
        .update_window(0, |w| w.minimum_size = Some(Size::new(750, 0)));
    let (e0, e1) = prepare_600_restore_pair(&mut harness);

    // Trigger e0 at t=0 (refuses at ~1220 ms) and e1 at t=140 ms (hold expires at ~1160 ms,
    // before widening; failed read arms Settling retry at ~1360 ms, after widening).
    trigger_native_tile_events(&mut harness, &[0]);
    harness.advance(Duration::from_millis(140));
    trigger_native_tile_events(&mut harness, &[1]);
    harness.advance(Duration::from_millis(300));
    harness
        .mock_state
        .update_window(1, |w| w.frame_read_failures = 1);
    harness.advance(Duration::from_millis(740));
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(e1)
            .is_some(),
        "e1 must still hold NativeResizeStart in Settling retry before widening"
    );

    for _ in 0..10 {
        harness.advance(Duration::from_millis(100));
    }
    settle_and_assert_stack_width(&mut harness, 750, maximized_frame);
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(e1)
            .is_none()
    );
    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e1)
            .map(|l| (l.min, l.max)),
        None,
        "superseded tile restore must not record a false WidthLimits on e1"
    );

    harness
        .mock_state
        .update_window(0, |w| w.minimum_size = None);
    harness.world().entity_mut(e0).remove::<WidthLimits>();
    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::SetWidth(500.0 / 1024.0)));
    for _ in 0..80 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    assert_eq!(window_frame(harness.world(), 0).width(), 500);
    assert_eq!(window_frame(harness.world(), 1).width(), 500);
}

/// #597 (Sol R6 S4): If sibling B's AX read fails in the same update pass
/// after A widened B, `window_frame_update` must not re-arm B's superseded
/// `NativeResizeStart` via `tiling.retry`.
#[test]
fn bug_repro_widening_retires_same_pass_native_resize_retry() {
    let (mut harness, maximized_frame) = setup_stacked_left_of_maximized_harness();
    harness
        .mock_state
        .update_window(0, |w| w.minimum_size = Some(Size::new(750, 0)));
    let (_e0, e1) = prepare_600_restore_pair(&mut harness);

    trigger_native_tile_events(&mut harness, &[0, 1]);
    harness.advance(Duration::from_millis(50));
    for _ in 0..9 {
        harness.advance(Duration::from_millis(100));
    }
    harness
        .mock_state
        .update_window(1, |w| w.frame_read_failures = 2);
    for _ in 0..10 {
        harness.advance(Duration::from_millis(100));
    }

    settle_and_assert_stack_width(&mut harness, 750, maximized_frame);
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(e1)
            .is_none()
    );
    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e1)
            .map(|l| (l.min, l.max)),
        None,
        "same-pass failed retry must not re-arm superseded restore into false WidthLimits"
    );
}

/// #597 (Sol R7 S8): When sibling A's refusal queues widening for B in the
/// same `window_frame_update` pass where macOS moves B to another display at
/// the same size, B's move notification must still trigger a Space membership
/// refresh instead of returning `Deferred` and letting widening pull B back.
#[test]
fn bug_repro_same_pass_widening_preserves_cross_display_move() {
    const EXT: u32 = 2;
    const EXT_SPACE: crate::platform::WorkspaceId = 200;

    let config: Config = (
        MainOptions {
            animation_speed: Some(0.2),
            auto_center: Some(crate::config::AutoCenter::Off),
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_display(EXT, IRect::new(1024, 0, 2048, 768), vec![EXT_SPACE])
        .with_config(config)
        .with_windows(2);
    harness.mock_state.set_spaces_follow_frames(true);
    let settle = |harness: &mut TestHarness| {
        for _ in 0..80 {
            harness.advance(Duration::from_millis(200));
            harness.settle();
        }
    };
    settle(&mut harness);
    harness.mock_state.focus_window(1);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::Stack(Side::West)));
    settle(&mut harness);
    harness.mock_state.focus_window(0);
    harness.settle();
    harness
        .world()
        .write_message(window_command(Operation::SetWidth(600.0 / 1024.0)));
    settle(&mut harness);
    assert_eq!(window_frame(harness.world(), 0).width(), 600);
    assert_eq!(window_frame(harness.world(), 1).width(), 600);

    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    harness
        .mock_state
        .update_window(0, |w| w.minimum_size = Some(Size::new(750, 0)));
    trigger_native_tile_events(&mut harness, &[0]);
    harness.advance(Duration::from_millis(1200));
    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e0)
            .map(|l| (l.min, l.max)),
        None
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(e1)
            .is_none()
    );

    harness.mock_state.update_window(1, |w| {
        w.frame.min.x += 1024;
        w.frame.max.x += 1024;
        w.workspace_id = EXT_SPACE;
    });
    harness
        .world()
        .write_message(crate::events::Event::WindowMoved { window_id: 0 });
    harness
        .world()
        .write_message(crate::events::Event::WindowMoved { window_id: 1 });
    harness.advance(Duration::from_millis(20));

    assert_eq!(
        harness
            .world()
            .get::<WidthLimits>(e0)
            .map(|l| (l.min, l.max)),
        Some((Some(750), None)),
        "e0 refusal must happen in the same pass as e1's move"
    );
    settle(&mut harness);

    let space_of = |world: &mut World, entity: Entity| {
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .find(|strip| strip.contains(entity))
            .map(LayoutStrip::id)
    };
    assert_eq!(space_of(harness.world(), e0), Some(TEST_WORKSPACE_ID));
    assert_eq!(space_of(harness.world(), e1), Some(EXT_SPACE));
    assert!(window_frame(harness.world(), 1).center().x >= 1024);
    assert_eq!(window_frame(harness.world(), 0).width(), 750);
    assert!(
        harness
            .world()
            .query_filtered::<Entity, Or<(With<Scrolling>, With<RepositionMarker>)>>()
            .iter(harness.world())
            .next()
            .is_none()
    );
}

#[test]
fn prop_toml_config_parser_totality_and_no_panics() {
    let mut rng = SplitMix64::new(0x544F_4D4C_F001 ^ prop_seed());
    let fragments = [
        "[options]\n",
        "[bindings]\n",
        "[windows.a]\n",
        "[swipe]\n",
        "[swipe.gesture]\n",
        "title = \".*\"\n",
        "title = \"[unclosed\"\n",
        "bundle_id = \"com.example.App\"\n",
        "width = \"complement_focused\"\n",
        "width = -1.0\n",
        "width = 999999999999\n",
        "floating = true\n",
        "manage = false\n",
        "display = \"built-in\"\n",
        "display_layout_policy = \"restore\"\n",
        "window_focus_west = \"ctrl+alt-h\"\n",
        "window_focus_0 = \"ctrl+alt-0\"\n",
        "unknown_action = [\"ctrl+alt-z\", \"bad-key\"]\n",
        "preset_column_widths = [0.25, 0.5, 0.75]\n",
        "preset_column_widths = []\n",
        "default_workspaces = 0\n",
        "stack_limit = \"fit\"\n",
        "padding_top = -5\n",
        "dim_inactive_opacity = 99.0\n",
        "focus_on_close = \"left\"\n",
        "[[broken]]\n",
        "= \"orphan\"\n",
        "\"日本語\" = \"é\u{0301}\"\n",
        "\0\r\n# comment\n",
    ];
    let cases = 300 * usize::try_from(prop_multiplier()).unwrap_or(1);
    for _ in 0..cases {
        let lines = 1 + rng.usize(10);
        let mut doc = String::new();
        for _ in 0..lines {
            doc.push_str(rng.pick(&fragments));
        }
        // Totality: must never panic regardless of malformed TOML, regexes, or numeric ranges.
        let _ = Config::try_from(doc.as_str());
    }
}

#[test]
fn prop_argv_parser_totality_and_canonical_round_trip() {
    let mut rng = SplitMix64::new(0x4152_4756_F002 ^ prop_seed());
    let tokens = [
        "",
        "window",
        "mouse",
        "quit",
        "restart",
        "printstate",
        "showmenu",
        "hidemenu",
        "overview",
        "focus",
        "swap",
        "center",
        "resize",
        "grow",
        "shrink",
        "maximize",
        "fullwidth",
        "stack",
        "unstack",
        "consume",
        "expel",
        "float",
        "id",
        "west",
        "east",
        "north",
        "south",
        "first",
        "last",
        "back",
        "forward",
        "previous",
        "managed",
        "raise",
        "floating",
        "displaymove",
        "displaysend",
        "display",
        "virtual",
        "virtualnum",
        "0",
        "1",
        "42",
        "+7",
        "-1",
        "999999999999999999999",
        "0.5",
        "NaN",
        "inf",
        "日本語",
        "a\u{0301}",
        "unknown_token",
    ];
    let cases = 600 * usize::try_from(prop_multiplier()).unwrap_or(1);
    for case in 0..cases {
        let len = rng.usize(6);
        let argv: Vec<&str> = (0..len).map(|_| *rng.pick(&tokens)).collect();
        if let Ok(cmd) = parse_command(&argv)
            && let Some(encoded) = cmd.to_argv()
        {
            let refs: Vec<&str> = encoded.iter().map(String::as_str).collect();
            let reparsed = parse_command(&refs).unwrap_or_else(|err| {
                panic!("case {case}: canonical argv {encoded:?} for {cmd:?} (from {argv:?}) failed to reparse: {err}")
            });
            assert_eq!(
                reparsed, cmd,
                "case {case}: canonical round-trip diverged for {argv:?} -> {encoded:?}"
            );
        }
    }
}

// ============================================================================
// Tier 3: Multi-display reconcile, refusal, and session state round-trip
// ============================================================================

fn random_saved_window(
    rng: &mut SplitMix64,
    id: i32,
    with_max: bool,
) -> crate::ecs::state::SavedWindow {
    use crate::ecs::layout::{ViewportAnchor, ViewportShare};
    use crate::ecs::state::{SavedMaximize, SavedStackHome, SavedWindow};
    use crate::platform::ProcessSerialNumber;

    let maximized = with_max.then(|| SavedMaximize {
        width: ViewportShare::of(rng.range_i32(200, 1024), 1024),
        height: ViewportShare::of(rng.range_i32(200, 1024), 1024),
        anchor: match rng.usize(3) {
            0 => ViewportAnchor::Left,
            1 => ViewportAnchor::Right,
            _ => ViewportAnchor::Center(ViewportShare::of(rng.range_i32(100, 924), 1024)),
        },
        stack: rng.bool().then(|| SavedStackHome {
            mates: vec![id + 100, id + 101],
            slot: rng.usize(3),
        }),
    });
    SavedWindow {
        window_id: id,
        pid: 10 + (id % 5),
        psn: ProcessSerialNumber {
            high: 0,
            low: 1 + (id.unsigned_abs() % 50),
        },
        bundle_id: format!("com.example.app{}", id % 4),
        title: format!("Window {id}"),
        identifier: format!("win-{id}"),
        role: "AXWindow".to_owned(),
        subrole: "AXStandardWindow".to_owned(),
        maximized,
        width: (!with_max && rng.bool()).then(|| ViewportShare::of(rng.range_i32(240, 1024), 1024)),
    }
}

fn random_paneru_state(rng: &mut SplitMix64, case: usize) -> crate::ecs::state::PaneruState {
    use crate::ecs::state::{
        PaneruState, SavedColumn, SavedDisplay, SavedRect, SavedStackItem, SavedStrip, SavedView,
        SavedWorkspace,
    };

    let mut next_id = 1i32;
    let display_count = 1 + rng.usize(3);
    let mut displays = Vec::with_capacity(display_count);
    let mut workspaces = Vec::with_capacity(display_count);

    for d in 0..display_count {
        let display_id = u32::try_from(d + 1).unwrap();
        let ws_id = u64::try_from((d + 1) * 10).unwrap();
        displays.push(SavedDisplay {
            display_id,
            bounds: SavedRect {
                min_x: i32::try_from(d).unwrap() * 1440,
                min_y: 0,
                max_x: i32::try_from(d + 1).unwrap() * 1440,
                max_y: 900,
            },
            active: d == 0,
            workspace_ids: vec![ws_id],
            display_uuid: rng.bool().then(|| format!("UUID-DISPLAY-{display_id}")),
        });

        let col_count = rng.usize(5);
        let mut columns = Vec::with_capacity(col_count);
        for _ in 0..col_count {
            let col = match rng.usize(4) {
                0 => {
                    let id = next_id;
                    next_id += 1;
                    let with_max = rng.bool();
                    SavedColumn::Single(random_saved_window(rng, id, with_max))
                }
                1 => {
                    let items = (0..=rng.usize(3))
                        .map(|_| {
                            if rng.bool() {
                                let id = next_id;
                                next_id += 1;
                                SavedStackItem::Single(random_saved_window(rng, id, false))
                            } else {
                                let tabs = (0..2)
                                    .map(|_| {
                                        let id = next_id;
                                        next_id += 1;
                                        random_saved_window(rng, id, false)
                                    })
                                    .collect();
                                SavedStackItem::Tabs(tabs)
                            }
                        })
                        .collect();
                    SavedColumn::Stack(items)
                }
                2 => {
                    let tabs = (0..=rng.usize(3))
                        .map(|_| {
                            let id = next_id;
                            next_id += 1;
                            random_saved_window(rng, id, false)
                        })
                        .collect();
                    SavedColumn::Tabs(tabs)
                }
                _ => {
                    let id = next_id;
                    next_id += 1;
                    SavedColumn::Fullscreen(random_saved_window(rng, id, false))
                }
            };
            columns.push(col);
        }

        let view = rng.bool().then(|| SavedView {
            window_id: 1.max(next_id - 1),
            x: rng.range_i32(-400, 800),
        });
        workspaces.push(SavedWorkspace {
            workspace_id: ws_id,
            display_id: Some(display_id),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                columns,
                view,
            }],
        });
    }

    PaneruState {
        version: 2,
        timestamp: 1_700_000_000 + u64::try_from(case).unwrap(),
        active_display_id: Some(1),
        displays,
        workspaces,
    }
}

#[test]
fn prop_state_json_deserializer_totality_and_round_trip() {
    use crate::ecs::state::PaneruState;

    let mut rng = SplitMix64::new(0x5354_4154_E001 ^ prop_seed());
    let fragments = [
        "{",
        "}",
        "[",
        "]",
        ",",
        ":",
        "null",
        "true",
        "false",
        "0",
        "-1",
        "2",
        "99999999999999999999",
        "1e309",
        "\"version\"",
        "\"timestamp\"",
        "\"active_display_id\"",
        "\"displays\"",
        "\"workspaces\"",
        "\"strips\"",
        "\"columns\"",
        "\"Single\"",
        "\"Stack\"",
        "\"Tabs\"",
        "\"Fullscreen\"",
        "\"view\"",
        "\"maximized\"",
        "\"width\"",
        "\"display_uuid\"",
        "\"日本語\"",
        "\"\\u0000\"",
    ];

    let fuzz_cases = 400 * usize::try_from(prop_multiplier()).unwrap_or(1);
    for _ in 0..fuzz_cases {
        let count = 1 + rng.usize(16);
        let mut payload = String::new();
        for _ in 0..count {
            payload.push_str(rng.pick(&fragments));
        }
        // Totality: arbitrary malformed or extreme JSON must never panic.
        let _ = serde_json::from_str::<PaneruState>(&payload);
    }

    let roundtrip_cases = 100 * usize::try_from(prop_multiplier()).unwrap_or(1);
    for case in 0..roundtrip_cases {
        let state = random_paneru_state(&mut rng, case);
        let encoded = serde_json::to_string(&state).expect("PaneruState serializes to JSON");
        let decoded: PaneruState =
            serde_json::from_str(&encoded).expect("PaneruState round-trips through JSON");
        assert_eq!(
            decoded, state,
            "case {case}: PaneruState JSON round-trip diverged"
        );
    }
}

#[derive(Clone, Debug)]
enum MultiDisplayAction {
    Focus(Direction),
    FocusDisplay(Direction),
    MoveToDisplay(Direction),
    Stack(Side),
    Unstack(Side),
    RescaleExternal { wide: bool, retina: bool },
    DisconnectAndReconnectExternal,
    RefusedResize { slot: usize, min_width: Option<i32> },
    SessionJsonRoundTrip,
}

fn extract_paneru_state(world: &mut World) -> crate::ecs::state::PaneruState {
    use crate::ecs::params::Windows;
    use crate::ecs::state::{PaneruState, SessionStrips};
    use crate::ecs::{ActiveDisplayMarker, DockPosition};
    use crate::manager::Application;
    use bevy::ecs::system::SystemState;

    type Extraction<'w, 's> = SystemState<(
        SessionStrips<'w, 's>,
        Query<'w, 's, (&'static Display, Entity, Has<ActiveDisplayMarker>)>,
        Query<'w, 's, &'static DockPosition>,
        Res<'w, Config>,
        Windows<'w, 's>,
        Query<'w, 's, &'static Application>,
    )>;

    let mut state: Extraction<'_, '_> = SystemState::new(world);
    let (strips, displays, docks, config, windows, apps) =
        state.get(world).expect("world state extractable");
    PaneruState::extract(&strips, &displays, &docks, &config, &windows, &apps)
}

fn check_multi_display_invariants(
    harness: &mut TestHarness,
    expected_window_ids: &[i32],
    expected_displays: usize,
) -> Result<(), String> {
    let world = harness.world();

    let mut display_entities: HashSet<Entity> = HashSet::new();
    {
        let mut dq = world.query_filtered::<Entity, With<Display>>();
        for entity in dq.iter(world) {
            display_entities.insert(entity);
        }
    }
    if display_entities.len() != expected_displays {
        return Err(format!(
            "display count {} != expected {expected_displays}",
            display_entities.len()
        ));
    }

    let mut live_windows: HashMap<Entity, (i32, IRect, bool)> = HashMap::new();
    let mut focused_count = 0usize;
    {
        let mut wq = world.query::<(Entity, &Window, Has<FocusedMarker>, Has<Unmanaged>)>();
        for (entity, win, focused, unmanaged) in wq.iter(world) {
            live_windows.insert(entity, (win.id(), win.frame(), unmanaged));
            if focused {
                focused_count += 1;
            }
        }
    }
    if focused_count > 1 {
        return Err(format!("multiple FocusedMarker entities ({focused_count})"));
    }

    let actual_ids: HashSet<i32> = live_windows.values().map(|(id, ..)| *id).collect();
    let expected_ids: HashSet<i32> = expected_window_ids.iter().copied().collect();
    if actual_ids != expected_ids {
        return Err(format!(
            "live window IDs {actual_ids:?} != expected {expected_ids:?}"
        ));
    }

    let mut seen_in_strips: HashSet<Entity> = HashSet::new();
    {
        let mut sq = world.query::<(&LayoutStrip, Option<&ChildOf>)>();
        for (strip, parent) in sq.iter(world) {
            if let Some(child_of) = parent
                && !display_entities.contains(&child_of.parent())
            {
                return Err(format!(
                    "strip {} parent {:?} is not a live Display",
                    strip.id(),
                    child_of.parent()
                ));
            }
            for (col_idx, col) in strip.columns().enumerate() {
                let members: Vec<Entity> = col.window_iter().collect();
                if members.is_empty() {
                    return Err(format!("empty column {col_idx} in strip {}", strip.id()));
                }
                for entity in members {
                    if !seen_in_strips.insert(entity) {
                        return Err(format!(
                            "window entity {entity:?} appears in multiple columns/strips"
                        ));
                    }
                    let Some((win_id, frame, unmanaged)) = live_windows.get(&entity) else {
                        return Err(format!("dead entity {entity:?} in strip {}", strip.id()));
                    };
                    if *unmanaged {
                        return Err(format!(
                            "Unmanaged window {win_id} still inside strip {}",
                            strip.id()
                        ));
                    }
                    if frame.width() <= 0 || frame.height() <= 0 {
                        return Err(format!("window {win_id} has non-positive frame {frame:?}"));
                    }
                }
            }
        }
    }

    for (entity, (win_id, _, unmanaged)) in &live_windows {
        if !*unmanaged && !seen_in_strips.contains(entity) {
            return Err(format!(
                "managed window {win_id} ({entity:?}) orphaned outside every LayoutStrip"
            ));
        }
    }

    let mut stuck = world.query_filtered::<Entity, Or<(With<Scrolling>, With<RepositionMarker>)>>();
    if stuck.iter(world).next().is_some() {
        return Err("Scrolling or RepositionMarker stuck after settle".to_owned());
    }

    Ok(())
}

fn build_two_display_harness(restored: Option<crate::ecs::state::PaneruState>) -> TestHarness {
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let config: Config = (
        MainOptions {
            animation_speed: Some(1000.0),
            auto_center: Some(crate::config::AutoCenter::Off),
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID])
        .with_config(config);
    if let Some(state) = restored {
        harness = harness.with_state(state);
    }
    harness.mock_state.set_display_metadata(
        TEST_DISPLAY_ID,
        Some("PROP-BUILTIN-UUID"),
        Some("Built-in"),
        true,
    );
    harness.mock_state.set_display_metadata(
        EXT_DISPLAY_ID,
        Some("PROP-EXT-UUID"),
        Some("External"),
        false,
    );
    harness.mock_state.set_spaces_follow_frames(true);

    let specs = [
        (0, TEST_WORKSPACE_ID, IRect::new(0, 20, 450, 720)),
        (1, TEST_WORKSPACE_ID, IRect::new(450, 20, 900, 720)),
        (
            2,
            EXT_WORKSPACE_ID,
            IRect::new(TEST_DISPLAY_WIDTH, 20, TEST_DISPLAY_WIDTH + 600, 900),
        ),
        (
            3,
            EXT_WORKSPACE_ID,
            IRect::new(TEST_DISPLAY_WIDTH + 600, 20, TEST_DISPLAY_WIDTH + 1200, 900),
        ),
    ];
    for (id, space, frame) in specs {
        let win = harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, space, id, frame);
        harness.existed_at_launch([id]);
        harness.world().trigger(SpawnWindowTrigger(vec![win]));
    }
    harness.mock_state.focus_window(0);
    harness.settle();
    harness
}

#[expect(
    clippy::too_many_lines,
    reason = "sequential multi-display state-machine driver kept cohesive in one function"
)]
fn run_multi_display_actions(actions: &[MultiDisplayAction]) -> Option<String> {
    let window_ids = [0, 1, 2, 3];
    let builtin_bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let mut ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = build_two_display_harness(None);

    let settle_all = |harness: &mut TestHarness| {
        for _ in 0..8 {
            harness.advance(Duration::from_millis(120));
            harness.settle();
        }
    };
    settle_all(&mut harness);

    if let Err(err) = check_multi_display_invariants(&mut harness, &window_ids, 2) {
        return Some(format!(
            "initial two-display setup violated invariant: {err}"
        ));
    }

    for (step_idx, action) in actions.iter().enumerate() {
        match *action {
            MultiDisplayAction::Focus(ref dir) => {
                harness
                    .world()
                    .write_message(window_command(Operation::Focus(dir.clone())));
            }
            MultiDisplayAction::FocusDisplay(ref dir) => {
                harness
                    .world()
                    .write_message(window_command(Operation::FocusDisplay(dir.clone())));
            }
            MultiDisplayAction::MoveToDisplay(ref dir) => {
                harness
                    .world()
                    .write_message(window_command(Operation::MoveToDisplay(dir.clone())));
            }
            MultiDisplayAction::Stack(side) => {
                harness
                    .world()
                    .write_message(window_command(Operation::Stack(side)));
            }
            MultiDisplayAction::Unstack(side) => {
                harness
                    .world()
                    .write_message(window_command(Operation::Unstack(side)));
            }
            MultiDisplayAction::RescaleExternal { wide, retina } => {
                ext_bounds = if wide {
                    IRect::new(
                        TEST_DISPLAY_WIDTH,
                        0,
                        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
                        EXT_DISPLAY_HEIGHT,
                    )
                } else {
                    IRect::new(TEST_DISPLAY_WIDTH, 0, TEST_DISPLAY_WIDTH + 1440, 900)
                };
                harness
                    .mock_state
                    .set_display_bounds(EXT_DISPLAY_ID, ext_bounds);
                harness
                    .mock_state
                    .set_display_scale(EXT_DISPLAY_ID, if retina { 2.0 } else { 1.0 });
                harness
                    .world()
                    .write_message(crate::events::Event::DisplayResized {
                        display_id: EXT_DISPLAY_ID,
                    });
            }
            MultiDisplayAction::DisconnectAndReconnectExternal => {
                harness
                    .world()
                    .write_message(crate::events::Event::DisplayConfigured {
                        display_id: EXT_DISPLAY_ID,
                    });
                harness.advance(Duration::from_millis(20));
                harness.mock_state.remove_display(EXT_DISPLAY_ID);
                for &id in &window_ids {
                    if harness.mock_state.space_of(id) == EXT_WORKSPACE_ID {
                        harness.mock_state.update_window(id, |w| {
                            let width = w.frame.width().min(builtin_bounds.width());
                            let height = w.frame.height().min(builtin_bounds.height() - 20);
                            w.frame = IRect::new(0, 20, width, 20 + height);
                        });
                    }
                }
                harness.mock_state.add_display(
                    TEST_DISPLAY_ID,
                    builtin_bounds,
                    vec![TEST_WORKSPACE_ID, EXT_WORKSPACE_ID],
                );
                harness
                    .world()
                    .write_message(crate::events::Event::DisplayRemoved {
                        display_id: EXT_DISPLAY_ID,
                    });
                harness.advance(Duration::from_secs(2));
                settle_all(&mut harness);
                if let Err(err) = check_multi_display_invariants(&mut harness, &window_ids, 1) {
                    return Some(format!(
                        "step {step_idx} ({action:?}) while disconnected: {err}"
                    ));
                }

                // Replug external display and return its Space.
                harness
                    .world()
                    .write_message(crate::events::Event::DisplayConfigured {
                        display_id: EXT_DISPLAY_ID,
                    });
                harness.advance(Duration::from_millis(20));
                harness
                    .mock_state
                    .add_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);
                harness.mock_state.add_display(
                    TEST_DISPLAY_ID,
                    builtin_bounds,
                    vec![TEST_WORKSPACE_ID],
                );
                for &id in &window_ids {
                    if harness.mock_state.space_of(id) == EXT_WORKSPACE_ID {
                        harness.mock_state.update_window(id, |w| {
                            let width = w.frame.width();
                            let height = w.frame.height();
                            w.frame = IRect::new(
                                ext_bounds.min.x,
                                20,
                                ext_bounds.min.x + width,
                                20 + height,
                            );
                        });
                    }
                }
                harness
                    .world()
                    .write_message(crate::events::Event::DisplayAdded {
                        display_id: EXT_DISPLAY_ID,
                    });
                harness.advance(Duration::from_secs(2));
            }
            MultiDisplayAction::RefusedResize { slot, min_width } => {
                let id = window_ids[slot % window_ids.len()];
                harness.mock_state.update_window(id, |w| {
                    w.minimum_size = min_width.map(|w_px| Size::new(w_px, 0));
                });
                harness.mock_state.focus_window(id);
                harness.settle();
                harness
                    .world()
                    .write_message(window_command(Operation::SetWidth(0.35)));
            }
            MultiDisplayAction::SessionJsonRoundTrip => {
                let extracted = extract_paneru_state(harness.world());
                let json = match serde_json::to_string(&extracted) {
                    Ok(text) => text,
                    Err(err) => {
                        return Some(format!("step {step_idx}: state encode failed: {err}"));
                    }
                };
                let decoded: crate::ecs::state::PaneruState = match serde_json::from_str(&json) {
                    Ok(state) => state,
                    Err(err) => {
                        return Some(format!("step {step_idx}: state decode failed: {err}"));
                    }
                };
                if decoded.version != extracted.version
                    || decoded.displays != extracted.displays
                    || decoded.workspaces.len() != extracted.workspaces.len()
                {
                    return Some(format!(
                        "step {step_idx}: PaneruState JSON round-trip lost structure"
                    ));
                }
            }
        }

        settle_all(&mut harness);
        if let Err(err) = check_multi_display_invariants(&mut harness, &window_ids, 2) {
            return Some(format!("step {step_idx} ({action:?}): {err}"));
        }
    }

    // End-of-seed session save + JSON reload into a fresh two-display world.
    let saved = extract_paneru_state(harness.world());
    let json = match serde_json::to_string(&saved) {
        Ok(text) => text,
        Err(err) => return Some(format!("final session encode failed: {err}")),
    };
    let restored: crate::ecs::state::PaneruState = match serde_json::from_str(&json) {
        Ok(state) => state,
        Err(err) => return Some(format!("final session decode failed: {err}")),
    };
    let mut fresh = build_two_display_harness(Some(restored));
    settle_all(&mut fresh);
    if let Err(err) = check_multi_display_invariants(&mut fresh, &window_ids, 2) {
        return Some(format!("session restore violated invariant: {err}"));
    }

    None
}

#[test]
fn prop_ecs_multi_display_reconcile_refusal_and_restore_invariants() {
    for seed in prop_seeds(12) {
        let mut rng = SplitMix64::new(0x4D55_4C54_D150 ^ seed);
        let actions: Vec<MultiDisplayAction> = (0..14)
            .map(|_| match rng.usize(10) {
                0 => MultiDisplayAction::Focus(if rng.bool() {
                    Direction::East
                } else {
                    Direction::West
                }),
                1 => MultiDisplayAction::FocusDisplay(if rng.bool() {
                    Direction::East
                } else {
                    Direction::West
                }),
                2 | 3 => MultiDisplayAction::MoveToDisplay(if rng.bool() {
                    Direction::East
                } else {
                    Direction::West
                }),
                4 => MultiDisplayAction::Stack(if rng.bool() { Side::West } else { Side::East }),
                5 => MultiDisplayAction::Unstack(if rng.bool() { Side::West } else { Side::East }),
                6 => MultiDisplayAction::RescaleExternal {
                    wide: rng.bool(),
                    retina: rng.bool(),
                },
                7 => MultiDisplayAction::DisconnectAndReconnectExternal,
                8 => MultiDisplayAction::RefusedResize {
                    slot: rng.usize(4),
                    min_width: rng.bool().then(|| rng.range_i32(550, 750)),
                },
                _ => MultiDisplayAction::SessionJsonRoundTrip,
            })
            .collect();

        if run_multi_display_actions(&actions).is_some() {
            let (minimal, reason) = shrink_sequence(&actions, run_multi_display_actions);
            panic!(
                "multi-display invariant failed (seed={seed}): {reason}\nminimal actions: {minimal:?}"
            );
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "randomized constrained layout property test"
)]
#[test]
fn prop_layout_strip_constrained_minimums_and_maximums() {
    let mut world = World::new();
    let pool: Vec<Entity> = (0..8).map(|_| world.spawn_empty().id()).collect();

    for seed in prop_seeds(150) {
        let mut rng = SplitMix64::new(0x434F_4E53_5452 ^ seed);
        let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 0);
        let mut widths = HashMap::new();
        let mut heights = HashMap::new();
        let mut mins: HashMap<Entity, Option<i32>> = HashMap::new();
        let mut maxs: HashMap<Entity, Option<i32>> = HashMap::new();
        let mut top_bars: HashMap<Entity, i32> = HashMap::new();
        let mut width_limits: HashMap<Entity, WidthLimits> = HashMap::new();

        for &e in &pool {
            widths.insert(e, rng.range_i32(200, 900));
            heights.insert(e, rng.range_i32(80, 900));
            mins.insert(e, rng.bool().then(|| rng.range_i32(50, 500)));
            maxs.insert(
                e,
                match rng.usize(4) {
                    0 => Some(rng.range_i32(80, 700)),
                    1 => Some(rng.range_i32(-20, 0)),
                    _ => None,
                },
            );
            top_bars.insert(e, rng.range_i32(24, 80));
            let min_w = (rng.usize(4) == 0).then(|| rng.range_i32(150, 600));
            let max_w = (rng.usize(4) == 0).then(|| rng.range_i32(300, 900));
            width_limits.insert(
                e,
                WidthLimits {
                    min: min_w,
                    max: max_w.map(|m| min_w.map_or(m, |lo| m.max(lo))),
                },
            );
        }

        for _ in 0..30 {
            let i = rng.usize(pool.len());
            match rng.usize(6) {
                0 => strip.append(pool[i]),
                1 => strip.remove(pool[i]),
                2 => {
                    let _ = strip.stack_within_limit(
                        pool[i],
                        if rng.bool() { Side::West } else { Side::East },
                        4,
                    );
                }
                3 => {
                    let _ =
                        strip.unstack(pool[i], if rng.bool() { Side::West } else { Side::East });
                }
                4 => {
                    let _ = strip.toggle_tabbed_display(pool[i]);
                }
                _ => {
                    if strip.len() >= 2 {
                        let a = rng.usize(strip.len());
                        let b = rng.usize(strip.len());
                        strip.swap(a, b);
                    }
                }
            }
        }

        let viewport = Size::new(rng.range_i32(800, 1800), rng.range_i32(450, 1200));
        let frames = strip.relative_positions_with_minimums(
            viewport,
            &|e| Some(IRect::new(0, 0, widths[&e], heights[&e])),
            &|e| mins[&e],
            &|e| maxs[&e],
            &|e| top_bars[&e],
            &|e| width_limits[&e],
            &|_| false,
        );
        let all = strip.all_windows();
        assert_eq!(
            frames.len(),
            all.len(),
            "seed={seed}: constrained layout lost or duplicated windows"
        );
        let frame_map: HashMap<Entity, IRect> = frames.into_iter().collect();
        for column in strip.columns() {
            let col_entities: Vec<Entity> = column.window_iter().collect();
            let col_frames: Vec<(Entity, IRect)> =
                col_entities.iter().map(|&e| (e, frame_map[&e])).collect();
            let tabbed = col_entities.iter().any(|&e| strip.is_tabbed_display(e));
            let overlaps = col_frames
                .windows(2)
                .any(|pair| pair[0].1.max.y > pair[1].1.min.y);
            for (e, f) in col_frames {
                assert!(
                    f.width() > 0 && f.height() > 0,
                    "seed={seed}: non-positive constrained frame {f:?}"
                );
                if !tabbed
                    && !overlaps
                    && let Some(max_h) = maxs[&e].filter(|&m| m > 0)
                {
                    assert!(
                        f.height() <= max_h,
                        "seed={seed}: frame height {} exceeded max {max_h}",
                        f.height()
                    );
                }
            }
        }
    }
}

#[test]
fn prop_config_numeric_sanitization_and_preset_order() {
    let mut rng = SplitMix64::new(0x434F_4E46_0005 ^ prop_seed());
    let float_tokens = [
        "nan", "+nan", "-nan", "inf", "-inf", "0.0", "-1.0", "0.01", "0.25", "0.5", "0.75", "1.0",
        "1.5", "14.0", "999.0",
    ];
    let cases = 200 * usize::try_from(prop_multiplier()).unwrap_or(1);
    for case in 0..cases {
        let presets: Vec<&str> = (0..rng.usize(6))
            .map(|_| *rng.pick(&float_tokens))
            .collect();
        let stack_presets: Vec<&str> = (0..rng.usize(5))
            .map(|_| *rng.pick(&float_tokens))
            .collect();
        let toml = format!(
            "[options]\nanimation_speed = {}\nsliver_height = {}\nwindow_hidden_ratio = {}\nborder_opacity = {}\nborder_width = {}\nborder_radius = {}\ndim_inactive_windows = {}\ndim_inactive_color = \"#000000\"\npreset_column_widths = [{}]\npreset_stack_heights = [{}]\n[swipe]\nsensitivity = {}\ndeceleration = {}\n",
            rng.pick(&float_tokens),
            rng.pick(&float_tokens),
            rng.pick(&float_tokens),
            rng.pick(&float_tokens),
            rng.pick(&float_tokens),
            rng.pick(&float_tokens),
            rng.pick(&float_tokens),
            presets.join(", "),
            stack_presets.join(", "),
            rng.pick(&float_tokens),
            rng.pick(&float_tokens),
        );
        let cfg = Config::try_from(toml.as_str()).unwrap_or_else(|err| {
            panic!("case {case}: valid TOML 1.1 failed to parse: {err}\n{toml}")
        });
        assert!(cfg.animation_speed().is_finite() && cfg.animation_speed() > 0.0);
        let dur = crate::ecs::ease::duration(&cfg);
        assert!(dur.is_finite(), "case {case}: non-finite ease duration");
        if !cfg.has_animation_speed() {
            assert!(!crate::ecs::ease::animates(dur));
        }
        assert!((0.1..=2.0).contains(&cfg.swipe_sensitivity()));
        assert!((1.0..=10.0).contains(&cfg.swipe_deceleration()));
        assert!((0.1..=1.0).contains(&cfg.sliver_height()));
        assert!((0.0..=1.0).contains(&cfg.window_hidden_ratio()));
        assert!((0.0..=1.0).contains(&cfg.border_opacity()));
        assert!(cfg.border_width().is_finite() && cfg.border_width() >= 0.0);
        assert!((0.0..=1.0).contains(&cfg.dim_inactive_opacity()));

        for list in [cfg.preset_column_widths(), cfg.preset_stack_heights()] {
            for &v in &list {
                assert!(v.is_finite() && v > 0.0, "case {case}: invalid preset {v}");
            }
            for pair in list.windows(2) {
                assert!(
                    pair[0] < pair[1],
                    "case {case}: presets must be strictly sorted ascending: {list:?}"
                );
            }
        }
    }
}

#[test]
fn prop_focus_back_batch_supersession_and_stepping_invariants() {
    use crate::events::Event as PaneruEvent;

    // Regression + randomized check:
    // 1) Same-batch [FocusBack, FocusId(focused)] must restore cursor to focused
    //    and leave stepping empty so later clicks on the stepped-to window are recorded.
    // 2) Cross-frame FocusBack -> FocusId(focused) must clear stepping so a later
    //    genuine click on the intermediate window is not swallowed.
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(500));

    // Build history: w0 -> w1 -> w2 (focused = w2).
    for id in [0, 1, 2] {
        harness
            .world()
            .write_message::<PaneruEvent>(PaneruEvent::Command {
                command: Command::Window(Operation::FocusId(id)),
            });
        harness.advance(Duration::from_millis(100));
    }
    let e1 = find_window_entity(1, harness.world());
    let e2 = find_window_entity(2, harness.world());
    assert_focused!(harness.world(), 2);

    // Same-batch [FocusBack, FocusId(2)] must keep cursor on e2.
    harness
        .world()
        .write_message::<PaneruEvent>(PaneruEvent::Command {
            command: Command::Window(Operation::FocusBack),
        });
    harness
        .world()
        .write_message::<PaneruEvent>(PaneruEvent::Command {
            command: Command::Window(Operation::FocusId(2)),
        });
    harness.app.update();
    let current_visit = {
        let mut history = harness
            .world()
            .resource_mut::<crate::ecs::focus::FocusHistory>();
        let (entries, cursor) = history.visits_mut().entries();
        entries.get(cursor).copied()
    };
    assert_eq!(
        current_visit,
        Some(e2),
        "same-batch FocusId(focused) superseding FocusBack must keep cursor on e2"
    );

    // Cross-frame FocusBack (targets e1) superseded by FocusId(2) before e1
    // confirms must clear stepping so a later genuine click on e1 is recorded.
    harness
        .world()
        .write_message::<PaneruEvent>(PaneruEvent::Command {
            command: Command::Window(Operation::FocusBack),
        });
    harness.app.update();
    harness
        .world()
        .write_message::<PaneruEvent>(PaneruEvent::Command {
            command: Command::Window(Operation::FocusId(2)),
        });
    harness.app.update();

    harness.mock_state.focus_window(1);
    harness
        .world()
        .write_message::<PaneruEvent>(PaneruEvent::WindowFocused { window_id: 1 });
    harness.advance(Duration::from_millis(50));
    let current_visit = {
        let mut history = harness
            .world()
            .resource_mut::<crate::ecs::focus::FocusHistory>();
        let (entries, cursor) = history.visits_mut().entries();
        entries.get(cursor).copied()
    };
    assert_eq!(
        current_visit,
        Some(e1),
        "genuine click on e1 after FocusId superseded FocusBack must not be swallowed"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "sequential DropUndo and Pressed-without-drag property test"
)]
#[test]
fn prop_drag_drop_undo_and_pressed_without_drag_invariants() {
    use crate::ecs::drag::DropUndo;
    use crate::events::{DestroySource, Event as PaneruEvent};
    use objc2_core_foundation::CGPoint;

    let cg = |p: IVec2| CGPoint::new(f64::from(p.x), f64::from(p.y));
    let md = |point: IVec2, window_id: Option<i32>| PaneruEvent::MouseDown {
        point: cg(point),
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
        window_id,
        clicks: 1,
        hold: None,
    };
    let mdrag = |point: IVec2| PaneruEvent::MouseDragged {
        point: cg(point),
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
    };
    let mup = |point: IVec2| PaneruEvent::MouseUp {
        point: cg(point),
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
    };

    for seed in prop_seeds(10) {
        let mut rng = SplitMix64::new(0x4452_4F50_00D0 ^ seed);
        let mut harness = TestHarness::new().with_windows(3);
        harness.advance(Duration::from_millis(500));

        // Grab window 2's title bar and drop it into column 0 to arm DropUndo.
        let w0 = find_window_entity(0, harness.world());
        let w2 = find_window_entity(2, harness.world());
        let f0 = harness.world().get::<Window>(w0).unwrap().frame();
        let f2 = harness.world().get::<Window>(w2).unwrap().frame();
        let start = IVec2::new(f2.min.x + 80, f2.min.y + 12);
        let drop_pt = f0.center();

        harness.mock_state.set_left_button_down(true);
        harness.world().write_message(md(start, Some(2)));
        harness.advance(Duration::from_millis(16));
        let moved_pt = start + IVec2::new(-40, 0);
        harness.mock_state.update_window(2, |w| {
            w.frame = IRect::from_corners(f2.min + IVec2::new(-40, 0), f2.max + IVec2::new(-40, 0));
        });
        harness.world().write_message(mdrag(moved_pt));
        harness
            .world()
            .write_message(PaneruEvent::WindowMoved { window_id: 2 });
        harness.advance(Duration::from_millis(16));
        harness.world().write_message(mdrag(drop_pt));
        harness.advance(Duration::from_millis(16));
        harness.mock_state.set_left_button_down(false);
        harness.world().write_message(mup(drop_pt));
        harness.advance(Duration::from_millis(100));

        assert!(
            harness.world().resource::<DropUndo>().is_pending(),
            "seed={seed}: dropping window 2 onto column 0 must arm DropUndo"
        );

        // Perform a random non-drag click or layout-mutating command and verify DropUndo.
        match rng.usize(3) {
            0 => {
                // Title-bar click on window 1 without dragging must keep DropUndo armed.
                let w1 = find_window_entity(1, harness.world());
                let f1 = harness.world().get::<Window>(w1).unwrap().frame();
                let title = IVec2::new(f1.min.x + 80, f1.min.y + 12);
                harness.mock_state.set_left_button_down(true);
                harness.world().write_message(md(title, Some(1)));
                harness.advance(Duration::from_millis(16));
                harness.mock_state.set_left_button_down(false);
                harness.world().write_message(mup(title));
                harness.advance(Duration::from_millis(16));
                assert!(
                    harness.world().resource::<DropUndo>().is_pending(),
                    "seed={seed}: Pressed-without-drag must leave DropUndo armed"
                );
            }
            1 => {
                // Swap command mutates strip layout and must invalidate DropUndo.
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Swap(Direction::East)),
                });
                harness.advance(Duration::from_millis(50));
                assert!(
                    !harness.world().resource::<DropUndo>().is_pending(),
                    "seed={seed}: post-drop layout swap must clear DropUndo"
                );
            }
            _ => {
                // Mid-drag window close on a fresh press must return DragState::Idle.
                let w1 = find_window_entity(1, harness.world());
                let f1 = harness.world().get::<Window>(w1).unwrap().frame();
                let title = IVec2::new(f1.min.x + 80, f1.min.y + 12);
                harness.mock_state.set_left_button_down(true);
                harness.world().write_message(md(title, Some(1)));
                harness.advance(Duration::from_millis(16));
                harness.mock_state.os_vanish_window(1);
                harness.world().write_message(PaneruEvent::WindowDestroyed {
                    window_id: 1,
                    source: DestroySource::SpaceNotification,
                });
                harness.advance(Duration::from_millis(50));
                assert_eq!(
                    *harness.world().resource::<DragState>(),
                    DragState::Idle,
                    "seed={seed}: destroying pressed window must return DragState::Idle"
                );
            }
        }
    }
}

// ============================================================================
// Tier 2: Stateful randomized CoverMorph invariants (mirrors CoverMorph.tla)
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct MorphAskMeta {
    window: crate::platform::WinID,
    size: IVec2,
    generation: u32,
    title_epoch: u64,
    from_morph: bool,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "recording cover screen tracks orthogonal per-frame and access flags"
)]
#[derive(Default)]
struct MorphScreenState {
    cover_shown: bool,
    cover_is_slide: bool,
    reject_next_replace: bool,
    sim_morph_share: Option<f64>,
    morph_share_read_this_frame: Option<f64>,
    last_morph_share: Option<f64>,
    morph_started_this_frame: bool,
    morph_elapsed_counted: f64,
    morph_length: f64,
    access_disallowed_before_layout: bool,
    refused_latched: bool,
    current_title_epoch: HashMap<crate::platform::WinID, u64>,
    /// Title epoch of each window when the current cover was shown.
    scene_title_epoch: HashMap<crate::platform::WinID, u64>,
    /// Latest cover scene frames shown when the cover went up (`Stage::Waiting` baseline).
    scene_frames: HashMap<crate::platform::WinID, IRect>,
    /// Active morph `(from, to)` per window from the latest `CoverScreen::morph`.
    active_frames: HashMap<crate::platform::WinID, (IRect, IRect)>,
    /// Installed picture size per window on the current cover (tracks morph `pictured`).
    cover_pictured: HashMap<crate::platform::WinID, IVec2>,
    /// Latest unanswered live ask per window: `(generation, size, is_morph_ask)`.
    latest_live_ask: HashMap<crate::platform::WinID, (u32, IVec2, bool)>,
    all_asks: Vec<(crate::ecs::strip_cover::CoverSubject, u32)>,
    window_asks: Vec<MorphAskMeta>,
    asks_by_gen: HashMap<u32, MorphAskMeta>,
    /// Metadata attached to synthetic `Photo` digests delivered via `Event::CoverPhoto`.
    photo_meta: HashMap<u64, MorphAskMeta>,
    morph_history: Vec<Vec<(crate::platform::WinID, IRect, IRect)>>,
    opened: Vec<crate::platform::WinID>,
    replaced: Vec<(crate::platform::WinID, IVec2, u32)>,
    retried_replaces: usize,
    headed: Vec<(crate::platform::WinID, IVec2)>,
    violation: Option<String>,
}

impl MorphScreenState {
    fn note_violation(&mut self, msg: String) {
        if self.violation.is_none() {
            self.violation = Some(msg);
        }
    }
}

type MorphScreenLog = std::rc::Rc<std::cell::RefCell<MorphScreenState>>;

struct PropMorphScreen(MorphScreenLog);

fn morph_presented_size(from: IRect, to: IRect, share: f64) -> (f64, f64) {
    let w = f64::from(from.width()) + f64::from(to.width() - from.width()) * share;
    let h = f64::from(from.height()) + f64::from(to.height() - from.height()) * share;
    (w, h)
}

fn morph_sizes_close(a: IVec2, b: IVec2) -> bool {
    (a - b).abs().max_element() <= 2
}

impl crate::ecs::strip_cover::CoverScreen for PropMorphScreen {
    fn may_photograph(&self) -> bool {
        true
    }

    fn photograph_window(
        &mut self,
        window: crate::platform::WinID,
        size: IVec2,
        _display: objc2_core_graphics::CGDirectDisplayID,
        generation: u32,
    ) {
        let mut state = self.0.borrow_mut();
        if state.refused_latched && state.violation.is_none() {
            state.violation = Some(format!(
                "NoUnveilWithoutAccess: photograph_window({window}, gen={generation}) started while refused"
            ));
        }
        let title_epoch = state.current_title_epoch.get(&window).copied().unwrap_or(0);
        let from_morph = state.cover_shown;
        let retitled_under_cover = state
            .scene_title_epoch
            .get(&window)
            .is_some_and(|&shown_epoch| title_epoch > shown_epoch);
        let outgrew_cover = state
            .cover_pictured
            .get(&window)
            .is_some_and(|&pictured| size.x > pictured.x || size.y > pictured.y);
        let is_morph_ask =
            state.cover_shown && !state.cover_is_slide && (retitled_under_cover || outgrew_cover);
        let meta = MorphAskMeta {
            window,
            size,
            generation,
            title_epoch,
            from_morph,
        };
        state.all_asks.push((
            crate::ecs::strip_cover::CoverSubject::Window(window),
            generation,
        ));
        state.window_asks.push(meta);
        state.asks_by_gen.insert(generation, meta);
        state
            .latest_live_ask
            .insert(window, (generation, size, is_morph_ask));
    }

    fn photograph_desktop(
        &mut self,
        display: objc2_core_graphics::CGDirectDisplayID,
        _excluding: &[crate::platform::WinID],
        generation: u32,
    ) {
        self.0.borrow_mut().all_asks.push((
            crate::ecs::strip_cover::CoverSubject::Desktop(display),
            generation,
        ));
    }

    fn show(&mut self, scene: &crate::ecs::strip_cover::CoverScene) {
        let mut state = self.0.borrow_mut();
        let state = &mut *state;
        state.cover_shown = true;
        state.cover_is_slide = false;
        state.scene_frames.clear();
        state.scene_title_epoch.clear();
        state.cover_pictured.clear();
        for &(id, frame, _) in &scene.pictures {
            let global = IRect::from_corners(frame.min + scene.strip, frame.max + scene.strip);
            state.scene_frames.insert(id, global);
            state.cover_pictured.insert(id, frame.size());
            let epoch = state.current_title_epoch.get(&id).copied().unwrap_or(0);
            state.scene_title_epoch.insert(id, epoch);
        }
        state.active_frames.clear();
        state.latest_live_ask.retain(|id, &mut (_, ask_size, _)| {
            state
                .scene_frames
                .get(id)
                .is_some_and(|frame| morph_sizes_close(ask_size, frame.size()))
        });
        state.morph_elapsed_counted = 0.0;
        state.morph_length = 0.0;
        state.morph_started_this_frame = false;
        state.morph_share_read_this_frame = None;
        state.last_morph_share = None;
    }

    fn slide(
        &mut self,
        _display: objc2_core_graphics::CGDirectDisplayID,
        _path: &[f64],
        _step: f64,
    ) {
        self.0.borrow_mut().cover_is_slide = true;
    }

    fn place(&mut self, _display: objc2_core_graphics::CGDirectDisplayID, _x: f64) {
        self.0.borrow_mut().cover_is_slide = true;
    }

    fn morph(
        &mut self,
        _display: objc2_core_graphics::CGDirectDisplayID,
        frames: &[(crate::platform::WinID, IRect, IRect)],
        shares: &[f64],
        step: f64,
    ) {
        let mut state = self.0.borrow_mut();
        state.cover_is_slide = false;
        if shares.last() != Some(&1.0) && state.violation.is_none() {
            state.violation = Some(format!("morph shares did not end at 1.0: {shares:?}"));
        }
        let is_first_morph = state.active_frames.is_empty();
        state.active_frames.clear();
        for &(id, from, to) in frames {
            if state
                .latest_live_ask
                .get(&id)
                .is_some_and(|&(_, ask_size, is_morph_ask)| {
                    !morph_sizes_close(ask_size, to.size())
                        || (is_first_morph && !is_morph_ask && from.size() != to.size())
                })
            {
                state.latest_live_ask.remove(&id);
            }
            state.active_frames.insert(id, (from, to));
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "keyframe count fits comfortably inside f64"
        )]
        {
            state.morph_length = step * shares.len().saturating_sub(1) as f64;
        }
        state.morph_elapsed_counted = 0.0;
        state.morph_started_this_frame = true;
        state.morph_share_read_this_frame = None;
        state.last_morph_share = Some(0.0);
        state.morph_history.push(frames.to_vec());
    }

    fn replace_picture(
        &mut self,
        _display: objc2_core_graphics::CGDirectDisplayID,
        window: crate::platform::WinID,
        size: IVec2,
        photo: &crate::ecs::slice_photos::Photo,
    ) -> bool {
        let mut state = self.0.borrow_mut();

        // Invariant: NoUnveilWithoutAccess
        if state.refused_latched || state.access_disallowed_before_layout {
            state.note_violation(format!(
                "NoUnveilWithoutAccess: replace_picture({window}, {size:?}) called while access disallowed/refused"
            ));
        }

        // Invariant: StaleAskNeverInstalls (generation, title_epoch, and target size must match)
        let current_epoch = state.current_title_epoch.get(&window).copied().unwrap_or(0);
        if let Some(&meta) = state.photo_meta.get(&photo.digest.0) {
            if meta.window != window {
                state.note_violation(format!(
                    "StaleAskNeverInstalls: photo for window {} installed into window {window}",
                    meta.window
                ));
            }
            if meta.title_epoch < current_epoch {
                state.note_violation(format!(
                    "StaleAskNeverInstalls: pre-retitle photo (epoch {} < {current_epoch}) installed for window {window}",
                    meta.title_epoch
                ));
            }
            if !morph_sizes_close(meta.size, size) {
                state.note_violation(format!(
                    "StaleAskNeverInstalls: photo asked at {:?} installed at mismatched size {size:?} for window {window}",
                    meta.size
                ));
            }
            if let Some(&(latest_gen, latest_size, _)) = state.latest_live_ask.get(&window) {
                if meta.generation != latest_gen || !morph_sizes_close(latest_size, size) {
                    state.note_violation(format!(
                        "StaleAskNeverInstalls: stale generation {} (latest {latest_gen}) installed for window {window}",
                        meta.generation
                    ));
                }
            } else {
                state.note_violation(format!(
                    "StaleAskNeverInstalls: generation {} installed for window {window} with no active ask",
                    meta.generation
                ));
            }
        }

        // Invariant: NeverUnveilWiderThanPresented and WaitingPicturesRest
        if let Some(&(from, to)) = state.active_frames.get(&window) {
            if to.size() != size {
                state.note_violation(format!(
                    "StaleAskNeverInstalls: replace_picture size {size:?} != active morph target {:?} for window {window}",
                    to.size()
                ));
            }
            let presented = if state.morph_started_this_frame {
                Some((f64::from(from.width()), f64::from(from.height())))
            } else if let Some(share) = state.morph_share_read_this_frame.or(state.last_morph_share)
                && state.morph_elapsed_counted < state.morph_length + 0.45
            {
                Some(morph_presented_size(from, to, share))
            } else {
                None
            };
            if let Some((shown_w, shown_h)) = presented
                && (shown_w > f64::from(size.x) + 0.5 || shown_h > f64::from(size.y) + 0.5)
            {
                state.note_violation(format!(
                    "NeverUnveilWiderThanPresented: unveiled {size:?} while presented size is {shown_w:.1}x{shown_h:.1} (from={from:?}, to={to:?}) for window {window}"
                ));
            }
        } else if let Some(&rest) = state.scene_frames.get(&window) {
            if !state.cover_is_slide {
                state.note_violation(format!(
                    "WaitingPicturesRest: replace_picture({window}, {size:?}) called while morph is in Stage::Waiting"
                ));
            } else if !morph_sizes_close(rest.size(), size) {
                state.note_violation(format!(
                    "StaleAskNeverInstalls: replace_picture size {size:?} != slide frame {:?} for window {window}",
                    rest.size()
                ));
            }
        }

        if state.reject_next_replace {
            state.reject_next_replace = false;
            state.retried_replaces += 1;
            return false;
        }
        let generation = state
            .photo_meta
            .get(&photo.digest.0)
            .map_or(0, |meta| meta.generation);
        if state
            .latest_live_ask
            .get(&window)
            .is_some_and(|&(latest_gen, ..)| latest_gen == generation)
        {
            state.latest_live_ask.remove(&window);
        }
        state.cover_pictured.insert(window, size);
        state.scene_title_epoch.insert(window, current_epoch);
        state.replaced.push((window, size, generation));
        true
    }

    fn open(
        &mut self,
        _display: objc2_core_graphics::CGDirectDisplayID,
        window: crate::platform::WinID,
    ) {
        self.0.borrow_mut().opened.push(window);
    }

    fn head_picture(
        &mut self,
        _display: objc2_core_graphics::CGDirectDisplayID,
        window: crate::platform::WinID,
        size: IVec2,
        photo: &crate::ecs::slice_photos::Photo,
    ) -> bool {
        let mut state = self.0.borrow_mut();
        let current_epoch = state.current_title_epoch.get(&window).copied().unwrap_or(0);
        if let Some(&meta) = state.photo_meta.get(&photo.digest.0)
            && meta.title_epoch < current_epoch
            && state.violation.is_none()
        {
            state.violation = Some(format!(
                "StaleAskNeverInstalls: head_picture installed pre-retitle photo (epoch {} < {current_epoch}) for window {window}",
                meta.title_epoch
            ));
        }
        state.headed.push((window, size));
        true
    }

    fn morph_share(&self, _display: objc2_core_graphics::CGDirectDisplayID) -> Option<f64> {
        let mut state = self.0.borrow_mut();
        let share = state.sim_morph_share;
        state.morph_share_read_this_frame = share;
        state.last_morph_share = share;
        share
    }

    fn showing(&self, _display: objc2_core_graphics::CGDirectDisplayID) -> Option<f64> {
        None
    }

    fn shown(&self) -> Vec<objc2_core_graphics::CGDirectDisplayID> {
        if self.0.borrow().cover_shown {
            vec![TEST_DISPLAY_ID]
        } else {
            Vec::new()
        }
    }

    fn hide(&mut self, _display: objc2_core_graphics::CGDirectDisplayID) {
        let mut state = self.0.borrow_mut();
        state.cover_shown = false;
        state.cover_is_slide = false;
        state.active_frames.clear();
        state.scene_frames.clear();
        state.scene_title_epoch.clear();
        state.cover_pictured.clear();
        state
            .latest_live_ask
            .retain(|_, &mut (_, _, is_morph_ask)| !is_morph_ask);
        state.morph_elapsed_counted = 0.0;
        state.morph_length = 0.0;
        state.morph_started_this_frame = false;
        state.morph_share_read_this_frame = None;
        state.last_morph_share = None;
    }

    fn forget(&mut self, _window: Option<crate::platform::WinID>) {}
}

fn prop_morph_pixel() -> crate::ecs::slice_photos::Picture {
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGImageAlphaInfo,
    };
    let space = CGColorSpace::new_device_rgb();
    // SAFETY: passing null asks Core Graphics to allocate a 1x1 RGBA bitmap buffer.
    let context = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            1,
            1,
            8,
            4,
            space.as_deref(),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
    .expect("1x1 CGContext for cover photo test");
    CGBitmapContextCreateImage(Some(&context))
        .expect("1x1 CGImage for cover photo test")
        .into()
}

fn prop_cover_morph_config() -> Config {
    (
        MainOptions {
            slide_window_pictures: Some(true),
            animation_speed: Some(14.0),
            preset_column_widths: vec![0.5, 0.75, 1.0],
            auto_center: Some(crate::config::AutoCenter::Off),
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into()
}

fn has_any_cover_component(world: &mut World) -> (bool, bool) {
    let morph = world
        .query::<&crate::ecs::strip_cover::CoverMorph>()
        .iter(world)
        .next()
        .is_some();
    let slide = world
        .query::<&crate::ecs::strip_cover::CoverSlide>()
        .iter(world)
        .next()
        .is_some();
    let swipe = world
        .query::<&crate::ecs::strip_cover::CoverSwipe>()
        .iter(world)
        .next()
        .is_some();
    (morph, morph || slide || swipe)
}

fn advance_morph_frame(
    harness: &mut TestHarness,
    log: &MorphScreenLog,
    dt: Duration,
) -> Result<(), String> {
    const SINGLE_FRAME: Duration = Duration::from_millis(20);
    let frames = dt.as_millis().div_ceil(SINGLE_FRAME.as_millis()).max(1);
    for _ in 0..frames {
        let disallowed_before = !harness
            .world()
            .resource::<crate::ecs::strip_cover::CoverPhotos>()
            .allows();
        {
            let mut state = log.borrow_mut();
            state.morph_started_this_frame = false;
            state.morph_share_read_this_frame = None;
            state.access_disallowed_before_layout = disallowed_before;
        }
        harness.advance(SINGLE_FRAME);
        let step_secs = SINGLE_FRAME.as_secs_f64();
        {
            let mut state = log.borrow_mut();
            if !state.morph_started_this_frame && !state.active_frames.is_empty() {
                state.morph_elapsed_counted += step_secs;
            }
        }
        if let Some(err) = log.borrow().violation.clone() {
            return Err(err);
        }
        let (_, has_any_cover) = has_any_cover_component(harness.world());
        let cover_shown = log.borrow().cover_shown;
        if cover_shown != has_any_cover {
            return Err(format!(
                "CoverOverlayMatchesStage: cover_shown={cover_shown} != has_any_cover={has_any_cover}"
            ));
        }
    }
    Ok(())
}

fn prime_cover_photos(harness: &mut TestHarness, log: &MorphScreenLog) -> Result<(), String> {
    use crate::ecs::slice_photos::{Digest, Photo};
    use crate::ecs::strip_cover::CoverSubject;
    use crate::events::Event as PaneruEvent;

    let mut answered = 0;
    for _ in 0..30 {
        advance_morph_frame(harness, log, Duration::from_millis(20))?;
        let asks = log.borrow().all_asks.clone();
        for &(subject, generation) in asks.iter().skip(answered) {
            let token = u64::from(generation);
            if let CoverSubject::Window(_) = subject {
                let meta = log.borrow().asks_by_gen.get(&generation).copied();
                if let Some(meta) = meta {
                    log.borrow_mut().photo_meta.insert(token, meta);
                }
            }
            harness.world().write_message(PaneruEvent::CoverPhoto {
                subject,
                generation,
                result: Ok(Photo {
                    digest: Digest(token),
                    image: prop_morph_pixel(),
                    edge_color: None,
                }),
                excluded: None,
            });
        }
        answered = asks.len();
    }
    log.borrow_mut().latest_live_ask.clear();
    Ok(())
}

#[derive(Clone, Debug)]
enum CoverPhotoDelivery {
    LatestOk,
    StaleOk,
    Blank,
    Failed,
    RefusedCurrent,
}

#[derive(Clone, Debug)]
enum CoverMorphAction {
    Resize(ResizeDirection),
    Maximize,
    Focus(Direction),
    Advance {
        dt_ms: u64,
        morph_share_pct: Option<u8>,
    },
    DeliverPhoto(CoverPhotoDelivery),
    TitleChanged(usize),
    ToggleShowLate {
        slot: usize,
        late: bool,
    },
    RejectNextReplace,
    DespawnWindow(usize),
    SameFrameReplyAndTurn(ResizeDirection),
    SameFrameReplyAndRetitle,
    ReloadConfig,
}

#[derive(Default)]
struct CoverMorphStats {
    morphs_started: usize,
    unveils: usize,
    retried_replaces: usize,
    stale_deliveries: usize,
    refusals: usize,
    despawns: usize,
    retitles: usize,
    same_frame_bursts: usize,
}

#[expect(
    clippy::too_many_lines,
    reason = "stateful randomized CoverMorph driver kept cohesive in one function"
)]
fn run_cover_morph_actions(
    actions: &[CoverMorphAction],
    stats: Option<&mut CoverMorphStats>,
) -> Option<String> {
    use crate::ecs::slice_photos::{Digest, Photo, PhotoError};
    use crate::ecs::strip_cover::{CoverScreenHandle, CoverSubject};
    use crate::events::{DestroySource, Event as PaneruEvent};

    let log = MorphScreenLog::default();
    let mut harness = TestHarness::new().with_config(prop_cover_morph_config());
    for id in 0..3 {
        harness = harness.with_window(id, |window| {
            window.frame.max.x = window.frame.min.x + 512;
        });
    }
    harness
        .world()
        .insert_non_send(CoverScreenHandle(Box::new(PropMorphScreen(log.clone()))));
    harness.run(vec![
        PaneruEvent::MenuOpened { window_id: 0 },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
    ]);
    harness.advance(Duration::from_secs(2));
    if let Err(err) = prime_cover_photos(&mut harness, &log) {
        return Some(format!("setup prime_cover_photos failed: {err}"));
    }

    let mut live_ids: Vec<i32> = vec![0, 1, 2];
    let mut late_ids: HashSet<i32> = HashSet::new();
    let mut delivered_gens: HashSet<u32> = HashSet::new();
    let mut next_token: u64 = 10_000;
    let mut config_epoch_gen: u32 = 0;
    let initial_morphs = log.borrow().morph_history.len();
    let initial_replaced = log.borrow().replaced.len();
    let mut stale_deliveries = 0_usize;
    let mut refusals = 0_usize;
    let mut despawns = 0_usize;
    let mut retitles = 0_usize;
    let mut same_frame_bursts = 0_usize;

    for (step_idx, action) in actions.iter().enumerate() {
        match action {
            CoverMorphAction::Resize(dir) => {
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Resize(*dir)),
                });
                if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                {
                    return Some(format!("step {step_idx} ({action:?}): {err}"));
                }
            }
            CoverMorphAction::Maximize => {
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Maximize),
                });
                if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                {
                    return Some(format!("step {step_idx} ({action:?}): {err}"));
                }
            }
            CoverMorphAction::Focus(dir) => {
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Focus(dir.clone())),
                });
                if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                {
                    return Some(format!("step {step_idx} ({action:?}): {err}"));
                }
            }
            CoverMorphAction::Advance {
                dt_ms,
                morph_share_pct,
            } => {
                log.borrow_mut().sim_morph_share =
                    morph_share_pct.map(|pct| f64::from(pct) / 100.0);
                if let Err(err) =
                    advance_morph_frame(&mut harness, &log, Duration::from_millis(*dt_ms))
                {
                    return Some(format!("step {step_idx} ({action:?}): {err}"));
                }
            }
            CoverMorphAction::DeliverPhoto(kind) => {
                let candidate = {
                    let screen = log.borrow();
                    match kind {
                        CoverPhotoDelivery::LatestOk => screen
                            .window_asks
                            .iter()
                            .rev()
                            .find(|ask| {
                                !delivered_gens.contains(&ask.generation)
                                    && screen
                                        .latest_live_ask
                                        .get(&ask.window)
                                        .is_some_and(|&(latest, ..)| latest == ask.generation)
                            })
                            .or_else(|| {
                                screen.window_asks.iter().rev().find(|ask| {
                                    ask.from_morph && !delivered_gens.contains(&ask.generation)
                                })
                            })
                            .copied(),
                        CoverPhotoDelivery::StaleOk => screen
                            .window_asks
                            .iter()
                            .find(|ask| {
                                !delivered_gens.contains(&ask.generation)
                                    && screen
                                        .latest_live_ask
                                        .get(&ask.window)
                                        .is_none_or(|&(latest, ..)| latest != ask.generation)
                            })
                            .or_else(|| screen.window_asks.iter().find(|ask| ask.from_morph))
                            .copied(),
                        CoverPhotoDelivery::Blank | CoverPhotoDelivery::Failed => screen
                            .window_asks
                            .iter()
                            .rev()
                            .find(|ask| !delivered_gens.contains(&ask.generation))
                            .copied(),
                        CoverPhotoDelivery::RefusedCurrent => screen
                            .window_asks
                            .iter()
                            .rev()
                            .find(|ask| {
                                ask.from_morph
                                    && ask.generation > config_epoch_gen
                                    && !delivered_gens.contains(&ask.generation)
                            })
                            .copied(),
                    }
                };
                if let Some(ask) = candidate {
                    delivered_gens.insert(ask.generation);
                    let result = match kind {
                        CoverPhotoDelivery::LatestOk | CoverPhotoDelivery::StaleOk => {
                            if matches!(kind, CoverPhotoDelivery::StaleOk) {
                                stale_deliveries += 1;
                            }
                            next_token += 1;
                            log.borrow_mut().photo_meta.insert(next_token, ask);
                            Ok(Photo {
                                digest: Digest(next_token),
                                image: prop_morph_pixel(),
                                edge_color: None,
                            })
                        }
                        CoverPhotoDelivery::Blank => {
                            let mut screen = log.borrow_mut();
                            if screen
                                .latest_live_ask
                                .get(&ask.window)
                                .is_some_and(|&(latest, ..)| latest == ask.generation)
                            {
                                screen.latest_live_ask.remove(&ask.window);
                            }
                            Err(PhotoError::Blank)
                        }
                        CoverPhotoDelivery::Failed => {
                            let mut screen = log.borrow_mut();
                            if screen
                                .latest_live_ask
                                .get(&ask.window)
                                .is_some_and(|&(latest, ..)| latest == ask.generation)
                            {
                                screen.latest_live_ask.remove(&ask.window);
                            }
                            Err(PhotoError::Failed)
                        }
                        CoverPhotoDelivery::RefusedCurrent => {
                            refusals += 1;
                            let mut screen = log.borrow_mut();
                            screen.refused_latched = true;
                            screen.latest_live_ask.clear();
                            Err(PhotoError::Refused)
                        }
                    };
                    harness.world().write_message(PaneruEvent::CoverPhoto {
                        subject: CoverSubject::Window(ask.window),
                        generation: ask.generation,
                        result,
                        excluded: None,
                    });
                    if let Err(err) =
                        advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                    {
                        return Some(format!("step {step_idx} ({action:?}): {err}"));
                    }
                }
            }
            CoverMorphAction::TitleChanged(slot) => {
                if !live_ids.is_empty() {
                    let window_id = live_ids[*slot % live_ids.len()];
                    retitles += 1;
                    {
                        let mut screen = log.borrow_mut();
                        *screen.current_title_epoch.entry(window_id).or_insert(0) += 1;
                        screen.latest_live_ask.remove(&window_id);
                    }
                    harness
                        .world()
                        .write_message(PaneruEvent::WindowTitleChanged { window_id });
                    if let Err(err) =
                        advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                    {
                        return Some(format!("step {step_idx} ({action:?}): {err}"));
                    }
                }
            }
            CoverMorphAction::ToggleShowLate { slot, late } => {
                if !live_ids.is_empty() {
                    let id = live_ids[*slot % live_ids.len()];
                    if *late {
                        if late_ids.insert(id) {
                            harness.mock_state.show_late(id);
                        }
                    } else if late_ids.remove(&id) {
                        harness.mock_state.show_now(id);
                    }
                }
            }
            CoverMorphAction::RejectNextReplace => {
                log.borrow_mut().reject_next_replace = true;
            }
            CoverMorphAction::DespawnWindow(slot) => {
                if live_ids.len() > 1 {
                    let idx = *slot % live_ids.len();
                    let victim = live_ids.remove(idx);
                    if late_ids.remove(&victim) {
                        harness.mock_state.show_now(victim);
                    }
                    despawns += 1;
                    harness.mock_state.os_vanish_window(victim);
                    harness.world().write_message(PaneruEvent::WindowDestroyed {
                        window_id: victim,
                        source: DestroySource::SpaceNotification,
                    });
                    if let Err(err) =
                        advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                    {
                        return Some(format!("step {step_idx} ({action:?}): {err}"));
                    }
                }
            }
            CoverMorphAction::SameFrameReplyAndTurn(dir) => {
                let candidate = log
                    .borrow()
                    .window_asks
                    .iter()
                    .rev()
                    .find(|ask| ask.from_morph && !delivered_gens.contains(&ask.generation))
                    .copied();
                if let Some(ask) = candidate {
                    same_frame_bursts += 1;
                    delivered_gens.insert(ask.generation);
                    next_token += 1;
                    log.borrow_mut().photo_meta.insert(next_token, ask);
                    harness.world().write_message(PaneruEvent::CoverPhoto {
                        subject: CoverSubject::Window(ask.window),
                        generation: ask.generation,
                        result: Ok(Photo {
                            digest: Digest(next_token),
                            image: prop_morph_pixel(),
                            edge_color: None,
                        }),
                        excluded: None,
                    });
                    harness.world().write_message(PaneruEvent::Command {
                        command: Command::Window(Operation::Resize(*dir)),
                    });
                    if let Err(err) =
                        advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                    {
                        return Some(format!("step {step_idx} ({action:?}): {err}"));
                    }
                }
            }
            CoverMorphAction::SameFrameReplyAndRetitle => {
                let candidate = log
                    .borrow()
                    .window_asks
                    .iter()
                    .rev()
                    .find(|ask| ask.from_morph && !delivered_gens.contains(&ask.generation))
                    .copied();
                if let Some(ask) = candidate {
                    same_frame_bursts += 1;
                    retitles += 1;
                    delivered_gens.insert(ask.generation);
                    next_token += 1;
                    {
                        let mut screen = log.borrow_mut();
                        screen.photo_meta.insert(next_token, ask);
                        *screen.current_title_epoch.entry(ask.window).or_insert(0) += 1;
                        screen.latest_live_ask.remove(&ask.window);
                    }
                    harness.world().write_message(PaneruEvent::CoverPhoto {
                        subject: CoverSubject::Window(ask.window),
                        generation: ask.generation,
                        result: Ok(Photo {
                            digest: Digest(next_token),
                            image: prop_morph_pixel(),
                            edge_color: None,
                        }),
                        excluded: None,
                    });
                    harness
                        .world()
                        .write_message(PaneruEvent::WindowTitleChanged {
                            window_id: ask.window,
                        });
                    if let Err(err) =
                        advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                    {
                        return Some(format!("step {step_idx} ({action:?}): {err}"));
                    }
                }
            }
            CoverMorphAction::ReloadConfig => {
                config_epoch_gen = log
                    .borrow()
                    .all_asks
                    .iter()
                    .map(|&(_, g)| g)
                    .max()
                    .unwrap_or(config_epoch_gen);
                log.borrow_mut().refused_latched = false;
                harness.world().resource_mut::<Config>().set_changed();
                if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                {
                    return Some(format!("step {step_idx} ({action:?}): {err}"));
                }
            }
        }
    }

    // Liveness check (`CoverEventuallyDrops`): even if `show_late` stays active and
    // `morph_share` stalls below 1.0, bounded frame advancement must drop the cover
    // and leave no wedged `CoverMorph` hiding live windows.
    for _ in 0..160 {
        if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20)) {
            return Some(format!("drain phase: {err}"));
        }
        let (_, has_any_cover) = has_any_cover_component(harness.world());
        if !has_any_cover && !log.borrow().cover_shown {
            break;
        }
    }
    let (has_morph, has_any_cover) = has_any_cover_component(harness.world());
    if has_morph || has_any_cover || log.borrow().cover_shown {
        return Some(format!(
            "CoverEventuallyDrops: cover wedged after 3.2s drain (has_morph={has_morph}, has_any_cover={has_any_cover}, cover_shown={})",
            log.borrow().cover_shown
        ));
    }

    if let Some(out) = stats {
        out.morphs_started += log
            .borrow()
            .morph_history
            .len()
            .saturating_sub(initial_morphs);
        out.unveils += log.borrow().replaced.len().saturating_sub(initial_replaced);
        out.retried_replaces += log.borrow().retried_replaces;
        out.stale_deliveries += stale_deliveries;
        out.refusals += refusals;
        out.despawns += despawns;
        out.retitles += retitles;
        out.same_frame_bursts += same_frame_bursts;
    }
    None
}

#[test]
fn prop_cover_morph_lifecycle_unveil_and_stale_generation_invariants() {
    let mut stats = CoverMorphStats::default();
    for seed in prop_seeds(20) {
        let mut rng = SplitMix64::new(0x434F_5645_5201 ^ seed);
        let actions: Vec<CoverMorphAction> = (0..28)
            .map(|step| match rng.usize(16) {
                0..=3 => CoverMorphAction::Resize(if rng.bool() {
                    ResizeDirection::Grow
                } else {
                    ResizeDirection::Shrink
                }),
                4 => CoverMorphAction::Maximize,
                5 => CoverMorphAction::Focus(if rng.bool() {
                    Direction::East
                } else {
                    Direction::West
                }),
                6..=8 => {
                    let share = match rng.usize(6) {
                        0 => Some(25),
                        1 => Some(50),
                        2 => Some(85),
                        3 => Some(95),
                        4 => Some(100),
                        _ => None,
                    };
                    CoverMorphAction::Advance {
                        dt_ms: *[16, 20, 40, 80].get(rng.usize(4)).unwrap(),
                        morph_share_pct: share,
                    }
                }
                9 | 10 => CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
                11 => CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::StaleOk),
                12 => CoverMorphAction::TitleChanged(rng.usize(3)),
                13 => CoverMorphAction::ToggleShowLate {
                    slot: rng.usize(3),
                    late: rng.bool(),
                },
                14 => match rng.usize(6) {
                    0 => CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::Blank),
                    1 => CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::Failed),
                    2 => CoverMorphAction::RejectNextReplace,
                    3 => CoverMorphAction::SameFrameReplyAndTurn(if rng.bool() {
                        ResizeDirection::Shrink
                    } else {
                        ResizeDirection::Grow
                    }),
                    4 => CoverMorphAction::SameFrameReplyAndRetitle,
                    _ if step >= 10 => {
                        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::RefusedCurrent)
                    }
                    _ => CoverMorphAction::ReloadConfig,
                },
                _ => {
                    if step >= 18 && rng.usize(3) == 0 {
                        CoverMorphAction::DespawnWindow(rng.usize(3))
                    } else if rng.bool() {
                        CoverMorphAction::ReloadConfig
                    } else {
                        CoverMorphAction::Resize(ResizeDirection::Grow)
                    }
                }
            })
            .collect();

        if run_cover_morph_actions(&actions, Some(&mut stats)).is_some() {
            let (minimal, reason) =
                shrink_sequence(&actions, |seq| run_cover_morph_actions(seq, None));
            panic!(
                "CoverMorph invariant failed (seed={seed}): {reason}\nminimal actions: {minimal:?}"
            );
        }
    }

    assert!(
        stats.morphs_started > 0 && stats.unveils > 0 && stats.stale_deliveries > 0,
        "CoverMorph property suite must exercise morphs ({}), unveils ({}), and stale deliveries ({})",
        stats.morphs_started,
        stats.unveils,
        stats.stale_deliveries
    );
    assert!(
        stats.retitles > 0
            && stats.despawns > 0
            && stats.refusals > 0
            && stats.same_frame_bursts > 0
            && stats.retried_replaces > 0,
        "CoverMorph property suite must exercise retitles ({}), despawns ({}), refusals ({}), same-frame bursts ({}), and retried replaces ({})",
        stats.retitles,
        stats.despawns,
        stats.refusals,
        stats.same_frame_bursts,
        stats.retried_replaces
    );
}

/// Regression for miri#808 (nightly seed 1900156): a valid pre-morph
/// background retitle capture for an unchanged neighbor window arriving during
/// a morph must be allowed to update the cover cleanly without tripping
/// `StaleAskNeverInstalls`.
#[test]
fn cover_morph_allows_valid_pre_morph_retitle_background_photo_for_unchanged_neighbor() {
    let actions = [
        CoverMorphAction::TitleChanged(1),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::StaleOk),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::StaleOk),
        CoverMorphAction::Resize(ResizeDirection::Grow),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::StaleOk),
    ];
    let mut stats = CoverMorphStats::default();
    if let Some(reason) = run_cover_morph_actions(&actions, Some(&mut stats)) {
        panic!("CoverMorph pre-morph background photo regression failed: {reason}");
    }
    assert!(
        stats.unveils > 0,
        "regression sequence must install the valid background or morph photo"
    );
}

/// Regression for miri#808: a background focus-refresh capture for a window
/// currently shrinking back to its pictured width (`704 -> 512`) must wait in
/// `pending_unveil` until the presented width fits `512`, then unveil cleanly.
#[test]
fn cover_morph_defers_background_focus_photo_while_shrinking_window_is_wider() {
    let actions = [
        CoverMorphAction::Resize(ResizeDirection::Grow),
        CoverMorphAction::Advance {
            dt_ms: 80,
            morph_share_pct: Some(75),
        },
        CoverMorphAction::Resize(ResizeDirection::Shrink),
        CoverMorphAction::Advance {
            dt_ms: 20,
            morph_share_pct: Some(25),
        },
        CoverMorphAction::Focus(Direction::East),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
        CoverMorphAction::Advance {
            dt_ms: 20,
            morph_share_pct: Some(100),
        },
    ];
    let mut stats = CoverMorphStats::default();
    if let Some(reason) = run_cover_morph_actions(&actions, Some(&mut stats)) {
        panic!("CoverMorph shrinking focus-refresh regression failed: {reason}");
    }
    assert!(
        stats.unveils >= 2,
        "expected both focused neighbor and deferred shrinking window to unveil, got {}",
        stats.unveils
    );
}

/// Regression for miri#808: a pre-morph background capture for a neighbor
/// window arriving while a maximize morph is still in `Stage::Waiting` must
/// hold until the cover starts moving (`WaitingPicturesRest`), then unveil.
#[test]
fn cover_morph_holds_background_photo_until_waiting_maximize_starts_moving() {
    let actions = [
        CoverMorphAction::TitleChanged(1),
        CoverMorphAction::Advance {
            dt_ms: 40,
            morph_share_pct: None,
        },
        CoverMorphAction::ToggleShowLate {
            slot: 0,
            late: true,
        },
        CoverMorphAction::Maximize,
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
        CoverMorphAction::ToggleShowLate {
            slot: 0,
            late: false,
        },
        CoverMorphAction::Advance {
            dt_ms: 40,
            morph_share_pct: None,
        },
    ];
    let mut stats = CoverMorphStats::default();
    if let Some(reason) = run_cover_morph_actions(&actions, Some(&mut stats)) {
        panic!("CoverMorph waiting-stage background photo regression failed: {reason}");
    }
    assert!(
        stats.unveils > 0,
        "deferred background photo must unveil once the waiting maximize begins moving"
    );
}

/// Regression for miri#736 (nightly seed 175): shifting a shrinking morph's
/// edges in opposite rounding directions (e.g. `min.x` -243.2 -> -243, `max.x`
/// 525.4 -> 525 at share 0.95) must not let `unveil_ready_pictures` unveil a
/// 768 pt picture while Core Animation still presents 768.6 pt.
#[test]
fn cover_morph_defers_unveil_when_shifted_edge_rounding_underestimates_width() {
    let actions = [
        CoverMorphAction::Resize(ResizeDirection::Grow),
        CoverMorphAction::Advance {
            dt_ms: 80,
            morph_share_pct: Some(95),
        },
        CoverMorphAction::Resize(ResizeDirection::Grow),
        CoverMorphAction::Resize(ResizeDirection::Shrink),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
        CoverMorphAction::Focus(Direction::East),
    ];
    let mut stats = CoverMorphStats::default();
    if let Some(reason) = run_cover_morph_actions(&actions, Some(&mut stats)) {
        panic!("CoverMorph shifted-edge unveil regression failed: {reason}");
    }
    assert!(
        stats.unveils > 0,
        "regression sequence must exercise an unveil once the presented frame fits"
    );
}

/// A fresh picture at the maximized width arrives while the cover still
/// waits for the window at its old width, so it must not show yet.
#[test]
fn a_fresh_picture_waits_while_a_turned_cover_waits_for_the_window() {
    let actions = [
        CoverMorphAction::Advance {
            dt_ms: 80,
            morph_share_pct: Some(100),
        },
        CoverMorphAction::Resize(ResizeDirection::Shrink),
        CoverMorphAction::Resize(ResizeDirection::Grow),
        CoverMorphAction::Maximize,
        CoverMorphAction::Resize(ResizeDirection::Shrink),
        CoverMorphAction::DeliverPhoto(CoverPhotoDelivery::LatestOk),
    ];
    if let Some(reason) = run_cover_morph_actions(&actions, None) {
        panic!("{reason}");
    }
}

#[derive(Clone, Debug)]
enum RefusedMaxDisturbance {
    Step(u64),
    TitleChanged,
    ManualRestore,
    DeliverLatestOrStale { stale: bool },
    DeliverRefused,
    ToggleShowLate(bool),
}

#[expect(
    clippy::too_many_lines,
    reason = "refused-maximize CoverMorph rollback driver kept cohesive in one function"
)]
fn run_refused_maximize_morph(
    cap_width: i32,
    disturbances: &[RefusedMaxDisturbance],
    observed_rollbacks: Option<&mut usize>,
) -> Option<String> {
    use crate::ecs::maximize::MaximizeRefused;
    use crate::ecs::slice_photos::{Digest, Photo, PhotoError};
    use crate::ecs::strip_cover::{CoverScreenHandle, CoverSubject};
    use crate::events::Event as PaneruEvent;

    let log = MorphScreenLog::default();
    let mut harness = TestHarness::new().with_config(prop_cover_morph_config());
    for id in 0..3 {
        harness = harness.with_window(id, |window| {
            window.frame.max.x = window.frame.min.x + 420;
        });
    }
    harness
        .world()
        .insert_non_send(CoverScreenHandle(Box::new(PropMorphScreen(log.clone()))));
    harness.run(vec![
        PaneruEvent::MenuOpened { window_id: 0 },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);
    harness.advance(Duration::from_secs(2));
    if let Err(err) = prime_cover_photos(&mut harness, &log) {
        return Some(format!("setup prime_cover_photos failed: {err}"));
    }

    let w1_entity = find_window_entity(1, harness.world());
    let rest_frame = harness
        .world()
        .get::<Window>(w1_entity)
        .unwrap()
        .shown_frame();
    harness.mock_state.update_window(1, |window| {
        window.maximum_size = Some(Size::new(cap_width, 4000));
    });

    let morphs_before = log.borrow().morph_history.len();
    let opened_before = log.borrow().opened.len();
    let mut late = false;
    let mut delivered: HashSet<u32> = HashSet::new();
    let mut next_token: u64 = 50_000;

    // Trigger maximize on capped window 1 (enters Stage::Waiting, then RefusingWidth).
    harness.world().write_message(PaneruEvent::Command {
        command: Command::Window(Operation::Maximize),
    });
    if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20)) {
        return Some(format!("maximize start: {err}"));
    }

    for (idx, event) in disturbances.iter().enumerate() {
        match *event {
            RefusedMaxDisturbance::Step(dt_ms) => {
                if let Err(err) =
                    advance_morph_frame(&mut harness, &log, Duration::from_millis(dt_ms))
                {
                    return Some(format!("disturbance {idx} ({event:?}): {err}"));
                }
            }
            RefusedMaxDisturbance::TitleChanged => {
                {
                    let mut state = log.borrow_mut();
                    *state.current_title_epoch.entry(1).or_insert(0) += 1;
                    state.latest_live_ask.remove(&1);
                }
                harness
                    .world()
                    .write_message(PaneruEvent::WindowTitleChanged { window_id: 1 });
                if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                {
                    return Some(format!("disturbance {idx} ({event:?}): {err}"));
                }
            }
            RefusedMaxDisturbance::ManualRestore => {
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Maximize),
                });
                if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                {
                    return Some(format!("disturbance {idx} ({event:?}): {err}"));
                }
            }
            RefusedMaxDisturbance::DeliverLatestOrStale { stale } => {
                let candidate = {
                    let state = log.borrow();
                    if stale {
                        state.window_asks.iter().find(|a| a.window == 1).copied()
                    } else {
                        state
                            .window_asks
                            .iter()
                            .rev()
                            .find(|a| a.window == 1 && !delivered.contains(&a.generation))
                            .copied()
                    }
                };
                if let Some(ask) = candidate {
                    delivered.insert(ask.generation);
                    next_token += 1;
                    log.borrow_mut().photo_meta.insert(next_token, ask);
                    harness.world().write_message(PaneruEvent::CoverPhoto {
                        subject: CoverSubject::Window(1),
                        generation: ask.generation,
                        result: Ok(Photo {
                            digest: Digest(next_token),
                            image: prop_morph_pixel(),
                            edge_color: None,
                        }),
                        excluded: None,
                    });
                    if let Err(err) =
                        advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                    {
                        return Some(format!("disturbance {idx} ({event:?}): {err}"));
                    }
                }
            }
            RefusedMaxDisturbance::DeliverRefused => {
                let candidate = log
                    .borrow()
                    .window_asks
                    .iter()
                    .rev()
                    .find(|a| a.from_morph && !delivered.contains(&a.generation))
                    .copied();
                if let Some(ask) = candidate {
                    delivered.insert(ask.generation);
                    log.borrow_mut().refused_latched = true;
                    harness.world().write_message(PaneruEvent::CoverPhoto {
                        subject: CoverSubject::Window(ask.window),
                        generation: ask.generation,
                        result: Err(PhotoError::Refused),
                        excluded: None,
                    });
                    if let Err(err) =
                        advance_morph_frame(&mut harness, &log, Duration::from_millis(20))
                    {
                        return Some(format!("disturbance {idx} ({event:?}): {err}"));
                    }
                }
            }
            RefusedMaxDisturbance::ToggleShowLate(want_late) => {
                if want_late != late {
                    late = want_late;
                    if late {
                        harness.mock_state.show_late(1);
                    } else {
                        harness.mock_state.show_now(1);
                    }
                }
            }
        }
    }

    // Drain until the refused maximize rolls back and the cover drops.
    for _ in 0..150 {
        if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(20)) {
            return Some(format!("refused drain: {err}"));
        }
        let (_, has_any_cover) = has_any_cover_component(harness.world());
        if !has_any_cover && !log.borrow().cover_shown {
            break;
        }
    }
    let (has_morph, has_any_cover) = has_any_cover_component(harness.world());
    if has_morph || has_any_cover || log.borrow().cover_shown {
        return Some(format!(
            "CoverEventuallyDrops: refused maximize cover wedged (has_morph={has_morph}, cover_shown={})",
            log.borrow().cover_shown
        ));
    }

    // Invariant: RefusedMaximizeNeverMovesTowardRejectedWidth
    let auto_rolled_back = harness.world().get::<MaximizeRefused>(w1_entity).is_some();
    let close_rect = |a: IRect, b: IRect| {
        (a.min.x - b.min.x).abs() <= 2
            && (a.min.y - b.min.y).abs() <= 2
            && (a.max.x - b.max.x).abs() <= 2
            && (a.max.y - b.max.y).abs() <= 2
    };
    let state = log.borrow();
    if state.opened[opened_before..].contains(&1) {
        return Some(format!(
            "RefusedMaximizeNeverMovesTowardRejectedWidth: cover opened onto width-refusing window 1: {:?}",
            &state.opened[opened_before..]
        ));
    }
    for (morph_idx, frames) in state.morph_history[morphs_before..].iter().enumerate() {
        for &(id, from, to) in frames {
            if id == 1 {
                if from.width() > cap_width + 2 || to.width() > cap_width + 2 {
                    return Some(format!(
                        "RefusedMaximizeNeverMovesTowardRejectedWidth: morph #{morph_idx} moved refusing window 1 (cap={cap_width}, rest={rest_frame:?}) from {from:?} to {to:?}"
                    ));
                }
                if auto_rolled_back
                    && (!close_rect(from, rest_frame) || !close_rect(to, rest_frame))
                {
                    return Some(format!(
                        "RefusedMaximizeNeverMovesTowardRejectedWidth: automatic rollback morph #{morph_idx} moved window 1 from {from:?} to {to:?} instead of staying at rest {rest_frame:?}"
                    ));
                }
            }
        }
    }
    drop(state);

    if auto_rolled_back {
        // Release any simulated WindowServer display lag now that we proved the cover dropped
        // under lag, then verify both the engine's frame and the mock WindowServer's displayed
        // frame settled at `rest_frame`.
        if late {
            harness.mock_state.show_now(1);
            if let Err(err) = advance_morph_frame(&mut harness, &log, Duration::from_millis(60)) {
                return Some(format!("post-lag settle: {err}"));
            }
        }
        let settled_frame = harness
            .world()
            .get::<Window>(w1_entity)
            .unwrap()
            .shown_frame();
        if !close_rect(settled_frame, rest_frame) {
            return Some(format!(
                "RefusedMaximizeNeverMovesTowardRejectedWidth: automatic rollback settled window 1 at {settled_frame:?}, expected rest {rest_frame:?}"
            ));
        }
        let sampled = harness.mock_state.shown_frames()(&[1]);
        let Some(&(_, ws_frame)) = sampled.first() else {
            return Some(
                "RefusedMaximizeNeverMovesTowardRejectedWidth: mock WindowServer missing window 1 after rollback".to_string(),
            );
        };
        if !close_rect(ws_frame, rest_frame) {
            return Some(format!(
                "RefusedMaximizeNeverMovesTowardRejectedWidth: mock WindowServer displays window 1 at {ws_frame:?}, expected rest {rest_frame:?}"
            ));
        }
        if let Some(count) = observed_rollbacks {
            *count += 1;
        }
    }
    None
}

/// A second maximize that lands while the restore's cover is still up waits
/// for the window, as the first one does. The cover used to turn straight
/// toward the width the app refuses.
#[test]
fn a_maximize_pressed_under_a_restores_cover_waits_for_the_window() {
    use RefusedMaxDisturbance::{ManualRestore, Step, ToggleShowLate};

    // Pressed again in the next frame.
    let quick = vec![ManualRestore, ManualRestore];
    // Pressed again 200 ms later, while the app has yet to show the restored
    // frame, so the cover stays up.
    let slow_app = vec![
        Step(20),
        ToggleShowLate(true),
        ManualRestore,
        Step(100),
        Step(100),
        ManualRestore,
        ToggleShowLate(false),
    ];
    for presses in [quick, slow_app] {
        if let Some(reason) = run_refused_maximize_morph(600, &presses, None) {
            panic!("{presses:?}: {reason}");
        }
    }
}

#[test]
fn prop_cover_morph_refused_maximize_rollback_invariants() {
    let mut rollbacks = 0_usize;
    for seed in prop_seeds(15) {
        let mut rng = SplitMix64::new(0x5245_4655_5345 ^ seed);
        let cap_width = rng.range_i32(420, 740);
        let disturbances: Vec<RefusedMaxDisturbance> = (0..12)
            .map(|step| match rng.usize(9) {
                0..=3 => RefusedMaxDisturbance::Step(*[20, 40, 60, 100].get(rng.usize(4)).unwrap()),
                4 => RefusedMaxDisturbance::TitleChanged,
                5 if step < 3 && rng.usize(3) == 0 => RefusedMaxDisturbance::ManualRestore,
                6 => RefusedMaxDisturbance::DeliverLatestOrStale { stale: rng.bool() },
                7 => RefusedMaxDisturbance::ToggleShowLate(rng.bool()),
                _ => {
                    if rng.usize(4) == 0 {
                        RefusedMaxDisturbance::DeliverRefused
                    } else {
                        RefusedMaxDisturbance::Step(40)
                    }
                }
            })
            .collect();

        if run_refused_maximize_morph(cap_width, &disturbances, Some(&mut rollbacks)).is_some() {
            let (minimal, reason) = shrink_sequence(&disturbances, |seq| {
                run_refused_maximize_morph(cap_width, seq, None)
            });
            panic!(
                "Refused-maximize CoverMorph invariant failed (seed={seed}, cap={cap_width}): {reason}\nminimal disturbances: {minimal:?}"
            );
        }
    }
    assert!(
        rollbacks > 0,
        "refused-maximize property suite must observe at least one automatic MaximizeRefused rollback"
    );
}
