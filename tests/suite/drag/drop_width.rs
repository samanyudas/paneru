//! A tiled window whose app widens it by a few points while the user drags it
//! below the screen and drops it at home returns to its column's slot and
//! width (samanyudas/miri#414).

use super::*;
use crate::ecs::Bounds;

const DRAGGED: WinID = 1;
const LEFT: WinID = 0;
const GROWTH: i32 = 2;

/// A drag of the middle of three columns from its top bar to just above the
/// display's bottom edge, `dx` points sideways within its own column, so the
/// drop puts it back home.
struct HomeDrop {
    harness: TestHarness,
    slot: IRect,
    left_slot: IRect,
    press: Origin,
    to: Origin,
}

impl HomeDrop {
    fn new(dx: i32) -> Self {
        let mut harness = three_columns();
        let slot = frame(harness.world(), DRAGGED);
        let left_slot = frame(harness.world(), LEFT);
        let press = grab(slot);
        let to = Origin::new(press.x + dx, TEST_DISPLAY_HEIGHT - 5);
        Self {
            harness,
            slot,
            left_slot,
            press,
            to,
        }
    }

    /// The window follows the pointer to the drop point in six steps, one
    /// frame apart, and its app widens it to the right at step `grow_at`,
    /// keeping its origin. Step 7 widens it at the drop point, after the
    /// window has rested there for a few frames. `reported` says whether the tap reports the
    /// pointer's moves.
    fn follow(&mut self, reported: bool, grow_at: i32) {
        for at in 1..=7 {
            if at <= 6 {
                let point = self.press + (self.to - self.press) * at / 6;
                if reported {
                    self.harness.world().write_message(mouse_dragged(point));
                }
                self.harness
                    .mock_state
                    .os_move_window(DRAGGED, self.slot.min + (point - self.press));
            }
            if at == 7 {
                self.harness.advance(FRAME * 3);
            }
            if at == grow_at {
                self.harness
                    .mock_state
                    .update_window(DRAGGED, |window| window.frame.max.x += GROWTH);
                self.harness
                    .world()
                    .write_message(Event::WindowResized { window_id: DRAGGED });
            }
            self.harness.advance(FRAME);
        }
    }

    fn column_width(&mut self) -> i32 {
        let world = self.harness.world();
        let entity = world
            .query::<(Entity, &Window)>()
            .iter(world)
            .find_map(|(entity, window)| (window.id() == DRAGGED).then_some(entity))
            .expect("dragged window exists");
        world.get::<Bounds>(entity).expect("bounds").0.x
    }

    /// Holds the button still at the drop point, longer than an app's own
    /// resize takes to settle.
    fn hold(&mut self) {
        self.harness.advance(ms(400));
        assert_eq!(
            self.column_width(),
            self.slot.width(),
            "the column keeps its width while the button is held"
        );
        assert_eq!(
            frame(self.harness.world(), LEFT),
            self.left_slot,
            "the left neighbour stays put while the button is held"
        );
    }

    fn release(&mut self) {
        self.harness.mock_state.set_left_button_down(false);
        self.harness.world().write_message(mouse_up(self.to));
        self.harness.advance(ms(1500));
    }

    fn assert_back_in_its_column(&mut self) {
        assert_eq!(
            frame(self.harness.world(), DRAGGED),
            self.slot,
            "the window is back in its column's slot at its width"
        );
        assert_eq!(
            self.column_width(),
            self.slot.width(),
            "the column keeps its width"
        );
        assert_eq!(
            frame(self.harness.world(), LEFT),
            self.left_slot,
            "the left neighbour does not move"
        );
    }
}

/// The engine never sees the press, as when the tap misses it, so it sees
/// only the window's moves and the app's resize.
fn unseen_drag(dx: i32, grow_at: i32) {
    let mut drop = HomeDrop::new(dx);
    drop.harness.mock_state.set_left_button_down(true);
    drop.harness.advance(FRAME);
    drop.follow(true, grow_at);
    drop.hold();
    drop.release();
    drop.assert_back_in_its_column();
}

#[test]
fn an_app_widening_its_window_during_an_unseen_drag_keeps_the_column_width() {
    unseen_drag(40, 3);
}

#[test]
fn an_app_widening_its_window_during_an_unseen_straight_down_drag_keeps_the_column_width() {
    unseen_drag(0, 3);
}

#[test]
fn an_app_widening_its_window_after_the_last_move_of_an_unseen_drag_keeps_the_column_width() {
    unseen_drag(40, 7);
}

