//! The texts of the overview that no app or window gives it, in the user's
//! language.
//!
//! Miri has its translations in its own bundle, and the engine is a helper in
//! there. Foundation reads the strings of another bundle in the languages of the
//! running program, and this one has none. So this picks the language itself.
//! Outside of Miri's bundle the texts are in English.

use objc2::rc::Retained;
use objc2_foundation::{NSBundle, NSLocale, NSString, ns_string};

/// Every text, as it is in English and in Miri's list of texts.
#[derive(Clone, Copy, Debug)]
pub(super) enum Text {
    /// The name of a desktop. The engine puts the number in.
    Desktop(u32),
    /// The name of a full-screen window whose app has no name.
    FullScreen,
    /// What `VoiceOver` calls the `+`.
    AddDesktop,
    /// What `VoiceOver` calls the `x`.
    CloseDesktop,
    /// In place of the cards, and the text below it.
    EmptyDesktop,
    EmptyDesktopHint,
}

impl Text {
    fn english(self) -> &'static NSString {
        match self {
            Self::Desktop(_) => ns_string!("Desktop %lld"),
            Self::FullScreen => ns_string!("Full-screen window"),
            Self::AddDesktop => ns_string!("Add desktop"),
            Self::CloseDesktop => ns_string!("Close desktop"),
            Self::EmptyDesktop => ns_string!("Empty desktop"),
            Self::EmptyDesktopHint => ns_string!("Click to use this desktop"),
        }
    }
}

pub(super) struct Texts {
    /// The folder with the strings in the user's language.
    strings: Option<Retained<NSBundle>>,
}

impl Texts {
    pub(super) fn new() -> Self {
        let strings = std::env::current_exe().ok().and_then(|engine| {
            let mut folders = engine.ancestors();
            let app = folders.find(|folder| folder.extension().is_some_and(|ext| ext == "app"))?;
            strings_of(app.to_str()?)
        });
        Self { strings }
    }

    pub(super) fn get(&self, text: Text) -> String {
        let english = text.english();
        let translated = self.strings.as_ref().map_or_else(
            || english.to_string(),
            |strings| {
                strings
                    .localizedStringForKey_value_table(english, None, None)
                    .to_string()
            },
        );
        match text {
            Text::Desktop(number) => translated.replace("%lld", &number.to_string()),
            _ => translated,
        }
    }
}

/// The strings of the app at `path` in the first language of the user that it
/// has.
fn strings_of(path: &str) -> Option<Retained<NSBundle>> {
    let app = NSBundle::bundleWithPath(&NSString::from_str(path))?;
    let language = NSBundle::preferredLocalizationsFromArray_forPreferences(
        &app.localizations(),
        Some(&NSLocale::preferredLanguages()),
    )
    .firstObject()?;
    let folder = app.pathForResource_ofType(Some(&language), Some(ns_string!("lproj")))?;
    NSBundle::bundleWithPath(&folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_outside_of_miri_has_the_english_texts() {
        let texts = Texts::new();
        assert_eq!(texts.get(Text::Desktop(3)), "Desktop 3");
        assert_eq!(texts.get(Text::FullScreen), "Full-screen window");
    }

    /// A text that Miri has no translation of yet is in English, too.
    #[test]
    fn the_texts_are_those_of_the_app_that_has_the_engine() {
        let folder = std::env::temp_dir().join(format!("paneru-texts-{}", std::process::id()));
        let app = folder.join("Some.app");
        let strings = app.join("Contents/Resources/en.lproj");
        std::fs::create_dir_all(&strings).expect("a folder");
        std::fs::write(
            strings.join("Localizable.strings"),
            "\"Desktop %lld\" = \"Bureau %lld\";",
        )
        .expect("a file");
        let texts = Texts {
            strings: strings_of(app.to_str().expect("a path")),
        };
        let (name, other) = (texts.get(Text::Desktop(2)), texts.get(Text::FullScreen));
        std::fs::remove_dir_all(&folder).expect("removing the folder");
        assert_eq!(
            (name.as_str(), other.as_str()),
            ("Bureau 2", "Full-screen window")
        );
    }
}
