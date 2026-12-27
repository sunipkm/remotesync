//! Which desk is used, of those whose devices are reachable.

use super::Desk;

/// A desk just arranged stays in use this long with none of its devices
/// reachable yet (their links take a moment).
const GRACE_MS: u64 = 2 * 60 * 1000;

/// The desk to use. First of the complete desks, whose devices are all
/// `reachable` directly (with one missing, the others may not touch: the
/// middle one of three, say); then of those with any device reachable.
/// Of either: the one chosen last, then the one with the most devices
/// reachable, then the one used last. With none reachable, `current` while
/// it was used in the last [`GRACE_MS`], else none.
pub(super) fn pick_desk(
    desks: &[Desk],
    reachable: impl Fn(&str) -> bool,
    current: Option<&str>,
    now: u64,
) -> Option<String> {
    let counted: Vec<(usize, bool, &Desk)> = desks
        .iter()
        .map(|d| {
            let n = d.screens.iter().filter(|s| reachable(&s.device)).count();
            (n, n > 0 && n == d.screens.len(), d)
        })
        .filter(|(n, _, _)| *n > 0)
        .collect();
    let best = |complete_only: bool| {
        counted
            .iter()
            .filter(|(_, complete, _)| *complete || !complete_only)
            .max_by_key(|(n, _, d)| (d.chosen, *n, d.used))
            .map(|(_, _, d)| d.id.clone())
    };
    if let Some(id) = best(true).or_else(|| best(false)) {
        return Some(id);
    }
    current
        .and_then(|c| desks.iter().find(|d| d.id == c))
        .filter(|d| now.saturating_sub(d.used) < GRACE_MS)
        .map(|d| d.id.clone())
}

/// The desks that may be used after disconnecting from all of them: those
/// with a device `reachable` that isn't one of the devices `left` then, and
/// `current`, in use since.
pub(super) fn desks_elsewhere(
    desks: &[Desk],
    left: &[String],
    reachable: impl Fn(&str) -> bool,
    current: Option<&str>,
) -> Vec<Desk> {
    desks
        .iter()
        .filter(|d| {
            Some(d.id.as_str()) == current
                || d.screens
                    .iter()
                    .any(|s| !left.contains(&s.device) && reachable(&s.device))
        })
        .cloned()
        .collect()
}
