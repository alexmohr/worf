//! Matching entries against the search and sorting them.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use gtk4::{FlowBoxChild, Ordering, prelude::WidgetExt};
use regex::Regex;

use super::{ArcMenuMap, MenuItem};
use crate::config::{Config, MatchMethod, SortOrder};

/// Where a search matched an item. Items sort by tier first, so a match in
/// the label always ranks above a match that is only in the action, no
/// matter how often the items were launched.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MatchTier {
    /// No search, or a method without tiers (fuzzy, none).
    #[default]
    None,
    /// Only the action matches, or the match spans action and label.
    Action,
    /// The label contains the search, but does not start with it.
    Label,
    /// The label is the search or starts with it.
    LabelPrefix,
}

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
            menu_item.search_tier = MatchTier::None;
            menu_item.visible = true;
            fb.set_visible(menu_item.visible);
        }
        return;
    }

    for (fb, menu_item) in items.iter_mut() {
        apply_search(
            menu_item,
            &query,
            insensitive,
            match_method,
            fuzzy_min_score,
        );
        fb.set_visible(menu_item.visible);
    }
}

/// Updates the search score, tier and visibility of `menu_item` for a
/// non-empty `query`.
fn apply_search<T: Clone>(
    menu_item: &mut MenuItem<T>,
    query: &str,
    insensitive: bool,
    match_method: MatchMethod,
    fuzzy_min_score: f64,
) {
    let mut label = menu_item.label.clone();
    let mut action = menu_item.action.clone().unwrap_or_default();
    if insensitive {
        label = label.to_lowercase();
        action = action.to_lowercase();
    }

    let (search_sort_score, search_tier, visible) =
        search_score(query, &label, &action, match_method, fuzzy_min_score);

    menu_item.search_sort_score = search_sort_score + menu_item.initial_sort_score;
    menu_item.search_tier = search_tier;
    menu_item.visible = visible;
}

/// Scores `label` and `action` against a non-empty `query`.
/// Returns the search score, the match tier and whether the item is shown.
fn search_score(
    query: &str,
    label: &str,
    action: &str,
    match_method: MatchMethod,
    fuzzy_min_score: f64,
) -> (f64, MatchTier, bool) {
    let menu_item_search = format!("{action} {label}");
    match match_method {
        MatchMethod::Fuzzy => {
            let mut score = strsim::jaro_winkler(query, &menu_item_search);
            if score == 0.0 {
                score = -1.0;
            }

            (
                score,
                MatchTier::None,
                score > fuzzy_min_score && score > 0.0,
            )
        }
        MatchMethod::Contains => {
            if menu_item_search.contains(query) {
                let (score, tier) = match_quality(query, label, action);
                (score, tier, true)
            } else {
                (0.0, MatchTier::None, false)
            }
        }
        MatchMethod::MultiContains => {
            let terms: Vec<&str> = query.split(' ').filter(|t| !t.is_empty()).collect();
            if !terms.iter().all(|t| menu_item_search.contains(t)) {
                (0.0, MatchTier::None, false)
            } else if label.starts_with(query.trim()) {
                // The whole search is the label or its prefix, so it is as good a
                // match as with Contains and must not be split into words.
                let (score, tier) = match_quality(query.trim(), label, action);
                (score, tier, true)
            } else {
                let matches: Vec<(f64, MatchTier)> = terms
                    .iter()
                    .map(|t| match_quality(t, label, action))
                    .collect();
                #[allow(clippy::cast_precision_loss)] // a query has only a few terms
                let score =
                    matches.iter().map(|(score, _)| score).sum::<f64>() / matches.len() as f64;
                // The weakest word decides the tier, so a word found only in the
                // action cannot ride on another word that matches the label.
                let tier = matches
                    .iter()
                    .map(|&(_, tier)| tier)
                    .min()
                    .unwrap_or_default();
                (score, tier, true)
            }
        }
        MatchMethod::None => {
            (1.0, MatchTier::None, true) // items are always shown
        }
    }
}

