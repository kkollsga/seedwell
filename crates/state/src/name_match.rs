//! Matching a torrent's name against the names of a content group (SPEC §7.1, "Folders by content"): the one place
//! that decides whether "below deck" matches `Below.Deck.S11E02.1080p`. The engine (placing and seeding a torrent),
//! the app's rows and the Rules editor's preview all call it, so they always agree.
//!
//! Both sides are reduced to a *key*: lowercase, accents folded (`é` → `e`, `ß` → `ss`, `æ` → `ae`), and every
//! character that is not a letter or a digit dropped (spaces, `.`, `_`, `-`, brackets, apostrophes). A term matches
//! when its key is found anywhere in the name's key. So "below deck" matches "Below.Deck", "below_deck",
//! "Below-Deck" and "BelowDeck"; it also matches inside a longer word ("deck" matches "Tdeckhand"), which is why the
//! editor warns about terms shorter than [`SHORT_TERM`] characters.
//!
//! Cost: one pass over the name (its key is made once per torrent and reused for every term), then a substring search
//! per term. No allocation per term once the keys exist.

/// A term whose key is shorter than this matches too much by accident; the editor says so.
pub const SHORT_TERM: usize = 3;

thread_local! {
    /// Strings keyed on this thread: what the cost tests count (a name or a term keyed once per pass, not once per
    /// torrent and group and entry).
    static KEYED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many strings this thread has keyed so far.
pub fn keyed_count() -> u64 {
    KEYED.with(std::cell::Cell::get)
}

fn count_keyed() {
    KEYED.with(|k| k.set(k.get() + 1));
}

/// The key of `s`: lowercase letters and digits only, accents folded.
pub fn name_key(s: &str) -> String {
    count_keyed();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        push_key(c, &mut out);
    }
    out
}

fn push_key(c: char, out: &mut String) {
    if c.is_ascii_alphanumeric() {
        out.push(c.to_ascii_lowercase());
        return;
    }
    if c.is_ascii() {
        return;
    }
    if let Some(f) = fold(c) {
        out.push_str(f);
        return;
    }
    if c.is_alphanumeric() {
        // Other scripts (Cyrillic, Greek, CJK…): lowercase, kept as they are.
        out.extend(c.to_lowercase());
    }
}

/// The plain Latin letters of an accented one (Latin-1 Supplement and Latin Extended-A), lowercase.
fn fold(c: char) -> Option<&'static str> {
    Some(match c {
        'À'..='Å' | 'à'..='å' | 'Ā'..='ą' => "a",
        'Æ' | 'æ' => "ae",
        'Ç' | 'ç' | 'Ć'..='č' => "c",
        'Ð' | 'ð' | 'Ď'..='đ' => "d",
        'È'..='Ë' | 'è'..='ë' | 'Ē'..='ě' => "e",
        'Ĝ'..='ģ' => "g",
        'Ĥ'..='ħ' => "h",
        'Ì'..='Ï' | 'ì'..='ï' | 'Ĩ'..='ı' => "i",
        'Ĳ' | 'ĳ' => "ij",
        'Ĵ' | 'ĵ' => "j",
        'Ķ'..='ĸ' => "k",
        'Ĺ'..='ł' => "l",
        'Ñ' | 'ñ' | 'Ń'..='ŋ' => "n",
        'Ò'..='Ö' | 'Ø' | 'ò'..='ö' | 'ø' | 'Ō'..='ő' => "o",
        'Œ' | 'œ' => "oe",
        'Ŕ'..='ř' => "r",
        'Ś'..='š' => "s",
        'ß' => "ss",
        'Ţ'..='ŧ' => "t",
        'Þ' | 'þ' => "th",
        'Ù'..='Ü' | 'ù'..='ü' | 'Ũ'..='ų' => "u",
        'Ŵ' | 'ŵ' => "w",
        'Ý' | 'ý' | 'ÿ' | 'Ŷ'..='Ÿ' => "y",
        'Ź'..='ž' => "z",
        _ => return None,
    })
}

