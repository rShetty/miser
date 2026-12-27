//! Experimental, local-only detection of person names and US-style street lines.
//!
//! This is a deterministic two-stage classifier, not a trained model. Stage one
//! proposes bounded lexical shapes; stage two looks at up to 96 bytes on each
//! side for evidence of how a candidate is used. A title-cased phrase alone is
//! not a name, and a bare numbered street line alone is not accepted. The
//! conservative operating point trades recall for fewer false redactions:
//!
//! - **Name (3 points):** a personal label qualifies directly. An honorific
//!   or interpersonal verb is worth 2, and a nearby human action or role is
//!   worth 1. Clear non-person labels veto a match.
//! - **Address (2 points):** address labels, clear delivery/residence cues,
//!   and a locality with state and postal code qualify directly. A weak
//!   positioning cue or locality without a postal code is worth 1 each.
//!   Document and route labels veto a match.
//!
//! The detector borrows the current field and returns only UTF-8 byte offsets.
//! It makes no requests, does not log or persist inputs or scores, and keeps
//! only compiled recognizers between calls. It is not a general multilingual NER or
//! international postal parser: name casing, English context, and numbered
//! street syntax matter. Locality can support an address match but is not part
//! of the returned street-line span.

use regex::Regex;
use std::{ops::Range, sync::LazyLock};

const PERSON_NAME: &str = "person_name";
const POSTAL_ADDRESS: &str = "postal_address";
const PERSON_THRESHOLD: u8 = 3;
const ADDRESS_THRESHOLD: u8 = 2;
const CONTEXT_BYTES: usize = 96;

/// Built-in names reserved for the experimental entity classifier.
pub const NAMES: [&str; 2] = [PERSON_NAME, POSTAL_ADDRESS];

macro_rules! entity_regex {
    ($name:ident, $pattern:literal) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect(stringify!($name)));
    };
}

entity_regex!(
    NAME_WORD,
    r"\b(?:\p{Lu}[’']\p{Lu}[\p{Ll}\p{M}]{1,31}|\p{Lu}[\p{Ll}\p{M}]{1,31}(?:[-’']\p{Lu}[\p{Ll}\p{M}]{1,31}){0,2})\b"
);
// The same word grammar restricted to ASCII. Use it only when the entire
// field is ASCII so word boundaries and eligible characters are identical.
entity_regex!(
    ASCII_NAME_WORD,
    r"(?-u:\b(?:[A-Z]'[A-Z][a-z]{1,31}|[A-Z][a-z]{1,31}(?:[-'][A-Z][a-z]{1,31}){0,2})\b)"
);
entity_regex!(
    NAME_LABEL,
    r"(?ix)(?:\b(?: (?:my|your|his|her|their|the)[\x20\t]+name[\x20\t]+is | i[\x20\t]+am | i['’]m | dear )[\x20\t]+
             |\b(?:(?:full|contact|recipient|patient|employee|client|customer)[\x20\t]+name|name|recipient|patient|employee|attention|attn)[\x20\t]*[:=][\x20\t]*)\z"
);
entity_regex!(NAME_HONORIFIC, r"(?i)\b(?:dr|mr|mrs|ms|mx|prof)\.?[ \t]+\z");
entity_regex!(
    NAME_ACTION,
    r"(?i)\b(?:ask|call|contact|email|meet|notify|tell)[ \t]+\z"
);
entity_regex!(
    NAME_BEHAVIOR,
    r"(?ix)\A(?: [\x20\t]+(?:asked|called|replied|said|signed|wrote)\b
               | [\x20\t]*,[\x20\t]+(?:a|an|the)[\x20\t]+(?:agent|author|client|coordinator|employee|engineer|manager|patient|teacher|volunteer)\b )"
);
entity_regex!(
    NAME_NONPERSON,
    r"(?i)\A[ \t]*\([ \t]*(?:(?:place|project|product|team)[ \t]+name|support[ \t]+queue|team[ \t]+alias)[ \t]*\)"
);
entity_regex!(
    NAME_NONPERSON_LABEL,
    r"(?i)\b(?:album|book|brand|company|file|place|product|project|queue|team|venue)[ \t]+name[ \t]*[:=][ \t]*\z"
);

