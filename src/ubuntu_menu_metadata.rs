use std::collections::{BTreeMap, BTreeSet};

use gtk::glib::KeyFile;
use serde::{Deserialize, Serialize};

const GROUP: &str = "Desktop Entry";
const MAX_CATEGORIES: usize = 32;
const MAX_TRANSLATIONS: usize = 256;
const MAX_FIELD_BYTES: usize = 10 * 1024;
const MAX_GENERIC_NAME: usize = 160;
const MAX_COMMENT: usize = 600;
const MAX_KEYWORDS: usize = 32;
const MAX_KEYWORD: usize = 96;

// See the Desktop Menu Specification's registered main and additional categories.
// Reserved categories require a desktop-specific OnlyShowIn, which we do not copy.
const MAIN_CATEGORIES: &[&str] = &[
    "AudioVideo",
    "Audio",
    "Video",
    "Development",
    "Education",
    "HealthFitness",
    "Game",
    "Graphics",
    "Network",
    "Office",
    "Science",
    "Settings",
    "System",
    "Utility",
];
const ADDITIONAL_CATEGORIES: &str = "
    Building Debugger IDE GUIDesigner Profiling RevisionControl Translation
    Calendar ContactManagement Database Dictionary Chart Email Finance FlowChart PDA
    ProjectManagement Presentation Spreadsheet WordProcessor 2DGraphics VectorGraphics
    RasterGraphics 3DGraphics Scanning OCR Photography Publishing Viewer TextTools
    DesktopSettings HardwareSettings Printing PackageManager Dialup InstantMessaging Chat
    IRCClient Feed FileTransfer HamRadio News P2P RemoteAccess Telephony TelephonyTools
    VideoConference WebBrowser WebDevelopment Midi Mixer Sequencer Tuner TV AudioVideoEditing
    Player Recorder DiscBurning ActionGame AdventureGame ArcadeGame BoardGame BlocksGame
    CardGame KidsGame LogicGame RolePlaying Shooter Simulation SportsGame StrategyGame
    LauncherStore GameTool Exercise Medication Mindfulness Nutrition CareProvider Sleep
    Art Construction Music Languages ArtificialIntelligence Astronomy Biology Chemistry
    ComputerScience DataVisualization Economy Electricity Geography Geology Geoscience
    History Humanities ImageProcessing Literature Maps Math NumericalAnalysis MedicalSoftware
    Physics Robotics Spirituality Sports ParallelComputing Amusement Archiving Compression
    Electronics Emulator Engineering FileTools FileManager TerminalEmulator Filesystem Monitor
    Security Accessibility Calculator Clock TextEditor Documentation Adult Core KDE COSMIC
    GNOME LXQt XFCE DDE GTK Qt Motif Java ConsoleOnly
";

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub(crate) struct Metadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    startup_wm_class: Option<String>,
    categories: Vec<String>,
    generic_name: BTreeMap<String, String>,
    comment: BTreeMap<String, String>,
    keywords: BTreeMap<String, Vec<String>>,
}

impl Metadata {
    pub(crate) fn is_empty(&self) -> bool {
        self.startup_wm_class.is_none()
            && self.categories.is_empty()
            && self.generic_name.is_empty()
            && self.comment.is_empty()
            && self.keywords.is_empty()
    }

    pub(crate) fn parse(keys: &KeyFile) -> Self {
        let category_list = keys.string_list(GROUP, "Categories").ok();
        let categories = category_list
            .as_ref()
            .map(|items| categories(items.iter().map(|item| item.as_str())))
            .unwrap_or_default();
        let text = |field, max| {
            translations(keys, field, |key| {
                let text = keys.string(GROUP, key).ok()?;
                let text = display_text(text.as_str(), max)?.to_owned();
                let bytes = 2 * text.len();
                Some((text, bytes))
            })
        };
        Self {
            startup_wm_class: keys
                .string(GROUP, "StartupWMClass")
                .ok()
                .and_then(|value| window_class(&value).map(str::to_owned)),
            categories,
            generic_name: text("GenericName", MAX_GENERIC_NAME),
            comment: text("Comment", MAX_COMMENT),
            keywords: translations(keys, "Keywords", |key| {
                let values = keys.string_list(GROUP, key).ok()?;
                let words = keywords(values.iter().map(|word| word.as_str()));
                let bytes = encode_list(&words).len();
                (!words.is_empty()).then_some((words, bytes))
            }),
        }
    }

