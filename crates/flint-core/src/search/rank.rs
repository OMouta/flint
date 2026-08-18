//! Turning matches into an order.
//!
//! Match quality decides the band a result lands in; everything else — how often it is used,
//! how recently, whether it is a favorite, what the user set by hand — moves it inside and
//! slightly beyond that band. The bands are the reason the palette stays predictable: an exact
//! match cannot be pushed below a fuzzy one by history, so typing the whole name always works,
//! however unusual the item.
//!
//! Every weight here is a constant with a stated intent, so retuning is a matter of arguing
//! about a number rather than reading the algorithm.

use super::matching::{Match, MatchField, MatchKind, Query, match_entry};
use super::{IndexEntry, SearchIndex};

/// The floor of each match kind's band, and how much quality within the kind can add.
///
/// Non-overlapping by construction: a substring hit can never score as a prefix hit.
const EXACT: (f32, f32) = (1.00, 0.00);
const PREFIX: (f32, f32) = (0.75, 0.20);
const ACRONYM: (f32, f32) = (0.55, 0.18);
const SUBSTRING: (f32, f32) = (0.35, 0.18);
const FUZZY: (f32, f32) = (0.05, 0.28);

/// A favorite is a standing statement that this matters. Enough to win a tie, not enough to
/// beat a better match.
const FAVORITE_BOOST: f32 = 0.06;

/// What matching an alias is worth over matching a name the same way.
///
/// Large enough to lift an alias hit clear of the band above it: an alias is the user having
/// declared, in advance, what they will type, and it should behave that way. Not unbounded,
/// though — a name the user types in full still wins, because nothing should be unreachable by
/// typing it out.
const ALIAS_BOOST: f32 = 0.35;

/// What one point of manual priority is worth, and the most it can add or subtract.
///
/// Bounded so the ranking cannot be turned into a manual ordering by a large enough number —
/// priority is a nudge, and an item the user wants first should get an alias.
const PRIORITY_STEP: f32 = 0.03;
const MAX_PRIORITY: f32 = 0.15;

/// What usage history is worth at most. Frequency outweighs recency: what you play every week
/// should beat what you opened once yesterday.
const FREQUENCY_WEIGHT: f32 = 0.14;
const RECENCY_WEIGHT: f32 = 0.06;

/// Launches at which the frequency component is half of its maximum.
///
/// Low on purpose. The difference between never and twice should be visible; the difference
/// between forty and eighty should not.
const FREQUENCY_SATURATION: f64 = 3.0;

/// Half-life of a launch's contribution to frequency, in milliseconds. Two weeks: long enough
/// that a weekend game survives the week, short enough that last month's obsession fades.
const FREQUENCY_HALF_LIFE_MS: f64 = 14.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// Half-life of the recency component. Days, not weeks — this is "what I am doing right now".
const RECENCY_HALF_LIFE_MS: f64 = 3.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// Fixed reference point for usage weights: 2024-01-01T00:00:00Z, in Unix milliseconds.
///
/// Weights are accumulated relative to this instant so recording a launch is an addition rather
/// than a recomputation of every stored event. The value must never change — it is baked into
/// the numbers already on disk.
const USAGE_EPOCH_MS: i64 = 1_704_067_200_000;

/// What a launcher-owned game is worth over an ordinary application.
///
/// Deliberately tiny, and expressed in terms of what an item *is* rather than which provider
/// found it: ranking must not learn the names of launchers.
const GAME_BONUS: f32 = 0.02;

/// One entry's usage history, in the form ranking needs it.
///
/// `weight` is a sum of `2^((launched_at - epoch) / half_life)` over every recorded launch.
/// Storing it relative to a fixed epoch rather than to "now" is what makes recording a launch a
/// single addition, and comparing two entries at any later moment still correct: dividing both
/// by the same factor cannot change their order.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UsageStats {
    pub weight: f64,
    pub last_launched_ms: Option<i64>,
}

impl UsageStats {
    /// Adds one launch.
    #[must_use]
    pub fn with_launch(mut self, launched_at_ms: i64) -> Self {
        self.weight += Self::launch_weight(launched_at_ms);
        self.last_launched_ms = Some(match self.last_launched_ms {
            Some(previous) => previous.max(launched_at_ms),
            None => launched_at_ms,
        });
        self
    }

    /// What one launch at `launched_at_ms` contributes to the stored weight.
    #[must_use]
    pub fn launch_weight(launched_at_ms: i64) -> f64 {
        exp2((launched_at_ms - USAGE_EPOCH_MS) as f64 / FREQUENCY_HALF_LIFE_MS)
    }

    /// The decayed number of launches as of `now_ms`.
    ///
    /// One launch a moment ago is 1.0; one launch two weeks ago is 0.5.
    #[must_use]
    pub fn launches(&self, now_ms: i64) -> f64 {
        self.weight / Self::launch_weight(now_ms)
    }