#[test]
fn an_app_widening_its_window_during_a_press_that_never_confirms_keeps_the_column_width() {
    let mut drop = HomeDrop::new(40);
    press_at(&mut drop.harness, drop.press);
    drop.harness.advance(FRAME);
    drop.follow(false, 3);
    drop.hold();
    let held = IRect::from_corners(
        drop.slot.min + (drop.to - drop.press),
        drop.slot.max + (drop.to - drop.press) + IVec2::new(GROWTH, 0),
    );
    assert_eq!(
        frame(drop.harness.world(), DRAGGED),
        held,
        "the engine leaves a pressed window where the user holds it"
    );
    drop.release();
    drop.assert_back_in_its_column();
}

#[test]
fn an_app_widening_its_window_during_a_confirmed_drag_keeps_the_column_width() {
    let mut drop = HomeDrop::new(40);
    press_at(&mut drop.harness, drop.press);
    drop.harness.advance(FRAME);
    drop.follow(true, 3);
    assert!(
        matches!(drag_state(drop.harness.world()), DragState::Dragging(_)),
        "the drag confirms"
    );
    drop.hold();
    drop.release();
    drop.assert_back_in_its_column();
}

/// Drags an edge of `id` inwards by 120 points in steps, the app reporting the
/// last step once the button is released.
fn resize_by_hand(harness: &mut TestHarness, id: WinID, left_edge: bool) {
    let rect = frame(harness.world(), id);
    let middle = rect.center().y;
    let mut at = if left_edge {
        Origin::new(rect.min.x + 1, middle)
    } else {
        Origin::new(rect.max.x - 1, middle)
    };
    press_at(harness, at);
    for step in 0..6 {
        at.x += if left_edge { 20 } else { -20 };
        harness.world().write_message(mouse_dragged(at));
        if step == 5 {
            harness.mock_state.set_left_button_down(false);
            harness.world().write_message(mouse_up(at));
        }
        let current = harness.mock_state.create_window(id).frame();
        if left_edge {
            harness
                .mock_state
                .os_move_window(id, current.min + IVec2::new(20, 0));
        }
        harness
            .mock_state
            .os_resize_window(id, current.size() - IVec2::new(20, 0));
        harness.advance(ms(20));
    }
    harness.advance(ms(1000));
}

#[test]
fn an_edge_resize_sets_the_width_share() {
    for left_edge in [true, false] {
        let mut harness = three_columns();
        let before_width = frame(harness.world(), 1).width();
        resize_by_hand(&mut harness, 1, left_edge);
        let width = harness.mock_state.create_window(1).frame().width();
        assert_eq!(width, before_width - 120);
        assert_eq!(
            width_share(1, harness.world()),
            f64::from(width) / f64::from(TEST_DISPLAY_WIDTH),
            "left edge: {left_edge}"
        );
    }
}

/// A column is one width, so resizing one window of a stack by hand gives all
/// of them that share.
#[test]
fn an_edge_resize_in_a_stack_sets_every_windows_share() {
    for id in [0, 1] {
        let mut harness = three_columns();
        harness.mock_state.focus_window(1);
        harness.advance(ms(500));
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        });
        harness.advance(ms(500));
        let before = width_share(id, harness.world());
        resize_by_hand(&mut harness, id, false);
        let shares = [0, 1].map(|win| width_share(win, harness.world()));
        assert!(shares[0] < before, "window {id} was made narrower");
        assert_eq!(shares[0], shares[1], "resized window {id}");
    }
}

#[test]
fn a_resize_during_a_titlebar_drag_does_not_change_the_width_share() {
    let mut drop = HomeDrop::new(40);
    let before = width_share(DRAGGED, drop.harness.world());
    press_at(&mut drop.harness, drop.press);
    drop.harness.advance(FRAME);
    drop.follow(true, 3);
    assert!(matches!(
        drag_state(drop.harness.world()),
        DragState::Dragging(_)
    ));
    drop.hold();
    drop.release();
    assert_eq!(width_share(DRAGGED, drop.harness.world()), before);
}

#[test]
fn a_cross_display_titlebar_drag_uses_the_width_share() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(
                TEST_DISPLAY_WIDTH,
                0,
                TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
                EXT_DISPLAY_HEIGHT,
            ),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3)
        .with_workspace_window(10, EXT_WORKSPACE_ID, |_| {});
    harness.advance(ms(500));

    harness
        .mock_state
        .update_window(2, |window| window.minimum_size = Some(IVec2::new(450, 0)));
    harness.mock_state.focus_window(2);
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(0.3)),
    });
    harness.advance(ms(1000));
    assert_eq!(harness.mock_state.create_window(2).frame().width(), 450);
    assert_eq!(width_share(2, harness.world()), 0.3);

    let slot = frame(harness.world(), 2);
    let start = grab(slot);
    let dest = Origin::new(TEST_DISPLAY_WIDTH + 400, 400);
    press_at(&mut harness, start);
    harness.advance(FRAME);
    for step in 1..=4 {
        let point = start + (dest - start) * step / 4;
        harness.world().write_message(mouse_dragged(point));
        harness
            .mock_state
            .os_move_window(2, slot.min + (point - start));
        harness.advance(FRAME);
    }
    harness.mock_state.set_left_button_down(false);
    harness.world().write_message(mouse_up(dest));
    harness.advance(ms(1500));

    assert_eq!(
        harness.mock_state.create_window(2).frame().width(),
        crate::util::round_px(0.3 * f64::from(EXT_DISPLAY_WIDTH))
    );
    assert_eq!(width_share(2, harness.world()), 0.3);
}

