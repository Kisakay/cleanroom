//! Tags in a search: `ocr:"bakery"` (or `ocr:bakery`, `ocr: "a few words"`) looks for words in the text read in the
//! photos; the rest of the search is kept as it is. Used by the server's search and by the desktop gallery.

/// A search split into its tags and the rest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// Words or phrases the photo's text must all contain, lowercase.
    pub ocr: Vec<String>,
    /// Whatever is not a tag, spaces tidied.
    pub rest: String,
}

/// The tags understood, all meaning "text in the photo".
const OCR_TAGS: [&str; 2] = ["ocr", "text"];

/// Splits `query` into its `ocr:` tags and the rest. A tag's value is a quoted phrase (`"..."`, up to the next
/// quote or the end) or a single word; a space after the colon is allowed.
pub fn parse(query: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let mut rest = Vec::new();
    let chars: Vec<char> = query.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != ':' && chars[i] != '"' {
            i += 1;
        }
        let word: String = chars[start..i].iter().collect();
        let is_tag = i < chars.len() && chars[i] == ':' && OCR_TAGS.contains(&word.to_lowercase().as_str());
        if !is_tag {
            // An ordinary word (possibly with a colon or quotes in it): up to the next space.
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            rest.push(chars[start..i].iter().collect::<String>());
            continue;
        }
        i += 1; // the colon
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let value: String = if i < chars.len() && chars[i] == '"' {
            i += 1;
            let from = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let phrase = chars[from..i].iter().collect();
            i += 1; // the closing quote, if any
            phrase
        } else {
            let from = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[from..i].iter().collect()
        };
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if !value.is_empty() {
            parsed.ocr.push(value);
        }
    }
    parsed.rest = rest.join(" ");
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(query: &str) -> (Vec<String>, String) {
        let parsed = parse(query);
        (parsed.ocr, parsed.rest)
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tags_in_every_form() {
        assert_eq!(split(r#"ocr:"test""#), (words(&["test"]), String::new()));
        assert_eq!(split(r#"ocr: "test""#), (words(&["test"]), String::new()));
        assert_eq!(split("ocr:Boulangerie"), (words(&["boulangerie"]), String::new()));
        assert_eq!(split(r#"OCR:"Boulangerie  du Port""#), (words(&["boulangerie du port"]), String::new()));
        assert_eq!(split(r#"text:"menu""#), (words(&["menu"]), String::new()));
    }

    #[test]
    fn tags_mix_with_an_ordinary_search() {
        assert_eq!(split(r#"a shop front ocr:"bakery" at night"#), (words(&["bakery"]), "a shop front at night".into()));
        assert_eq!(split(r#"ocr:"open" ocr:sunday"#), (words(&["open", "sunday"]), String::new()));
    }

    #[test]
    fn other_words_are_left_alone() {
        assert_eq!(split("cat on a sofa"), (words(&[]), "cat on a sofa".into()));
        assert_eq!(split("time:12:30 ocr"), (words(&[]), "time:12:30 ocr".into()));
        assert_eq!(split(r#"ocr:"unclosed phrase"#), (words(&["unclosed phrase"]), String::new()));
        assert_eq!(split("ocr:"), (words(&[]), String::new()));
    }
}