    /// How recently this was launched, from 1 (just now) to 0 (never, or long ago).
    #[must_use]
    pub fn recency(&self, now_ms: i64) -> f32 {
        let Some(last) = self.last_launched_ms else {
            return 0.0;
        };

        let elapsed = (now_ms - last).max(0) as f64;
        exp2(-elapsed / RECENCY_HALF_LIFE_MS) as f32
    }
}

/// One result, with the reason it is where it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ranked<'a> {
    pub entry: &'a IndexEntry,
    pub matched: Match,
    pub score: f32,
}

/// Every entry the query matches, best first.
///
/// `now_ms` is passed in rather than read here so a ranking is reproducible: the same index,
/// query, and instant always produce the same order, which is what makes this testable at all.
#[must_use]
pub fn search<'a>(
    index: &'a SearchIndex,
    query: &Query,
    now_ms: i64,
    limit: usize,
) -> Vec<Ranked<'a>> {
    let mut ranked: Vec<Ranked<'a>> = index
        .entries()
        .iter()
        .filter(|entry| !entry.hidden)
        .filter_map(|entry| {
            let matched = match_entry(query, entry)?;
            Some(Ranked {
                entry,
                matched,
                score: score(entry, matched, now_ms),
            })
        })
        .collect();

    // Name breaks ties, so two equally good results always come back in the same order.
    // An order that shifts between keystrokes reads as a bug even when the scores are equal.
    ranked.sort_unstable_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.entry.display_name.cmp(&right.entry.display_name))
    });

    ranked.truncate(limit);
    ranked
}

/// What one entry scores for one match.
fn score(entry: &IndexEntry, matched: Match, now_ms: i64) -> f32 {
    let (floor, spread) = match matched.kind {
        MatchKind::Exact => EXACT,
        MatchKind::Prefix => PREFIX,
        MatchKind::Acronym => ACRONYM,
        MatchKind::Substring => SUBSTRING,
        MatchKind::Fuzzy => FUZZY,
    };

    let base = floor + spread * matched.score.clamp(0.0, 1.0);

    let alias = match matched.field {
        MatchField::Alias => ALIAS_BOOST,
        MatchField::Name => 0.0,
    };

    base + alias + boosts(entry, now_ms)
}

/// Everything about the entry itself, independent of what was typed.
fn boosts(entry: &IndexEntry, now_ms: i64) -> f32 {
    let usage = entry.usage;

    let launches = usage.launches(now_ms);
    let frequency = (launches / (launches + FREQUENCY_SATURATION)) as f32;

    let priority = (entry.priority as f32 * PRIORITY_STEP).clamp(-MAX_PRIORITY, MAX_PRIORITY);

    FREQUENCY_WEIGHT * frequency
        + RECENCY_WEIGHT * usage.recency(now_ms)
        + if entry.favorite { FAVORITE_BOOST } else { 0.0 }
        + priority
        + if entry.kind == flint_proto::library::ItemKind::Game {
            GAME_BONUS
        } else {
            0.0
        }
}

