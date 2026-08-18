//! Deciding whether a query matches a candidate, and how well.
//!
//! Four routes, in the order a user would defend them: the text *is* the query, the text
//! *starts with* the query, the query is the candidate's *initials*, or the query's characters
//! appear *in order*. Anything that matches by more than one route is reported as the strongest
//! one, because that is the explanation the user would give.
//!
//! Matching says nothing about which result wins — that is [`super::rank`]'s job, and keeping
//! the two apart is what lets ranking be retuned without the notion of "matched" moving
//! underneath it.
//!
//! Everything here works on characters rather than bytes. Game names are full of things that
//! are not ASCII, and a byte offset into "Ōkami" is not a position a user would recognize.

use super::IndexEntry;

/// Weights inside a fuzzy score. They sum to 1, so a fuzzy score stays comparable to the other
/// kinds' scores.
const FUZZY_CONTIGUITY: f32 = 0.5;
const FUZZY_WORD_STARTS: f32 = 0.3;
const FUZZY_COVERAGE: f32 = 0.2;

/// How much of a fuzzy score a late first match can cost. A query that starts matching at the
/// end of a long name is a weaker answer than one that starts at the front.
const FUZZY_LATE_START_PENALTY: f32 = 0.25;

/// How much a mid-word substring hit is discounted against one that starts a word.
///
/// "strike" inside "Counter-Strike" is what the user meant; the "rike" inside it is not.
const MID_WORD_DISCOUNT: f32 = 0.6;

/// The shortest query that may match by initials.
///
/// A single letter is a prefix, not an acronym, and treating it as one would make every item
/// whose first word starts with that letter an acronym match.
const MIN_ACRONYM_LEN: usize = 2;

/// How a query matched, strongest first.
///
/// The order is the ordering used in ranking, so it is part of the behavior rather than a
/// declaration detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchKind {
    /// The query is the whole text.
    Exact,
    /// The text starts with the query.
    Prefix,
    /// The query is the first letters of the text's words: `cs2` for `Counter-Strike 2`.
    Acronym,
    /// The query appears somewhere inside the text.
    Substring,
    /// The query's characters appear in order, with gaps.
    Fuzzy,
}

/// Which of an entry's names matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchField {
    Name,
    /// A user-defined term. Weighted far above a name match, because an alias is the user
    /// stating what they will type.
    Alias,
}

/// One successful match.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Match {
    pub kind: MatchKind,
    pub field: MatchField,
    /// Quality within the kind, from 0 to 1. Compares two candidates that matched the same way;
    /// it says nothing across kinds.
    pub score: f32,
}

/// A query, folded once so a keystroke costs one fold rather than one per candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    chars: Vec<char>,
}

impl Query {
    /// Folds a raw query, or `None` if there is nothing to search for.
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let chars: Vec<char> = text.trim().chars().flat_map(char::to_lowercase).collect();

        (!chars.is_empty()).then_some(Self { chars })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.chars.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }
}

/// A candidate prepared for matching.
///
/// Folded once at index time and matched on every keystroke after that, which is the whole
/// reason the index holds these rather than the raw strings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Haystack {
    chars: Vec<char>,
    /// Parallel to `chars`: whether that character begins a word.
    word_start: Vec<bool>,
    /// The characters that begin words, in order.
    initials: Vec<char>,
}

