//! Wall-clock time.
//!
//! Everything Flint stores or ranks by time uses Unix milliseconds UTC. Reading the clock lives
//! here so the subsystems that need "now" agree on what it means, and so the ones that must be
//! reproducible — ranking, in particular — take it as a parameter instead.

/// The current time in Unix milliseconds.
///
/// A clock before the epoch is reported as 0 rather than as a negative time: nothing downstream
/// has a use for a negative timestamp, and a machine with a badly wrong clock should produce a
/// strange ordering, not an arithmetic surprise.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(i64::MAX as u128) as i64
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_reads_as_a_recent_moment() {
        // 2024-01-01, comfortably in the past for any machine this runs on.
        assert!(now_ms() > 1_704_067_200_000);
    }
}
