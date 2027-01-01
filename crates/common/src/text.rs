//! Text measures shared by the prompts (moved from impeccable-skills).

/// `str.length` in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// A path in quotes, and not endless.
pub fn quoted(path: &str) -> String {
    const MAX: usize = 300;
    let start: String = path.chars().take(MAX).collect();
    let more = if path.chars().nth(MAX).is_some() { " (and more)" } else { "" };
    format!("\"{}\"{more}", one_line(&start.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// `text` on one line, with nothing that turns its direction around, whatever names the checkout put into it.
pub fn one_line(text: &str) -> String {
    let bad = |c: char| c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars().map(|c| if bad(c) { c.escape_unicode().to_string() } else { c.to_string() }).collect()
}
