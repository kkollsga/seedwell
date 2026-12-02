//! The user's content groups as the app shows them (SPEC §7.1, Settings › Rules › Folders by content): which group a
//! torrent is in, and the icons a group can have. Where a torrent is in a group, the group's name and icon show where
//! its category's label and symbol show (the row's pill, the notifier's pill, Get Info, the chooser's line); the
//! category stays in the pill's help and in Get Info, because it still decides the list's filter and detection.

use seedwell_state::rules::{CONTENT_ICONS, ContentIndex, RuleSet, TorrentAttrs, content_icon};
use seedwell_state::trackers::TrackerProfiles;

use crate::settings::category_from;
use crate::types::Category;

/// The content group a torrent is in: its name and icon id (one of [`content_icons`]; each app maps the id to a symbol
/// of its own).
#[derive(Clone, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct ContentTag {
    pub id: String,
    pub name: String,
    pub icon: String,
}

/// One icon a content group can have, for the editor's grid.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ContentIconChoice {
    pub id: String,
    /// Its name in words (the grid's help).
    pub title: String,
}

/// Every icon a content group can have, in the editor's order. Each app maps the ids to its own symbols.
#[uniffi::export]
pub fn content_icons() -> Vec<ContentIconChoice> {
    CONTENT_ICONS.iter().map(|(id, title)| ContentIconChoice { id: (*id).into(), title: (*title).into() }).collect()
}

/// The group of a torrent named `name`. `tracker_id` is the row's tracker (a favorite's id counts; `public`, an
/// automatic tracker or none is "no profile").
pub(crate) fn tag_of(rules: &RuleSet, profiles: &TrackerProfiles, name: &str, category: Category, private: bool, tracker_id: Option<&str>) -> Option<ContentTag> {
    let profile = tracker_id.filter(|t| profiles.get(t).is_some());
    let a = TorrentAttrs { tracker: profile, linked_rule: None, private, category: category_from(category), name };
    rules.content_for(&a).map(|c| ContentTag { id: c.id.clone(), name: c.name.clone(), icon: content_icon(&c.icon).into() })
}

/// The group of a torrent, asked of an index made once for many rows (each name keyed once, the terms never again).
pub(crate) fn tag_in(index: &ContentIndex<'_>, profiles: &TrackerProfiles, name: &str, category: Category, private: bool, tracker_id: Option<&str>) -> Option<ContentTag> {
    let profile = tracker_id.filter(|t| profiles.get(t).is_some());
    let a = TorrentAttrs { tracker: profile, linked_rule: None, private, category: category_from(category), name };
    index.group_for(&a).map(|c| ContentTag { id: c.id.clone(), name: c.name.clone(), icon: content_icon(&c.icon).into() })
}

/// Sets `content` on every row of `rows` (a list from the engine or the mock).
pub(crate) fn tag_rows<'a>(rules: &RuleSet, profiles: &TrackerProfiles, rows: impl IntoIterator<Item = &'a mut crate::types::TransferRow>) {
    if rules.content.is_empty() {
        for r in rows {
            r.content = None;
        }
        return;
    }
    let index = rules.content_index();
    for r in rows {
        r.content = tag_in(&index, profiles, &r.name, r.category, r.is_private, Some(&r.tracker_id));
    }
}

/// Every row list of a snapshot, tagged.
pub(crate) fn tag_snapshot(rules: &RuleSet, profiles: &TrackerProfiles, s: &mut crate::types::Snapshot) {
    let lists = [
        &mut s.downloading,
        &mut s.queued,
        &mut s.recent,
        &mut s.hidden_downloading,
        &mut s.hidden_queued,
        &mut s.hidden_recent,
        &mut s.sharing_busiest,
    ];
    for l in lists {
        tag_rows(rules, profiles, l.iter_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedwell_state::rules::ContentRule;

    fn reality() -> RuleSet {
        let mut rs = RuleSet::default();
        rs.add_content(ContentRule { id: "reality".into(), name: "Reality".into(), icon: "reality".into(), terms: vec!["below deck".into()], ..ContentRule::default() }).unwrap();
        rs
    }

    /// Failure: a row of the group was not tagged, a row outside it was, or a group with an icon this build does not
    /// know reached the host with that id (it has no symbol for it).
    #[test]
    fn rows_of_the_group_carry_its_name_and_a_known_icon() {
        let rs = reality();
        let p = TrackerProfiles::default();
        let t = tag_of(&rs, &p, "Below.Deck.S11E02", Category::Tv, false, Some("public")).unwrap();
        assert_eq!((t.name.as_str(), t.icon.as_str()), ("Reality", "reality"));
        assert!(tag_of(&rs, &p, "Other.Show", Category::Tv, false, Some("public")).is_none());
        let mut odd = rs.clone();
        odd.content[0].icon = "spaceship".into();
        assert_eq!(tag_of(&odd, &p, "BelowDeck", Category::Tv, false, None).unwrap().icon, seedwell_state::rules::DEFAULT_CONTENT_ICON);
    }

    #[test]
    fn the_icon_list_is_the_state_crates() {
        let icons = content_icons();
        assert_eq!(icons.len(), CONTENT_ICONS.len());
        assert!(icons.iter().all(|i| !i.title.is_empty()));
    }
}