entity_regex!(
    ADDRESS,
    r"(?ix)\b[0-9]{1,5}[a-z]?[\x20\t]+(?:\p{L}[\p{L}\p{M}0-9'’\-]{0,31}[\x20\t]+){1,4}
      (?:street|st|avenue|ave|road|rd|lane|ln|drive|dr|court|ct|way|place|pl|boulevard|blvd|terrace|ter)\b
      (?:(?:[\x20\t]*,[\x20\t]*|[\x20\t]+)(?:(?:apt\.?|unit|suite|ste\.?)[\x20\t]+|\x23[\x20\t]*)[a-z]?[0-9]{1,5}[a-z]?\b)?"
);
entity_regex!(
    ADDRESS_LABEL,
    r"(?ix)(?:\b(?:(?:billing|delivery|mailing|postal|return|shipping|street)[\x20\t]+)?address(?:[\x20\t]*[:=][\x20\t]*|[\x20\t]+is[\x20\t]+)
             |\b(?:(?:deliver(?:ed)?|mail(?:ed)?|ship(?:ped)?)(?:[\x20\t]+it)?[\x20\t]+to|lives?[\x20\t]+at|resides?[\x20\t]+at)[\x20\t]+)\z"
);
entity_regex!(ADDRESS_POSITION, r"(?i)\b(?:at|near|to)[ \t]+\z");
entity_regex!(
    ADDRESS_LOCALITY,
    r"(?x)\A,[\x20\t]*\p{Lu}[\p{Ll}\p{M}]{1,31}(?:[\x20\t]+\p{Lu}[\p{Ll}\p{M}]{1,31}){0,3}
      (?:,[\x20\t]*[A-Z]{2}[\x20\t]+[0-9]{5}(?:-[0-9]{4})?\b|[\x20\t]*(?:[.!?;]|\z))"
);
entity_regex!(
    ADDRESS_NONPOSTAL,
    r"(?i)\b(?:chapter|exhibit|level|route|scene|step|table)(?:[ \t]+at)?[ \t]*[:=#]?[ \t]*\z"
);

#[derive(Clone, Copy)]
enum Entity {
    Person,
    Address,
}

impl Entity {
    fn named(name: &str) -> Option<Self> {
        match name {
            PERSON_NAME => Some(Self::Person),
            POSTAL_ADDRESS => Some(Self::Address),
            _ => None,
        }
    }

    fn candidates(self, text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
        let names = matches!(self, Self::Person).then(|| name_candidates(text));
        let streets = matches!(self, Self::Address).then(|| ADDRESS.find_iter(text));
        names
            .into_iter()
            .flatten()
            .chain(streets.into_iter().flatten().map(|m| m.range()))
    }

    fn accepts(self, text: &str, span: &Range<usize>) -> bool {
        let mut left = span.start.saturating_sub(CONTEXT_BYTES);
        let mut right = span.end.saturating_add(CONTEXT_BYTES).min(text.len());
        while !text.is_char_boundary(left) {
            left += 1;
        }
        while !text.is_char_boundary(right) {
            right -= 1;
        }
        let before = &text[left..span.start];
        let after = &text[span.end..right];
        match self {
            Self::Person => {
                let honorific = NAME_HONORIFIC.find(before);
                let cue = honorific.map_or(before, |title| &before[..title.start()]);
                if NAME_NONPERSON_LABEL.is_match(cue) || NAME_NONPERSON.is_match(after) {
                    return false;
                }
                if NAME_LABEL.is_match(cue) {
                    return true;
                }
                let score = 2 * u8::from(honorific.is_some())
                    + 2 * u8::from(NAME_ACTION.is_match(cue))
                    + u8::from(NAME_BEHAVIOR.is_match(after));
                score >= PERSON_THRESHOLD
            }
            Self::Address => {
                if ADDRESS_NONPOSTAL.is_match(before) {
                    return false;
                }
                if ADDRESS_LABEL.is_match(before) {
                    return true;
                }
                let locality = ADDRESS_LOCALITY.find(after).map_or(0, |locality| {
                    // Only the complete locality form ends in a postal digit.
                    if locality
                        .as_str()
                        .as_bytes()
                        .last()
                        .is_some_and(u8::is_ascii_digit)
                    {
                        2
                    } else {
                        1
                    }
                });
                let score = locality + u8::from(ADDRESS_POSITION.is_match(before));
                score >= ADDRESS_THRESHOLD
            }
        }
    }
}

