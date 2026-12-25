use std::time::Duration;

use crate::platform::Modifiers;

/// How long Control+Option must be held alone before showing the shortcut cheat sheet.
pub(super) const CHEAT_SHEET_HOLD_DELAY: Duration = Duration::from_millis(500);

/// Pure state machine tracking a clean Control+Option hold gesture without any
/// CoreGraphics or run-loop dependencies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CheatSheetHoldTracker {
    state: State,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Pending,
    Visible {
        shift: bool,
        command: bool,
    },
    CancelledUntilRelease,
}

/// Side effect requested by [`CheatSheetHoldTracker`] after processing an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HoldAction {
    None,
    ArmTimer,
    CancelTimer,
    Emit {
        visible: bool,
        shift: bool,
        command: bool,
    },
}

impl CheatSheetHoldTracker {
    /// Whether an interrupt carrying `modifiers` can change state or emit an
    /// action, allowing callers to skip expensive inspection when idle.
    #[must_use]
    pub(super) fn should_interrupt_for(self, modifiers: Modifiers) -> bool {
        let ctrl = modifiers.intersects(Modifiers::CTRL);
        let alt = modifiers.intersects(Modifiers::ALT);
        match self.state {
            State::Idle => ctrl || alt,
            State::Pending | State::Visible { .. } => true,
            State::CancelledUntilRelease => false,
        }
    }

    /// Processes a modifier-flag change.
    #[must_use]
    pub(super) fn on_flags_changed(&mut self, modifiers: Modifiers) -> HoldAction {
        let ctrl = modifiers.intersects(Modifiers::CTRL);
        let alt = modifiers.intersects(Modifiers::ALT);
        let shift = modifiers.intersects(Modifiers::SHIFT);
        let cmd = modifiers.intersects(Modifiers::CMD);

        match self.state {
            State::Idle => {
                if ctrl && alt && !shift && !cmd {
                    self.state = State::Pending;
                    HoldAction::ArmTimer
                } else {
                    HoldAction::None
                }
            }
            State::Pending => {
                if ctrl && alt && !shift && !cmd {
                    HoldAction::None
                } else {
                    self.state = if ctrl || alt {
                        State::CancelledUntilRelease
                    } else {
                        State::Idle
                    };
                    HoldAction::CancelTimer
                }
            }
            State::Visible {
                shift: prev_shift,
                command: prev_cmd,
            } => {
                if ctrl && alt {
                    self.state = State::Visible {
                        shift,
                        command: cmd,
                    };
                    if (shift, cmd) == (prev_shift, prev_cmd) {
                        HoldAction::None
                    } else {
                        HoldAction::Emit {
                            visible: true,
                            shift,
                            command: cmd,
                        }
                    }
                } else {
                    self.state = if ctrl || alt {
                        State::CancelledUntilRelease
                    } else {
                        State::Idle
                    };
                    HoldAction::Emit {
                        visible: false,
                        shift: false,
                        command: false,
                    }
                }
            }
            State::CancelledUntilRelease => {
                if !ctrl && !alt {
                    self.state = State::Idle;
                }
                HoldAction::None
            }
        }
    }

    /// Processes expiry of the 500 ms one-shot hold timer.
    #[must_use]
    pub(super) fn on_timer_fired(&mut self) -> HoldAction {
        if self.state == State::Pending {
            self.state = State::Visible {
                shift: false,
                command: false,
            };
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        } else {
            HoldAction::None
        }
    }

    /// Processes any interrupting input (`KeyDown`, mouse button down, scroll
    /// wheel, or active trackpad gesture touch).
    #[must_use]
    pub(super) fn on_interrupt(&mut self, modifiers: Modifiers) -> HoldAction {
        let ctrl = modifiers.intersects(Modifiers::CTRL);
        let alt = modifiers.intersects(Modifiers::ALT);
        let next_after_cancel = if ctrl || alt {
            State::CancelledUntilRelease
        } else {
            State::Idle
        };

        match self.state {
            State::Idle => {
                if ctrl || alt {
                    self.state = State::CancelledUntilRelease;
                }
                HoldAction::None
            }
            State::Pending => {
                self.state = next_after_cancel;
                HoldAction::CancelTimer
            }
            State::Visible { .. } => {
                self.state = next_after_cancel;
                HoldAction::Emit {
                    visible: false,
                    shift: false,
                    command: false,
                }
            }
            State::CancelledUntilRelease => HoldAction::None,
        }
    }

    /// Resets tracker state on tap disable, re-arm, or teardown.
    #[must_use]
    pub(super) fn on_reset(&mut self) -> HoldAction {
        let prev = std::mem::replace(&mut self.state, State::Idle);
        match prev {
            State::Pending => HoldAction::CancelTimer,
            State::Visible { .. } => HoldAction::Emit {
                visible: false,
                shift: false,
                command: false,
            },
            State::Idle | State::CancelledUntilRelease => HoldAction::None,
        }
    }
}
