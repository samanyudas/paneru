//! What `VoiceOver` finds in the overview: on each display every stop of the bar,
//! the `+`, and then the cards.

use bevy::math::{DVec2, IRect};
use objc2_core_graphics::CGDirectDisplayID;

use super::bar::name;
use super::texts::{Text, Texts};
use crate::ecs::overview::bar::{BarHit, StopId};
use crate::ecs::overview::layout::DRect;
use crate::ecs::overview::{Input, RowScene, Scene};
use crate::platform::WinID;

/// A part of the overview, also once the overview has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Stop(CGDirectDisplayID, StopId),
    Add(CGDirectDisplayID),
    Card(WinID),
}

impl Part {
    /// What a press does.
    pub(super) fn press(self) -> Input {
        match self {
            Self::Stop(display, stop) => Input::Bar(display, BarHit::Stop(stop)),
            Self::Add(display) => Input::Bar(display, BarHit::Add),
            Self::Card(window) => Input::Press(window),
        }
    }

    /// What its action does, if it has one: a desktop closes.
    pub(super) fn close(self) -> Option<Input> {
        match self {
            Self::Stop(display, stop) => Some(Input::Bar(display, BarHit::Close(stop.strip))),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct Spoken {
    pub(super) part: Part,
    pub(super) label: String,
    /// In global points, from the top.
    pub(super) frame: IRect,
    /// The display shows this stop.
    pub(super) in_view: bool,
    /// The name of the action that closes this desktop, if it can close.
    pub(super) close: Option<String>,
}

/// Everything in `scene`, in the order in which `VoiceOver` goes through it.
pub(super) fn parts(scene: &Scene, texts: &Texts) -> Vec<Spoken> {
    let in_row = |row: &RowScene| {
        let place = |frame: DRect, pan| {
            let min = frame.min - DVec2::new(pan, 0.0) + row.bounds.min.as_dvec2();
            IRect::from_corners(min.as_ivec2(), (min + frame.size()).as_ivec2())
        };
        let stops = row.bar.tabs.iter().map(|tab| Spoken {
            part: Part::Stop(row.display, tab.picture.stop),
            label: name(&tab.picture.name, texts),
            frame: place(tab.frame, 0.0),
            in_view: tab.in_view,
            close: (tab.picture.closes).then(|| texts.get(Text::CloseDesktop)),
        });
        let add = Spoken {
            part: Part::Add(row.display),
            label: texts.get(Text::AddDesktop),
            frame: place(row.bar.add, 0.0),
            in_view: false,
            close: None,
        };
        let cards = row.cards.iter().map(|card| Spoken {
            part: Part::Card(card.window),
            label: label(&card.title, &card.app),
            frame: place(card.frame, if card.floating { 0.0 } else { row.pan }),
            in_view: false,
            close: None,
        });
        stops.chain([add]).chain(cards).collect::<Vec<_>>()
    };
    scene.rows.iter().flat_map(in_row).collect()
}

/// Where `VoiceOver` goes by itself: to the selected card, or on an empty
/// desktop to its name.
pub(super) fn focus(scene: &Scene) -> Option<Part> {
    scene.selected.map(Part::Card).or_else(|| {
        let row = scene.rows.iter().find(|row| row.cards.is_empty())?;
        let tab = row.bar.tabs.iter().find(|tab| tab.in_view)?;
        Some(Part::Stop(row.display, tab.picture.stop))
    })
}

fn label(title: &str, app: &str) -> String {
    match (title, app) {
        ("", app) => app.to_string(),
        (title, "") => title.to_string(),
        (title, app) if title == app => title.to_string(),
        (title, app) => format!("{title}, {app}"),
    }
}

#[cfg(test)]
mod tests {
    use bevy::ecs::entity::Entity;

    use super::*;
    use crate::ecs::overview::CardScene;
    use crate::ecs::overview::bar::{Bar, Name, Picture, Tab};

    fn rect(x: f64, y: f64, width: f64, height: f64) -> DRect {
        DRect::new(DVec2::new(x, y), DVec2::new(width, height))
    }

    /// Display `display` at `left`, with desktop 1 and a video, and with the cards
    /// of `windows` on the desktop.
    fn row(display: CGDirectDisplayID, left: i32, windows: &[WinID]) -> RowScene {
        let desktop = Entity::from_raw_u32(1).expect("an entity");
        let video = Entity::from_raw_u32(2).expect("an entity");
        let tab = |strip, full_screen, name, x| Tab {
            picture: Picture {
                stop: StopId { strip, full_screen },
                name,
                windows: Vec::new(),
                closes: full_screen.is_none(),
            },
            in_view: strip == desktop,
            frame: rect(x, 40.0, 100.0, 80.0),
            thumb: rect(x, 40.0, 100.0, 60.0),
            label: rect(x, 104.0, 100.0, 16.0),
            close: None,
        };
        RowScene {
            display,
            space: 1,
            stop: desktop,
            bounds: IRect::new(left, 0, left + 1000, 600),
            bar: Bar {
                frame: rect(200.0, 40.0, 260.0, 80.0),
                tabs: vec![
                    tab(desktop, None, Name::Desktop(1), 200.0),
                    tab(video, Some(9), Name::FullScreen("TV".into()), 310.0),
                ],
                add: rect(420.0, 40.0, 40.0, 60.0),
            },
            screen: rect(300.0, 200.0, 400.0, 240.0),
            map: None,
            pan: 30.0,
            cards: windows
                .iter()
                .map(|&window| CardScene {
                    window,
                    pid: 1,
                    title: "Inbox".into(),
                    app: "Mail".into(),
                    frame: rect(330.0, 200.0, 200.0, 240.0),
                    floating: false,
                    real: IRect::new(0, 0, 500, 600),
                })
                .collect(),
            selected: windows.first().copied(),
        }
    }

    /// The name, whether it is in view, the place on the screen, and the press
    /// of each part, with the bar before the cards.
    #[test]
    fn voiceover_finds_every_stop_the_plus_and_the_cards() {
        let scene = Scene {
            rows: vec![row(1, 0, &[5]), row(2, 1000, &[])],
            beside: vec![row(1, 0, &[7])],
            selected: Some(5),
        };
        let parts = parts(&scene, &Texts::new());
        let read = parts.iter().map(|part| (part.label.as_str(), part.in_view));
        let bar = [("Desktop 1", true), ("TV", false), ("Add desktop", false)];
        let all = [&bar[..], &[("Inbox, Mail", false)], &bar[..]].concat();
        assert_eq!(read.collect::<Vec<_>>(), all);

        assert_eq!(parts[0].frame, IRect::new(200, 40, 300, 120));
        assert_eq!(parts[3].frame, IRect::new(300, 200, 500, 440));
        assert_eq!(parts[6].frame, IRect::new(1420, 40, 1460, 100));

        let video = scene.rows[0].bar.tabs[1].picture.stop;
        assert_eq!(parts[1].part.press(), Input::Bar(1, BarHit::Stop(video)));
        assert_eq!(parts[6].part.press(), Input::Bar(2, BarHit::Add));
        assert_eq!(parts[3].part.press(), Input::Press(5));

        let closes = parts.iter().filter_map(|part| part.close.as_deref());
        assert_eq!(closes.collect::<Vec<_>>(), ["Close desktop"; 2]);
        let close = Input::Bar(1, BarHit::Close(scene.rows[0].stop));
        assert_eq!(parts[0].part.close(), Some(close));
    }

    #[test]
    fn voiceover_goes_to_the_selected_card_or_to_the_name_of_an_empty_desktop() {
        let mut scene = Scene {
            rows: vec![row(1, 0, &[5]), row(2, 1000, &[])],
            beside: Vec::new(),
            selected: Some(5),
        };
        assert_eq!(focus(&scene), Some(Part::Card(5)));
        scene.selected = None;
        let desktop = scene.rows[1].bar.tabs[0].picture.stop;
        assert_eq!(focus(&scene), Some(Part::Stop(2, desktop)));
    }

    #[test]
    fn voiceover_reads_the_title_then_the_app_once_each() {
        assert_eq!(label("Inbox", "Mail"), "Inbox, Mail");
        assert_eq!(label("Mail", "Mail"), "Mail");
        assert_eq!(label("", "Mail"), "Mail");
        assert_eq!(label("Inbox", ""), "Inbox");
    }
}
