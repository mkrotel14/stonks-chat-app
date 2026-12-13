use super::tokens;
use std::ops::Range;
use stonks_ui::components::{emoji_picker::shortcode_matches, CustomEmoji};

const LIMIT: usize = 8;

#[derive(Clone)]
pub(in super::super) enum Choice {
    Unicode(&'static str),
    Custom(String),
}

#[derive(Clone, Copy)]
pub(in super::super) enum Suggestion<'a> {
    Unicode {
        shortcode: &'static str,
        glyph: &'static str,
    },
    Custom(&'a CustomEmoji),
}

impl<'a> Suggestion<'a> {
    pub fn shortcode(self) -> &'a str {
        match self {
            Self::Unicode { shortcode, .. } => shortcode,
            Self::Custom(emoji) => &emoji.name,
        }
    }

    pub fn choice(self) -> Choice {
        match self {
            Self::Unicode { glyph, .. } => Choice::Unicode(glyph),
            Self::Custom(emoji) => Choice::Custom(emoji.id.clone()),
        }
    }

    pub fn is_choice(self, choice: &Choice) -> bool {
        match (self, choice) {
            (Self::Unicode { glyph, .. }, Choice::Unicode(value)) => glyph == *value,
            (Self::Custom(emoji), Choice::Custom(id)) => emoji.id == *id,
            _ => false,
        }
    }

    pub fn insertion(self, custom: &[CustomEmoji], at_end: bool) -> String {
        match self {
            Self::Unicode { glyph, .. } => glyph.to_owned(),
            Self::Custom(emoji) => {
                let mut token = tokens::display_token(emoji, custom);
                if !at_end {
                    token.pop();
                }
                token
            }
        }
    }
}

pub(in super::super) fn complete<'a>(
    text: &str,
    caret: usize,
    custom: &'a [CustomEmoji],
) -> Option<(Range<usize>, Vec<Suggestion<'a>>)> {
    let (range, query, closed) = shortcode_at(text, caret)?;
    let mut matches: Vec<_> = shortcode_matches(query, LIMIT)
        .into_iter()
        .map(|(shortcode, glyph)| Suggestion::Unicode { shortcode, glyph })
        .collect();
    matches.extend(custom.iter().filter_map(|emoji| {
        emoji
            .name
            .get(..query.len())?
            .eq_ignore_ascii_case(query)
            .then_some(Suggestion::Custom(emoji))
    }));
    if closed {
        matches.retain(|suggestion| suggestion.shortcode().len() == query.len());
    }
    // Shorter matching codes first (exact matches before longer prefixes).
    // Ties preserve the catalog order and keep server entries in picker scope order.
    matches.sort_by_key(|suggestion| suggestion.shortcode().len());
    matches.truncate(LIMIT);
    (!matches.is_empty()).then_some((range, matches))
}

fn shortcode_at(text: &str, caret: usize) -> Option<(Range<usize>, &str, bool)> {
    let (before, after) = text.split_at_checked(caret)?;
    let closed = before.ends_with(':');
    let before = if closed {
        &before[..before.len() - 1]
    } else {
        before
    };
    let (left, query) = before.rsplit_once(':')?;
    if query.is_empty()
        || query.len() > 64
        || !query.bytes().all(shortcode_byte)
        || left
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_whitespace() && !matches!(ch, '(' | '[' | '{' | '"' | '\''))
    {
        return None;
    }
    // When completing in the middle of a token, also consume its remaining
    // shortcode characters and optional closing colon, but leave other text intact.
    let end = if closed {
        caret
    } else {
        let tail = after
            .bytes()
            .take_while(|&byte| shortcode_byte(byte))
            .count();
        caret + tail + usize::from(after.as_bytes().get(tail) == Some(&b':'))
    };
    Some((left.len()..end, query, closed))
}

fn shortcode_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_partial_and_closed_shortcodes() {
        let (range, suggestions) = complete(":ey", 3, &[]).unwrap();
        assert_eq!(range, 0..3);
        assert!(suggestions
            .iter()
            .any(|suggestion| suggestion.is_choice(&Choice::Unicode("👀"))));
        let (range, suggestions) = complete(":EYES:", 6, &[]).unwrap();
        assert_eq!(range, 0..6);
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].insertion(&[], true), "👀");
        assert!(complete(":ey:", 4, &[]).is_none());
        assert!(complete(":no_such_shortcode:", 19, &[]).is_none());
    }

    #[test]
    fn replacement_uses_byte_ranges_and_preserves_surrounding_text() {
        let text = "Olá 🦀 (:eyes:), keep this";
        let caret = text.find("es:").unwrap();
        let (range, suggestions) = complete(text, caret, &[]).unwrap();
        assert_eq!(&text[range.clone()], ":eyes:");
        let mut replaced = text.to_owned();
        let eyes = suggestions
            .iter()
            .find(|suggestion| suggestion.shortcode() == "eyes")
            .unwrap();
        replaced.replace_range(range, &eyes.insertion(&[], false));
        assert_eq!(replaced, "Olá 🦀 (👀), keep this");
        assert!(shortcode_at(text, 3).is_none()); // Inside the multibyte á.
    }

    #[test]
    fn ignores_non_shortcode_colons() {
        for text in [
            ":",
            "word:eyes",
            "12:30",
            "https://example.org/:ey",
            "\\:eyes:",
            ":two words",
            "::ey",
        ] {
            assert!(shortcode_at(text, text.len()).is_none(), "{text}");
        }
        assert!(shortcode_at("a\n:ey", 5).is_some());
        assert!(shortcode_at(":+1:", 4).is_some());
    }

    #[test]
    fn custom_suggestions_use_existing_unambiguous_tokens_and_serialization() {
        let emoji = |id: &str, name: &str| CustomEmoji {
            id: id.into(),
            name: name.into(),
            server_name: None,
            url: None,
        };
        let custom = [
            emoji("01M00000000000000000000000", "eyepatch"),
            emoji("01M00000000000000000000001", "EYEPATCH"),
            emoji("01M00000000000000000000002", "eyes"),
        ];
        let (_, suggestions) = complete(":EYEPATCH:", 10, &custom).unwrap();
        assert_eq!(suggestions.len(), 2);
        let second = &suggestions[1];
        assert!(second.is_choice(&Choice::Custom(custom[1].id.clone())));
        let token = second.insertion(&custom, true);
        assert_eq!(token, ":01M00000000000000000000001: ");
        assert_eq!(tokens::serialize(&token, &custom), token);

        let (_, suggestions) = complete(":eyes:", 6, &custom).unwrap();
        assert_eq!(suggestions[0].insertion(&custom, false), "👀");
        let token = suggestions[1].insertion(&custom, false);
        assert_eq!(token, ":eyes:");
        assert_eq!(
            tokens::serialize(&token, &custom),
            ":01M00000000000000000000002:"
        );
    }
}