/// `2^x`, saturating rather than overflowing.
///
/// The weights grow with wall-clock time, and a machine whose clock is decades wrong should
/// produce a strange ranking, not a `NaN` that poisons every comparison.
fn exp2(x: f64) -> f64 {
    let value = x.exp2();
    if value.is_finite() { value } else { f64::MAX }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use crate::search::SearchIndex;
    use crate::search::matching::Haystack;
    use flint_proto::library::{ItemKind, LaunchTarget};

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;
    const NOW: i64 = USAGE_EPOCH_MS + 400 * DAY_MS;

    fn entry(id: &str, name: &str) -> IndexEntry {
        IndexEntry {
            id: id.to_owned(),
            kind: ItemKind::Application,
            source: "test".to_owned(),
            source_display_name: "Test".to_owned(),
            display_name: name.to_owned(),
            name: Haystack::new(name),
            launch: LaunchTarget::Url {
                url: format!("test://{id}"),
            },
            icon_path: None,
            aliases: Vec::new(),
            favorite: false,
            hidden: false,
            priority: 0,
            usage: UsageStats::default(),
        }
    }

    fn index_of(entries: impl IntoIterator<Item = IndexEntry>) -> SearchIndex {
        let mut index = SearchIndex::default();
        for entry in entries {
            index.insert(entry);
        }
        index
    }

    fn query(text: &str) -> Query {
        Query::new(text).expect("the test query should not be empty")
    }

    fn names(ranked: &[Ranked<'_>]) -> Vec<String> {
        ranked
            .iter()
            .map(|result| result.entry.display_name.clone())
            .collect()
    }

    #[test]
    fn match_quality_decides_the_order() {
        let index = index_of([
            entry("a", "Discord"),
            entry("b", "Discord Canary"),
            entry("c", "Disk Cleanup"),
            entry("d", "Duplicate Files Inspector"),
        ]);

        let ranked = search(&index, &query("disc"), NOW, 10);

        assert_eq!(
            names(&ranked),
            [
                "Discord",
                "Discord Canary",
                "Disk Cleanup",
                "Duplicate Files Inspector"
            ]
        );
    }

    #[test]
    fn history_cannot_push_a_fuzzy_match_over_an_exact_one() {
        // The point of the bands: typing a full name always finds it, however popular the
        // other candidate is.
        let mut used = entry("b", "Doom Eternal");
        for day in 0..40 {
            used.usage = used.usage.with_launch(NOW - day * DAY_MS);
        }
        used.favorite = true;
        used.priority = 100;

        let index = index_of([entry("a", "Dota"), used]);
        let ranked = search(&index, &query("dota"), NOW, 10);

        assert_eq!(names(&ranked)[0], "Dota");
    }

    #[test]
    fn a_frequently_launched_item_rises_above_an_equal_match() {
        let mut used = entry("b", "Steam Big Picture");
        for week in 0..8 {
            used.usage = used.usage.with_launch(NOW - week * 7 * DAY_MS);
        }

        let index = index_of([entry("a", "Steam Beta"), used]);
        let ranked = search(&index, &query("steam b"), NOW, 10);

        assert_eq!(names(&ranked)[0], "Steam Big Picture");
    }

    #[test]
    fn usage_decays_so_last_months_obsession_stops_winning() {
        let mut stale = entry("b", "Steam Big Picture");
        for day in 0..20 {
            stale.usage = stale.usage.with_launch(NOW - (120 + day) * DAY_MS);
        }

        let mut recent = entry("a", "Steam Beta");
        recent.usage = recent.usage.with_launch(NOW - DAY_MS);

        let index = index_of([recent, stale]);

        assert_eq!(
            names(&search(&index, &query("steam b"), NOW, 10))[0],
            "Steam Beta"
        );
    }

    #[test]
    fn a_favorite_wins_an_otherwise_equal_match() {
        // Same-length names, so both match the same way and only the favorite separates them.
        let mut favorite = entry("b", "Notepad Two");
        favorite.favorite = true;

        let index = index_of([entry("a", "Notepad One"), favorite]);
        let ranked = search(&index, &query("notepad"), NOW, 10);

        assert_eq!(names(&ranked)[0], "Notepad Two");
    }

    #[test]
    fn manual_priority_lifts_and_buries() {
        let mut buried = entry("a", "Steam Beta");
        buried.priority = -10;
        let mut lifted = entry("b", "Steam Big Picture");
        lifted.priority = 10;

        let index = index_of([buried, lifted]);

        assert_eq!(
            names(&search(&index, &query("steam b"), NOW, 10)),
            ["Steam Big Picture", "Steam Beta"]
        );
    }

    #[test]
    fn a_hidden_item_is_never_a_result() {
        let mut hidden = entry("b", "Dota 2");
        hidden.hidden = true;

        let index = index_of([entry("a", "Dota Underlords"), hidden]);

        assert_eq!(
            names(&search(&index, &query("dota"), NOW, 10)),
            ["Dota Underlords"]
        );
    }

    #[test]
    fn ties_come_back_in_a_stable_order() {
        let index = index_of([entry("a", "Same Name B"), entry("b", "Same Name A")]);

        let first = names(&search(&index, &query("same"), NOW, 10));
        let second = names(&search(&index, &query("same"), NOW, 10));

        assert_eq!(first, ["Same Name A", "Same Name B"]);
        assert_eq!(first, second);
    }

    #[test]
    fn only_the_asked_for_number_of_results_comes_back() {
        let index = index_of((0..50).map(|n| entry(&format!("{n}"), &format!("Game {n}"))));

        assert_eq!(search(&index, &query("game"), NOW, 8).len(), 8);
    }

    #[test]
    fn a_game_edges_out_an_application_that_matched_the_same_way() {
        let mut game = entry("b", "Portal");
        game.kind = ItemKind::Game;

        let index = index_of([entry("a", "Portal"), game]);
        let ranked = search(&index, &query("portal"), NOW, 10);

        assert_eq!(ranked[0].entry.id, "b");
    }

    #[test]
    fn a_launch_counts_for_less_as_it_ages() {
        let usage = UsageStats::default().with_launch(NOW);

        assert!((usage.launches(NOW) - 1.0).abs() < 0.001);
        assert!((usage.launches(NOW + 14 * DAY_MS) - 0.5).abs() < 0.001);
        assert_eq!(usage.recency(NOW), 1.0);
        assert!(usage.recency(NOW + 3 * DAY_MS) < 0.51);
    }

    #[test]
    fn an_entry_never_launched_contributes_nothing() {
        let usage = UsageStats::default();

        assert_eq!(usage.launches(NOW), 0.0);
        assert_eq!(usage.recency(NOW), 0.0);
    }
}