// Adjacent title-cased cue words can occur before a name (for example,
// "Dear …"). Leave them in the surrounding context, not in the candidate.
fn name_boundary(word: &str) -> bool {
    matches!(
        word,
        "Ask"
            | "Attn"
            | "Call"
            | "Contact"
            | "Dear"
            | "Dr"
            | "Email"
            | "Meet"
            | "Mr"
            | "Mrs"
            | "Ms"
            | "Mx"
            | "Notify"
            | "Please"
            | "Prof"
            | "Tell"
    )
}

fn name_candidates(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let pattern = if text.is_ascii() {
        &*ASCII_NAME_WORD
    } else {
        &*NAME_WORD
    };
    let mut words = pattern.find_iter(text).peekable();
    std::iter::from_fn(move || {
        while let Some(first) = words.next() {
            if name_boundary(first.as_str()) {
                continue;
            }
            let mut end = first.end();
            let mut count = 1;
            while let Some(next) = words.peek() {
                let gap = &text.as_bytes()[end..next.start()];
                if !(1..=4).contains(&gap.len())
                    || !gap.iter().all(|byte| matches!(byte, b' ' | b'\t'))
                    || name_boundary(next.as_str())
                {
                    break;
                }
                end = next.end();
                count += 1;
                words.next();
            }
            if (2..=3).contains(&count) {
                return Some(first.start()..end);
            }
        }
        None
    })
}

/// Return lexical candidates without contextual scoring, for offline comparison.
/// Unknown detector names return an empty iterator. No matched text is copied.
pub fn candidates<'a>(
    text: &'a str,
    detector_name: &str,
) -> impl Iterator<Item = Range<usize>> + use<'a> {
    Entity::named(detector_name)
        .into_iter()
        .flat_map(move |entity| entity.candidates(text))
}

/// Return accepted, nonempty, disjoint UTF-8 byte ranges in source order.
/// Unknown detector names return an empty iterator. The caller controls opt-in.
pub fn find<'a>(
    text: &'a str,
    detector_name: &str,
) -> impl Iterator<Item = Range<usize>> + use<'a> {
    Entity::named(detector_name)
        .into_iter()
        .flat_map(move |entity| {
            entity
                .candidates(text)
                .filter(move |span| entity.accepts(text, span))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contextual_name_spans_exclude_cues_and_honorifics() {
        let text = "🌿 Please contact Dr. Élodine O’Vesper; recipient: Neris Embervale.";
        let names: Vec<_> = find(text, PERSON_NAME).map(|span| &text[span]).collect();
        assert_eq!(names, ["Élodine O’Vesper", "Neris Embervale"]);
    }

    #[test]
    fn ascii_name_scanning_preserves_word_boundaries_and_punctuation() {
        let field = "Contact name: Neris O'Vesper; recipient: Elodie Ash-Quill; \
                     project name: Cedar Pavilion; name: blocked_Neris Embervale.";
        for text in [field.to_owned(), format!("🌿 {field}")] {
            let names: Vec<_> = find(&text, PERSON_NAME).map(|span| &text[span]).collect();
            assert_eq!(names, ["Neris O'Vesper", "Elodie Ash-Quill"]);
        }
    }

    #[test]
    fn street_unit_is_included_but_locality_is_not() {
        let text = "Send a note to 72 Ternlight Lane, Unit 4B, Glowfen, OR 00000.";
        let streets: Vec<_> = find(text, POSTAL_ADDRESS).map(|span| &text[span]).collect();
        assert_eq!(streets, ["72 Ternlight Lane, Unit 4B"]);
    }

    #[test]
    fn weak_context_does_not_promote_every_lexical_candidate() {
        let text = "Please call Cedar Pavilion near 9 Paper Trail Road.";
        assert_eq!(find(text, PERSON_NAME).count(), 0);
        assert_eq!(find(text, POSTAL_ADDRESS).count(), 0);
    }
}
