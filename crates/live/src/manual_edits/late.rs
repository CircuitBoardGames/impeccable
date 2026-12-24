//! Takes the edits of an apply out of a file again where others can have written there too: after a discard, and for a late answer
//! to an apply that timed out (impeccable#132).

use serde_json::Value;
use std::collections::HashSet;

/// Lines without their `\n`, so that a last line without one is the same line.
type Lines<'a> = &'a [&'a [u8]];

enum Part<'a> {
    Same(Lines<'a>),
    /// A line, and the same with an edit in it.
    Edit(&'a [u8]),
    /// Where the lines of the one begin, those lines, and what stands there in the other.
    Differs(usize, Lines<'a>, Lines<'a>),
    /// Too much to tell whose it is.
    Unclear(Lines<'a>),
}

/// More pairs of lines than this are not compared. What stands there now is left then: it can be the user's work.
const PAIRS: usize = 4_000_000;

/// A shorter text counts as an edit's only at its place: `3` can be anywhere.
const LONG_ENOUGH: usize = 4;

/// An edit, its texts without gaps, and the lines of the file, from 0, that have its text. None if that is not known: the text is in
/// more than one place, or it is an edit of another file.
struct Edit {
    from: Vec<char>,
    to: Vec<char>,
    place: Option<(usize, usize)>,
}

impl Edit {
    fn is_at(&self, line: usize) -> bool {
        self.place.is_some_and(|(first, last)| (first..=last).contains(&line))
    }

    /// Whether its text on that line can be that of the edit: the agent changes a lookup key or a label with the same text too.
    fn may_be_at(&self, line: usize) -> bool {
        self.is_at(line) || self.from.len() >= LONG_ENOUGH
    }

    /// The end of its old text, if `text` has it from `at` on, and not as a part of a longer word.
    fn end_in(&self, text: &[char], at: usize) -> Option<usize> {
        let end = after(text, at, &self.from)?;
        let in_a_word = |at: usize| at > 0 && text.get(at - 1..=at).is_some_and(|two| two.iter().all(|c| c.is_alphanumeric()));
        (!in_a_word(at) && !in_a_word(end)).then_some(end)
    }

    /// How often `text` has its old text.
    fn times_in(&self, text: &[char]) -> usize {
        (0..text.len()).filter(|at| !text[*at].is_whitespace() && self.end_in(text, *at).is_some()).count()
    }
}

/// `now` without what the edits changed since `before`, and whether other changes are left in it. A change is one of an edit if
/// - a line is the old one with edits in it, or
/// - it is in the lines that had the text of the edit, and those do not become more, or
/// - it is edits and nothing else, over other lines than before.
///
/// So a line that somebody added is never taken away, and what the user wrote on the very lines of an edit is.
pub fn without_the_edits(ops: &[Value], file: &str, before: &[u8], now: &[u8]) -> (Vec<u8>, bool) {
    let old: Vec<&[u8]> = before.split(|b| *b == b'\n').collect();
    let new: Vec<&[u8]> = now.split(|b| *b == b'\n').collect();
    let edits = edits(ops, file, &old);
    let is_place = |line: usize| edits.iter().any(|edit| edit.is_at(line));
    let mut out: Vec<&[u8]> = Vec::new();
    let mut others = false;
    for part in parts(&edits, &old, &new) {
        match part {
            Part::Same(lines) => out.extend(lines),
            Part::Edit(was) => out.push(was),
            Part::Unclear(is) => {
                others = true;
                out.extend(is);
            }
            Part::Differs(at, was, is) => {
                // As many lines as before, or none: each for itself, as the user can have changed the one below.
                let hunks: Vec<(usize, Lines, Lines)> = if (was.len() == is.len() || is.is_empty()) && !is_spread(&edits, at, was, is) {
                    (0..was.len()).map(|i| (at + i, &was[i..i + 1], is.get(i..i + 1).unwrap_or_default())).collect()
                } else {
                    vec![(at, was, is)]
                };
                for (at, was, is) in hunks {
                    let in_place = !was.is_empty() && is.len() <= was.len() && (at..at + was.len()).all(is_place);
                    let of_an_edit = in_place || is_spread(&edits, at, was, is);
                    others |= !of_an_edit;
                    out.extend(if of_an_edit { was } else { is });
                }
            }
        }
    }
    (out.join(&b'\n'), others)
}

fn edits(ops: &[Value], file: &str, old: Lines) -> Vec<Edit> {
    let seen = visible(old);
    let text = |op: &Value, key: &str| op[key].as_str().map(|t| plain(t.as_bytes()).into_iter().filter(|c| !c.is_whitespace()).collect::<Vec<char>>());
    let edit = |op: &Value| {
        let from = text(op, "originalText").filter(|t| !t.is_empty())?;
        let to = text(op, "newText").unwrap_or_default();
        let hint = &op["sourceHint"];
        if hint["file"].as_str().is_some_and(|f| f.trim_start_matches("./") != file) {
            return Some(Edit { from, to, place: None });
        }
        // The new text where an earlier try had put it there. Only in the file of the hint: in another one it can be the user's.
        let mut found = places(&seen, &from);
        if found.is_empty() && hint["file"].is_string() {
            found = places(&seen, &to);
        }
        let hinted = hint["line"].as_u64().or_else(|| hint["line"].as_str()?.parse().ok()).and_then(|line| (line as usize).checked_sub(1));
        // The hint can be the line of the tag, with the text some lines below.
        let near = |line: usize| {
            let on_it = found.iter().find(|(first, last)| (*first..=*last).contains(&line));
            on_it.or_else(|| found.iter().find(|(first, _)| (line..line + 20).contains(first))).copied()
        };
        let place = hinted.and_then(near).or(if found.len() == 1 { found.first().copied() } else { None });
        Some(Edit { from, to, place })
    };
    ops.iter().filter_map(edit).collect()
}

/// A character that a page shows, its line, and whether it is the first after a gap or a tag.
struct Seen(char, usize, bool);

fn visible(lines: Lines) -> Vec<Seen> {
    text_and_tags(lines).0
}

/// What a page shows of the lines, and the tags in them.
fn text_and_tags(lines: Lines) -> (Vec<Seen>, Vec<Vec<char>>) {
    let mut text: Vec<(char, usize)> = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        text.extend(String::from_utf8_lossy(line).chars().map(|c| (c, n)));
        text.push(('\n', n));
    }
    let (mut out, mut tags, mut at, mut gap) = (Vec::new(), Vec::new(), 0, true);
    while let Some((c, line)) = text.get(at).copied() {
        let next = text.get(at + 1).map_or(' ', |(c, _)| *c);
        if c == '<' && (next.is_alphabetic() || "/!>".contains(next)) {
            // Not each `<` is the start of a tag, so the end has to be near.
            if let Some(end) = text[at..].iter().take(4000).position(|(c, _)| *c == '>') {
                tags.push(plain(text[at..=at + end].iter().map(|(c, _)| *c).collect::<String>().as_bytes()));
                (at, gap) = (at + end + 1, true);
                continue;
            }
        }
        if c.is_whitespace() {
            (at, gap) = (at + 1, true);
            continue;
        }
        let entity = ENTITIES.iter().find(|(name, _)| c == '&' && name.chars().eq(text[at..].iter().take(name.len()).map(|(c, _)| *c)));
        let (shown, length) = entity.map_or((c, 1), |(name, shown)| (*shown, name.len()));
        if shown == ' ' {
            gap = true;
        } else {
            out.push(Seen(shown, line, std::mem::take(&mut gap)));
        }
        at += length;
    }
    (out, tags)
}

const ENTITIES: [(&str, char); 6] = [("&lt;", '<'), ("&gt;", '>'), ("&quot;", '"'), ("&#39;", '\''), ("&nbsp;", ' '), ("&amp;", '&')];

/// The first and the last line of each place that shows `text`, whatever gaps and tags are in it, and not as a part of a longer word.
fn places(seen: &[Seen], text: &[char]) -> Vec<(usize, usize)> {
    let (Some(first), Some(last)) = (text.first(), text.last()) else { return Vec::new() };
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (at, window) in seen.windows(text.len()).enumerate() {
        if window[0].0 != *first || !window.iter().map(|s| s.0).eq(text.iter().copied()) {
            continue;
        }
        let in_a_word = |before: Option<char>, after: &Seen| !after.2 && after.0.is_alphanumeric() && before.is_some_and(char::is_alphanumeric);
        let begins_in_one = at.checked_sub(1).is_some_and(|before| in_a_word(Some(seen[before].0), &window[0]));
        let ends_in_one = seen.get(at + text.len()).is_some_and(|after| in_a_word(Some(*last), after));
        let place = (window[0].1, window[text.len() - 1].1);
        if !begins_in_one && !ends_in_one && out.last() != Some(&place) {
            out.push(place);
        }
    }
    out
}

/// Where `text` goes on after `what`, whatever gaps are in it.
fn after(text: &[char], mut at: usize, what: &[char]) -> Option<usize> {
    for c in what {
        while text.get(at).is_some_and(|c| c.is_whitespace()) {
            at += 1;
        }
        if text.get(at) != Some(c) {
            return None;
        }
        at += 1;
    }
    Some(at)
}

/// Whether `is` is `was` with edits in it, one or more, whatever the gaps: a line can have two of them, or one twice, and the agent
/// need not have made each.
fn has_edits(edits: &[&Edit], was: &[char], is: &[char]) -> bool {
    // Where both can go on from, after an edit. From there they are the same up to the next one, or it is another text.
    let (mut open, mut known) = (vec![(0, 0)], HashSet::new());
    // More is a text that repeats itself, and then it is not told apart.
    let mut steps = 8 * (was.len() + is.len()) + 10_000;
    while let Some((mut i, mut j)) = open.pop() {
        let edited = (i, j) != (0, 0);
        loop {
            if steps == 0 {
                return false;
            }
            steps -= 1;
            if was.get(i).is_some_and(|c| c.is_whitespace()) {
                i += 1;
                continue;
            }
            if is.get(j).is_some_and(|c| c.is_whitespace()) {
                j += 1;
                continue;
            }
            if i == was.len() {
                if edited && j == is.len() {
                    return true;
                }
                break;
            }
            for edit in edits {
                let next = edit.end_in(was, i).zip(after(is, j, &edit.to));
                open.extend(next.filter(|next| known.insert(*next)));
            }
            if was.get(i) != is.get(j) {
                break;
            }
            (i, j) = (i + 1, j + 1);
        }
    }
    false
}

/// Whether `is` is `was` with edits in it, only in other lines: `<p>`, the new text, `</p>`.
fn is_spread(edits: &[Edit], at: usize, was: Lines, is: Lines) -> bool {
    if was.is_empty() || is.is_empty() {
        return false;
    }
    let text = plain(&was.join(&b'\n'));
    // A short text is in its place on one of the lines, and can be another one below: `3`, and a number that the user changed.
    let is_clear = |edit: &&Edit| edit.from.len() >= LONG_ENOUGH || edit.times_in(&text) <= 1;
    let edits: Vec<&Edit> = edits.iter().filter(|edit| (at..at + was.len()).any(|line| edit.may_be_at(line))).filter(is_clear).collect();
    // Also where a tag was in the text. With a new tag it is more than the edit.
    has_edits(&edits, &text, &plain(&is.join(&b'\n')))
        || has_edits(&edits, &shown(was), &shown(is)) && has_no_new_tag(&edits, &tags(was), &tags(is))
}

/// The visible text, with a gap for a tag.
fn shown(lines: Lines) -> Vec<char> {
    visible(lines).iter().flat_map(|s| s.2.then_some(' ').into_iter().chain([s.0])).collect()
}

fn tags(lines: Lines) -> Vec<Vec<char>> {
    text_and_tags(lines).1
}

/// Whether each tag of `is` is one of `was`, as it was or with edits in it.
fn has_no_new_tag(edits: &[&Edit], was: &[Vec<char>], is: &[Vec<char>]) -> bool {
    let bare = |tag: &[char]| tag.iter().copied().filter(|c| !c.is_whitespace()).collect::<Vec<char>>();
    let mut left: Vec<&Vec<char>> = was.iter().collect();
    is.iter().all(|tag| {
        let same = left.iter().position(|had| bare(had) == bare(tag) || has_edits(edits, had, tag));
        same.map(|i| left.remove(i)).is_some()
    })
}

/// As one reads it: one space for each gap, and the characters that a source spells in another way.
fn plain(text: &[u8]) -> Vec<char> {
    let text = String::from_utf8_lossy(text);
    let text = text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&nbsp;", " ").replace("&amp;", "&");
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().collect()
}

fn parts<'a>(edits: &[Edit], old: Lines<'a>, new: Lines<'a>) -> Vec<Part<'a>> {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (rest_old, rest_new) = (&old[head..], &new[head..]);
    let tail = rest_old.iter().rev().zip(rest_new.iter().rev()).take_while(|(a, b)| a == b).count();
    let (a, b) = (&rest_old[..rest_old.len() - tail], &rest_new[..rest_new.len() - tail]);
    let mut out = vec![Part::Same(&old[..head])];
    if a.len().saturating_mul(b.len()) > PAIRS {
        out.push(Part::Unclear(b));
    } else {
        // A line and the same with edits in it belong together too: what the user added right beside it is then on its own.
        let read = |lines: Lines| -> Vec<(Vec<char>, Vec<char>)> { lines.iter().map(|line| (plain(line), shown(&[*line]))).collect() };
        let (a_read, b_read) = (read(a), read(b));
        let of_line = |(i, (text, seen)): (usize, &(Vec<char>, Vec<char>))| -> Vec<&Edit> {
            edits.iter().filter(|edit| edit.may_be_at(head + i) && (edit.times_in(text) > 0 || edit.times_in(seen) > 0)).collect()
        };
        let edits_of: Vec<Vec<&Edit>> = a_read.iter().enumerate().map(of_line).collect();
        // The same through a tag in the text. With all the tags of before: the text alone can be one line of several.
        let has_its_tags = |i: usize, j: usize| {
            let (was, is) = (tags(&a[i..i + 1]), tags(&b[j..j + 1]));
            was.len() == is.len() && has_no_new_tag(&edits_of[i], &was, &is)
        };
        let is_edited = |i: usize, j: usize| has_edits(&edits_of[i], &a_read[i].0, &b_read[j].0);
        let is_seen_so = |i: usize, j: usize| has_edits(&edits_of[i], &a_read[i].1, &b_read[j].1) && has_its_tags(i, j);
        let is_pair = |i: usize, j: usize| a[i] == b[j] || !edits_of[i].is_empty() && (is_edited(i, j) || is_seen_so(i, j));
        // The longest common subsequence of the lines: `common[i][j]` is its length for `a[i..]` and `b[j..]`.
        let width = b.len() + 1;
        let mut common = vec![0u32; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                common[i * width + j] =
                    if is_pair(i, j) { common[(i + 1) * width + j + 1] + 1 } else { common[(i + 1) * width + j].max(common[i * width + j + 1]) };
            }
        }
        let (mut i, mut j, mut from) = (0, 0, (0, 0));
        while i < a.len() && j < b.len() {
            if is_pair(i, j) {
                if from != (i, j) {
                    out.push(Part::Differs(head + from.0, &a[from.0..i], &b[from.1..j]));
                }
                out.push(if a[i] == b[j] { Part::Same(&a[i..i + 1]) } else { Part::Edit(a[i]) });
                (i, j) = (i + 1, j + 1);
                from = (i, j);
            } else if common[(i + 1) * width + j] >= common[i * width + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
        if from != (a.len(), b.len()) {
            out.push(Part::Differs(head + from.0, &a[from.0..], &b[from.1..]));
        }
    }
    out.push(Part::Same(&rest_old[rest_old.len() - tail..]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn undone(ops: &[Value], before: &str, now: &str) -> (String, bool) {
        let (text, others) = without_the_edits(ops, "a.html", before.as_bytes(), now.as_bytes());
        (String::from_utf8(text).unwrap(), others)
    }

    fn op(from: &str, to: &str, file: &str, line: u64) -> Value {
        json!({ "originalText": from, "newText": to, "sourceHint": { "file": file, "line": line } })
    }

    #[test]
    fn the_edits_go_and_the_rest_stays() {
        // The hint of the second one is of another file, and that of the third one of a wrong line.
        let ops = [op("Two", "Zwei", "a.html", 2), op("Tom & Jerry", "Max", "b.html", 1), op("Five", "Fünf", "a.html", 1)];
        let before = "<h1>One</h1>\n<p>Two</p>\n<p>Three</p>\n<i>Tom &amp; Jerry</i>\n<b>Five</b>\n";
        // Only the edits, also a wrong one on its line, one over more lines, one of a text with an entity, and a line taken out.
        for (from, to) in [("", ""), ("Two", "Zwei"), ("<p>Two</p>", "<p>Zw</p>"), ("<p>Two</p>", "<p>\n  Zwei\n</p>"), ("Tom &amp; Jerry", "Max"), ("<p>Two</p>\n", ""), ("Five", "Funf")] {
            assert_eq!(undone(&ops, before, &before.replace(from, to)), (before.to_string(), false), "{to}");
        }
        // What the user wrote stays, with an edit and without one: beside it, below, at the end, and with the words of an edit.
        let mine = [
            before.replace("One", "Mine"),
            before.replace("Three", "Mine"),
            before.replace("Three", "Two of three"),
            format!("{before}<p>Mine</p>\n"),
            format!("{before}<p>Two weeks of notice</p>\n"),
            format!("<!-- -->\n{before}"),
            before.replace("<p>Two</p>\n", "<b>Mine</b>\n<p>Two</p>\n<p>Two, Zwei</p>\n"),
        ];
        for mine in mine {
            assert_eq!(undone(&ops, before, &mine), (mine.clone(), true));
            assert_eq!(undone(&ops, before, &mine.replace("<p>Two</p>", "<p>Zwei</p>")), (mine.clone(), true));
        }
        // Not the text of the edit, and a new line: nobody can tell which is whose, so both stay, and that is said.
        let unclear = before.replace("<p>Two</p>", "<p>Zw</p>\n<p>Mine</p>");
        assert_eq!(undone(&ops, before, &unclear), (unclear.clone(), true));
    }

    /// A text that a source has over several lines, or with a tag in it.
    #[test]
    fn a_text_is_found_through_gaps_and_tags() {
        let ops = [op("Hello big, wide world", "Hallo Welt", "a.html", 1), op("Bye now", "Ciao", "a.html", 5)];
        let before = "<p>\n  Hello <b>big</b>, wide\n  world\n</p>\n<p>Bye <i>now</i></p>\n<p>Three</p>\n";
        let edits = [
            before.replace("Hello <b>big</b>, wide\n  world", "Hallo Welt"),
            before.replace("Hello <b>big</b>, wide\n  world", "Hallo\n  Welt"),
            before.replace("<p>\n  Hello <b>big</b>, wide\n  world\n</p>", "<p>Hallo Welt</p>"),
            before.replace("Bye <i>now</i>", "<i>Ciao</i>"),
            before.replace("<p>Bye <i>now</i></p>", "<p>\n  Ciao\n</p>"),
        ];
        for edit in edits {
            assert_eq!(undone(&ops, before, &edit), (before.to_string(), false), "{edit}");
            let mine = |text: &str| text.replace("<p>Three</p>\n", "<p>Mine</p>\n<p>More</p>\n");
            // An edit over more lines, and right below it a change of the user: that is one change, so all of it stays, and that is said.
            let is_one = edit.contains("<p>\n  Ciao\n</p>");
            assert_eq!(undone(&ops, before, &mine(&edit)), (mine(if is_one { &edit } else { before }), true), "{edit}");
        }
    }

    /// The agent is told to change a lookup key or a label with the same text too.
    #[test]
    fn what_the_agent_changed_with_an_edit_goes_too() {
        let hinted = [op("Fast builds", "Quick builds", "a.html", 5)];
        let icons = "const icons = {\n  \"Fast builds\": bolt,\n};\n<hr>\n<h2>Fast builds</h2>\n";
        let somewhere = [json!({ "originalText": "Read more", "newText": "Learn more" })];
        let label = "<button\n  aria-label=\"Read more\"\n>\n  Read more\n</button>\n";
        // The place is the first line, and the other one has the text in a tag and beside it.
        let link = "<h2>Read more</h2>\n<hr>\n<a title=\"Read more\" class=\"a\">Read <b>more</b></a>\n";
        let hinted_link = [op("Read more", "Learn more", "a.html", 1)];
        for (ops, before, from, to) in [(&hinted, icons, "Fast", "Quick"), (&somewhere, label, "Read", "Learn"), (&hinted_link, link, "Read", "Learn")] {
            assert_eq!(undone(ops, before, &before.replace(from, to)), (before.to_string(), false), "{before}");
        }
        // The user's change of a tag there is not lost.
        let mine = link.replace("Read", "Learn").replace("class=\"a\"", "class=\"mine\"");
        assert_eq!(undone(&hinted_link, link, &mine), (mine.replace("<h2>Learn", "<h2>Read"), true));
    }

    /// Two edits on a line, or one twice, and not at a known place: the text is in the file more than once, and there is no hint.
    #[test]
    fn a_line_can_have_more_than_one_edit() {
        let op = |from: &str, to: &str| json!({ "originalText": from, "newText": to });
        let nav = "<nav><a>Home page</a> <a>Contact us</a></nav>\n<hr>\n<footer><a>Home page</a> <a>Contact us</a></footer>\n";
        let ops = [op("Home page", "Start page"), op("Contact us", "Contact us now"), op("Imprint", "")];
        let both = nav.replacen("Home page", "Start page", 1).replacen("Contact us", "Contact us now", 1);
        let all = nav.replace("Home page", "Start page").replace("Contact us", "Contact us now");
        for now in [&both, &all, &nav.replacen("Contact us", "Contact us now", 1)] {
            assert_eq!(undone(&ops, nav, now), (nav.to_string(), false), "{now}");
        }
        // What the user wrote on another line stays, and on this one it is not the edit alone.
        let mine = both.replace("<hr>", "<p>Mine</p>");
        assert_eq!(undone(&ops, nav, &mine), (nav.replace("<hr>", "<p>Mine</p>"), true));
        let mine = both.replacen("<nav>", "<nav id=\"mine\">", 1);
        assert_eq!(undone(&ops, nav, &mine), (mine.clone(), true));

        let twice = "[\n  { id: \"Basic plan\", name: \"Basic plan\" },\n];\nconst icons = {\n  \"Basic plan\": bolt,\n};\n";
        assert_eq!(undone(&[op("Basic plan", "Starter plan")], twice, &twice.replace("Basic", "Starter")), (twice.to_string(), false));
        // A long line that repeats itself comes to an end.
        let long = format!("{}\n", "Save it ".repeat(20_000));
        let saved = long.replace("Save it", "Save it Save it");
        let (text, others) = undone(&[op("Save it", "Save it Save it")], &long, &saved);
        assert!((text == long && !others) || (text == saved && others));
    }

    /// As many lines as before, with the breaks in other places: line by line it became a mix of both texts.
    #[test]
    fn an_edit_over_as_many_lines_goes_as_a_whole() {
        let ops = [json!({ "originalText": "Read more", "newText": "Learn more" })];
        let link = ("<a href=\"/about\"\n   class=\"link\">Read more</a>\n", "<a href=\"/about\" class=\"link\"\n   >Learn more</a>\n");
        let button = ("<button>\n  Read more\n</button>\n", "<button>Learn\n  more\n</button>\n");
        for (before, now) in [link, button] {
            assert_eq!(undone(&ops, before, now), (before.to_string(), false), "{now}");
        }
    }

    #[test]
    fn a_tag_of_the_user_beside_an_edit_stays() {
        let ops = [op("Two", "Zwei", "a.html", 1)];
        let before = "<p>Two</p>\n<div class=\"a\">\n<hr>\n";
        let spread = before.replace("<p>Two</p>", "<p>\n  Zwei\n</p>");
        assert_eq!(undone(&ops, before, &spread), (before.to_string(), false));
        let mine = spread.replace("\"a\"", "\"mine\"");
        assert_eq!(undone(&ops, before, &mine), (mine.clone(), true));
    }

    /// The new text is the place only in the file that the hint names.
    #[test]
    fn a_text_that_was_there_already_is_not_an_edits() {
        let (before, mine) = ("<a>Sign up</a>\n", "<a href=\"/mine\">Sign up now, mine</a>\n");
        let somewhere = [json!({ "originalText": "Get started", "newText": "Sign up" })];
        assert_eq!(undone(&somewhere, before, mine), (mine.to_string(), true));
        assert_eq!(undone(&[op("Get started", "Sign up", "a.html", 1)], before, "<a>Sign on</a>\n"), (before.to_string(), false));
    }

    /// Without a hint, and with the same text in another place.
    #[test]
    fn the_same_change_in_another_place_is_not_an_edits() {
        let hinted = [op("3", "4", "a.html", 1)];
        let before = "<b>3</b>\n<Grid cols={3} />\n<p>Three</p>\n";
        let mine = before.replace("{3}", "{4}");
        assert_eq!(undone(&hinted, before, &mine.replace("<b>3", "<b>4")), (mine.clone(), true));
        // The agent wrote its edit over more lines, and the user changed the number below.
        let mine = "<b>\n  4\n</b>\nconst cols = 4;\n<hr>\n";
        assert_eq!(undone(&hinted, "<b>3</b>\nconst cols = 3;\n<hr>\n", mine), (mine.to_string(), true));
        assert_eq!(undone(&hinted, "<b>3</b>\n<hr>\n", "<b>\n  4\n</b>\n<hr>\n"), ("<b>3</b>\n<hr>\n".to_string(), false), "control");
        let somewhere = [json!({ "originalText": "3", "newText": "4" })];
        let before = "<b>3</b>\n<i>3</i>\n";
        assert_eq!(undone(&somewhere, before, "<b>4</b>\n<i>3</i>\n"), ("<b>4</b>\n<i>3</i>\n".to_string(), true));
        // Lines that are gone are looked at one by one.
        let ops = [op("Two", "", "a.html", 1)];
        assert_eq!(undone(&ops, "<p>Two</p>\n<p>Three</p>\n<hr>\n", "<hr>\n"), ("<p>Two</p>\n<hr>\n".to_string(), true));
    }

    /// Of a text that is there twice the hint says which one: on its line, or the first one below it, where it is the line of the tag.
    #[test]
    fn the_hint_says_which_of_two() {
        let before = "<b>3</b>\n<p\n  class=\"x\">\n  3\n</p>\n";
        for (line, now) in [(1, before.replacen('3', "4", 1)), (2, before.replace("  3", "  4"))] {
            assert_eq!(undone(&[op("3", "4", "a.html", line)], before, &now), (before.to_string(), false), "{line}");
        }
        // A hint of another file says nothing of this one.
        assert_eq!(undone(&[op("3", "4", "b.html", 1)], "<b>3</b>\n", "<b>4</b>\n"), ("<b>4</b>\n".to_string(), true));
    }

    #[test]
    fn what_is_not_the_edit_alone_stays() {
        // One line for two, of which one only is the place of an edit.
        let now = "<p>Mine</p>\n<hr>\n";
        assert_eq!(undone(&[op("Two", "Zwei", "a.html", 1)], "<p>Two</p>\n<p>Three</p>\n<hr>\n", now), (now.to_string(), true));
        // The same letters in a longer word.
        let ops = [json!({ "originalText": "Read", "newText": "Learn" })];
        let before = "<b>Read</b>\n<hr>\n<p>Readers</p>\n";
        assert_eq!(undone(&ops, before, "<b>Learn</b>\n<hr>\n<p>Learners</p>\n"), ("<b>Read</b>\n<hr>\n<p>Learners</p>\n".to_string(), true));
        // A line that the user added right below an edit that is only in a tag.
        let ops = [json!({ "originalText": "Read more", "newText": "Learn more" })];
        let before = "<img alt=\"Read more\">\n<hr>\n<b>Read more</b>\n";
        let now = "<img alt=\"Learn more\">\n<p>Mine</p>\n<hr>\n<b>Learn more</b>\n";
        assert_eq!(undone(&ops, before, now), (before.replace("<hr>", "<p>Mine</p>\n<hr>"), true));
    }

    #[test]
    fn a_short_text_is_not_found_in_a_word_or_a_tag() {
        let ops = [json!({ "originalText": "a", "newText": "b" })];
        let before = "<main>\n<a>a</a>\n<p>data</p>\n</main>\n";
        let mine = before.replace("<main>", "<main class=\"x\">").replace("data", "Mine");
        assert_eq!(undone(&ops, before, &mine.replace(">a<", ">b<")), (mine, true));
    }

    #[test]
    fn line_ends_and_bytes_stay_as_they_are() {
        let ops = [op("Two", "Zwei", "a.html", 2)];
        // No newline at the end: a line that the user appended is one of its own.
        let before = "<h1>One</h1>\n<p>Two</p>";
        assert_eq!(undone(&ops, before, "<h1>One</h1>\n<p>Zwei</p>"), (before.to_string(), false));
        for line in ["<p>Two</p>", "<p>Zwei</p>"] {
            assert_eq!(undone(&ops, before, &format!("<h1>One</h1>\n{line}\n<p>Mine</p>\n")), (format!("{before}\n<p>Mine</p>\n"), true));
        }
        let before = "<h1>One</h1>\r\n<p>Two</p>\r\n";
        assert_eq!(undone(&ops, before, &(before.replace("Two", "Zwei") + "Mine\r\n")), (format!("{before}Mine\r\n"), true));
        let (text, others) = without_the_edits(&ops, "a.html", b"\xff\nTwo \xfe\n", b"\xff\nZwei \xfe\n\xfd\n");
        assert_eq!((text.as_slice(), others), (b"\xff\nTwo \xfe\n\xfd\n".as_slice(), true));
        // Too long to compare: it stays, and that is said.
        let long = |n: usize, mid: &str| (0..n).map(|i| format!("{mid}{i}\n")).collect::<String>();
        let (a, b) = (long(2500, "a") + "Two\n", long(2500, "b") + "Zwei\n");
        assert_eq!(undone(&ops, &a, &b), (b.clone(), true));
    }
}
