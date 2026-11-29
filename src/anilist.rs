use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::model::{Airing, AniListMedia, FuzzyDate, MediaTag, Ranking};
use crate::{net, recommend};

pub const API: &str = "https://graphql.anilist.co";

/// What every card needs. Keep it lean: it is fetched for whole rows and
/// schedules. Detail-only fields go in `MEDIA_GQL`.
const CARD_FRAGMENT: &str = "fragment card on Media { id idMal title { romaji english } \
    coverImage { extraLarge large } bannerImage description genres averageScore \
    seasonYear format status episodes isAdult nextAiringEpisode { episode airingAt } }";

const MEDIA_GQL: &str = "query ($id: Int) { Media(id: $id, type: ANIME) { \
    ...card streamingEpisodes { title thumbnail } meanScore popularity favourites season \
    startDate { year month day } endDate { year month day } duration source \
    studios(isMain: true) { nodes { name } } \
    rankings { rank type allTime season year context } \
    tags { name rank category isMediaSpoiler isGeneralSpoiler isAdult } } }";

const CARDS_GQL: &str = "query ($ids: [Int]) { Page(perPage: 50) { \
    media(id_in: $ids, type: ANIME) { ...card } } }";

const TRENDING_GQL: &str = "query ($n: Int) { Page(perPage: $n) { \
    media(type: ANIME, sort: TRENDING_DESC, isAdult: false) { ...card } } }";

const SCHEDULE_GQL: &str = "query ($page: Int, $from: Int, $to: Int) { \
    Page(page: $page, perPage: 50) { pageInfo { hasNextPage } \
    airingSchedules(airingAt_greater: $from, airingAt_lesser: $to, sort: TIME) { \
    episode airingAt media { ...card } } } }";

const RECOMMENDATIONS_GQL: &str = "query ($ids: [Int]) { Page(perPage: 50) { \
    media(id_in: $ids, type: ANIME) { id recommendations(sort: RATING_DESC, perPage: 10) { \
    nodes { mediaRecommendation { ...card } } } } } }";

const GRAPH_GQL: &str = "query ($ids: [Int]) { Page(perPage: 25) { \
    media(id_in: $ids, type: ANIME) { id recommendations(sort: RATING_DESC, perPage: 15) { \
    nodes { rating mediaRecommendation { ...card popularity tags { name rank } } } } } } }";

const TRAITS_GQL: &str = "query ($ids: [Int]) { Page(perPage: 50) { \
    media(id_in: $ids, type: ANIME) { id genres tags { name rank } } } }";

const SCHEDULE_MAX_PAGES: i64 = 3;

/// Runs `gql`, which uses the `card` fragment.
fn query(gql: &str, variables: Value) -> Result<Value> {
    query_plain(&format!("{gql} {CARD_FRAGMENT}"), variables)
}