/// Does any of `terms` match a name whose key is `name_key`? Terms with an empty key never match. Keys every term:
/// for many names, key the terms once ([`name_key`]) and use [`any_key_matches`].
pub fn any_term_matches<'a>(name_key: &str, terms: impl IntoIterator<Item = &'a str>) -> bool {
    let mut key = String::new();
    terms.into_iter().any(|t| {
        count_keyed();
        key.clear();
        for c in t.chars() {
            push_key(c, &mut key);
        }
        !key.is_empty() && name_key.contains(key.as_str())
    })
}

/// Does any of the term keys `keys` (made with [`name_key`]) match a name whose key is `name_key`? Empty keys never
/// match.
pub fn any_key_matches(name_key: &str, keys: &[String]) -> bool {
    keys.iter().any(|k| !k.is_empty() && name_key.contains(k.as_str()))
}

/// Does `term` match `name`? (Both are keyed here; for many terms or names, key the name once and use
/// [`any_term_matches`].)
pub fn term_matches(name: &str, term: &str) -> bool {
    any_term_matches(&name_key(name), [term])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Failure: the user's own example missed a spelling. "below deck" must match every way a release names it.
    #[test]
    fn the_users_example_matches_every_separator_and_case() {
        for name in [
            "Below.Deck.S11E02.1080p.WEB.h264-GROUP",
            "below_deck_s11e02",
            "Below-Deck S11E02",
            "BelowDeck.S11E02",
            "Below Deck (2013) Season 11",
            "[TV] BELOW DECK - 11x02",
        ] {
            assert!(term_matches(name, "below deck"), "{name}");
            assert!(term_matches(name, "Below.Deck"), "{name}: the term's own separators do not matter either");
        }
        for name in ["Below.Sea.Deck", "Bellow Deck", "Deck Below"] {
            assert!(!term_matches(name, "below deck"), "{name}");
        }
    }

    /// Failure: an accented title in the name or the term missed its plain spelling, or the other way round.
    #[test]
    fn accents_fold_both_ways() {
        assert!(term_matches("Pokémon.S01E01", "pokemon"));
        assert!(term_matches("Pokemon.S01E01", "Pokémon"));
        assert!(term_matches("Les.Misérables.2012", "les miserables"));
        assert!(term_matches("Straße.der.Lieder", "strasse"));
        assert!(term_matches("Ærø.Dokumentar", "aero"));
        assert!(term_matches("Łódź.Story", "lodz"));
        // Other scripts are kept, lowercased.
        assert!(term_matches("Война.и.мир", "война и мир"));
        assert!(term_matches("Война.и.мир", "ВОЙНА"));
    }

    /// Documented behaviour, not a bug: a term found inside a longer word matches ("deck" in "Tdeckhand"). The
    /// editor warns about short terms because of it.
    #[test]
    fn a_term_inside_a_longer_word_matches() {
        assert!(term_matches("Tdeckhand.Diaries", "deck"));
        assert!(term_matches("Masterchef.Australia", "chef"));
    }

    /// Failure: an empty term (or one of only punctuation) matched every torrent.
    #[test]
    fn empty_and_punctuation_only_terms_match_nothing() {
        for t in ["", "   ", "...", "-_-", "()"] {
            assert!(!term_matches("Anything at all", t), "{t:?}");
        }
        assert!(!any_term_matches(&name_key("Anything"), [] as [&str; 0]));
        // A short term still matches: it is only warned about.
        assert!(term_matches("QI.S20E01", "qi"));
        assert_eq!(name_key(" Q.I "), "qi");
        assert!(name_key("qi").chars().count() < SHORT_TERM);
    }

    #[test]
    fn keys_drop_separators_and_brackets() {
        assert_eq!(name_key("The [Great] British_Bake-Off (2010)"), "thegreatbritishbakeoff2010");
        assert_eq!(name_key(""), "");
    }
}
