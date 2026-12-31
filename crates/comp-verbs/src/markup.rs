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

/// The path of a file as a URL reference: `#` and `?` would end the path, and `%` would start a code.
pub(crate) fn path_url(path: &str) -> String {
    path.replace('%', "%25").replace('#', "%23").replace('?', "%3f")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_character_that_ends_a_value_is_escaped() {
        assert_eq!(html_escape(r#"&lt;<>"'"#), "&amp;lt;&lt;&gt;&quot;&#39;");
        assert_eq!(css_string("a'b\\c\nd\"e"), "a\\27 b\\5c c\\a d\"e");
        assert_eq!(css_name("Héro-1_a b.c"), "Héro-1_a_20b_2ec");
        assert_eq!(path_url("a/50% #1?.png"), "a/50%25 %231%3f.png");
    }
}