impl Haystack {
    /// Folds a candidate string.
    ///
    /// Word starts are found before folding, so `CounterStrike` splits the way it reads even
    /// though the lowercased form has nothing to split on.
    #[must_use]
    pub fn new(text: &str) -> Self {
        let mut chars = Vec::new();
        let mut word_start = Vec::new();
        let mut initials = Vec::new();

        let mut previous: Option<char> = None;

        for raw in text.chars() {
            if !raw.is_alphanumeric() {
                // Separators are kept so a substring hit still lines up with what the user
                // sees, but they never begin a word.
                for folded in raw.to_lowercase() {
                    chars.push(folded);
                    word_start.push(false);
                }
                previous = Some(raw);
                continue;
            }

            let starts_word = match previous {
                None => true,
                Some(previous) => {
                    !previous.is_alphanumeric()
                        // camelCase and PascalCase are word boundaries the eye sees and a
                        // separator-only rule would miss.
                        || (previous.is_lowercase() && raw.is_uppercase())
                        || (previous.is_alphabetic() && raw.is_numeric())
                }
            };

            let mut first = true;
            for folded in raw.to_lowercase() {
                if first && starts_word {
                    initials.push(folded);
                }
                chars.push(folded);
                word_start.push(first && starts_word);
                first = false;
            }

            previous = Some(raw);
        }

        Self {
            chars,
            word_start,
            initials,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.chars.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// The folded text. For diagnostics and tests; matching works on the characters directly.
    #[must_use]
    pub fn folded(&self) -> String {
        self.chars.iter().collect()
    }

    /// The strongest route by which `query` matches this candidate, if any.
    #[must_use]
    pub fn match_query(&self, query: &Query) -> Option<(MatchKind, f32)> {
        if query.is_empty() || self.is_empty() || query.len() > self.len() {
            return None;
        }

        if self.chars == query.chars {
            return Some((MatchKind::Exact, 1.0));
        }

        if self.chars.starts_with(&query.chars) {
            return Some((MatchKind::Prefix, coverage(query.len(), self.len())));
        }

        if query.len() >= MIN_ACRONYM_LEN && self.initials.starts_with(&query.chars) {
            return Some((
                MatchKind::Acronym,
                coverage(query.len(), self.initials.len()),
            ));
        }

        if let Some(at) = self.find(&query.chars) {
            let score = coverage(query.len(), self.len())
                * if self.word_start[at] {
                    1.0
                } else {
                    MID_WORD_DISCOUNT
                };
            return Some((MatchKind::Substring, score));
        }

        self.fuzzy(&query.chars)
            .map(|score| (MatchKind::Fuzzy, score))
    }

    fn find(&self, needle: &[char]) -> Option<usize> {
        self.chars
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// Scores a subsequence match, or `None` if the characters do not all appear in order.
    ///
    /// Greedy: each query character takes the next place it occurs. An exhaustive search would
    /// score a handful of cases better, but greedy is predictable — a user can see why a result
    /// matched — and predictability is the stated goal.
    fn fuzzy(&self, needle: &[char]) -> Option<f32> {
        let mut at = 0;
        let mut first = None;
        let mut previous = None;
        let mut contiguous = 0.0;
        let mut word_starts = 0.0;

        for &wanted in needle {
            let found = at + self.chars[at..].iter().position(|c| *c == wanted)?;

            first.get_or_insert(found);
            if previous.is_some_and(|previous| found == previous + 1) {
                contiguous += 1.0;
            }
            if self.word_start[found] {
                word_starts += 1.0;
            }

            previous = Some(found);
            at = found + 1;
        }

        let length = needle.len() as f32;
        // One character can never be contiguous with a predecessor, so the denominator is the
        // number of adjacencies rather than the number of characters.
        let adjacencies = (length - 1.0).max(1.0);

        let quality = FUZZY_CONTIGUITY * (contiguous / adjacencies)
            + FUZZY_WORD_STARTS * (word_starts / length)
            + FUZZY_COVERAGE * coverage(needle.len(), self.len());

        let start = first.unwrap_or(0) as f32 / self.len() as f32;

        Some(quality * (1.0 - FUZZY_LATE_START_PENALTY * start))
    }
}

/// How much of the candidate the query accounts for. Short names beat long ones at equal
/// evidence, which is why `Dota 2` wins `dota` over `Dota 2 Test Client`.
fn coverage(query_len: usize, candidate_len: usize) -> f32 {
    if candidate_len == 0 {
        return 0.0;
    }

    query_len as f32 / candidate_len as f32
}

/// The strongest way `query` matches an entry, over its name and every alias.
#[must_use]
pub fn match_entry(query: &Query, entry: &IndexEntry) -> Option<Match> {
    let name = entry.name.match_query(query).map(|(kind, score)| Match {
        kind,
        field: MatchField::Name,
        score,
    });

    let alias = entry
        .aliases
        .iter()
        .filter_map(|alias| alias.match_query(query))
        .map(|(kind, score)| Match {
            kind,
            field: MatchField::Alias,
            score,
        })
        .min_by(compare);

    match (name, alias) {
        (Some(name), Some(alias)) => Some(std::cmp::min_by(name, alias, compare)),
        (found, None) | (None, found) => found,
    }
}

/// Orders two matches best-first: kind decides, score breaks the tie.
fn compare(left: &Match, right: &Match) -> std::cmp::Ordering {
    left.kind
        .cmp(&right.kind)
        .then_with(|| right.score.total_cmp(&left.score))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(text: &str) -> Query {
        #[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
        Query::new(text).expect("the test query should not be empty")
    }

    fn kind_of(candidate: &str, text: &str) -> Option<MatchKind> {
        Haystack::new(candidate)
            .match_query(&query(text))
            .map(|(kind, _)| kind)
    }

    fn score_of(candidate: &str, text: &str) -> f32 {
        Haystack::new(candidate)
            .match_query(&query(text))
            .map_or(0.0, |(_, score)| score)
    }

    #[test]
    fn an_empty_query_is_not_a_query() {
        assert!(Query::new("   ").is_none());
    }

    #[test]
    fn the_whole_name_matches_exactly_whatever_the_case() {
        assert_eq!(kind_of("VALORANT", "valorant"), Some(MatchKind::Exact));
        assert_eq!(kind_of("VALORANT", "  VaLoRaNt "), Some(MatchKind::Exact));
    }

    #[test]
    fn a_leading_fragment_is_a_prefix() {
        assert_eq!(kind_of("Counter-Strike 2", "coun"), Some(MatchKind::Prefix));
    }

    #[test]
    fn initials_match_as_an_acronym() {
        assert_eq!(kind_of("Counter-Strike 2", "cs"), Some(MatchKind::Acronym));
        assert_eq!(kind_of("Counter-Strike 2", "cs2"), Some(MatchKind::Acronym));
        assert_eq!(
            kind_of("Grand Theft Auto V", "gta"),
            Some(MatchKind::Acronym)
        );
    }

    #[test]
    fn case_changes_and_digits_start_words_too() {
        // Nothing separates these visually except case, and a user reading "PowerToys" sees
        // two words.
        assert_eq!(kind_of("PowerToys", "pt"), Some(MatchKind::Acronym));
        assert_eq!(kind_of("Portal2", "p2"), Some(MatchKind::Acronym));
    }

    #[test]
    fn a_single_letter_is_a_prefix_rather_than_an_acronym() {
        // Otherwise every item whose first word starts with that letter would claim an acronym
        // match, which is a worse answer than the prefix it already is.
        assert_eq!(kind_of("Counter-Strike 2", "c"), Some(MatchKind::Prefix));
    }

    #[test]
    fn an_inner_word_matches_as_a_substring() {
        assert_eq!(
            kind_of("Counter-Strike 2", "strike"),
            Some(MatchKind::Substring)
        );
    }

    #[test]
    fn a_substring_that_starts_a_word_beats_one_that_does_not() {
        assert!(score_of("Counter-Strike 2", "strike") > score_of("Counter-Strike 2", "rike"));
    }

    #[test]
    fn scattered_characters_match_fuzzily() {
        assert_eq!(kind_of("Counter-Strike 2", "cntr"), Some(MatchKind::Fuzzy));
        assert_eq!(kind_of("Cyberpunk 2077", "cyber2"), Some(MatchKind::Fuzzy));
    }

    #[test]
    fn characters_out_of_order_do_not_match() {
        assert_eq!(kind_of("Counter-Strike 2", "rtnuoc"), None);
        assert_eq!(kind_of("Dota 2", "dota 3"), None);
    }

    #[test]
    fn a_query_longer_than_the_candidate_does_not_match() {
        assert_eq!(kind_of("Dota 2", "dota 2 reborn"), None);
    }

    #[test]
    fn a_shorter_name_wins_the_same_prefix() {
        // "dota" is more of "Dota 2" than it is of the test client, and that is the whole
        // difference between them at this stage.
        assert!(score_of("Dota 2", "dota") > score_of("Dota 2 Test Client", "dota"));
    }

    #[test]
    fn a_contiguous_fuzzy_run_beats_a_scattered_one() {
        assert!(score_of("Cyberpunk 2077", "cybe") > score_of("Cyberpunk 2077", "cbpk"));
    }

    #[test]
    fn non_ascii_names_fold_and_match() {
        assert_eq!(kind_of("Ōkami HD", "ōkami"), Some(MatchKind::Prefix));
        assert_eq!(
            kind_of("NieR:Automata", "automata"),
            Some(MatchKind::Substring)
        );
    }

    #[test]
    fn the_strongest_route_is_the_one_reported() {
        // "cs" is both the acronym and a fuzzy subsequence; acronym is the explanation a user
        // would give.
        assert_eq!(kind_of("Counter-Strike", "cs"), Some(MatchKind::Acronym));
    }
}