/// Dropping a narrower window into a wider column on the same display adopts
/// that column's width share, so toggling maximize or narrowing the display
/// keeps both windows at the joined column's share.
#[test]
fn dropping_into_a_column_on_the_same_display_adopts_its_width_share() {
    let mut harness = three_columns();
    harness.mock_state.focus_window(0);
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(0.5)),
    });
    harness.advance(ms(500));

    harness.mock_state.focus_window(1);
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(0.25)),
    });
    harness.advance(ms(500));
    assert_eq!(width_share(0, harness.world()), 0.5);
    assert_eq!(width_share(1, harness.world()), 0.25);

    let into_col0 = middle_of(harness.world(), 0, 500);
    press_and_drag(&mut harness, 1, into_col0);
    release(&mut harness, into_col0);
    harness.advance(SETTLE);

    assert_eq!(layout(harness.world()), vec![vec![0, 1], vec![2]]);
    assert_eq!(frame(harness.world(), 0).width(), TEST_DISPLAY_WIDTH / 2);
    assert_eq!(frame(harness.world(), 1).width(), TEST_DISPLAY_WIDTH / 2);
    assert_eq!(width_share(0, harness.world()), 0.5);
    assert_eq!(width_share(1, harness.world()), 0.5);

    // Toggle maximize on then off on the dropped window: it must restore to
    // the joined column's 0.5 share, not its pre-drop 0.25 share.
    harness.mock_state.focus_window(1);
    harness.advance(ms(500));
    for _ in 0..2 {
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Maximize),
        });
        harness.advance(ms(500));
    }
    assert_eq!(frame(harness.world(), 1).width(), TEST_DISPLAY_WIDTH / 2);
    assert_eq!(width_share(1, harness.world()), 0.5);

    // Narrow the display: both windows in the column scale to 0.5 of 768 px.
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, 768, TEST_DISPLAY_HEIGHT));
    harness.world().write_message(Event::DisplayConfigured {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(ms(3000));
    assert_eq!(frame(harness.world(), 0).width(), 384);
    assert_eq!(frame(harness.world(), 1).width(), 384);
}

/// Dropping a window into a maximized column restores that column first and
/// gives the dropped window the restored column's share rather than 1.0.
#[test]
fn dropping_into_a_maximized_column_adopts_its_restored_width_share() {
    let mut harness = three_columns();
    harness.mock_state.focus_window(0);
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(0.5)),
    });
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Maximize),
    });
    harness.advance(ms(500));

    harness.mock_state.focus_window(1);
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(0.25)),
    });
    harness.advance(ms(500));

    let into_col0 = middle_of(harness.world(), 0, 500);
    press_and_drag(&mut harness, 1, into_col0);
    release(&mut harness, into_col0);
    harness.advance(SETTLE);

    assert_eq!(layout(harness.world()), vec![vec![0, 1], vec![2]]);
    assert_eq!(width_share(0, harness.world()), 0.5);
    assert_eq!(width_share(1, harness.world()), 0.5);
    assert_eq!(frame(harness.world(), 0).width(), TEST_DISPLAY_WIDTH / 2);
    assert_eq!(frame(harness.world(), 1).width(), TEST_DISPLAY_WIDTH / 2);
}

/// When macOS native tiling undoes a column drop, the dropped window regains
/// its pre-drop `WidthRatio` as well as its pre-drop column and size.
#[test]
fn undoing_a_column_drop_restores_the_dropped_windows_width_share() {
    let mut harness = three_columns();
    harness.mock_state.focus_window(0);
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(0.5)),
    });
    harness.advance(ms(500));

    harness.mock_state.focus_window(1);
    harness.advance(ms(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(0.25)),
    });
    harness.advance(ms(500));

    let into_col0 = middle_of(harness.world(), 0, 500);
    press_and_drag(&mut harness, 1, into_col0);
    release(&mut harness, into_col0);
    harness.advance(ms(250));
    assert_eq!(layout(harness.world()), vec![vec![0, 1], vec![2]]);
    assert_eq!(width_share(1, harness.world()), 0.5);

    harness
        .mock_state
        .update_window(1, |window| window.frame = IRect::new(341, 20, 682, 768));
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 1 });
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 1 });
    harness.advance(FRAME);
    harness.advance(SETTLE);

    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
    assert_eq!(width_share(0, harness.world()), 0.5);
    assert_eq!(width_share(1, harness.world()), 0.25);
}
