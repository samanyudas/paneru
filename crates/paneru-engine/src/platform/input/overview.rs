//! What the event tap does with the keyboard, the pointer and the trackpad
//! while the window overview is open, so none of it reaches an app.

use std::cell::Cell;

use objc2_core_graphics::{CGEvent, CGEventField, CGEventType};

use super::swipe::{SwipeMovement, SwipeSampleOutcome};
use super::{CG_SCROLL_PHASE_BEGAN, CG_SCROLL_PHASE_MAY_BEGIN};
use crate::commands::Direction;
use crate::ecs::overview::Input;
use crate::platform::Modifiers;

thread_local! {
    /// Whether the overview is up. The engine and the tap's callback both run
    /// on the main thread.
    static OPEN: Cell<bool> = const { Cell::new(false) };
    /// Whether the open overview has another desktop to go to.
    static HAS_DESKTOPS: Cell<bool> = const { Cell::new(false) };
}

/// Tells the tap whether the overview takes the user's input.
pub(crate) fn set_overview_open(open: bool) {
    OPEN.set(open);
    HAS_DESKTOPS.set(HAS_DESKTOPS.get() && open);
}

/// Tells the tap whether a swipe to the side goes to another desktop in the
/// open overview. Otherwise it is for macOS.
pub(crate) fn set_overview_desktops(several: bool) {
    HAS_DESKTOPS.set(several);
}

pub(super) fn has_desktops() -> bool {
    HAS_DESKTOPS.get()
}

pub(super) fn is_open() -> bool {
    OPEN.get()
}

/// The keys the overview answers to, by their virtual key codes.
pub(crate) fn key_input(keycode: i64) -> Option<Input> {
    Some(match keycode {
        36 | 76 => Input::Pick,
        53 => Input::Close,
        115 => Input::Step(Direction::First),
        119 => Input::Step(Direction::Last),
        123 => Input::Step(Direction::West),
        124 => Input::Step(Direction::East),
        125 => Input::Step(Direction::South),
        126 => Input::Step(Direction::North),
        _ => return None,
    })
}

/// What becomes of an event the tap saw.
#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    /// Not the overview's. The tap goes on with it.
    Ignore,
    /// For macOS or the overview's own panel, but not for the engine.
    Pass,
    Swallow,
    Send(Input),
    /// A shortcut, if the user bound one. Anything else goes to macOS when
    /// `system`, and is swallowed otherwise.
    Shortcut {
        system: bool,
    },
}

/// A fraction of the trackpad's height, as a mean over the fingers, that a
/// swipe goes before it opens the overview or picks a card: about 6 mm.
const SWIPE_DISTANCE: f64 = 0.07;
/// The same for the trackpad's width, before a swipe goes to another desktop.
const SIDEWAYS_DISTANCE: f64 = 0.05;

/// Whether a scroll event is one that macOS adds after the fingers left.
fn coasts(event: &CGEvent) -> bool {
    CGEvent::integer_value_field(Some(event), CGEventField::ScrollWheelEventMomentumPhase) != 0
}

/// Whether a scroll event belongs to a scroll that began before it. One with
/// no phase, from a mouse wheel, stands alone.
fn continues_scroll(event: &CGEvent) -> bool {
    let scroll =
        CGEvent::integer_value_field(Some(event), CGEventField::ScrollWheelEventScrollPhase);
    coasts(event)
        || !matches!(
            scroll,
            0 | CG_SCROLL_PHASE_BEGAN | CG_SCROLL_PHASE_MAY_BEGIN
        )
}

const LEFT_BUTTON_BIT: u64 = 1 << 0;
const RIGHT_BUTTON_BIT: u64 = 1 << 1;

/// Returns the bit in `OverviewTap::pressed_buttons` for an `OtherMouse*` event,
/// distinguishing middle and side buttons independently via `MouseEventButtonNumber`.
fn other_button_bit(event: &CGEvent) -> u64 {
    let number = CGEvent::integer_value_field(Some(event), CGEventField::MouseEventButtonNumber);
    let index = u32::try_from(number).unwrap_or(2).clamp(2, 63);
    1_u64 << index
}

#[derive(Debug, Default)]
pub(super) struct OverviewTap {
    /// The key the overview took last. macOS repeats it while it is held,
    /// also after it closed the overview, and an app must not see that.
    held_key: Option<i64>,
    /// Bitmask of mouse buttons pressed while the overview was open (bit 0 = left,
    /// bit 1 = right, bits 2..63 = auxiliary buttons by `MouseEventButtonNumber`).
    pressed_buttons: u64,
    /// The overview took the last scroll, so the rest of it and its momentum
    /// are not for an app either.
    scrolling: bool,
    /// How far the fingers went since the swipe last did something. Up is
    /// negative.
    travel: f64,
    /// The swipe has gone to another desktop. Each one goes one desktop on.
    has_stepped: bool,
}

