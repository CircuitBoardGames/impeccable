//! Values of a spec, a regions file or an argument written into HTML and CSS. The one that wrote them is not trusted with more
//! than the value: it closes no attribute, tag, comment, string or rule (impeccable#25, impeccable#26).

/// `s` as HTML text, as the value of a quoted attribute, or in a comment.
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// `s` as what stands between the single quotes of a CSS string. In a `style` attribute it goes through `html_escape` too.
pub fn css_string(s: &str) -> String {
    s.chars().map(|c| if matches!(c, '\'' | '\\') || c.is_control() { format!("\\{:x} ", c as u32) } else { c.to_string() }).collect()
}

/// A region id as a part of a class and of a custom property: a slug stays as it is, and any other character is `_` and its hex
/// code. An id may hold a space or a dot (`names_a_file`), which end a class name.
pub(crate) fn css_name(id: &str) -> String {
    id.chars().map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_') { c.to_string() } else { format!("_{:x}", c as u32) }).collect()
}