/// Runs a complete query. GraphQL rejects unused fragments, so queries
/// without `...card` come here directly.
pub fn query_plain(gql: &str, variables: Value) -> Result<Value> {
    let body = json!({ "query": gql, "variables": variables });
    let v = net::post_json(API, &body, &[])?;
    if let Some(err) = v["errors"].as_array().and_then(|e| e.first()) {
        bail!(
            "AniList: {}",
            err["message"].as_str().unwrap_or("unknown error")
        );
    }
    Ok(v)
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn num<T: TryFrom<i64>>(v: &Value) -> Option<T> {
    v.as_i64().and_then(|n| T::try_from(n).ok())
}

/// Parses one `Media` object.
pub fn parse_media(v: &Value) -> AniListMedia {
    let title_english = text(&v["title"]["english"]);
    let next = &v["nextAiringEpisode"];
    AniListMedia {
        id: v["id"].as_i64().unwrap_or_default(),
        title_romaji: text(&v["title"]["romaji"])
            .or_else(|| title_english.clone())
            .unwrap_or_default(),
        title_english,
        cover_url: text(&v["coverImage"]["extraLarge"])
            .or_else(|| text(&v["coverImage"]["large"]))
            .unwrap_or_default(),
        banner_url: text(&v["bannerImage"]),
        synopsis: v["description"].as_str().and_then(strip_html),
        genres: v["genres"]
            .as_array()
            .map(|g| g.iter().filter_map(text).collect())
            .unwrap_or_default(),
        score: num(&v["averageScore"]),
        year: num(&v["seasonYear"]),
        format: text(&v["format"]),
        status: text(&v["status"]),
        episodes: num(&v["episodes"]),
        next_airing: num(&next["episode"]).zip(next["airingAt"].as_i64()),
        episode_thumbs: v["streamingEpisodes"]
            .as_array()
            .map(|eps| {
                eps.iter()
                    .filter_map(|e| text(&e["title"]).zip(text(&e["thumbnail"])))
                    .collect()
            })
            .unwrap_or_default(),
        id_mal: v["idMal"].as_i64().filter(|&id| id > 0),
        mean_score: num(&v["meanScore"]),
        popularity: num(&v["popularity"]),
        favourites: num(&v["favourites"]),
        season: text(&v["season"]),
        start_date: fuzzy_date(&v["startDate"]),
        end_date: fuzzy_date(&v["endDate"]),
        duration: num::<u32>(&v["duration"]).filter(|&d| d > 0),
        source: text(&v["source"]),
        studios: v["studios"]["nodes"]
            .as_array()
            .map(|n| n.iter().filter_map(|s| text(&s["name"])).collect())
            .unwrap_or_default(),
        rankings: v["rankings"]
            .as_array()
            .map(|r| r.iter().filter_map(parse_ranking).collect())
            .unwrap_or_default(),
        tags: v["tags"]
            .as_array()
            .map(|t| parse_tags(t))
            .unwrap_or_default(),
    }
}

/// Tags most relevant first, without adult-only ones.
fn parse_tags(tags: &[Value]) -> Vec<MediaTag> {
    let mut tags: Vec<MediaTag> = tags
        .iter()
        .filter(|t| t["isAdult"].as_bool() != Some(true))
        .filter_map(|t| {
            Some(MediaTag {
                name: text(&t["name"])?,
                rank: num::<u8>(&t["rank"]).unwrap_or(0).min(100),
                spoiler: t["isMediaSpoiler"].as_bool() == Some(true)
                    || t["isGeneralSpoiler"].as_bool() == Some(true),
                category: text(&t["category"]),
            })
        })
        .collect();
    tags.sort_by_key(|t| std::cmp::Reverse(t.rank));
    tags
}

/// A date with at least its year known.
fn fuzzy_date(v: &Value) -> Option<FuzzyDate> {
    let date = FuzzyDate {
        year: num(&v["year"]),
        month: num::<u8>(&v["month"]).filter(|m| (1..=12).contains(m)),
        day: num::<u8>(&v["day"]).filter(|d| (1..=31).contains(d)),
    };
    date.year.map(|_| date)
}

fn parse_ranking(v: &Value) -> Option<Ranking> {
    Some(Ranking {
        rank: num::<u32>(&v["rank"]).filter(|&r| r > 0)?,
        rated: v["type"].as_str()? == "RATED",
        all_time: v["allTime"].as_bool() == Some(true),
        season: text(&v["season"]),
        year: num(&v["year"]),
        context: text(&v["context"])?,
    })
}

/// Plain text from AniList's HTML: `<br>` and block tags (`<p>`, `<hr>`,
/// headings, …) become line breaks, other tags are dropped, runs of blank
/// lines collapse to one. Nothing here is ever rendered as HTML.
pub fn strip_html(html: &str) -> Option<String> {
    let mut plain = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        plain.push_str(&rest[..open]);
        let Some(len) = rest[open..].find('>') else {
            rest = &rest[open..];
            break;
        };
        let name = rest[open + 1..open + len]
            .trim_start_matches('/')
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default();
        const BREAKS: [&str; 14] = [
            "br",
            "p",
            "hr",
            "div",
            "li",
            "blockquote",
            "center",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "ul",
        ];
        if BREAKS.iter().any(|b| name.eq_ignore_ascii_case(b)) {
            plain.push('\n');
        }
        rest = &rest[open + len + 1..];
    }
    plain.push_str(rest);
    let plain = plain
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&");

    let mut lines: Vec<&str> = Vec::new();
    for line in plain.lines().map(str::trim) {
        if line.is_empty() && lines.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        lines.push(line);
    }
    if lines.last() == Some(&"") {
        lines.pop();
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// One page of an `airingSchedules` response, plus whether more pages exist.
pub fn parse_schedule(v: &Value) -> (Vec<Airing>, bool) {
    let page = &v["data"]["Page"];
    let items = page["airingSchedules"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|a| is_listable(&a["media"]))
                .filter_map(|a| {
                    Some(Airing {
                        media: parse_media(&a["media"]),
                        episode: num(&a["episode"])?,
                        airing_at: a["airingAt"].as_i64()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (
        items,
        page["pageInfo"]["hasNextPage"].as_bool() == Some(true),
    )
}

/// Recommendations of each seed (in `seeds` order, best rated first),
/// de-duplicated and without the seeds themselves.
pub fn parse_recommendations(v: &Value, seeds: &[i64]) -> Vec<AniListMedia> {
    let mut media: Vec<&Value> = v["data"]["Page"]["media"]
        .as_array()
        .map(|m| m.iter().collect())
        .unwrap_or_default();
    media.sort_by_key(|m| {
        seeds
            .iter()
            .position(|&id| Some(id) == m["id"].as_i64())
            .unwrap_or(usize::MAX)
    });

    let mut seen: HashSet<i64> = seeds.iter().copied().collect();
    media
        .iter()
        .filter_map(|m| m["recommendations"]["nodes"].as_array())
        .flatten()
        .map(|node| &node["mediaRecommendation"])
        .filter(|rec| is_listable(rec))
        .map(parse_media)
        .filter(|rec| seen.insert(rec.id))
        .collect()
}

/// A media object that is not marked adult.
fn is_listable(media: &Value) -> bool {
    media.is_object() && media["isAdult"].as_bool() != Some(true)
}

pub fn media(id: i64) -> Result<AniListMedia> {
    let v = query(MEDIA_GQL, json!({ "id": id }))?;
    let media = &v["data"]["Media"];
    if !media.is_object() {
        bail!("AniList has no anime with id {id}");
    }
    Ok(parse_media(media))
}

/// Card data for `ids` (at most 50 are asked for), in no particular order.
/// Ids AniList doesn't know, or marks adult, are left out.
pub fn cards(ids: &[i64]) -> Result<Vec<AniListMedia>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids = &ids[..ids.len().min(50)];
    let v = query(CARDS_GQL, json!({ "ids": ids }))?;
    Ok(v["data"]["Page"]["media"]
        .as_array()
        .map(|m| {
            m.iter()
                .filter(|m| is_listable(m))
                .map(parse_media)
                .collect()
        })
        .unwrap_or_default())
}

pub fn trending(n: usize) -> Result<Vec<AniListMedia>> {
    let v = query(TRENDING_GQL, json!({ "n": n.clamp(1, 50) }))?;
    let media = v["data"]["Page"]["media"]
        .as_array()
        .context("AniList trending: missing media list")?;
    Ok(media.iter().map(parse_media).collect())
}

pub fn schedule(from_ts: i64, to_ts: i64) -> Result<Vec<Airing>> {
    let mut all = Vec::new();
    for page in 1..=SCHEDULE_MAX_PAGES {
        let v = query(
            SCHEDULE_GQL,
            json!({ "page": page, "from": from_ts, "to": to_ts }),
        )?;
        let (items, has_next) = parse_schedule(&v);
        all.extend(items);
        if !has_next {
            break;
        }
    }
    Ok(all)
}

pub fn recommendations(ids: &[i64]) -> Result<Vec<AniListMedia>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids = &ids[..ids.len().min(50)];
    let v = query(RECOMMENDATIONS_GQL, json!({ "ids": ids }))?;
    Ok(parse_recommendations(&v, ids))
}

fn parse_tag_ranks(v: &Value) -> Vec<(String, u8)> {
    v.as_array()
        .map(|tags| {
            tags.iter()
                .filter(|t| t["isAdult"].as_bool() != Some(true))
                .filter_map(|t| {
                    let name = text(&t["name"])?;
                    let rank = num::<u8>(&t["rank"]).unwrap_or(0).min(100);
                    Some((name, rank))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Recommendation edges `(seed -> recommended media)` with AniList vote counts,
/// skipping null and adult entries.
pub fn parse_graph(v: &Value) -> Vec<recommend::Edge> {
    let Some(media) = v["data"]["Page"]["media"].as_array() else {
        return Vec::new();
    };
    let mut edges = Vec::new();
    for seed_media in media {
        let Some(seed) = seed_media["id"].as_i64() else {
            continue;
        };
        let Some(nodes) = seed_media["recommendations"]["nodes"].as_array() else {
            continue;
        };
        for node in nodes {
            let rec = &node["mediaRecommendation"];
            if !is_listable(rec) {
                continue;
            }
            let rating = node["rating"]
                .as_i64()
                .and_then(|r| i32::try_from(r).ok())
                .unwrap_or(0);
            let tags = parse_tag_ranks(&rec["tags"]);
            edges.push(recommend::Edge {
                seed,
                rating,
                media: parse_media(rec),
                tags,
            });
        }
    }
    edges
}

/// Recommendation graph for `ids`, queried in batches of at most `MAX_SEEDS` (25).
#[allow(dead_code)]
pub fn recommendation_graph(ids: &[i64]) -> Result<Vec<recommend::Edge>> {
    let mut all = Vec::new();
    for chunk in ids.chunks(recommend::MAX_SEEDS) {
        if chunk.is_empty() {
            continue;
        }
        let v = query(GRAPH_GQL, json!({ "ids": chunk }))?;
        all.extend(parse_graph(&v));
    }
    Ok(all)
}

/// Genre and ranked tag data per AniList media id, for taste profiling.
pub fn parse_traits(v: &Value) -> HashMap<i64, recommend::MediaTraits> {
    let Some(media) = v["data"]["Page"]["media"].as_array() else {
        return HashMap::new();
    };
    let mut out = HashMap::with_capacity(media.len());
    for item in media {
        let Some(id) = item["id"].as_i64() else {
            continue;
        };
        let genres = item["genres"]
            .as_array()
            .map(|g| g.iter().filter_map(text).collect())
            .unwrap_or_default();
        let tags = parse_tag_ranks(&item["tags"]);
        out.insert(id, (genres, tags));
    }
    out
}

/// Genres and tag ranks for up to 50 media ids, in one plain GraphQL request.
#[allow(dead_code)]
pub fn traits(ids: &[i64]) -> Result<HashMap<i64, recommend::MediaTraits>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = &ids[..ids.len().min(recommend::MAX_TRAIT_ENTRIES)];
    let v = query_plain(TRAITS_GQL, json!({ "ids": ids }))?;
    Ok(parse_traits(&v))
}

/// AniList's fixed genre list (without Hentai, which ani-gui never lists).
pub const GENRES: [&str; 18] = [
    "Action",
    "Adventure",
    "Comedy",
    "Drama",
    "Ecchi",
    "Fantasy",
    "Horror",
    "Mahou Shoujo",
    "Mecha",
    "Music",
    "Mystery",
    "Psychological",
    "Romance",
    "Sci-Fi",
    "Slice of Life",
    "Sports",
    "Supernatural",
    "Thriller",
];

/// Who a show is written for: AniList's "Demographic" tags.
pub const DEMOGRAPHICS: [&str; 5] = ["Shounen", "Shoujo", "Seinen", "Josei", "Kids"];

/// Popular AniList tags offered as Search filters (names checked against
/// AniList's `MediaTagCollection`).
pub const THEME_TAGS: [&str; 30] = [
    "Isekai",
    "Iyashikei",
    "School",
    "Military",
    "Martial Arts",
    "Magic",
    "Super Power",
    "Time Manipulation",
    "Reincarnation",
    "Survival",
    "Revenge",
    "Tragedy",
    "Gore",
    "Vampire",
    "Demons",
    "Detective",
    "Historical",
    "Post-Apocalyptic",
    "Space",
    "Cyberpunk",
    "Found Family",
    "Female Protagonist",
    "Ensemble Cast",
    "Anti-Hero",
    "Love Triangle",
    "Coming of Age",
    "Cute Girls Doing Cute Things",
    "Battle Royale",
    "Mythology",
    "Idol",
];

/// (AniList value, label) for the single- and multi-choice filters.
pub const FORMATS: [(&str, &str); 6] = [
    ("TV", "TV"),
    ("TV_SHORT", "TV Short"),
    ("MOVIE", "Movie"),
    ("SPECIAL", "Special"),
    ("OVA", "OVA"),
    ("ONA", "ONA"),
];
pub const STATUSES: [(&str, &str); 4] = [
    ("RELEASING", "Airing"),
    ("FINISHED", "Finished"),
    ("NOT_YET_RELEASED", "Not yet aired"),
    ("HIATUS", "On hiatus"),
];
pub const SEASONS: [(&str, &str); 4] = [
    ("WINTER", "Winter"),
    ("SPRING", "Spring"),
    ("SUMMER", "Summer"),
    ("FALL", "Fall"),
];
pub const SOURCES: [(&str, &str); 8] = [
    ("ORIGINAL", "Original"),
    ("MANGA", "Manga"),
    ("LIGHT_NOVEL", "Light novel"),
    ("WEB_NOVEL", "Web novel"),
    ("NOVEL", "Novel"),
    ("VISUAL_NOVEL", "Visual novel"),
    ("VIDEO_GAME", "Video game"),
    ("OTHER", "Other"),
];
pub const COUNTRIES: [(&str, &str); 4] = [
    ("JP", "Japan"),
    ("KR", "South Korea"),
    ("CN", "China"),
    ("TW", "Taiwan"),
];
pub const SORTS: [(&str, &str); 6] = [
    ("POPULARITY_DESC", "Popularity"),
    ("TRENDING_DESC", "Trending"),
    ("SCORE_DESC", "Score"),
    ("START_DATE_DESC", "Newest"),
    ("FAVOURITES_DESC", "Favourites"),
    ("TITLE_ROMAJI", "Title"),
];

/// A Search listing from AniList: every set field narrows it, `None` and
/// empty lists leave it open. Values are AniList enum names (`FORMATS`, …).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Browse {
    pub search: Option<String>,
    pub genres: Vec<String>,
    pub genres_not: Vec<String>,
    pub tags: Vec<String>,
    pub tags_not: Vec<String>,
    pub formats: Vec<String>,
    pub status: Option<String>,
    pub season: Option<String>,
    pub year: Option<i32>,
    pub source: Option<String>,
    pub country: Option<String>,
    /// Lowest average score shown, 0–100.
    pub min_score: Option<u8>,
    pub min_episodes: Option<u32>,
    pub max_episodes: Option<u32>,
    pub sort: String,
}

impl Default for Browse {
    fn default() -> Self {
        Browse {
            search: None,
            genres: Vec::new(),
            genres_not: Vec::new(),
            tags: Vec::new(),
            tags_not: Vec::new(),
            formats: Vec::new(),
            status: None,
            season: None,
            year: None,
            source: None,
            country: None,
            min_score: None,
            min_episodes: None,
            max_episodes: None,
            sort: "POPULARITY_DESC".into(),
        }
    }
}

/// Results per Search page.
pub const BROWSE_PAGE: u32 = 30;

const BROWSE_GQL: &str = "query ($page: Int, $perPage: Int, $search: String, \
    $genre_in: [String], $genre_not_in: [String], $tag_in: [String], $tag_not_in: [String], \
    $format_in: [MediaFormat], $status: MediaStatus, $season: MediaSeason, $seasonYear: Int, \
    $source: MediaSource, $countryOfOrigin: CountryCode, $averageScore_greater: Int, \
    $episodes_greater: Int, $episodes_lesser: Int, $sort: [MediaSort]) { \
    Page(page: $page, perPage: $perPage) { pageInfo { hasNextPage } \
    media(type: ANIME, isAdult: false, search: $search, genre_in: $genre_in, \
    genre_not_in: $genre_not_in, tag_in: $tag_in, tag_not_in: $tag_not_in, \
    format_in: $format_in, status: $status, season: $season, seasonYear: $seasonYear, \
    source: $source, countryOfOrigin: $countryOfOrigin, \
    averageScore_greater: $averageScore_greater, episodes_greater: $episodes_greater, \
    episodes_lesser: $episodes_lesser, sort: $sort) { ...card } } }";

impl Browse {
    /// The query's variables, with unset filters left out: AniList fails
    /// with a 500 on some explicit nulls, and an empty list would match
    /// nothing.
    pub fn variables(&self, page: u32) -> Value {
        let list = |v: &[String]| (!v.is_empty()).then(|| v.to_vec());
        let search = self
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // With a title typed, the best match comes first unless another
        // order was picked.
        let sort: Vec<&str> = match search {
            Some(_) if self.sort == "POPULARITY_DESC" => vec!["SEARCH_MATCH", "POPULARITY_DESC"],
            _ => vec![self.sort.as_str()],
        };
        let mut vars = json!({
            "page": page.max(1),
            "perPage": BROWSE_PAGE,
            "search": search,
            "genre_in": list(&self.genres),
            "genre_not_in": list(&self.genres_not),
            "tag_in": list(&self.tags),
            "tag_not_in": list(&self.tags_not),
            "format_in": list(&self.formats),
            "status": self.status,
            "season": self.season,
            "seasonYear": self.year,
            "source": self.source,
            "countryOfOrigin": self.country,
            // AniList's bounds are exclusive.
            "averageScore_greater": self.min_score.map(|s| i64::from(s) - 1),
            "episodes_greater": self.min_episodes.map(|n| i64::from(n) - 1),
            "episodes_lesser": self.max_episodes.map(|n| i64::from(n) + 1),
            "sort": sort,
        });
        if let Some(map) = vars.as_object_mut() {
            map.retain(|_, v| !v.is_null());
        }
        vars
    }
}

/// One page of a Search listing, plus whether more pages exist.
pub fn browse(filters: &Browse, page: u32) -> Result<(Vec<AniListMedia>, bool)> {
    let v = query(BROWSE_GQL, filters.variables(page))?;
    Ok(parse_browse(&v))
}

pub fn parse_browse(v: &Value) -> (Vec<AniListMedia>, bool) {
    let page = &v["data"]["Page"];
    let media = page["media"]
        .as_array()
        .map(|m| {
            m.iter()
                .filter(|m| is_listable(m))
                .map(parse_media)
                .collect()
        })
        .unwrap_or_default();
    (
        media,
        page["pageInfo"]["hasNextPage"].as_bool() == Some(true),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn parse_media_strips_html() {
        let m = parse_media(&fixture("anilist_media.json")["data"]["Media"]);
        assert_eq!(m.id, 154587);
        assert_eq!(m.title_romaji, "Sousou no Frieren");
        assert_eq!(
            m.title_english.as_deref(),
            Some("Frieren: Beyond Journey’s End")
        );
        assert_eq!(
            m.cover_url,
            "https://s4.anilist.co/file/anilistcdn/media/anime/cover/large/bx154587-qQTzQnEJJ3oB.jpg"
        );
        assert_eq!(
            m.banner_url.as_deref(),
            Some(
                "https://s4.anilist.co/file/anilistcdn/media/anime/banner/154587-ivXNJ23SM1xB.jpg"
            )
        );
        let synopsis = m.synopsis.unwrap();
        assert!(synopsis.starts_with("The adventure is over"));
        assert!(synopsis.ends_with("new adventure…\n\n(Source: Crunchyroll)"));
        assert!(!synopsis.contains('<'));
        assert_eq!(m.genres, ["Adventure", "Drama", "Fantasy"]);
        assert_eq!(m.score, Some(90));
        assert_eq!(m.year, Some(2023));
        assert_eq!(m.format.as_deref(), Some("TV"));
        assert_eq!(m.status.as_deref(), Some("FINISHED"));
        assert_eq!(m.episodes, Some(28));
        assert_eq!(m.next_airing, None);
        assert_eq!(m.episode_thumbs.len(), 3);
        assert_eq!(m.episode_thumbs[0].0, "Episode 1 - The Journey's End");
        assert_eq!(m.id_mal, Some(52991));
        assert_eq!(m.mean_score, Some(90));
        assert_eq!(m.popularity, Some(501_920));
        assert_eq!(m.favourites, Some(57_272));
        assert_eq!(m.season.as_deref(), Some("FALL"));
        let date = |year, month, day| FuzzyDate {
            year: Some(year),
            month: Some(month),
            day: Some(day),
        };
        assert_eq!(m.start_date, Some(date(2023, 9, 29)));
        assert_eq!(m.end_date, Some(date(2024, 3, 22)));
        assert_eq!(m.duration, Some(24));
        assert_eq!(m.source.as_deref(), Some("MANGA"));
        assert_eq!(m.studios, ["MADHOUSE"]);
        assert_eq!(m.rankings.len(), 3);
        assert_eq!(
            m.rankings[1],
            Ranking {
                rank: 50,
                rated: false,
                all_time: true,
                season: None,
                year: None,
                context: "most popular all time".into(),
            }
        );
        assert!(m.rankings[0].rated);
        assert_eq!(m.rankings[2].season.as_deref(), Some("FALL"));

        let m = parse_media(&json!({
            "id": 1,
            "title": { "romaji": "R", "english": null },
            "coverImage": { "extraLarge": null, "large": "https://x/l.jpg" },
            "description": "<b>Bold</b> &amp; <i>it&#039;s</i> &quot;fine&quot;<br>Next",
            "nextAiringEpisode": { "episode": 5, "airingAt": 1700000000 }
        }));
        assert_eq!(m.synopsis.as_deref(), Some("Bold & it's \"fine\"\nNext"));
        assert_eq!(m.cover_url, "https://x/l.jpg");
        assert_eq!(m.title_english, None);
        assert_eq!(m.next_airing, Some((5, 1_700_000_000)));
        assert!(m.genres.is_empty() && m.episode_thumbs.is_empty());
        assert_eq!(
            parse_media(&json!({ "description": " <br> " })).synopsis,
            None
        );
    }

    #[test]
    fn parse_media_tolerates_missing_and_odd_detail_fields() {
        let m = parse_media(&json!({
            "id": 2,
            "idMal": 0,
            "duration": 0,
            "startDate": { "year": null, "month": 4, "day": 1 },
            "endDate": { "year": 2025, "month": 13, "day": null },
            "studios": { "nodes": [{ "name": "" }, { "name": "Bones" }] },
            "rankings": [
                { "rank": 0, "type": "RATED", "context": "x" },
                { "rank": 3, "type": "POPULAR" },
                { "rank": 4, "type": "RATED", "allTime": false, "year": 2025, "context": "highest rated" }
            ]
        }));
        assert_eq!(m.id_mal, None);
        assert_eq!(m.duration, None);
        assert_eq!(m.start_date, None);
        assert_eq!(
            m.end_date,
            Some(FuzzyDate {
                year: Some(2025),
                month: None,
                day: None
            })
        );
        assert_eq!(m.studios, ["Bones"]);
        assert_eq!(m.rankings.len(), 1);
        assert_eq!(m.rankings[0].year, Some(2025));

        let bare = parse_media(&json!({ "id": 3 }));
        assert!(bare.studios.is_empty() && bare.rankings.is_empty());
        assert_eq!((bare.popularity, bare.source), (None, None));
    }

    #[test]
    fn media_stored_before_detail_fields_still_loads() {
        // A `shows.media_json` row written by an older build.
        let old = r#"{"id":1,"title_romaji":"R","title_english":null,"cover_url":"c",
            "banner_url":null,"synopsis":null,"genres":["Drama"],"score":80,"year":2020,
            "format":"TV","status":"FINISHED","episodes":12,"next_airing":null,
            "episode_thumbs":[]}"#;
        let m: AniListMedia = serde_json::from_str(old).unwrap();
        assert_eq!((m.id, m.score, m.id_mal), (1, Some(80), None));
        assert!(m.studios.is_empty() && m.rankings.is_empty());
        assert_eq!(m.start_date, None);
    }

    #[test]
    fn detail_query_keeps_heavy_fields_out_of_cards() {
        for heavy in [
            "studios",
            "rankings",
            "startDate",
            "popularity",
            "source",
            "tags",
        ] {
            assert!(MEDIA_GQL.contains(heavy), "{heavy}");
            assert!(!CARD_FRAGMENT.contains(heavy), "{heavy}");
        }
        assert!(CARD_FRAGMENT.contains("idMal"));
    }

    #[test]
    fn parse_schedule_items() {
        let (items, has_next) = parse_schedule(&fixture("anilist_schedule.json"));
        assert!(has_next);
        let summary: Vec<_> = items
            .iter()
            .map(|a| (a.media.id, a.episode, a.airing_at))
            .collect();
        assert_eq!(
            summary,
            [
                (207191, 8, 1_795_437_000),
                (209219, 8, 1_795_438_800),
                (160803, 8, 1_795_453_200)
            ]
        );
        assert_eq!(
            items[0].media.title_english.as_deref(),
            Some("Hello, I am a Witch and my Crush Wants me to Make a Love Potion!")
        );
        assert!(!items[0].media.synopsis.as_deref().unwrap().contains("<b>"));

        let (items, has_next) = parse_schedule(&json!({ "data": { "Page": {
            "pageInfo": { "hasNextPage": false },
            "airingSchedules": [{ "episode": 1, "airingAt": 5, "media": null }]
        } } }));
        assert!(items.is_empty() && !has_next);
    }

    #[test]
    fn recommendations_dedupe_and_exclude_seeds() {
        let rec = |id: i64| json!({ "mediaRecommendation": { "id": id, "title": { "romaji": format!("t{id}") } } });
        let v = json!({ "data": { "Page": { "media": [
            { "id": 2, "recommendations": { "nodes": [rec(30), rec(1), rec(10)] } },
            { "id": 1, "recommendations": { "nodes": [rec(10), { "mediaRecommendation": null }, rec(20)] } }
        ] } } });
        let ids: Vec<i64> = parse_recommendations(&v, &[1, 2])
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [10, 20, 30]);
    }

    #[test]
    fn schedule_and_recommendations_skip_adult() {
        assert!(CARD_FRAGMENT.contains("isAdult"));
        let (items, _) = parse_schedule(&json!({ "data": { "Page": { "airingSchedules": [
            { "episode": 1, "airingAt": 10, "media": { "id": 1, "isAdult": true } },
            { "episode": 2, "airingAt": 20, "media": { "id": 2, "isAdult": false } },
            { "episode": 3, "airingAt": 30, "media": { "id": 3 } }
        ] } } }));
        let ids: Vec<i64> = items.iter().map(|a| a.media.id).collect();
        assert_eq!(ids, [2, 3]);

        let rec =
            |id: i64, adult: bool| json!({ "mediaRecommendation": { "id": id, "isAdult": adult } });
        let v = json!({ "data": { "Page": { "media": [
            { "id": 1, "recommendations": { "nodes": [rec(10, true), rec(20, false)] } }
        ] } } });
        let ids: Vec<i64> = parse_recommendations(&v, &[1])
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [20]);
    }

    #[test]
    fn parse_tags_sorts_by_rank_and_drops_adult() {
        let m = parse_media(&json!({ "id": 1, "tags": [
            { "name": "Magic", "rank": 60, "category": "Theme-Fantasy", "isMediaSpoiler": false },
            { "name": "Shounen", "rank": 90, "category": "Demographic" },
            { "name": "Twist", "rank": 70, "isGeneralSpoiler": true },
            { "name": "Nudity", "rank": 95, "isAdult": true },
            { "name": "", "rank": 99 }
        ] }));
        let names: Vec<&str> = m.tags.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Shounen", "Twist", "Magic"]);
        assert!(m.tags[1].spoiler && !m.tags[0].spoiler);
        assert_eq!(m.tags[0].category.as_deref(), Some("Demographic"));
    }

    #[test]
    fn browse_variables_send_only_set_filters() {
        let v = Browse::default().variables(0);
        assert_eq!(v["page"], 1);
        assert_eq!(v["sort"], json!(["POPULARITY_DESC"]));
        for unset in [
            "search",
            "genre_in",
            "tag_not_in",
            "format_in",
            "seasonYear",
            "averageScore_greater",
        ] {
            assert!(v[unset].is_null(), "{unset}");
        }

        let v = Browse {
            search: Some("  frieren ".into()),
            genres: vec!["Fantasy".into()],
            tags_not: vec!["Gore".into()],
            formats: vec!["TV".into(), "MOVIE".into()],
            season: Some("FALL".into()),
            year: Some(2023),
            min_score: Some(80),
            min_episodes: Some(13),
            max_episodes: Some(26),
            ..Browse::default()
        }
        .variables(2);
        assert_eq!(v["search"], "frieren");
        assert_eq!(v["sort"], json!(["SEARCH_MATCH", "POPULARITY_DESC"]));
        assert_eq!(v["genre_in"], json!(["Fantasy"]));
        assert_eq!(v["tag_not_in"], json!(["Gore"]));
        assert_eq!(v["format_in"], json!(["TV", "MOVIE"]));
        assert_eq!(
            (v["season"].as_str(), v["seasonYear"].as_i64()),
            (Some("FALL"), Some(2023))
        );
        assert_eq!(v["averageScore_greater"], 79);
        assert_eq!(
            (
                v["episodes_greater"].as_i64(),
                v["episodes_lesser"].as_i64()
            ),
            (Some(12), Some(27))
        );

        let v = Browse {
            search: Some("x".into()),
            sort: "SCORE_DESC".into(),
            ..Browse::default()
        }
        .variables(1);
        assert_eq!(v["sort"], json!(["SCORE_DESC"]));
    }

    #[test]
    fn parse_browse_reads_page_and_skips_adult() {
        let (media, more) = parse_browse(&json!({ "data": { "Page": {
            "pageInfo": { "hasNextPage": true },
            "media": [{ "id": 1, "isAdult": true }, { "id": 2, "title": { "romaji": "B" } }]
        } } }));
        assert!(more);
        assert_eq!(media.iter().map(|m| m.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn graph_parse_skips_null_adult() {
        let v = json!({ "data": { "Page": { "media": [
            {
                "id": 100,
                "recommendations": { "nodes": [
                    { "rating": 42, "mediaRecommendation": null },
                    { "rating": 15, "mediaRecommendation": { "id": 1, "isAdult": true, "title": { "romaji": "Adult" } } },
                    {
                        "rating": 27,
                        "mediaRecommendation": {
                            "id": 2,
                            "isAdult": false,
                            "title": { "romaji": "Pick" },
                            "averageScore": 85,
                            "popularity": 120000,
                            "genres": ["Fantasy"],
                            "tags": [
                                { "name": "Magic", "rank": 88 },
                                { "name": "", "rank": 50 }
                            ]
                        }
                    },
                    {
                        "rating": -3,
                        "mediaRecommendation": {
                            "id": 3,
                            "title": { "romaji": "Downvoted" }
                        }
                    }
                ] }
            }
        ] } } });
        let edges = parse_graph(&v);
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].seed, 100);
        assert_eq!(edges[0].rating, 27);
        assert_eq!(edges[0].media.id, 2);
        assert_eq!(edges[0].media.popularity, Some(120_000));
        assert_eq!(edges[0].media.score, Some(85));
        assert_eq!(edges[0].tags, vec![("Magic".to_string(), 88)]);
        assert_eq!(edges[1].seed, 100);
        assert_eq!(edges[1].rating, -3);
        assert_eq!(edges[1].media.id, 3);
    }

    #[test]
    fn traits_parse() {
        let v = json!({ "data": { "Page": { "media": [
            {
                "id": 10,
                "genres": ["Adventure", "Fantasy"],
                "tags": [
                    { "name": "Iyashikei", "rank": 92 },
                    { "name": "Magic", "rank": 70 },
                    { "name": "", "rank": 80 }
                ]
            },
            {
                "id": 20,
                "genres": ["Drama"],
                "tags": []
            }
        ] } } });
        let map = parse_traits(&v);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map[&10],
            (
                vec!["Adventure".to_string(), "Fantasy".to_string()],
                vec![("Iyashikei".to_string(), 92), ("Magic".to_string(), 70)]
            )
        );
        assert_eq!(map[&20], (vec!["Drama".to_string()], vec![]));
    }
}
