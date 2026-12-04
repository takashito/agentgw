//! Small text helpers shared across the crate.

/// The first `max` characters of `t`, with `…` added when anything was dropped.
pub fn truncate_chars(t: &str, max: usize) -> String {
    if t.chars().count() <= max {
        return t.to_string();
    }
    t.chars().take(max).chain(['…']).collect()
}