    pub(crate) fn startup_wm_class(&self) -> Option<&str> {
        self.startup_wm_class.as_deref().and_then(window_class)
    }

    pub(crate) fn publish(&self, keys: &KeyFile) {
        let mut categories = categories(self.categories.iter().map(String::as_str));
        if !categories
            .iter()
            .any(|value| MAIN_CATEGORIES.contains(&value.as_str()))
        {
            categories.truncate(MAX_CATEGORIES - 1);
            categories.insert(0, "Utility".to_owned());
        }
        keys.set_value(GROUP, "Categories", &encode_list(&categories));
        for (field, values, max) in [
            ("GenericName", &self.generic_name, MAX_GENERIC_NAME),
            ("Comment", &self.comment, MAX_COMMENT),
        ] {
            publish_translations(
                field,
                values,
                |value| {
                    let value = display_text(value, max)?;
                    Some((value.to_owned(), 2 * value.len()))
                },
                |key, value| keys.set_string(GROUP, key, value),
            );
        }
        publish_translations(
            "Keywords",
            &self.keywords,
            |values| {
                let values = keywords(values.iter().map(String::as_str));
                let encoded = encode_list(&values);
                let bytes = encoded.len();
                (!encoded.is_empty()).then_some((encoded, bytes))
            },
            |key, value| keys.set_value(GROUP, key, value),
        );
    }
}

fn window_class(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control))
        .then_some(value)
}

fn categories<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut main = Vec::new();
    let mut additional = Vec::new();
    for value in values {
        let output = if MAIN_CATEGORIES.contains(&value) {
            &mut main
        } else if ADDITIONAL_CATEGORIES
            .split_ascii_whitespace()
            .any(|item| item == value)
            || value.strip_prefix("X-").is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix.len() <= 62
                    && suffix.as_bytes()[0].is_ascii_alphanumeric()
                    && suffix.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            })
        {
            &mut additional
        } else {
            continue;
        };
        if output.len() < MAX_CATEGORIES && !output.contains(&value) {
            output.push(value);
        }
    }
    if (main.contains(&"Audio") || main.contains(&"Video")) && !main.contains(&"AudioVideo") {
        main.insert(0, "AudioVideo");
    }
    main.into_iter()
        .chain(additional)
        .take(MAX_CATEGORIES)
        .map(str::to_owned)
        .collect()
}

fn locale_key(key: &str, field: &str) -> bool {
    let Some(suffix) = key.strip_prefix(field) else {
        return false;
    };
    if suffix.is_empty() {
        return true;
    }
    let Some(locale) = suffix
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    else {
        return false;
    };
    if locale.is_empty() || locale.len() > 48 {
        return false;
    }
    let (locale, modifier) = locale
        .split_once('@')
        .map_or((locale, None), |(s, p)| (s, Some(p)));
    let (locale, encoding) = locale
        .split_once('.')
        .map_or((locale, None), |(s, p)| (s, Some(p)));
    let (language, territory) = locale
        .split_once(['_', '-'])
        .map_or((locale, None), |(s, p)| (s, Some(p)));
    let component = |value: Option<&str>, extra: &[u8]| {
        value.is_none_or(|value| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
        })
    };
    !language.is_empty()
        && language.bytes().all(|byte| byte.is_ascii_alphabetic())
        && component(territory, b"")
        && component(encoding, b"-")
        && component(modifier, b"-_")
}

fn display_text(value: &str, max: usize) -> Option<&str> {
    if value.chars().any(char::is_control) {
        return None;
    }
    let value = value.trim();
    (!value.is_empty() && value.len() <= max).then_some(value)
}

fn keywords<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut words = Vec::new();
    for word in values.filter_map(|value| display_text(value, MAX_KEYWORD)) {
        if words.iter().all(|value| value != word) {
            words.push(word.to_owned());
        }
        if words.len() == MAX_KEYWORDS {
            break;
        }
    }
    words
}