impl OverviewTap {
    pub(super) fn key(&mut self, keycode: i64, modifiers: Modifiers, repeat: bool) -> Verdict {
        if !is_open() {
            if repeat && self.held_key == Some(keycode) {
                return Verdict::Swallow;
            }
            self.held_key = None;
            return Verdict::Ignore;
        }
        self.held_key = Some(keycode);
        let system = modifiers.intersects(Modifiers::CMD | Modifiers::CTRL);
        let plain = !system && !modifiers.intersects(Modifiers::ALT | Modifiers::SHIFT);
        match key_input(keycode) {
            Some(Input::Step(direction)) if plain => Verdict::Send(Input::Step(direction)),
            Some(_) if plain && repeat => Verdict::Swallow,
            Some(input) if plain => Verdict::Send(input),
            _ => Verdict::Shortcut { system },
        }
    }

    pub(super) fn pointer(&mut self, kind: CGEventType, event: &CGEvent) -> Verdict {
        match kind {
            CGEventType::LeftMouseDragged if self.pressed_buttons & LEFT_BUTTON_BIT != 0 => {
                Verdict::Swallow
            }
            CGEventType::LeftMouseUp if self.pressed_buttons & LEFT_BUTTON_BIT != 0 => {
                self.pressed_buttons &= !LEFT_BUTTON_BIT;
                Verdict::Swallow
            }
            CGEventType::RightMouseDragged if self.pressed_buttons & RIGHT_BUTTON_BIT != 0 => {
                Verdict::Swallow
            }
            CGEventType::RightMouseUp if self.pressed_buttons & RIGHT_BUTTON_BIT != 0 => {
                self.pressed_buttons &= !RIGHT_BUTTON_BIT;
                Verdict::Swallow
            }
            CGEventType::OtherMouseDragged
                if self.pressed_buttons & other_button_bit(event) != 0 =>
            {
                Verdict::Swallow
            }
            CGEventType::OtherMouseUp if self.pressed_buttons & other_button_bit(event) != 0 => {
                self.pressed_buttons &= !other_button_bit(event);
                Verdict::Swallow
            }
            CGEventType::ScrollWheel if self.scrolling && !is_open() => {
                self.scrolling = continues_scroll(event);
                if self.scrolling {
                    Verdict::Swallow
                } else {
                    Verdict::Ignore
                }
            }
            _ if !is_open() => Verdict::Ignore,
            CGEventType::LeftMouseDown => {
                self.pressed_buttons |= LEFT_BUTTON_BIT;
                Verdict::Send(Input::Click(CGEvent::location(Some(event))))
            }
            CGEventType::RightMouseDown => {
                self.pressed_buttons |= RIGHT_BUTTON_BIT;
                Verdict::Swallow
            }
            CGEventType::OtherMouseDown => {
                self.pressed_buttons |= other_button_bit(event);
                Verdict::Swallow
            }
            CGEventType::MouseMoved => Verdict::Pass,
            CGEventType::ScrollWheel => {
                self.scrolling = true;
                let points = |field| CGEvent::double_value_field(Some(event), field);
                let down = points(CGEventField::ScrollWheelEventPointDeltaAxis1);
                let right = points(CGEventField::ScrollWheelEventPointDeltaAxis2);
                let delta = if right.abs() >= down.abs() {
                    right
                } else {
                    down
                };
                Verdict::Send(Input::Pan {
                    point: CGEvent::location(Some(event)),
                    delta: -delta,
                    coasting: coasts(event),
                })
            }
            _ => Verdict::Ignore,
        }
    }

    /// What a swipe of `fingers` fingers does once it moved: opens the
    /// overview on the way up, and brings the selected window to the screen on
    /// the way down. To the side it goes to the next desktop.
    pub(super) fn swiped(&mut self, outcome: &SwipeSampleOutcome, fingers: usize) -> Option<Input> {
        let SwipeSampleOutcome::Movement {
            movement,
            just_committed,
        } = outcome
        else {
            return None;
        };
        if *just_committed {
            self.travel = 0.0;
            self.has_stepped = false;
        }
        let (SwipeMovement::Vertical(delta) | SwipeMovement::Horizontal { delta, .. }) = movement;
        self.travel += delta / f64::from(u32::try_from(fingers).unwrap_or(u32::MAX));
        if matches!(movement, SwipeMovement::Horizontal { .. }) {
            let steps = !self.has_stepped && self.travel.abs() >= SIDEWAYS_DISTANCE;
            self.has_stepped |= steps;
            return steps.then_some(Input::Swipe(self.travel));
        }
        if self.travel.abs() < SWIPE_DISTANCE {
            return None;
        }
        let up = self.travel < 0.0;
        self.travel = 0.0;
        (up != is_open()).then_some(if up { Input::Open } else { Input::Pick })
    }
}
