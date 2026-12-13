//! Generated from the same installed emoji-datasource-twitter and filtering
//! rules as vite.config.ts::compactEmojiData and src/features/messages/emojis.tsx.
use std::sync::OnceLock;

pub struct Entry {
    pub emoji: String,
    pub label: String,
    pub category: String,
    pub search: String,
}
pub fn entries() -> &'static [Entry] {
    static ENTRIES: OnceLock<Vec<Entry>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        let rows: Vec<(String, String, String, String)> =
            serde_json::from_str(include_str!("../../../assets/emoji/picker.json"))
                .expect("bundled source emoji catalog is valid");
        rows.into_iter()
            .map(|(emoji, label, category, search)| Entry {
                emoji,
                label,
                category,
                search,
            })
            .collect()
    })
}
pub fn categories() -> Vec<String> {
    let mut categories: Vec<_> = entries()
        .iter()
        .map(|entry| entry.category.clone())
        .collect();
    categories.sort();
    categories.dedup();
    categories
}
pub fn matches(query: &str, category: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    entries()
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            (if query.is_empty() {
                entry.category == category
            } else {
                entry.search.contains(&query)
            })
            .then_some(index)
        })
        .collect()
}
/// Return (shortcode, emoji) pairs, with exact aliases before prefix matches.
/// Skin-tone rows share their base emoji's aliases and remain available in the picker.
pub fn shortcode_matches(query: &str, limit: usize) -> Vec<(&'static str, &'static str)> {
    static ALIASES: OnceLock<Vec<(&str, &str)>> = OnceLock::new();
    if query.is_empty() {
        return Vec::new();
    }
    let query = query.to_ascii_lowercase();
    let mut matches: Vec<_> = ALIASES
        .get_or_init(|| {
            entries()
                .iter()
                .filter_map(|entry| {
                    // The bundled picker search string is the lowercase label followed by aliases.
                    let label = entry.label.to_lowercase();
                    let aliases = entry.search.strip_prefix(&label)?.strip_prefix(' ')?;
                    Some((aliases, entry.emoji.as_str()))
                })
                .collect()
        })
        .iter()
        .filter_map(|&(aliases, emoji)| {
            let code = aliases
                .split_ascii_whitespace()
                .filter(|code| code.starts_with(&query))
                .min_by_key(|code| (code.len(), *code))?;
            Some((code, emoji))
        })
        .collect();
    matches.sort_by_key(|&(code, _)| (code.len(), code));
    matches.truncate(limit);
    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shortcode_search_uses_aliases_not_label_words_or_skin_tone_rows() {
        let eyes = shortcode_matches("Ey", 8);
        assert!(eyes.contains(&("eyes", "👀")));
        assert_eq!(shortcode_matches("EYES", 1), [("eyes", "👀")]);
        assert_eq!(shortcode_matches("thumbsup", 8), [("thumbsup", "👍")]);
        assert_eq!(shortcode_matches("+1", 8), [("+1", "👍")]);
        assert!(shortcode_matches("tightly", 8).is_empty());
        assert!(shortcode_matches("", 8).is_empty());
    }

    #[test]
    fn source_catalog_search_covers_names_shortcodes_tones_and_categories() {
        assert!(entries().len() > 3000);
        let smiles = matches("", "Smileys & Emotion");
        assert!(!smiles.is_empty());
        assert!(smiles
            .iter()
            .all(|&i| entries()[i].category == "Smileys & Emotion"));
        for query in ["thumbsup", "skin tone", "brazil", "family"] {
            assert!(!matches(query, "unused").is_empty(), "{query}");
        }
        assert_eq!(matches("  BrAZil ", "unused"), matches("brazil", "unused"));
        assert!(matches("no-emoji-has-this-phrase", "Smileys & Emotion").is_empty());
        assert_eq!(categories().first().map(String::as_str), Some("Activities"));
    }
}
