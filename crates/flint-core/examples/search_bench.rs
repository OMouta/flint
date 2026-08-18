//! Measures how long a local query takes.
//!
//! `cargo run -p flint-core --release --example search_bench`
//!
//! Two libraries are measured: the one on this machine, if a Flint profile exists, and a
//! synthetic one several times larger. The first is what the number actually means today; the
//! second is the headroom, and it is the one that will catch a matching change that quietly
//! became quadratic.
//!
//! Release matters. A debug build measures the debug build, and the budget is about the product.

use std::time::{Duration, Instant};

use flint_core::clock::now_ms;
use flint_core::db::Database;
use flint_core::paths::AppPaths;
use flint_core::search::matching::{Haystack, Query};
use flint_core::search::rank::{self, UsageStats};
use flint_core::search::{IndexEntry, SearchIndex};
use flint_proto::library::{ItemKind, LaunchTarget};

/// The acceptance criterion: p95 under 10 ms.
const BUDGET: Duration = Duration::from_millis(10);

/// Rounds per query. Enough for a stable p95 without the run taking long enough to skip.
const ITERATIONS: usize = 200;

const WARMUP: usize = 20;

/// What the palette asks for.
const LIMIT: usize = 30;

/// Deliberately mixed: the cheap cases are what a user types most, and the expensive ones are
/// what a benchmark exists to catch.
const QUERIES: &[&str] = &[
    "c",                               // one letter, matches nearly everything
    "co",                              //
    "cou",                             //
    "counter",                         // a real prefix
    "cs",                              // an acronym
    "cs2",                             //
    "strike",                          // an inner word
    "cntr",                            // fuzzy, contiguous-ish
    "ctse",                            // fuzzy, scattered — the worst shape for the matcher
    "e",                               // the commonest letter there is
    "the",                             // matches many, ranks none well
    "zzzqqq",                          // matches nothing, so every entry is examined in full
    "counter-strike global offensive", // long, and longer than most names
];

fn main() {
    let installed = installed_library();

    // With a query, print what this machine would actually show. A benchmark that ranks
    // nothing usefully but does it quickly has measured the wrong thing, and this is the
    // cheapest way to keep an eye on that.
    if let Some(text) = std::env::args().nth(1) {
        match installed {
            Some(index) => show(&index, &text),
            None => println!("no local Flint profile found, so there is nothing to search"),
        }
        return;
    }

    match installed {
        Some(index) => report("installed library", &index),
        None => println!("no local Flint profile found; skipping the installed library\n"),
    }

    report("synthetic library", &synthetic(5_000));
}

/// Prints the ranked answer to one query.
fn show(index: &SearchIndex, text: &str) {
    let Some(query) = Query::new(text) else {
        println!("nothing to search for");
        return;
    };

    println!("== \"{text}\" against {} entries\n", index.len());

    for result in rank::search(index, &query, now_ms(), 10) {
        println!(
            "  {:>6.3}  {:<45} {:<12} {:?}",
            result.score, result.entry.display_name, result.entry.source, result.matched.kind,
        );
    }
}

/// Measures every query against one index and prints the distribution.
fn report(label: &str, index: &SearchIndex) {
    println!("== {label} — {} entries", index.len());

    let now = now_ms();
    let mut all = Vec::with_capacity(QUERIES.len() * ITERATIONS);
    let mut slowest = ("", Duration::ZERO);

    for text in QUERIES {
        let Some(query) = Query::new(text) else {
            continue;
        };

        for _ in 0..WARMUP {
            let _ = rank::search(index, &query, now, LIMIT);
        }

        let mut samples = Vec::with_capacity(ITERATIONS);
        let mut results = 0;

        for _ in 0..ITERATIONS {
            let started = Instant::now();
            let ranked = rank::search(index, &query, now, LIMIT);
            samples.push(started.elapsed());
            results = ranked.len();
        }

        samples.sort_unstable();
        let p95 = percentile(&samples, 95);

        println!(
            "  {:<34} {:>4} hits   p50 {:>8}   p95 {:>8}",
            format!("\"{text}\""),
            results,
            micros(percentile(&samples, 50)),
            micros(p95),
        );

        if p95 > slowest.1 {
            slowest = (text, p95);
        }

        all.extend(samples);
    }

    all.sort_unstable();
    let p95 = percentile(&all, 95);

    println!(
        "  overall: p50 {}  p95 {}  p99 {}  max {}",
        micros(percentile(&all, 50)),
        micros(p95),
        micros(percentile(&all, 99)),
        micros(all.last().copied().unwrap_or_default()),
    );
    println!(
        "  slowest query: \"{}\" at {}",
        slowest.0,
        micros(slowest.1)
    );
    println!(
        "  budget {}: {}\n",
        micros(BUDGET),
        if p95 <= BUDGET { "met" } else { "MISSED" }
    );
}

/// The index this machine would actually search, or `None` if Flint has never run here.
fn installed_library() -> Option<SearchIndex> {
    let paths = AppPaths::resolve().ok()?;
    let file = paths.database_file();
    if !file.exists() {
        return None;
    }

    let database = Database::open(&file).ok()?;
    SearchIndex::build(database.connection()).ok()
}

/// A library that looks like a real one: long names, shared words, repeated initials.
///
/// Random-looking names would be easier to match and would flatter the numbers — the expensive
/// case is names that nearly match.
fn synthetic(count: usize) -> SearchIndex {
    const FIRST: &[&str] = &[
        "Counter", "Cyber", "Dark", "Deep", "Elder", "Final", "Grand", "Half", "Hollow", "Iron",
        "Lost", "Metal", "Neon", "Rain", "Shadow", "Silent", "Space", "Star", "Steel", "Total",
    ];
    const SECOND: &[&str] = &[
        "Strike", "Punk", "Souls", "Rock", "Scrolls", "Fantasy", "Theft", "Life", "Knight",
        "Harvest", "Ark", "Gear", "World", "Code", "Tactics", "Hunter", "Program", "Citizen",
        "Division", "War",
    ];
    const THIRD: &[&str] = &[
        "",
        " 2",
        " III",
        " Remastered",
        " Deluxe Edition",
        " Online",
        " Legacy",
        " 2077",
        " Classic",
        " Definitive Edition",
    ];

    let mut index = SearchIndex::default();

    for n in 0..count {
        let name = format!(
            "{}{}{}",
            FIRST[n % FIRST.len()],
            SECOND[(n / FIRST.len()) % SECOND.len()],
            THIRD[(n / (FIRST.len() * SECOND.len())) % THIRD.len()],
        );

        // A tail of distinct suffixes, so the last few thousand are not exact duplicates of the
        // first few hundred.
        let name = format!("{name} {n}");

        index.insert(IndexEntry {
            id: format!("bench:{n}"),
            kind: if n % 3 == 0 {
                ItemKind::Game
            } else {
                ItemKind::Application
            },
            source: "bench".to_owned(),
            source_display_name: "Bench".to_owned(),
            name: Haystack::new(&name),
            display_name: name,
            launch: LaunchTarget::Url {
                url: format!("bench://{n}"),
            },
            icon_path: None,
            aliases: Vec::new(),
            favorite: n % 17 == 0,
            hidden: false,
            priority: 0,
            usage: UsageStats::default(),
        });
    }

    index
}

/// The `p`th percentile of a sorted sample.
fn percentile(sorted: &[Duration], p: usize) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }

    let at = (sorted.len() * p / 100).min(sorted.len() - 1);
    sorted[at]
}

fn micros(duration: Duration) -> String {
    format!("{:.3} ms", duration.as_secs_f64() * 1000.0)
}