/// Returns the tier of a match of `term` and a score in the range [0.1, 1.1)
/// that ranks matches within a tier.
///
/// The label is what the user sees, so a hit there ranks above a hit that
/// only appears in the action (for drun the `Exec` line, which for example
/// contains "lutris" for every game Lutris installed). Within the label and
/// the action, an exact match ranks above a prefix, a prefix above the start
/// of a word and that above any other substring. Matching both the label and
/// the action and matching closer to the start add a small bonus that never
/// lifts an item past the next better kind of match.
///
/// All scores lie less than 1 apart, which is the difference of one launch
/// in the drun cache, so within a tier frequently used items come first.
fn match_quality(term: &str, label: &str, action: &str) -> (f64, MatchTier) {
    const BOTH_BONUS: f64 = 0.05;
    const POSITION_BONUS: f64 = 0.04;

    // match_tier rates a prefix 0.3, shifted into the label range.
    const LABEL_PREFIX: f64 = 0.3 + 0.6;

    let label_tier = match_tier(term, label).map(|(tier, pos)| (tier + 0.6, pos));
    let action_tier = match_tier(term, action).map(|(tier, pos)| (tier + 0.2, pos));

    #[allow(clippy::cast_precision_loss)] // positions are small
    let position_bonus = |pos: usize| POSITION_BONUS / (1.0 + pos as f64);

    let score = match (label_tier, action_tier) {
        (Some((tier, pos)), Some(_)) => tier + BOTH_BONUS + position_bonus(pos),
        (Some((tier, pos)), None) | (None, Some((tier, pos))) => tier + position_bonus(pos),
        // The term only matches across the boundary of action and label.
        (None, None) => 0.1,
    };
    let tier = match label_tier {
        Some((tier, _)) if tier >= LABEL_PREFIX => MatchTier::LabelPrefix,
        Some(_) => MatchTier::Label,
        None => MatchTier::Action,
    };
    (score, tier)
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
                match menu2.search_tier.cmp(&menu1.search_tier) {
                    core::cmp::Ordering::Less => Ordering::Smaller,
                    core::cmp::Ordering::Greater => Ordering::Larger,
                    core::cmp::Ordering::Equal => {
                        compare(menu1.search_sort_score, menu2.search_sort_score)
                    }
                }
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

    /// Searches `items` given as (label, action, launches) and returns the
    /// labels of the shown items in the order the menu sorts them.
    fn rank<'a>(query: &str, method: MatchMethod, items: &[(&'a str, &str, u32)]) -> Vec<&'a str> {
        let mut menu: Vec<MenuItem<()>> = items
            .iter()
            .map(|(label, action, launches)| {
                let mut item = MenuItem::new(
                    (*label).to_owned(),
                    None,
                    Some((*action).to_owned()),
                    Vec::new(),
                    None,
                    f64::from(*launches),
                    None,
                );
                apply_search(&mut item, query, true, method, 0.0);
                item
            })
            .filter(|item| item.visible)
            .collect();
        menu.sort_by(|l, r| into_core_order(sort_menu_items_by_score(Some(l), Some(r))));
        menu.iter()
            .map(|item| {
                items
                    .iter()
                    .find(|(label, _, _)| *label == item.label)
                    .unwrap()
                    .0
            })
            .collect()
    }

    #[test]
    fn label_match_ranks_above_action_match() {
        let items = [
            ("Removable Drives and Media", "thunar-volman-settings", 0),
            ("Thunar Preferences", "thunar-settings", 0),
            ("Bulk Rename", "thunar --bulk-rename %F", 0),
            ("Thunar File Manager", "thunar %F", 0),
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
    fn label_prefix_ranks_above_launched_action_matches() {
        let items = [
            (
                "DELTARUNE",
                "env LUTRIS_SKIP_INIT=1 lutris lutris:rungameid/1",
                12,
            ),
            (
                "Mortal Kombat 1",
                "env LUTRIS_SKIP_INIT=1 lutris lutris:rungameid/2",
                3,
            ),
            (
                "Split Fiction",
                "env LUTRIS_SKIP_INIT=1 lutris lutris:rungameid/3",
                1,
            ),
            ("Lutris", "lutris %U", 0),
        ];
        for method in [MatchMethod::Contains, MatchMethod::MultiContains] {
            let ranked = rank("lutris", method, &items);
            assert_eq!(
                ranked,
                ["Lutris", "DELTARUNE", "Mortal Kombat 1", "Split Fiction"]
            );
        }
    }

    #[test]
    fn label_ranks_above_launched_action_match() {
        let items = [
            ("Bulk Rename", "thunar --bulk-rename %F", 5),
            ("Open with Thunar", "thunar-open %F", 0),
        ];
        let ranked = rank("thunar", MatchMethod::Contains, &items);
        assert_eq!(ranked, ["Open with Thunar", "Bulk Rename"]);
    }

    #[test]
    fn launches_order_items_within_a_tier() {
        let items = [
            ("Firefox", "firefox %u", 0),
            (
                "Firefox Developer Edition",
                "firefox-developer-edition %u",
                4,
            ),
            ("Firefox Nightly", "firefox-nightly %u", 1),
        ];
        let ranked = rank("firefox", MatchMethod::Contains, &items);
        assert_eq!(
            ranked,
            ["Firefox Developer Edition", "Firefox Nightly", "Firefox"]
        );
    }

    #[test]
    fn prefix_ranks_above_word_start_above_substring() {
        let items = [
            ("Manage Disks", "gnome-disks", 0),
            ("Kdisk", "kdisk", 0),
            ("Disk Usage Analyzer", "baobab", 0),
        ];
        let ranked = rank("disk", MatchMethod::Contains, &items);
        assert_eq!(ranked, ["Disk Usage Analyzer", "Manage Disks", "Kdisk"]);
    }

    #[test]
    fn earlier_word_start_ranks_higher() {
        let items = [("Open the Terminal", "a", 0), ("My Terminal", "b", 0)];
        let ranked = rank("terminal", MatchMethod::Contains, &items);
        assert_eq!(ranked, ["My Terminal", "Open the Terminal"]);
    }

    #[test]
    fn multi_contains_uses_the_weakest_word_for_the_tier() {
        let items = [
            ("Steam Game", "steam steam://rungameid/1", 0),
            ("Steam", "steam %U game", 0),
        ];
        // "game" is in the label of the first entry only, "steam" in both.
        let ranked = rank("steam game", MatchMethod::MultiContains, &items);
        assert_eq!(ranked, ["Steam Game", "Steam"]);
    }

    #[test]
    fn multi_contains_whole_search_as_label_prefix_is_top_tier() {
        let items = [
            ("Open File in Thunar", "thunar-open %F", 5),
            ("Thunar File Manager", "thunar %F", 0),
        ];
        let (_, tier, _) = search_score(
            "thunar file",
            "thunar file manager",
            "thunar %f",
            MatchMethod::MultiContains,
            0.0,
        );
        assert_eq!(tier, MatchTier::LabelPrefix);
        let ranked = rank("thunar file", MatchMethod::MultiContains, &items);
        assert_eq!(ranked, ["Thunar File Manager", "Open File in Thunar"]);
    }

    #[test]
    fn scores_span_less_than_one_launch() {
        let (best, best_tier) = match_quality("a", "a", "a");
        let (worst, worst_tier) = match_quality("b a", "a", "b");
        assert_eq!(best_tier, MatchTier::LabelPrefix);
        assert_eq!(worst_tier, MatchTier::Action);
        assert!(best < 1.1);
        assert!(worst >= 0.1);
        assert!(best - worst < 1.0);
    }

    #[test]
    fn visibility_is_unchanged() {
        let items = [("Firefox", "firefox %u", 0), ("Files", "nautilus", 0)];
        assert_eq!(rank("fox", MatchMethod::Contains, &items), ["Firefox"]);
        assert_eq!(rank("x f", MatchMethod::MultiContains, &items), ["Firefox"]);
        assert_eq!(rank("chrome", MatchMethod::Contains, &items).len(), 0);
        assert_eq!(rank("u x", MatchMethod::MultiContains, &items).len(), 1);
    }
}
