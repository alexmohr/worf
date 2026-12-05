//! Matching entries against the search and sorting them.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use gtk4::{FlowBoxChild, Ordering, prelude::WidgetExt};
use regex::Regex;

use super::{ArcMenuMap, MenuItem};
use crate::config::{Config, MatchMethod, SortOrder};

pub(super) fn into_core_order(gtk_order: Ordering) -> core::cmp::Ordering {
    match gtk_order {
        Ordering::Smaller => core::cmp::Ordering::Less,
        Ordering::Larger => core::cmp::Ordering::Greater,
        _ => core::cmp::Ordering::Equal,
    }
}

pub(super) fn set_menu_visibility_for_search<T: Clone>(
    query: &str,
    items: &mut HashMap<FlowBoxChild, MenuItem<T>>,
    config: &Arc<RwLock<Config>>,
    search_ignored_words: Option<&Vec<Regex>>,
) {
    let (insensitive, match_method, fuzzy_min_score) = {
        let config = config.read().unwrap();
        (
            config.insensitive(),
            config.match_method(),
            config.fuzzy_min_score(),
        )
    };

    let query = if insensitive {
        query.to_lowercase()
    } else {
        query.to_owned()
    };
    let query = filtered_query(search_ignored_words, &query);

    // Fuzzy matching scores everything 0 against an empty query, so handle it here.
    if query.trim().is_empty() {
        for (fb, menu_item) in items.iter_mut() {
            menu_item.search_sort_score = menu_item.initial_sort_score;
            menu_item.visible = true;
            fb.set_visible(menu_item.visible);
        }
        return;
    }

    for (fb, menu_item) in items.iter_mut() {
        let mut label = menu_item.label.clone();
        let mut action = menu_item.action.clone().unwrap_or_default();
        if insensitive {
            label = label.to_lowercase();
            action = action.to_lowercase();
        }

        let (search_sort_score, visible) =
            search_score(&query, &label, &action, match_method, fuzzy_min_score);

        menu_item.search_sort_score = search_sort_score + menu_item.initial_sort_score;
        menu_item.visible = visible;
        fb.set_visible(menu_item.visible);
    }
}

/// Scores `label` and `action` against a non-empty `query`.
/// Returns the search score and whether the item is shown.
fn search_score(
    query: &str,
    label: &str,
    action: &str,
    match_method: MatchMethod,
    fuzzy_min_score: f64,
) -> (f64, bool) {
    let menu_item_search = format!("{action} {label}");
    match match_method {
        MatchMethod::Fuzzy => {
            let mut score = strsim::jaro_winkler(query, &menu_item_search);
            if score == 0.0 {
                score = -1.0;
            }

            (score, score > fuzzy_min_score && score > 0.0)
        }
        MatchMethod::Contains => {
            if menu_item_search.contains(query) {
                (match_quality(query, label, action), true)
            } else {
                (0.0, false)
            }
        }
        MatchMethod::MultiContains => {
            let terms: Vec<&str> = query.split(' ').filter(|t| !t.is_empty()).collect();
            if terms.iter().all(|t| menu_item_search.contains(t)) {
                #[allow(clippy::cast_precision_loss)] // a query has only a few terms
                let score = terms
                    .iter()
                    .map(|t| match_quality(t, label, action))
                    .sum::<f64>()
                    / terms.len().max(1) as f64;
                (score, true)
            } else {
                (0.0, false)
            }
        }
        MatchMethod::None => {
            (1.0, true) // items are always shown
        }
    }
}

