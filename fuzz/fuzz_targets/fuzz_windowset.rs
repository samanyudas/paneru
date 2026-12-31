#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use paneru_types::types::state::{Frame, WindowPresence};
use paneru_types::types::windowset::{
    ColumnSet, DisplaySet, LayoutOp, RelativeRect, WinID, WindowRec, WindowSet, WorkspaceSet,
};

/// Every window id in the set, sorted, with repeats kept.
fn window_ids(set: &WindowSet) -> Vec<WinID> {
    let mut ids: Vec<WinID> = set.windows().map(|window| window.id).collect();
    ids.sort_unstable();
    ids
}

fn base_window_set() -> WindowSet {
    let make_win = |id: i32| WindowRec {
        id,
        app_name: format!("App{id}"),
        bundle_id: format!("com.example.app{id}"),
        title: format!("Window {id}"),
        role: Some("AXWindow".to_owned()),
        subrole: Some("AXStandardWindow".to_owned()),
        frame: Some(Frame {
            x: id * 100,
            y: 20,
            width: 500,
            height: 700,
        }),
        floating: false,
        managed: true,
        presence: WindowPresence {
            visible: true,
            focused: id == 1,
        },
    };
    let ws1 = WorkspaceSet {
        number: 1,
        native_id: 10,
        active: true,
        columns: Arc::new(vec![
            ColumnSet::single(make_win(1), 0.5),
            ColumnSet::single(make_win(2), 0.5),
            ColumnSet::single(make_win(3), 0.5),
        ]),
        floating: Arc::new(Vec::new()),
    };
    let ws2 = WorkspaceSet {
        number: 2,
        native_id: 20,
        active: false,
        columns: Arc::new(vec![ColumnSet::single(make_win(4), 0.5)]),
        floating: Arc::new(Vec::new()),
    };
    let display = DisplaySet {
        id: 1,
        frame: Frame {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        },
        active: true,
        workspaces: Arc::new(vec![ws1, ws2]),
    };
    WindowSet::new(vec![display], Some(1))
}

fuzz_target!(|data: &[u8]| {
    // Totality of JSON and MessagePack deserialization for WindowSet and LayoutOp.
    let _ = serde_json::from_slice::<WindowSet>(data);
    let _ = serde_json::from_slice::<LayoutOp>(data);
    let _ = rmp_serde::from_slice::<WindowSet>(data);
    let _ = rmp_serde::from_slice::<LayoutOp>(data);

    // Byte-driven transform sequence over a live WindowSet must keep exactly the
    // same windows and never panic regardless of operation ordering or invalid ids/ratios.
    let mut set = base_window_set();
    let initial_ids = window_ids(&set);

    for chunk in data.chunks(4) {
        let op = chunk[0] % 11;
        let a = i32::from(chunk.get(1).copied().unwrap_or(1) % 6);
        let b = i32::from(chunk.get(2).copied().unwrap_or(2) % 6);
        let extra = chunk.get(3).copied().unwrap_or(0);

        set = match op {
            0 => set.focus(a),
            1 => set.swap(a, b),
            2 => set.shift(a, u32::from(extra % 4)),
            3 => set.shift_following(a, u32::from(extra % 4), extra & 1 == 1),
            4 => set.view(u32::from(extra % 4)),
            5 => set.float(a),
            6 => set.sink(a),
            7 => set.float_at(
                a,
                RelativeRect {
                    x: f64::from(a) * 0.25 - 0.5,
                    y: f64::from(b) * 0.25 - 0.5,
                    width: f64::from(extra) / 255.0,
                    height: f64::from(extra.wrapping_mul(3)) / 255.0,
                },
            ),
            8 => set.width(a, f64::from(extra) / 100.0),
            9 => {
                if extra & 1 == 1 {
                    set.tab(a, b)
                } else {
                    set.stack(a, b)
                }
            }
            _ => set.unstack(a),
        };

        assert_eq!(
            window_ids(&set),
            initial_ids,
            "WindowSet transform must never drop or duplicate windows"
        );
        let _ = set.east(a);
        let _ = set.west(a);
        let _ = set.next(a);
        let _ = set.prev(a);
        let _ = set.current();
    }

    let encoded = serde_json::to_vec(&set).expect("a WindowSet must always encode");
    let decoded: WindowSet =
        serde_json::from_slice(&encoded).expect("an encoded WindowSet must always decode");
    assert_eq!(decoded, set);
});