fn encode_list(values: &[String]) -> String {
    let mut encoded = String::new();
    for value in values {
        for character in value.chars() {
            if matches!(character, '\\' | ';') {
                encoded.push('\\');
            }
            encoded.push(character);
        }
        encoded.push(';');
    }
    encoded
}

fn field_size(key: &str, bytes: usize) -> usize {
    key.len() + bytes + 2
}

fn translations<T>(
    keys: &KeyFile,
    field: &str,
    read: impl Fn(&str) -> Option<(T, usize)>,
) -> BTreeMap<String, T> {
    let Some((base, mut budget)) = read(field).and_then(|(base, bytes)| {
        MAX_FIELD_BYTES
            .checked_sub(field_size(field, bytes))
            .map(|budget| (base, budget))
    }) else {
        return BTreeMap::new();
    };
    let mut output = BTreeMap::from([(field.to_owned(), base)]);
    if let Ok(keys) = keys.keys(GROUP) {
        let candidates: BTreeSet<_> = keys
            .iter()
            .map(|key| key.as_str())
            .filter(|key| *key != field && locale_key(key, field))
            .collect();
        for key in candidates.into_iter().take(MAX_TRANSLATIONS) {
            if let Some((value, bytes)) = read(key)
                && let Some(remaining) = budget.checked_sub(field_size(key, bytes))
            {
                output.insert(key.to_owned(), value);
                budget = remaining;
            }
        }
    }
    output
}