/// Ranks how well `term` matches an item, in the range [0.1, 1.1).
///
/// The label is what the user sees, so a hit there ranks above a hit that
/// only appears in the action (for drun the `Exec` line, which for example
/// contains "lutris" for every game Lutris installed). Within the label and
/// the action, an exact match ranks above a prefix, a prefix above the start
/// of a word and that above any other substring. Matching both the label and
/// the action and matching closer to the start add a small bonus that never
/// lifts an item into the next tier.
///
/// All results lie less than 1 apart, which is the difference of one launch
/// in the drun cache, so frequently used items keep their place.
fn match_quality(term: &str, label: &str, action: &str) -> f64 {
    const BOTH_BONUS: f64 = 0.05;
    const POSITION_BONUS: f64 = 0.04;

    let label_tier = match_tier(term, label).map(|(tier, pos)| (tier + 0.6, pos));
    let action_tier = match_tier(term, action).map(|(tier, pos)| (tier + 0.2, pos));

    #[allow(clippy::cast_precision_loss)] // positions are small
    let position_bonus = |pos: usize| POSITION_BONUS / (1.0 + pos as f64);

    match (label_tier, action_tier) {
        (Some((tier, pos)), Some(_)) => tier + BOTH_BONUS + position_bonus(pos),
        (Some((tier, pos)), None) | (None, Some((tier, pos))) => tier + position_bonus(pos),
        // The term only matches across the boundary of action and label.
        (None, None) => 0.1,
    }
}

