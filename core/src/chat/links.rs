//! Finding links in a message's text.

/// Splits text into plain runs and URLs, for rendering links.
pub fn split_links(text: &str) -> Vec<(bool, &str)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = ["https://", "http://"]
        .iter()
        .filter_map(|p| rest.find(p))
        .min()
    {
        let (before, tail) = rest.split_at_checked(start).unwrap_or((rest, ""));
        if !before.is_empty() {
            out.push((false, before));
        }
        let url = tail
            .split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .next()
            .unwrap_or_default();
        // Trailing punctuation is almost never part of the URL.
        let url = url.trim_end_matches(['.', ',', ')', '!', '?', ';', ':', '\'']);
        let scheme_len = if tail.starts_with("https://") { 8 } else { 7 };
        let link = url.len() > scheme_len;
        let len = if link { url.len() } else { scheme_len };
        let (part, after) = tail.split_at_checked(len).unwrap_or((tail, ""));
        out.push((link, part));
        rest = after;
    }
    if !rest.is_empty() {
        out.push((false, rest));
    }
    out
}