fn publish_translations<T>(
    field: &str,
    values: &BTreeMap<String, T>,
    encode: impl Fn(&T) -> Option<(String, usize)>,
    write: impl Fn(&str, &str),
) {
    let Some((base, mut budget)) = values
        .get(field)
        .and_then(&encode)
        .and_then(|(base, bytes)| {
            MAX_FIELD_BYTES
                .checked_sub(field_size(field, bytes))
                .map(|budget| (base, budget))
        })
    else {
        return;
    };
    write(field, &base);
    for (key, value) in values
        .iter()
        .filter(|(key, _)| key.as_str() != field && locale_key(key, field))
        .take(MAX_TRANSLATIONS)
    {
        if let Some((encoded, bytes)) = encode(value)
            && let Some(remaining) = budget.checked_sub(field_size(key, bytes))
        {
            write(key, &encoded);
            budget = remaining;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::glib::KeyFileFlags;

    fn render(source: &str) -> anyhow::Result<KeyFile> {
        let keys = KeyFile::new();
        keys.load_from_data(source, KeyFileFlags::KEEP_TRANSLATIONS)?;
        let output = KeyFile::new();
        Metadata::parse(&keys).publish(&output);
        Ok(output)
    }

    #[test]
    fn publishes_only_display_metadata_and_preserves_locale_and_list_escaping() -> anyhow::Result<()>
    {
        let keys = render(
            r"[Desktop Entry]
Categories=Graphics;RasterGraphics;GTK;Graphics;X-Example.Filter;Screensaver;unknown;
GenericName=Image Editor
GenericName[fr]=Éditeur d’images
GenericName[en-GB]=Image Editor
Comment=Edit pictures
Comment[sr_RS@latin]=Uredi slike
Comment[zh-CN]=编辑图片
Keywords=art;two words;semi\;colon;back\\slash;art;
Keywords[fr]=dessin;photo;
Keywords[pt-BR]=imagem;fotografia;
Name=From Guest
Exec=/bin/false
TryExec=/bin/false
DBusActivatable=true
MimeType=text/plain;
OnlyShowIn=GNOME;
",
        )?;
        assert_eq!(
            keys.value(GROUP, "Categories")?,
            "Graphics;RasterGraphics;GTK;X-Example.Filter;"
        );
        assert_eq!(keys.string(GROUP, "GenericName[fr]")?, "Éditeur d’images");
        assert_eq!(keys.string(GROUP, "GenericName[en-GB]")?, "Image Editor");
        assert_eq!(keys.string(GROUP, "Comment[sr_RS@latin]")?, "Uredi slike");
        assert_eq!(keys.string(GROUP, "Comment[zh-CN]")?, "编辑图片");
        let words = keys.string_list(GROUP, "Keywords")?;
        assert_eq!(
            words.iter().map(|word| word.as_str()).collect::<Vec<_>>(),
            ["art", "two words", "semi;colon", "back\\slash"]
        );
        assert_eq!(keys.value(GROUP, "Keywords[fr]")?, "dessin;photo;");
        assert_eq!(keys.value(GROUP, "Keywords[pt-BR]")?, "imagem;fotografia;");
        for field in [
            "Name",
            "Exec",
            "TryExec",
            "DBusActivatable",
            "MimeType",
            "OnlyShowIn",
        ] {
            assert!(keys.value(GROUP, field).is_err());
        }
        Ok(())
    }

    #[test]
    fn adds_main_category_and_ignores_invalid_or_unpaired_translations() -> anyhow::Result<()> {
        let keys = render(
            r"[Desktop Entry]
Categories=TextEditor;TrayIcon;Fake;X-;
GenericName[fr]=Éditeur
Comment=bad\nExec=/bin/false
Keywords=editor;invalid\nitem;
",
        )?;
        assert_eq!(keys.value(GROUP, "Categories")?, "Utility;TextEditor;");
        assert_eq!(keys.value(GROUP, "Keywords")?, "editor;");
        assert!(keys.value(GROUP, "GenericName[fr]").is_err());
        assert!(keys.value(GROUP, "Comment").is_err());
        let audio = render("[Desktop Entry]\nCategories=Audio;Player;\n")?;
        assert_eq!(
            audio.value(GROUP, "Categories")?,
            "AudioVideo;Audio;Player;"
        );
        Ok(())
    }

    #[test]
    fn budget_bounds_serialized_metadata_and_default_is_compatible() -> anyhow::Result<()> {
        assert!(serde_json::from_str::<Metadata>("{}")?.is_empty());
        let base = format!("Comment={}\n", "a".repeat(MAX_COMMENT));
        let mut source = format!("[Desktop Entry]\n{base}");
        for number in 0..64 {
            use std::fmt::Write;
            writeln!(source, "Comment[en_X{number}]={}", "b".repeat(MAX_COMMENT))?;
        }
        let keys = render(&source)?;
        assert_eq!(keys.value(GROUP, "Comment")?.len(), MAX_COMMENT);
        assert!(keys.to_data().len() < MAX_FIELD_BYTES);
        assert!(keys.keys(GROUP)?.len() > 2);
        Ok(())
    }

    #[test]
    fn maximally_escaped_keywords_roundtrip_and_restored_metadata_is_rechecked()
    -> anyhow::Result<()> {
        let words: Vec<_> = (0..MAX_KEYWORDS)
            .map(|number| format!("{number:02}{}", "\\".repeat(MAX_KEYWORD - 2)))
            .collect();
        let guest = format!("[Desktop Entry]\nKeywords={}\n", encode_list(&words));
        let original = render(&guest)?;
        let original_words = original.string_list(GROUP, "Keywords")?;
        assert_eq!(
            original_words
                .iter()
                .map(|word| word.as_str())
                .collect::<Vec<_>>(),
            words
        );

        let restored: Metadata = serde_json::from_value(serde_json::json!({
            "categories": ["Network", "TrayIcon", "X-"] ,
            "comment": {"Comment": "readable", "Comment[fr]": "invalid\nline", "Exec": "false"},
            "keywords": {"Keywords": words}
        }))?;
        let keys = KeyFile::new();
        restored.publish(&keys);
        assert_eq!(keys.value(GROUP, "Categories")?, "Network;");
        assert_eq!(keys.value(GROUP, "Comment")?, "readable");
        assert_eq!(
            keys.value(GROUP, "Keywords")?,
            original.value(GROUP, "Keywords")?
        );
        assert!(keys.value(GROUP, "Comment[fr]").is_err());
        assert!(keys.value(GROUP, "Exec").is_err());
        Ok(())
    }
}
