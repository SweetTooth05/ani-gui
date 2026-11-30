use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::anyhow;
use serde::{Deserialize, Serialize};

use crate::paths;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Sub,
    Dub,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Sub => "sub",
            Mode::Dub => "dub",
        }
    }
}

impl FromStr for Mode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s {
            "sub" => Ok(Mode::Sub),
            "dub" => Ok(Mode::Dub),
            other => Err(anyhow!("unknown mode: {other:?}")),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ShowSummary {
    pub id: String,
    pub title: String,
    pub english_title: Option<String>,
    pub cover_url: String,
    pub anilist_id: Option<i64>,
    pub sub_count: u32,
    pub dub_count: u32,
}

impl ShowSummary {
    pub fn count(&self, mode: Mode) -> u32 {
        match mode {
            Mode::Sub => self.sub_count,
            Mode::Dub => self.dub_count,
        }
    }

    pub fn display_title(&self) -> &str {
        pick_title(self.english_title.as_deref(), &self.title)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AniListMedia {
    pub id: i64,
    pub title_romaji: String,
    pub title_english: Option<String>,
    pub cover_url: String,
    pub banner_url: Option<String>,
    /// Plain text; HTML tags are stripped when parsing.
    pub synopsis: Option<String>,
    pub genres: Vec<String>,
    pub score: Option<u8>,
    pub year: Option<u16>,
    pub format: Option<String>,
    pub status: Option<String>,
    pub episodes: Option<u32>,
    /// (episode, airing_at unix seconds)
    pub next_airing: Option<(u32, i64)>,
    /// (title, thumbnail url)
    pub episode_thumbs: Vec<(String, String)>,

    // Fields below arrived after `AniListMedia` was first stored as JSON
    // (`shows.media_json`, `api_cache`); each must default so old rows load.
    /// The MyAnimeList id, for Jikan lookups.
    #[serde(default)]
    pub id_mal: Option<i64>,
    /// Plain mean of user scores (0–100); `score` is AniList's weighted one.
    #[serde(default)]
    pub mean_score: Option<u8>,
    /// Users with the show on their list.
    #[serde(default)]
    pub popularity: Option<u32>,
    #[serde(default)]
    pub favourites: Option<u32>,
    /// "WINTER", "SPRING", "SUMMER" or "FALL".
    #[serde(default)]
    pub season: Option<String>,
    #[serde(default)]
    pub start_date: Option<FuzzyDate>,
    #[serde(default)]
    pub end_date: Option<FuzzyDate>,
    /// Minutes per episode.
    #[serde(default)]
    pub duration: Option<u32>,
    /// What it was adapted from ("MANGA", "LIGHT_NOVEL", "ORIGINAL", …).
    #[serde(default)]
    pub source: Option<String>,
    /// Main studios, in AniList's order.
    #[serde(default)]
    pub studios: Vec<String>,
    #[serde(default)]
    pub rankings: Vec<Ranking>,
    /// AniList's descriptive tags (e.g. "Shounen", "Time Manipulation"),
    /// most relevant first. Only the detail query asks for them.
    #[serde(default)]
    pub tags: Vec<MediaTag>,
    /// Compact episode thumbnails and English titles from ani.zip, keyed by
    /// normalized episode number (e.g. `"1"`, `"12.5"`). Kept lightweight so
    /// callers holding only `AniListMedia` (player loading screen, Continue
    /// Watching) benefit without bloating `shows.media_json` with overviews.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub anizip_episodes: HashMap<String, EpisodeThumb>,
}

/// Compact per-episode title and thumbnail URL stored on [`AniListMedia`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeThumb {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// One of AniList's tags on a show.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTag {
    pub name: String,
    /// How strongly it applies, 0–100 (AniList users vote on it).
    pub rank: u8,
    /// Gives away the plot, for this show or in general.
    pub spoiler: bool,
    /// e.g. "Demographic", "Theme-Fantasy", "Cast-Traits".
    pub category: Option<String>,
}

/// An AniList date, any part of which may be unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FuzzyDate {
    pub year: Option<i32>,
    pub month: Option<u8>,
    pub day: Option<u8>,
}

/// One of AniList's chart positions, e.g. #12 most popular all time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ranking {
    pub rank: u32,
    /// Ranked by score ("highest rated") rather than by popularity.
    pub rated: bool,
    pub all_time: bool,
    pub season: Option<String>,
    pub year: Option<u16>,
    /// AniList's wording, e.g. "most popular all time".
    pub context: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Airing {
    pub media: AniListMedia,
    pub episode: u32,
    pub airing_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stream {
    pub url: String,
    pub referrer: Option<String>,
    pub audio_file: Option<String>,
    pub sub_file: Option<String>,
    pub title: Option<String>,
}

/// Whether `ep` is a plain episode number (`^[0-9]+(\.[0-9]+)?$`). Only
/// these may reach ani-cli: it pastes the episode into a `sed` script, so
/// anything else could run commands.
pub fn valid_episode(ep: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match ep.split_once('.') {
        Some((whole, frac)) => digits(whole) && digits(frac),
        None => digits(ep),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EpisodeRequest {
    /// What ani-cli searches its provider for.
    pub query: String,
    /// Titles the menu shim accepts in ani-cli's "Select anime" menu.
    pub want_titles: Vec<String>,
    /// 1-based `-S` pick, once the user chose among ani-cli's results.
    pub select_index: Option<usize>,
    pub ep: String,
    pub mode: Mode,
    pub quality: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub show_id: String,
    pub mode: Mode,
    pub ep: String,
    pub position: f64,
    pub duration: f64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MangaProgress {
    pub manga_id: String,
    pub chapter_id: String,
    pub chapter: Option<String>,
    pub page: u32,
    pub title: String,
    pub cover_url: Option<String>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShowRecord {
    pub summary: ShowSummary,
    pub media: Option<AniListMedia>,
    pub updated_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DlStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl DlStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            DlStatus::Queued => "queued",
            DlStatus::Running => "running",
            DlStatus::Done => "done",
            DlStatus::Failed => "failed",
            DlStatus::Cancelled => "cancelled",
        }
    }
}

impl FromStr for DlStatus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s {
            "queued" => Ok(DlStatus::Queued),
            "running" => Ok(DlStatus::Running),
            "done" => Ok(DlStatus::Done),
            "failed" => Ok(DlStatus::Failed),
            "cancelled" => Ok(DlStatus::Cancelled),
            other => Err(anyhow!("unknown download status: {other:?}")),
        }
    }
}

impl fmt::Display for DlStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: String,
    pub show_id: String,
    pub title: String,
    pub ep: String,
    pub mode: Mode,
    pub quality: String,
    pub path: Option<String>,
    pub status: DlStatus,
    pub progress: f32,
    pub error: Option<String>,
    pub created_at: i64,
}

/// A fixed set of named options stored as text in the settings table:
/// `as_str` is the stored key, `label` what the Settings page shows.
macro_rules! choice {
    ($(#[$meta:meta])* $name:ident { $($variant:ident = $key:literal, $label:literal;)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($variant,)+ }

        #[allow(dead_code)]
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant,)+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $key,)+ }
            }

            pub fn label(self) -> &'static str {
                match self { $($name::$variant => $label,)+ }
            }
        }

        impl FromStr for $name {
            type Err = anyhow::Error;

            fn from_str(s: &str) -> anyhow::Result<Self> {
                match s {
                    $($key => Ok($name::$variant),)+
                    other => Err(anyhow!(concat!("unknown ", stringify!($name), ": {:?}"), other)),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = String::deserialize(deserializer)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

choice!(
    /// Colour scheme for everything but the video player, which stays dark.
    Theme {
        Night = "night", "Night";
        Midnight = "midnight", "Midnight";
        Dusk = "dusk", "Dusk";
        Daylight = "daylight", "Daylight";
    }
);

choice!(
    /// The colour of Play buttons, progress and the current page. The
    /// options come from the logo's palette (plus mint).
    Accent {
        Amber = "amber", "Amber";
        Coral = "coral", "Coral";
        Violet = "violet", "Violet";
        Cyan = "cyan", "Cyan";
        Mint = "mint", "Mint";
    }
);

choice!(
    /// Which title to show when a show has both.
    TitleLanguage {
        English = "english", "English";
        Romaji = "romaji", "Romaji";
    }
);

choice!(
    /// The page ani-gui opens on.
    StartPage {
        Home = "home", "Home";
        Search = "search", "Search";
        MyList = "my-list", "My List";
        Calendar = "calendar", "Calendar";
    }
);

choice!(
    ClockFormat {
        H24 = "24h", "24-hour";
        H12 = "12h", "12-hour";
    }
);

choice!(
    /// A ready-made Search listing, shown before anything is typed.
    BrowsePreset {
        Trending = "trending", "Trending now";
        Season = "season", "Popular this season";
        Upcoming = "upcoming", "Upcoming";
        AllTime = "all-time", "All-time popular";
        TopRated = "top-rated", "Top rated";
    }
);

choice!(
    /// How the manga reader displays pages: one page at a time or continuous scroll.
    ReaderMode {
        Pages = "pages", "Single page";
        Scroll = "scroll", "Long strip";
    }
);

#[allow(clippy::derivable_impls)]
impl Default for ReaderMode {
    fn default() -> Self {
        ReaderMode::Pages
    }
}

choice!(
    /// Page-turning direction in the manga reader.
    ReadingDirection {
        Ltr = "ltr", "Left to right";
        Rtl = "rtl", "Right to left";
    }
);

#[allow(clippy::derivable_impls)]
impl Default for ReadingDirection {
    fn default() -> Self {
        ReadingDirection::Ltr
    }
}

choice!(
    /// How manga pages are scaled to fit the reader viewport.
    ImageFit {
        Height = "height", "Fit height";
        Width = "width", "Fit width";
    }
);

#[allow(clippy::derivable_impls)]
impl Default for ImageFit {
    fn default() -> Self {
        ImageFit::Height
    }
}

/// Seconds the "Up next" card counts down before autoplaying.
pub const UP_NEXT_CHOICES: [u32; 4] = [3, 5, 10, 15];
/// Seconds the player's skip buttons and arrow keys jump.
pub const SEEK_CHOICES: [u32; 4] = [5, 10, 15, 30];
/// Days of inactivity before a finished-airing Watching show is auto-dropped (`None` = Off).
pub const AUTO_DROP_CHOICES: [Option<u32>; 5] = [None, Some(30), Some(60), Some(90), Some(180)];

fn default_auto_drop_after_days() -> Option<u32> {
    Some(60)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    pub quality: String,
    pub download_dir: PathBuf,
    pub autoplay_next: bool,
    /// Install signed releases in place when ani-gui can update itself.
    pub auto_update: bool,
    pub theme: Theme,
    pub accent: Accent,
    pub title_language: TitleLanguage,
    pub start_page: StartPage,
    pub clock: ClockFormat,
    /// Facts and synopsis over a poster while it is hovered.
    pub poster_details: bool,
    /// What Search lists before a title is typed.
    pub browse_preset: BrowsePreset,
    /// Tags AniList marks as spoilers, on show pages.
    pub show_spoiler_tags: bool,
    /// Jump past an episode's opening as soon as it starts.
    pub auto_skip_intro: bool,
    /// One of `UP_NEXT_CHOICES`.
    pub up_next_secs: u32,
    /// One of `SEEK_CHOICES`.
    pub seek_secs: u32,
    /// Keep the screen from blanking while a video plays.
    pub keep_awake: bool,
    /// Preferred translated language for MangaDex chapters (e.g. `"en"`).
    pub manga_language: String,
    /// Request compressed data-saver manga pages from MangaDex at-home.
    pub manga_data_saver: bool,
    /// Manga reader layout: single-page flipper (default) or vertical long strip.
    pub manga_reader_mode: ReaderMode,
    /// Manga reading direction: left-to-right (default) or right-to-left.
    pub manga_reading_direction: ReadingDirection,
    /// How manga pages fit the viewport: fit height (default) or fit width.
    pub manga_image_fit: ImageFit,
    /// Add vertical spacing between pages in Long strip mode (default on).
    pub manga_strip_gap: bool,
    /// Show the Latest updates grid on the Manga page in 2 columns (default) or 1 column.
    pub manga_latest_two_cols: bool,
    /// Days without watching before a non-airing Watching show is marked Dropped (`None` = Off).
    #[serde(default = "default_auto_drop_after_days")]
    pub auto_drop_after_days: Option<u32>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            mode: Mode::Sub,
            quality: "best".to_string(),
            download_dir: paths::default_download_dir(),
            autoplay_next: true,
            auto_update: true,
            theme: Theme::Night,
            accent: Accent::Amber,
            title_language: TitleLanguage::English,
            start_page: StartPage::Home,
            clock: ClockFormat::H24,
            poster_details: true,
            browse_preset: BrowsePreset::Trending,
            show_spoiler_tags: false,
            auto_skip_intro: false,
            up_next_secs: 5,
            seek_secs: 10,
            keep_awake: true,
            manga_language: "en".to_string(),
            manga_data_saver: false,
            manga_reader_mode: ReaderMode::Pages,
            manga_reading_direction: ReadingDirection::Ltr,
            manga_image_fit: ImageFit::Height,
            manga_strip_gap: true,
            manga_latest_two_cols: true,
            auto_drop_after_days: default_auto_drop_after_days(),
        }
    }
}

static PREFER_ROMAJI: AtomicBool = AtomicBool::new(false);
/// Bumped whenever the title language changes, so pages that keep titles
/// they built earlier know to rebuild them.
static DISPLAY_GEN: AtomicU64 = AtomicU64::new(0);

/// Makes `display_title` (and `ui::view_models::media_title`) follow the
/// user's title language. Process-wide, like the theme.
pub fn set_title_language(language: TitleLanguage) {
    let romaji = language == TitleLanguage::Romaji;
    if PREFER_ROMAJI.swap(romaji, Ordering::Relaxed) != romaji {
        DISPLAY_GEN.fetch_add(1, Ordering::Relaxed);
    }
}

/// Changes each time titles should be rebuilt (see `set_title_language`).
pub fn display_generation() -> u64 {
    DISPLAY_GEN.load(Ordering::Relaxed)
}

/// The title to show: `english` unless missing or romaji is preferred.
pub fn pick_title<'a>(english: Option<&'a str>, romaji: &'a str) -> &'a str {
    pick_title_with(english, romaji, PREFER_ROMAJI.load(Ordering::Relaxed))
}

fn pick_title_with<'a>(english: Option<&'a str>, romaji: &'a str, prefer_romaji: bool) -> &'a str {
    match english.filter(|t| !t.is_empty()) {
        Some(english) if !prefer_romaji || romaji.is_empty() => english,
        _ => romaji,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn valid_episode_accepts_only_plain_numbers() {
        for ok in ["1", "12", "0", "5.5", "100.25", "007"] {
            assert!(super::valid_episode(ok), "{ok:?}");
        }
        for bad in [
            "",
            " 1",
            "1 ",
            "1.",
            ".5",
            "1.2.3",
            "-1",
            "+1",
            "1e3",
            "inf",
            "NaN",
            "special",
            "１",
            "1\\|x$|touch FILE|e;#",
            "1\n2",
        ] {
            assert!(!super::valid_episode(bad), "{bad:?}");
        }
    }

    use super::*;

    #[test]
    fn mode_and_status_roundtrip_strings() {
        for mode in [Mode::Sub, Mode::Dub] {
            assert_eq!(mode.as_str().parse::<Mode>().ok(), Some(mode));
        }
        for status in [
            DlStatus::Queued,
            DlStatus::Running,
            DlStatus::Done,
            DlStatus::Failed,
            DlStatus::Cancelled,
        ] {
            assert_eq!(status.as_str().parse::<DlStatus>().ok(), Some(status));
        }
        assert!("SUB".parse::<Mode>().is_err());
        assert_eq!(Mode::default(), Mode::Sub);
    }

    #[test]
    fn pick_title_prefers_english_unless_romaji_wanted() {
        assert_eq!(
            pick_title_with(Some("Frieren"), "Sousou no Frieren", false),
            "Frieren"
        );
        assert_eq!(
            pick_title_with(Some("Frieren"), "Sousou no Frieren", true),
            "Sousou no Frieren"
        );
        assert_eq!(
            pick_title_with(None, "Sousou no Frieren", false),
            "Sousou no Frieren"
        );
        assert_eq!(
            pick_title_with(Some(""), "Sousou no Frieren", false),
            "Sousou no Frieren"
        );
        assert_eq!(pick_title_with(Some("Frieren"), "", true), "Frieren");
    }

    #[test]
    fn choices_roundtrip_strings() {
        for theme in Theme::ALL {
            assert_eq!(theme.as_str().parse::<Theme>().ok(), Some(*theme));
        }
        for accent in Accent::ALL {
            assert_eq!(accent.as_str().parse::<Accent>().ok(), Some(*accent));
        }
        for preset in BrowsePreset::ALL {
            assert_eq!(preset.as_str().parse::<BrowsePreset>().ok(), Some(*preset));
        }
        for mode in ReaderMode::ALL {
            assert_eq!(mode.as_str().parse::<ReaderMode>().ok(), Some(*mode));
            assert!(!mode.label().is_empty());
        }
        assert_eq!(ReaderMode::Pages.as_str(), "pages");
        assert_eq!(ReaderMode::Scroll.as_str(), "scroll");
        assert_eq!(ReaderMode::default(), ReaderMode::Pages);
        for dir in ReadingDirection::ALL {
            assert_eq!(dir.as_str().parse::<ReadingDirection>().ok(), Some(*dir));
            assert!(!dir.label().is_empty());
        }
        assert_eq!(ReadingDirection::default(), ReadingDirection::Ltr);
        for fit in ImageFit::ALL {
            assert_eq!(fit.as_str().parse::<ImageFit>().ok(), Some(*fit));
            assert!(!fit.label().is_empty());
        }
        assert_eq!(ImageFit::default(), ImageFit::Height);
        assert_eq!("my-list".parse::<StartPage>().ok(), Some(StartPage::MyList));
        assert!("Night".parse::<Theme>().is_err());
    }

    #[test]
    fn summary_count_and_display_title() {
        let mut show = ShowSummary {
            title: "Sousou no Frieren".into(),
            sub_count: 28,
            dub_count: 10,
            ..Default::default()
        };
        assert_eq!(show.count(Mode::Sub), 28);
        assert_eq!(show.count(Mode::Dub), 10);
        assert_eq!(show.display_title(), "Sousou no Frieren");
        show.english_title = Some("Frieren: Beyond Journey's End".into());
        assert_eq!(show.display_title(), "Frieren: Beyond Journey's End");
    }

    #[test]
    fn settings_serde_defaults_and_roundtrip() {
        let from_empty: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty, Settings::default());
        assert_eq!(from_empty.auto_drop_after_days, Some(60));

        let disabled: Settings = serde_json::from_str(r#"{"auto_drop_after_days": null}"#).unwrap();
        assert_eq!(disabled.auto_drop_after_days, None);

        let custom: Settings = serde_json::from_str(r#"{"auto_drop_after_days": 90}"#).unwrap();
        assert_eq!(custom.auto_drop_after_days, Some(90));

        let json = serde_json::to_string(&custom).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, custom);
    }
}