/// Returns the tier of the best match of `term` in `text` (0.1 for any
/// substring up to 0.4 for an exact match) and the byte position it was found at.
fn match_tier(term: &str, text: &str) -> Option<(f64, usize)> {
    if text == term {
        return Some((0.4, 0));
    }
    if text.starts_with(term) {
        return Some((0.3, 0));
    }

    let first = text.find(term)?;
    let word_start = text.match_indices(term).map(|(pos, _)| pos).find(|&pos| {
        text[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
    });
    Some(word_start.map_or((0.1, first), |pos| (0.2, pos)))
}

#[must_use]
pub fn filtered_query(search_ignored_words: Option<&Vec<Regex>>, query: &str) -> String {
    let mut query = query.to_owned();
    if let Some(s) = search_ignored_words.as_ref() {
        s.iter().for_each(|rgx| {
            query = rgx.replace_all(&query, "").to_string();
        });
    }
    query
}

pub(super) fn sort_flow_box_childs<T: Clone>(
    child1: &FlowBoxChild,
    child2: &FlowBoxChild,
    items_lock: &ArcMenuMap<T>,
) -> Ordering {
    // Hidden children go last, so they never get between visible ones.
    match (child1.is_visible(), child2.is_visible()) {
        (false, false) => return Ordering::Equal,
        (false, true) => return Ordering::Larger,
        (true, false) => return Ordering::Smaller,
        (true, true) => {}
    }

    let lock = items_lock.read().unwrap();
    sort_menu_items_by_score(lock.get(child1), lock.get(child2))
}

pub(super) fn sort_menu_items_by_score<T: Clone>(
    m1: Option<&MenuItem<T>>,
    m2: Option<&MenuItem<T>>,
) -> Ordering {
    match (m1, m2) {
        (Some(menu1), Some(menu2)) => {
            fn compare(a: f64, b: f64) -> Ordering {
                if a > b {
                    Ordering::Smaller
                } else if a < b {
                    Ordering::Larger
                } else {
                    Ordering::Equal
                }
            }

            if menu1.search_sort_score > 0.0 || menu2.search_sort_score > 0.0 {
                compare(menu1.search_sort_score, menu2.search_sort_score)
            } else {
                compare(menu1.initial_sort_score, menu2.initial_sort_score)
            }
        }
        (Some(_), None) => Ordering::Larger,
        (None, Some(_)) => Ordering::Smaller,
        (None, None) => Ordering::Equal,
    }
}

/// Sorts menu items in alphabetical order, while maintaining the initial score
pub fn apply_sort<T: Clone>(items: &mut [MenuItem<T>], order: &SortOrder) {
    match order {
        SortOrder::Default => {}
        SortOrder::Alphabetical => {
            // we won't deal w/ enough items that this matters
            #[allow(clippy::cast_precision_loss)]
            let item_count = items.len() as f64;
            let special_score = item_count;
            // The alphabetical position is only a tie-breaker. All positions together
            // stay below 1e-6, so they do not outweigh the search score (0..1).
            let regular_step = 1e-6 / item_count.max(1.0);
            let mut regular_score = 0.0;
            items.sort_by(|l, r| r.label.cmp(&l.label));

            for item in items.iter_mut() {
                if item.initial_sort_score == 0.0 {
                    item.initial_sort_score += regular_score;
                    regular_score += regular_step;
                } else {
                    item.initial_sort_score += special_score;
                }
            }

            items.sort_by(|l, r| into_core_order(sort_menu_items_by_score(Some(l), Some(r))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank<'a>(query: &str, method: MatchMethod, items: &[(&'a str, &str)]) -> Vec<&'a str> {
        let mut scored: Vec<(f64, &str)> = items
            .iter()
            .filter_map(|(label, action)| {
                let (score, visible) = search_score(
                    query,
                    &label.to_lowercase(),
                    &action.to_lowercase(),
                    method,
                    0.0,
                );
                visible.then_some((score, *label))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.into_iter().map(|(_, label)| label).collect()
    }

    #[test]
    fn label_match_ranks_above_action_match() {
        let items = [
            ("Removable Drives and Media", "thunar-volman-settings"),
            ("Thunar Preferences", "thunar-settings"),
            ("Bulk Rename", "thunar --bulk-rename %F"),
            ("Thunar File Manager", "thunar %F"),
        ];
        for method in [MatchMethod::Contains, MatchMethod::MultiContains] {
            let ranked = rank("thunar", method, &items);
            assert_eq!(ranked.len(), 4);
            let mut top = ranked[..2].to_vec();
            top.sort_unstable();
            assert_eq!(top, ["Thunar File Manager", "Thunar Preferences"]);
        }
    }

    #[test]
    fn exact_label_ranks_first() {
        let items = [
            (
                "DELTARUNE",
                "env LUTRIS_SKIP_INIT=1 lutris lutris:rungameid/1",
            ),
            (
                "Mortal Kombat 1",
                "env LUTRIS_SKIP_INIT=1 lutris lutris:rungameid/2",
            ),
            ("Lutris", "lutris %U"),
        ];
        let ranked = rank("lutris", MatchMethod::MultiContains, &items);
        assert_eq!(ranked[0], "Lutris");
        assert_eq!(ranked.len(), 3);
    }

    #[test]
    fn prefix_ranks_above_word_start_above_substring() {
        let items = [
            ("Manage Disks", "gnome-disks"),
            ("Kdisk", "kdisk"),
            ("Disk Usage Analyzer", "baobab"),
        ];
        let ranked = rank("disk", MatchMethod::Contains, &items);
        assert_eq!(ranked, ["Disk Usage Analyzer", "Manage Disks", "Kdisk"]);
    }

    #[test]
    fn earlier_word_start_ranks_higher() {
        let items = [("Open the Terminal", "a"), ("My Terminal", "b")];
        let ranked = rank("terminal", MatchMethod::Contains, &items);
        assert_eq!(ranked, ["My Terminal", "Open the Terminal"]);
    }

    #[test]
    fn scores_span_less_than_one_launch() {
        let best = match_quality("a", "a", "a");
        let worst = match_quality("b a", "a", "b");
        assert!(best < 1.1);
        assert!(worst >= 0.1);
        assert!(best - worst < 1.0);
    }

    #[test]
    fn visibility_is_unchanged() {
        let items = [("Firefox", "firefox %u"), ("Files", "nautilus")];
        assert_eq!(rank("fox", MatchMethod::Contains, &items), ["Firefox"]);
        assert_eq!(rank("x f", MatchMethod::MultiContains, &items), ["Firefox"]);
        assert_eq!(rank("chrome", MatchMethod::Contains, &items).len(), 0);
        assert_eq!(rank("u x", MatchMethod::MultiContains, &items).len(), 1);
    }
}
