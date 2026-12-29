//! The word filter: words a cheer's name and message may not show on
//! stream. A blocked word is replaced by as many `*`, on the overlay and on
//! Streamlabs; the ledger and the app keep what the viewer wrote.
//!
//! Deliberately rudimentary: whole words, ignoring case, where a word is a
//! run of letters and digits, so punctuation around or inside one splits it
//! ("f.o.o" is three words). No misspellings, look-alike letters or words
//! run together; an entry ending in `*` matches any word it begins.
//!
//! The streamer's list starts as [`built_in`] ([`crate::user_value::BlockedWords`])
//! and is theirs to change, adding or removing words.

use std::sync::{Arc, RwLock};

/// The list a new wallet starts with: `blocked-words.txt`.
const BUILT_IN: &str = include_str!("blocked-words.txt");

/// The built-in list, one entry each.
pub fn built_in() -> Vec<String> {
    parse(BUILT_IN)
}

/// The entries in `text`: one per line or separated by spaces or commas,
/// lowercased, without `#` comments, duplicates or empty ones, in order.
pub fn parse(text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        for word in line.split(|c: char| c.is_whitespace() || c == ',') {
            let word = word.trim().to_lowercase();
            // A bare `*` would hide every word.
            if word.is_empty() || word == "*" || words.contains(&word) {
                continue;
            }
            words.push(word);
        }
    }
    words
}

/// The streamer's blocked words, shared by everything that shows cheers, so
/// a change applies at once.
#[derive(Clone, Debug)]
pub struct Blocked(Arc<RwLock<Arc<[String]>>>);

impl Default for Blocked {
    /// The built-in list.
    fn default() -> Blocked {
        Blocked::new(built_in())
    }
}

impl Blocked {
    pub fn new(words: Vec<String>) -> Blocked {
        Blocked(Arc::new(RwLock::new(words.into())))
    }

    /// Replaces the list, for every holder.
    pub fn set(&self, words: Vec<String>) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = words.into();
    }

    /// `text` with each blocked word replaced by as many `*`.
    pub fn mask(&self, text: &str) -> String {
        let words = self
            .0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        mask(&words, text)
    }
}

fn mask(blocked: &[String], text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if is_blocked(blocked, word) {
            out.extend(word.chars().map(|_| '*'));
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_alphanumeric() {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn is_blocked(blocked: &[String], word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let word = word.to_lowercase();
    blocked.iter().any(|entry| match entry.strip_suffix('*') {
        Some(prefix) => word.starts_with(prefix),
        None => word == *entry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(words: &str) -> Blocked {
        Blocked::new(parse(words))
    }

    #[test]
    fn hides_whole_words_whatever_their_case() {
        let filter = blocked("darn\nheck*");
        assert_eq!(filter.mask("Darn it, DARN!"), "**** it, ****!");
        assert_eq!(filter.mask("darned darnit"), "darned darnit");
        assert_eq!(filter.mask("Heckin' heck heckle"), "******' **** ******");
        assert_eq!(filter.mask("what the heck."), "what the ****.");
        // Punctuation splits a word; no more than that is undone.
        assert_eq!(
            filter.mask("d.a.r.n d-a-r-n darn-it"),
            "d.a.r.n d-a-r-n ****-it"
        );
        // A combining mark isn't a letter, so it ends a word.
        assert_eq!(filter.mask("dærn darn\u{301}"), "dærn ****\u{301}");
        assert_eq!(filter.mask(""), "");
    }

    #[test]
    fn a_change_applies_to_every_holder() {
        let filter = blocked("darn");
        let elsewhere = filter.clone();
        filter.set(parse("heck"));
        assert_eq!(elsewhere.mask("darn heck"), "darn ****");
        filter.set(Vec::new());
        assert_eq!(elsewhere.mask("darn heck"), "darn heck");
    }

    #[test]
    fn reads_a_list() {
        assert_eq!(
            parse("# a comment\nDarn, heck*  darn\n\n *\nshoot # why\n"),
            ["darn", "heck*", "shoot"]
        );
    }

    #[test]
    fn the_built_in_list_reads_and_spares_ordinary_words() {
        let words = built_in();
        assert!(words.len() > 30, "{words:?}");
        let filter = Blocked::default();
        let ordinary = "Spicy raccoon coonhound, a niggle in Scunthorpe; retardant, skyscraper";
        assert_eq!(filter.mask(ordinary), ordinary);
        assert!(words.iter().all(|word| !word.contains(' ')));
    }
}
