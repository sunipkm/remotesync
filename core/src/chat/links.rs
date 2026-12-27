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
        if start > 0 {
            out.push((false, &rest[..start]));
        }
        let tail = &rest[start..];
        let mut end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .unwrap_or(tail.len());
        // Trailing punctuation is almost never part of the URL.
        while end > 0
            && matches!(
                tail.as_bytes()[end - 1],
                b'.' | b',' | b')' | b'!' | b'?' | b';' | b':' | b'\''
            )
        {
            end -= 1;
        }
        let scheme_len = if tail.starts_with("https://") { 8 } else { 7 };
        if end <= scheme_len {
            out.push((false, &tail[..scheme_len]));
            rest = &tail[scheme_len..];
            continue;
        }
        out.push((true, &tail[..end]));
        rest = &tail[end..];
    }
    if !rest.is_empty() {
        out.push((false, rest));
    }
    out
}
