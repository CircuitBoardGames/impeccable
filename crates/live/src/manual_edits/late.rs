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
    /// Too much to tell whose it is: how many lines of the one, and what stands there in the other.
    Unclear(usize, Lines<'a>),
}

/// More pairs of lines than this are not compared. What stands there now is left then: it can be the user's work.
const PAIRS: usize = 4_000_000;

/// A shorter text counts as an edit's only at its place: `3` can be anywhere.
const LONG_ENOUGH: usize = 4;

pub fn is_long_enough(text: &str) -> bool {
    text.chars().filter(|c| !c.is_whitespace()).count() >= LONG_ENOUGH
}

/// The line of the file, from 0, that the edit is said to be on.
pub fn hinted_line(op: &Value) -> Option<usize> {
    let line = &op["sourceHint"]["line"];
    line.as_u64().or_else(|| line.as_str()?.parse().ok()).and_then(|line| (line as usize).checked_sub(1))
}

/// An edit, its texts without gaps, and the lines of the file, from 0, that have its text. None if that is not known: the text is in
/// more than one place, or it is an edit of another file.
#[derive(Clone)]
struct Edit {
    from: Vec<char>,
    to: Vec<char>,
    place: Option<(usize, usize)>,
    /// Whether the element goes with all that is in it, and not its text alone.
    removes: bool,
    /// The element in the browser: its tag, its id and its classes, and the line that it is said to be on.
    tag: String,
    names: Vec<String>,
    hint: Option<usize>,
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
///
/// An element that was removed comes back whole: some of its lines alone are broken markup, and by its lines alone it cannot be told
/// from the next one with the same tags (impeccable#163). So it is tried which of the elements around the text explains the most of
/// what is gone. If nothing is left to explain, the answer is `before`.
pub fn without_the_edits(ops: &[Value], file: &str, before: &[u8], now: &[u8]) -> (Vec<u8>, bool) {
    without_the_edits_in(TRIES, ops, file, before, now)
}

fn without_the_edits_in(mut cells: usize, ops: &[Value], file: &str, before: &[u8], now: &[u8]) -> (Vec<u8>, bool) {
    let old: Vec<&[u8]> = before.split(|b| *b == b'\n').collect();
    let new: Vec<&[u8]> = now.split(|b| *b == b'\n').collect();
    let edits = edits(ops, file, &old);
    let mut best = undo(&edits, &[], &old, &new);
    let mut removals: Vec<(&Edit, (usize, usize))> = edits.iter().filter(|edit| edit.removes).filter_map(|edit| Some((edit, edit.place?))).collect();
    if best.unexplained == 0 || removals.is_empty() {
        return (best.text, best.unexplained > 0);
    }
    // The agent can be half done. An element with its text still there explains what is gone of the next one like it, so it is the last.
    let (seen, seen_now) = (visible(&old), visible(&new));
    let still_stands = |edit: &Edit| places(&seen_now, &edit.from).len() >= places(&seen, &edit.from).len();
    removals.sort_by_cached_key(|(edit, _)| still_stands(edit));
    let of_gone = removals.iter().take_while(|(edit, _)| !still_stands(edit)).count();
    let removed: Vec<(usize, usize)> = removals.iter().map(|(_, place)| *place).collect();
    let nothing = || (now.to_vec(), true);
    // A pair of lines with the text of an edit is read letter by letter, if the edit can be there.
    let has_text = |(i, line): (usize, &&[u8])| edits.iter().any(|edit| edit.may_be_at(i) && edit.times_in(&plain(line)) > 0);
    let with_text: Vec<bool> = old.iter().enumerate().map(has_text).collect();
    // By what is compared in this try: where nobody removed the element, all from it to the next change differs (impeccable#171).
    let cost = |gone: &[(usize, usize)]| {
        let left: Vec<usize> = (0..old.len()).filter(|line| !is_in(gone, *line)).collect();
        let size = differing(&left.iter().map(|line| old[*line]).collect::<Vec<_>>(), &new);
        let texts = left.iter().filter(|line| with_text[**line]).count();
        // More than PAIRS is not compared at all.
        if size > PAIRS { old.len() + new.len() } else { size + size.min(texts * new.len()) * 200 }
    };
    let mut try_without = |gone: &[(usize, usize)]| {
        cells = cells.checked_sub(cost(gone))?;
        Some(undo(&edits, gone, &old, &new)).filter(|undone| !undone.is_unclear)
    };
    let lines: Vec<String> = old.iter().map(|line| String::from_utf8_lossy(line).into_owned()).collect();
    let dialect = crate::wrap_common::Dialect::of(file);
    let around: Vec<Vec<(usize, usize)>> = removed.iter().map(|place| elements_around(&lines, *place, dialect)).collect();
    // The elements to remove themselves, as far as they are known. A search may take the widest that can be meant; what is said not.
    let targets: Vec<Target> = removals.iter().zip(&around).filter_map(|((edit, _), around)| target(edit, &old, &lines, around)).collect();
    let likely: Vec<(usize, usize)> = targets.iter().map(|target| target.element).collect();
    let widest: Vec<(usize, usize)> = targets.iter().map(|target| target.widest).collect();
    let sure: Vec<(usize, usize)> = targets.iter().filter(|target| target.is_sure).map(|target| target.element).collect();
    // Whether these lines have more in them than those elements, and what is empty without them. The first are for what is text.
    let has_more = |gone: &[(usize, usize)], texts: &[(usize, usize)], likely: &[(usize, usize)]| {
        let rest = |but: &[(usize, usize)]| -> Vec<usize> { (0..old.len()).filter(|line| is_in(gone, *line) && !is_in(&removed, *line) && !is_in(but, *line)).collect() };
        let text: Vec<&[u8]> = rest(texts).iter().map(|line| old[*line]).collect();
        if !visible(&text).is_empty() {
            return true;
        }
        if likely.len() < removals.len() {
            return false;
        }
        // Above what was to go there are only tags that open, and below it those that close them. Any other tag shows something by
        // itself: an image, a field, an icon, a component. A comment is somebody's too.
        let (mut opened, mut closed) = (0, 0);
        for run in rest(likely).chunk_by(|line, next| line + 1 == *next) {
            let run: Vec<&[u8]> = run.iter().map(|line| old[*line]).collect();
            let closes: Vec<bool> = text_and_tags(&run).1.iter().map(|tag| tag.starts_with(&['<', '/'])).collect();
            if closes.windows(2).any(|two| !two[0] && two[1]) {
                return true;
            }
            closed += closes.iter().filter(|closes| **closes).count();
            opened += closes.iter().filter(|closes| !**closes).count();
        }
        opened != closed
    };
    let mut gone: Vec<(usize, usize)> = Vec::new();
    // First each for itself: what is around two of them explains the lines of both, and can still be there.
    for is_wide in [false, true] {
        for (nth, (place, around)) in removed.iter().zip(&around).enumerate() {
            if best.unexplained == 0 || !is_wide && is_in(&gone, place.0) {
                continue;
            }
            let others = gone.clone();
            for element in around {
                if !is_wide && removed.iter().any(|other| other != place && is_in(&[*element], other.0)) {
                    continue;
                }
                let with_it = joined(others.iter().copied().chain([*element]));
                let Some(undone) = try_without(&with_it) else {
                    // Not the best of some: the one that was not tried can be the one around this. But where all that are gone were
                    // found, and this one still stands, what was found is right.
                    let is_right = nth >= of_gone && removed[..of_gone].iter().all(|place| is_in(&gone, place.0)) && !best.is_unclear;
                    return if is_right { (best.text, true) } else { nothing() };
                };
                // With more in it, it is not the one to remove. It is only if that explains all: the user can have changed the rest.
                if undone.unexplained < best.unexplained && (undone.unexplained == 0 || !has_more(&[*element], &widest, &widest)) {
                    (best, gone) = (undone, with_it);
                }
            }
        }
    }
    if best.unexplained == 0 {
        // The user can have taken out what else was in it.
        return (best.text, has_more(&gone, &sure, &likely));
    }
    // With what was around it alone (`{open && (`), or the lines of an object. The user can have taken out a line there, so it is said.
    let known = if gone.is_empty() { &removed } else { &gone };
    for (above, below) in (0..=5).flat_map(|above| (0..=5).map(move |below| (above, below))) {
        let wider = joined(known.iter().map(|(first, last)| (first.saturating_sub(above), (last + below).min(old.len() - 1))));
        // What was found before is right without this too.
        let Some(undone) = try_without(&wider) else { break };
        if undone.unexplained == 0 {
            return (undone.text, true);
        }
    }
    if best.is_unclear {
        return nothing();
    }
    (best.text, true)
}

/// More pairs of lines than this are not looked at for all the elements that can be the removed one.
const TRIES: usize = 200_000_000;

/// The pairs of lines that `parts` compares.
fn differing(old: Lines, new: Lines) -> usize {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..].iter().rev().zip(new[head..].iter().rev()).take_while(|(a, b)| a == b).count();
    ((old.len() - head - tail).max(1)).saturating_mul((new.len() - head - tail).max(1))
}

/// The ranges in their order, those that touch or overlap as one.
fn joined(ranges: impl Iterator<Item = (usize, usize)>) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = ranges.collect();
    ranges.sort();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (first, last) in ranges {
        match out.last_mut() {
            Some((_, end)) if first <= *end + 1 => *end = last.max(*end),
            _ => out.push((first, last)),
        }
    }
    out
}

fn is_in(ranges: &[(usize, usize)], line: usize) -> bool {
    ranges.iter().any(|(first, last)| (*first..=*last).contains(&line))
}

struct Undone {
    text: Vec<u8>,
    /// How many lines, of the one and of the other, are neither the same nor of an edit. With none it is the text of before.
    unexplained: usize,
    is_unclear: bool,
}

/// `new` without the edits, and with the lines `gone` of `old` put back where they were.
fn undo<'a>(edits: &[Edit], gone: &[(usize, usize)], old: Lines<'a>, new: Lines) -> Undone {
    let left: Vec<usize> = (0..old.len()).filter(|line| !is_in(gone, *line)).collect();
    let gone_lines: Vec<(usize, Lines<'a>)> = gone.iter().map(|(first, last)| (left.partition_point(|line| line < first), &old[*first..=*last])).collect();
    let mut gone_lines = gone_lines.into_iter().peekable();
    let edits: Vec<Edit> = edits
        .iter()
        .filter(|edit| !(edit.removes && edit.place.is_some_and(|(first, _)| is_in(gone, first))))
        .map(|edit| {
            let place = edit.place.and_then(|(first, last)| Some((left.binary_search(&first).ok()?, left.binary_search(&last).ok()?)));
            Edit { place, ..edit.clone() }
        })
        .collect();
    let old: Vec<&[u8]> = left.iter().map(|line| old[*line]).collect();
    let is_place = |line: usize| edits.iter().any(|edit| edit.is_at(line));
    let is_removed = |line: usize| edits.iter().any(|edit| edit.removes && edit.is_at(line));
    // Each line with a `\n`; the last one is taken away at the end.
    let (mut out, mut unexplained, mut is_unclear) = (Vec::<u8>::new(), 0, false);
    fn write(out: &mut Vec<u8>, lines: &[&[u8]]) {
        for line in lines {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    // The line of before that is next.
    let mut next = 0;
    // `lines` for the next `count` lines of before: these themselves, or what stands there now.
    let mut put = |out: &mut Vec<u8>, count: usize, lines: &[&[u8]], is_as_before: bool| {
        for i in 0..count.max(1) {
            while let Some((_, element)) = gone_lines.next_if(|(at, _)| *at <= next + i) {
                write(out, element);
            }
            if is_as_before {
                write(out, lines.get(i..i + 1).unwrap_or_default());
            }
        }
        if !is_as_before {
            write(out, lines);
        }
        next += count;
    };
    for part in parts(&edits, &old, new) {
        match part {
            Part::Same([]) => {}
            Part::Same(lines) => put(&mut out, lines.len(), lines, true),
            Part::Edit(was) => put(&mut out, 1, &[was], true),
            Part::Unclear(count, is) => {
                is_unclear = true;
                unexplained += count + is.len();
                put(&mut out, count, is, false);
            }
            Part::Differs(at, was, is) => {
                // More than the text of a removed element: one of these lines alone is broken markup.
                let is_blank = |line: &[u8]| line.trim_ascii().is_empty();
                let range = at..at + was.len();
                let is_cut = is.is_empty() && range.clone().any(is_removed) && range.clone().any(|line| !is_place(line) && !is_blank(old[line]));
                // As many lines as before, or none: each for itself, as the user can have changed the one below. But where one of
                // them was to go and is gone, as many as before are one more than the edits leave, and that one is somebody's (impeccable#171).
                // Only its own place is looked at: the text can also be in a line that the user wrote.
                let is_gone = |line: usize| {
                    edits.iter().any(|edit| {
                        let Some((first, last)) = edit.place.filter(|_| edit.removes && edit.is_at(line)) else { return false };
                        places(&visible(&is[first.max(at) - at..=(last - at).min(is.len() - 1)]), &edit.from).is_empty()
                    })
                };
                let is_one_for_one = was.len() == is.len() && !(was.len() > 1 && range.clone().any(is_gone));
                let hunks: Vec<(usize, Lines, Lines)> = if !is_cut && (is_one_for_one || is.is_empty()) && !is_spread(&edits, at, was, is) {
                    (0..was.len()).map(|i| (at + i, &was[i..i + 1], is.get(i..i + 1).unwrap_or_default())).collect()
                } else {
                    vec![(at, was, is)]
                };
                for (at, was, is) in hunks {
                    // In the place of a removed element a line is the user's, if it is not the old one without the text.
                    let is_its_place = |line: usize| if is.is_empty() { is_place(line) } else { edits.iter().any(|edit| !edit.removes && edit.is_at(line)) };
                    let in_place = !was.is_empty() && is.len() <= was.len() && (at..at + was.len()).all(is_its_place);
                    let of_an_edit = in_place || is_spread(&edits, at, was, is);
                    if !of_an_edit {
                        unexplained += was.len() + is.len();
                    }
                    put(&mut out, was.len(), if of_an_edit { was } else { is }, of_an_edit);
                }
            }
        }
    }
    for (_, element) in gone_lines {
        write(&mut out, element);
    }
    out.pop();
    Undone { text: out, unexplained, is_unclear }
}

fn edits(ops: &[Value], file: &str, old: Lines) -> Vec<Edit> {
    let seen = visible(old);
    let text = |op: &Value, key: &str| op[key].as_str().map(|t| plain(t.as_bytes()).into_iter().filter(|c| !c.is_whitespace()).collect::<Vec<char>>());
    let edit = |op: &Value| {
        let from = text(op, "originalText").filter(|t| !t.is_empty())?;
        let to = text(op, "newText").unwrap_or_default();
        let tag = op["tag"].as_str().unwrap_or_default().to_string();
        let names = op["classes"].as_array().into_iter().flatten().chain([&op["elementId"]]).filter_map(Value::as_str).filter(|name| !name.is_empty());
        let names: Vec<String> = names.map(String::from).collect();
        let hint = &op["sourceHint"];
        if hint["file"].as_str().is_some_and(|f| f.trim_start_matches("./") != file) {
            return Some(Edit { from, to, place: None, removes: false, tag, names, hint: None });
        }
        // The new text where an earlier try had put it there. Only in the file of the hint: in another one it can be the user's.
        let mut found = places(&seen, &from);
        if found.is_empty() && hint["file"].is_string() {
            found = places(&seen, &to);
        }
        let hinted = hinted_line(op);
        let removes = op["removeElement"] == true;
        // The hint can be the line of the tag, with the text some lines below.
        let near = |line: usize| {
            // The text of an element with all that is in it does not begin above its tag.
            if let Some(below) = found.iter().find(|(first, _)| removes && (line..line.saturating_add(20)).contains(first)) {
                return Some(*below);
            }
            let on_it = found.iter().find(|(first, last)| (*first..=*last).contains(&line));
            on_it.or_else(|| found.iter().find(|(first, _)| (line..line.saturating_add(20)).contains(first))).copied()
        };
        let place = hinted.and_then(near).or(if found.len() == 1 { found.first().copied() } else { None });
        Some(Edit { from, to, place, removes, tag, names, hint: hinted })
    };
    ops.iter().filter_map(edit).collect()
}

/// The elements that have the lines of `place`, and their own lines for themselves. The innermost one first.
fn elements_around(lines: &[String], place: (usize, usize), dialect: crate::wrap_common::Dialect) -> Vec<(usize, usize)> {
    use crate::wrap_common::{find_closing_line, opener_tag};
    // Each tag above that is not closed is looked for up to the end.
    let lines = &lines[..lines.len().min(place.1 + 2_000)];
    let above = place.0.saturating_sub(200);
    if lines[above..].iter().map(String::len).sum::<usize>() > 1_000_000 {
        return Vec::new();
    }
    let of = |first: usize| {
        let tag = opener_tag(&lines[first])?;
        lines[first].trim_start().strip_prefix('<')?.strip_prefix(tag.as_str())?;
        let last = find_closing_line(lines, first, dialect).filter(|last| *last >= place.1)?;
        // Tag by tag, nothing comes after the one that closes it.
        let tags: Vec<String> = lines[first..=last].join("\n").split_inclusive('>').map(String::from).collect();
        let end = find_closing_line(&tags, 0, dialect)?;
        tags[end + 1..].iter().all(|rest| rest.trim().is_empty()).then_some((first, last))
    };
    (above..=place.0).rev().filter_map(of).take(8).collect()
}

/// The element that an edit removes.
struct Target {
    element: (usize, usize),
    is_sure: bool,
    /// If it is not sure, the widest one that can be meant.
    widest: (usize, usize),
}

/// Which of the elements `around` the text the edit removes, and whether that is sure: the one on the line of the hint, if it has the
/// tag or is a component; the only one that can have the tag, the id and the classes; else the innermost one that fits best.
fn target(edit: &Edit, old: Lines, lines: &[String], around: &[(usize, usize)]) -> Option<Target> {
    let tag = |element: &(usize, usize)| crate::wrap_common::opener_tag(&lines[element.0]).unwrap_or_default();
    let is_its = |element: &&(usize, usize)| tag(element).eq_ignore_ascii_case(&edit.tag);
    let is_component = |element: &(usize, usize)| tag(element).starts_with(|c: char| c.is_ascii_uppercase());
    let is_part = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let opener = |element: &(usize, usize)| -> String {
        let (first, last) = *element;
        text_and_tags(&old[first..=last.min(first + 20)]).1.into_iter().next().unwrap_or_default().into_iter().collect()
    };
    let has_names = |element: &&(usize, usize)| {
        let opener = opener(element);
        let has = |name: &String| opener.match_indices(name.as_str()).any(|(at, _)| !opener[..at].ends_with(is_part) && !opener[at + name.len()..].starts_with(is_part));
        !edit.names.is_empty() && edit.names.iter().all(has)
    };
    if let Some(hinted) = around.iter().find(|element| Some(element.0) == edit.hint && (is_its(element) || is_component(element))) {
        return Some(Target { element: *hinted, is_sure: true, widest: *hinted });
    }
    let its: Vec<&(usize, usize)> = around.iter().filter(is_its).collect();
    let named = its.iter().position(&has_names);
    // What is computed in a tag can be the same names.
    let is_only = |at: usize| its.iter().enumerate().all(|(other, element)| other == at || !has_names(element) && !opener(element).contains('{'));
    let is_sure = named.is_some_and(is_only);
    let element = **its.get(named.unwrap_or(0))?;
    Some(Target { element, is_sure, widest: if is_sure { element } else { **its.last()? } })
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
        out.push(Part::Unclear(a.len(), b));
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

    fn removal(text: &str, line: u64) -> Value {
        json!({ "originalText": text, "deleted": true, "removeElement": true, "tag": "section", "sourceHint": { "file": "a.html", "line": line } })
    }

    const CARD: &str = "<section class=\"card\">\n  <hr>\n  <h2>Fast builds</h2>\n</section>\n";

    /// impeccable#163: line by line, only the one with the text came back.
    #[test]
    fn a_removed_element_comes_back_whole() {
        let other = CARD.replace("Fast builds", "Other");
        let footer = "<footer>\n  <p>Old words here</p>\n</footer>\n";
        let ops = |line: u64| [removal("Fast builds", line), json!({ "originalText": "Old words here", "newText": "New words" })];
        for before in [CARD.to_string(), format!("{CARD}{other}"), format!("{other}{CARD}{other}"), format!("<main>\n{CARD}</main>\n"), CARD.replace("section", "Card")] {
            let before = format!("{before}{footer}");
            let line = before.split("Fast").next().unwrap().lines().count() as u64;
            let without = if before.contains("<Card") { before.replace(&CARD.replace("section", "Card"), "") } else { before.replace(CARD, "") };
            assert_ne!(without, before);
            for hint in [line, line - 2] {
                for now in [without.clone(), without.replace("Old words here", "New words")] {
                    assert_eq!(undone(&ops(hint), &before, &now), (before.clone(), false), "{now}");
                    // What the user wrote elsewhere stays.
                    let mine = |text: &str| text.replace("</footer>", "</footer>\n<p>Mine</p>");
                    assert_eq!(undone(&ops(hint), &before, &mine(&now)), (mine(&before), true), "{now}");
                }
            }
        }
        // The hint is the tag, and the same text stands above it.
        let team = "<p>Our team</p>\n<div>\n  <h2>Our team</h2>\n  <p>Our team</p>\n</div>\n<hr>\n";
        assert_eq!(undone(&[removal("Our team Our team", 2)], team, "<p>Our team</p>\n<hr>\n"), (team.to_string(), false));
        // All that is in an element that stays.
        let grid = format!("<h1>Title</h1>\n<div>\n{CARD}{}</div>\n", CARD.replace("Fast builds", "Slow builds"));
        let empty = "<h1>Title</h1>\n<div>\n</div>\n";
        assert_eq!(undone(&[removal("Fast builds", 3), removal("Slow builds", 7)], &grid, empty), (grid.clone(), false));
        // Two next to each other, by two edits, in either order.
        let slow = CARD.replace("Fast builds", "Slow builds");
        let mut both = [removal("Fast builds", 1), removal("Slow builds", 5)];
        for _ in 0..2 {
            assert_eq!(undone(&both, &format!("{CARD}{slow}<hr>\n"), "<hr>\n"), (format!("{CARD}{slow}<hr>\n"), false));
            both.reverse();
        }
        // Of two that are the same it is the one of the hint.
        let item = "<li>\n  Fast builds\n</li>\n";
        assert_eq!(undone(&[removal("Fast builds", 1)], &format!("{item}{item}"), item), (format!("{item}{item}"), false));
    }

    /// The agent is told to take out what is empty without it. That comes back too, and what is no element is said, as the user can
    /// have done it.
    #[test]
    fn what_went_with_a_removed_element_comes_back() {
        for (start, end, is_said) in [("<li>\n", "</li>\n", false), ("{open && (\n", ")}\n", true), ("<b>Mine</b>\n", "", true)] {
            let before = format!("<p>a</p>\n{start}{CARD}{end}<p>x</p>\n");
            assert_eq!(undone(&[removal("Fast builds", 3)], &before, "<p>a</p>\n<p>x</p>\n"), (before, is_said));
        }
    }

    fn removal_of(tag: &str, text: &str, line: u64) -> Value {
        let mut op = removal(text, line);
        op["tag"] = json!(tag);
        op
    }

    /// An apply that stopped between two of them: the one that still stands there is not the one that is gone.
    #[test]
    fn a_removed_element_comes_back_beside_one_that_is_not_removed_yet() {
        let slow = CARD.replace("Fast builds", "Slow builds");
        let page = |inner: &str| format!("<main>\n{inner}</main>\n");
        let before = page(&format!("{CARD}{slow}"));
        let mut both = [removal("Fast builds", 2), removal("Slow builds", 6)];
        for _ in 0..2 {
            for left in [CARD, slow.as_str()] {
                assert_eq!(undone(&both, &before, &page(left)), (before.clone(), false), "{left}");
                let mine = "<b>Mine</b>\n";
                assert_eq!(undone(&both, &before, &page(&format!("{left}{mine}"))), (page(&format!("{CARD}{slow}{mine}")), true), "{left}");
            }
            both.reverse();
        }
    }

    /// What stood around it is the user's: it does not come back beside what they made of it, and not without a word.
    #[test]
    fn a_removed_element_brings_nothing_else_back_in_silence() {
        let page = |inner: &str| format!("<main>\n{inner}<p>x</p>\n</main>\n");
        let before = page("<div class=\"card\">\n  <h2>Fast builds</h2>\n  <p>Old words</p>\n</div>\n");
        let mine = |heading: &str| page(&format!("<div class=\"mine\">\n{heading}  <p>My words</p>\n</div>\n"));
        assert_eq!(undone(&[removal_of("h2", "Fast builds", 3)], &before, &mine("")), (mine("  <h2>Fast builds</h2>\n"), true));
        for other in ["<img src=\"mine.png\">", "<input name=\"mail\">", "<Chart data={sales} />", "<!-- my note -->", "<!-- one --><!-- two -->", "<i class=\"icon\"></i>", "<iframe src=\"/mine\"></iframe>"] {
            let before = page(&format!("<div>\n  {other}\n  <h2>Fast builds</h2>\n</div>\n"));
            assert_eq!(undone(&[removal_of("h2", "Fast builds", 4)], &before, &page("")), (before.clone(), true), "{other}");
            assert_eq!(undone(&[removal_of("div", "Fast builds", 2)], &before, &page("")), (before.clone(), false), "{other}: all of it was to go");
        }
    }

    /// What is in the element itself is no reason to leave it out, whatever it is: by the line of the hint, or by its names.
    #[test]
    fn a_removed_element_is_known_by_its_line_or_its_names() {
        let page = |inner: &str, end: &str| format!("<main>\n{inner}<p>{end}</p>\n</main>\n");
        let nested = "<div class=\"card big\">\n  <img src=\"x.png\">\n  <div class=\"card-body\">\n    <h2>Fast builds</h2>\n  </div>\n</div>\n";
        let by_id = nested.replace("class=\"card big\"", "id=\"card\"");
        let elements = [
            ("li", json!(null), json!([]), "<li onClick={() => open(1)}>\n  Fast builds\n</li>\n"),
            ("div", json!(null), json!([]), "<div>\n  {open && (\n    <h2>Fast builds</h2>\n  )}\n</div>\n"),
            ("section", json!(null), json!([]), "<Card>\n  <hr>\n  {open && (\n    <h2>Fast builds</h2>\n  )}\n</Card>\n"),
            ("div", json!(null), json!(["big", "card"]), nested),
            ("div", json!("card"), json!([]), by_id.as_str()),
        ];
        for (tag, id, classes, element) in elements {
            let mut op = removal_of(tag, "Fast builds", 2);
            (op["classes"], op["elementId"]) = (classes, id);
            let mut unhinted = op.clone();
            unhinted["sourceHint"] = json!(null);
            let has_names = op["classes"] != json!([]) || op["elementId"].is_string();
            for (op, is_sure) in [(op, true), (unhinted, has_names)] {
                if !is_sure && tag == "section" {
                    continue; // Nothing says that it is the component.
                }
                assert_eq!(undone(std::slice::from_ref(&op), &page(element, "x"), &page("", "x")), (page(element, "x"), !is_sure), "{op}");
                assert_eq!(undone(std::slice::from_ref(&op), &page(element, "x"), &page("", "Mine")), (page(element, "Mine"), true), "{op}");
            }
        }
    }

    /// Two that fit: the one or the other comes back, and what else does is said.
    #[test]
    fn a_removed_element_that_can_be_another_one_is_said() {
        let page = |inner: &str| format!("<main>\n{inner}<p>x</p>\n</main>\n");
        for inner in ["<div class=\"flex\">", "<div onClick={() => go()} class=\"flex\">", "<div class={row}>"] {
            let before = page(&format!("<div class=\"flex\">\n  <p>Keep</p>\n  {inner}\n    Fast builds\n  </div>\n</div>\n"));
            let mut op = removal_of("div", "Fast builds", 4);
            (op["classes"], op["sourceHint"]) = (json!(["flex"]), json!(null));
            assert_eq!(undone(std::slice::from_ref(&op), &before, &page("")), (before.clone(), true), "{inner}");
            // The outer one explains it better, so it is that one.
            let end = |text: &str| text.replace("<p>x</p>", "<p>Mine</p>");
            assert_eq!(undone(&[op], &before, &end(&page(""))), (end(&before), true), "{inner}");
        }
    }

    /// The whole of a large element went with it. Nothing else is left to explain, so it comes back, and it is said.
    #[test]
    fn a_removed_element_can_have_taken_a_large_one_with_it() {
        let rest = (0..8).map(|i| format!("  <p>Keep {i}</p>\n")).collect::<String>();
        let before = format!("<main>\n<section>\n  <h2>Fast builds</h2>\n{rest}</section>\n<p>x</p>\n</main>\n");
        assert_eq!(undone(&[removal_of("h2", "Fast builds", 3)], &before, "<main>\n<p>x</p>\n</main>\n"), (before, true));
    }

    /// Some of its lines alone would not even parse. So nothing comes back, and that is said.
    #[test]
    fn a_removed_element_does_not_come_back_in_part() {
        let list = |inner: &str, n: u8| format!("const cards = [\n{inner}];\nconst n = {n};\n");
        let now = list("", 2);
        assert_eq!(undone(&[removal("Fast builds", 3)], &list("  {\n    title: \"Fast builds\",\n  },\n", 1), &now), (now, true));
        // What stands behind its end on the same line is not a part of it.
        let before = "<div>\n  Fast builds\n</div><img src=\"mine.png\">\n<hr>\n";
        let now = "<hr>\n<b>Mine</b>\n";
        assert_eq!(undone(&[removal_of("div", "Fast builds", 1)], before, now), (now.to_string(), true));
    }

    /// The search for what went with it can end early. What was found by then stays found.
    #[test]
    fn a_removed_element_is_found_with_little_left_to_try() {
        let page = |title: &str, inner: &str, more: &str, end: &str| format!("<main>\n  <h1>{title}</h1>\n{inner}  <p>{more}</p>\n  <p>{end}</p>\n</main>\n");
        let before = page("Title", CARD, "Read more", "end");
        let now = page("Mine", "", "Learn more", "Mine too");
        let ops = [removal("Fast builds", 3), op("Read more", "Learn more", "a.html", 7)];
        let within = |tries: usize| {
            let (text, others) = without_the_edits_in(tries, &ops, "a.html", before.as_bytes(), now.as_bytes());
            (String::from_utf8(text).unwrap(), others)
        };
        assert_eq!(within(TRIES), (page("Mine", CARD, "Read more", "Mine too"), true));
        assert_eq!(within(20_000), within(TRIES));
        assert_eq!(within(0), (now.clone(), true), "nothing was found yet");
    }

    /// Many removals that nobody did, or that one was done of, and one line of the user at the end: each try compared nearly the whole
    /// file, and was counted as one line (impeccable#171).
    #[test]
    fn many_removals_that_are_not_done_yet() {
        let card = |i: u64| CARD.replace("Fast builds", &format!("Fast builds {i}"));
        let page = |first: u64, end: &str| (first..475).map(card).collect::<String>() + &format!("<p>{end}</p>\n");
        let ops: Vec<Value> = (0..60).map(|i| removal(&format!("Fast builds {i}"), i * 4 + 3)).collect();
        for first in [0, 1] {
            let start = std::time::Instant::now();
            assert_eq!(undone(&ops, &page(0, "The end"), &page(first, "Mine")), (page(0, "Mine"), true), "{first}");
            // Seconds; without the count it is many minutes.
            assert!(start.elapsed().as_secs() < 120, "{:?}", start.elapsed());
        }
    }

    /// Whatever stands beside it, and whatever else the agent changed: the edits alone go without a trace, and a line of the user stays.
    #[test]
    fn a_removed_element_among_others_like_it() {
        let mut seed = 163u64;
        let mut below = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % n
        };
        let (mut removals, mut with_mine, mut not_yet) = (0, 0, 0);
        for round in 0..3_000 {
            let (mut before, mut agent, mut ops) = (Vec::new(), Vec::new(), Vec::new());
            for i in 0..2 + below(5) {
                let text = format!("Text number {i}");
                let shape = below(4);
                let lines = |text: &str| -> Vec<String> {
                    let block: &[&str] = [&["<li>@</li>"][..], &["<li>", "  @", "</li>"], &["<div>", "  <hr>", "  <h2>@</h2>", "</div>"], &["<div>", "  <p>", "    @", "  </p>", "</div>"]][shape];
                    block.iter().map(|line| line.replace('@', text)).collect()
                };
                let line = before.len() as u64 + 1;
                let tag = if shape < 2 { "li" } else { "div" };
                match below(4) {
                    0 => {
                        ops.push(removal_of(tag, &text, line));
                        removals += 1;
                    }
                    // The agent has not come to it.
                    3 => {
                        ops.push(removal_of(tag, &text, line));
                        agent.extend(lines(&text));
                        not_yet += 1;
                    }
                    1 => {
                        ops.push(op(&text, &format!("Copy {i}"), "a.html", line));
                        agent.extend(lines(&format!("Copy {i}")));
                    }
                    _ => agent.extend(lines(&text)),
                }
                before.extend(lines(&text));
            }
            let end = if below(2) == 0 { "\n" } else { "" };
            let file = |lines: &[String]| format!("<main>\n{}</main>{end}", lines.iter().map(|line| format!("{line}\n")).collect::<String>());
            for op in &mut ops {
                op["sourceHint"]["line"] = json!(op["sourceHint"]["line"].as_u64().unwrap() + 1);
            }
            assert_eq!(undone(&ops, &file(&before), &file(&agent)), (file(&before), false), "round {round}: {}", file(&agent));
            let mut mine = agent.clone();
            mine.insert(below(agent.len() + 1), "<b>Mine</b>".to_string());
            let (text, others) = undone(&ops, &file(&before), &file(&mine));
            assert!(others, "round {round}: {}\n->\n{text}", file(&mine));
            if text.contains("<b>Mine</b>") {
                with_mine += 1;
            }
        }
        assert!(removals > 2_000 && not_yet > 2_000);
        assert_eq!(with_mine, 3_000, "a line that the user added is never taken away");
    }

    /// impeccable#171: as many lines as before were taken one for one, so the line of the user passed for the place of the second edit.
    #[test]
    fn a_line_of_the_user_beside_a_removed_element_stays() {
        let ops = [removal_of("p", "Zero", 1), op("One", "Eins", "a.html", 2)];
        let before = "<p>Zero</p>\n<p>One</p>\n";
        assert_eq!(undone(&ops, before, "<p>Uno</p>\n<b>Mine</b>\n"), ("<p>Zero</p>\n<p>Uno</p>\n<b>Mine</b>\n".to_string(), true));
        assert_eq!(undone(&ops, before, "<p>Eins</p>\n<b>Mine</b>\n"), (format!("{before}<b>Mine</b>\n"), true));
        // The line of the user has the removed text in it.
        assert_eq!(undone(&ops, before, "<p>Uno</p>\n<b>Zero weeks</b>\n"), ("<p>Zero</p>\n<p>Uno</p>\n<b>Zero weeks</b>\n".to_string(), true));
        // The controls: the edits alone, the second one also with a wrong text.
        for now in ["<p>Eins</p>\n", "<p>Uno</p>\n"] {
            assert_eq!(undone(&ops, before, now), (before.to_string(), false), "{now}");
        }
        // It was not taken out, and the user changed it: it is not put back beside itself.
        let there = "<p class=\"x\">Zero</p>\n<p>Uno</p>\n";
        assert_eq!(undone(&ops, before, there), (there.replace("Uno", "One"), true));
    }

    #[test]
    fn what_the_user_wrote_in_the_place_of_a_removed_element_stays() {
        let of = |inner: &str| format!("<p>a</p>\n{inner}<p>b</p>\n");
        for mine in ["<ul>\n  <li>x</li>\n  <li>Mine</li>\n</ul>\n", "  <hr>\n", "<b>Mine</b>\n"] {
            assert_eq!(undone(&[removal("Fast builds", 2)], &of(CARD), &of(mine)), (of(&format!("{CARD}{mine}")), true), "{mine}");
        }
        // They took out more than the element, and that is said.
        let section = "<section>\n  <h2>Keep this heading</h2>\n  <p>Fast builds</p>\n</section>\n";
        assert_eq!(undone(&[removal("Fast builds", 4)], &of(section), &of("")), (of(section), true));
        // It is still there, and the user changed it.
        let mine = of(&CARD.replace("<hr>", "<hr class=\"mine\">"));
        assert_eq!(undone(&[removal("Fast builds", 2)], &of(CARD), &mine), (mine.clone(), true));
    }

    #[test]
    fn a_removed_element_that_shares_its_line_or_has_no_tag() {
        // On a line with others, and only its text gone.
        let shared = "<p>a</p><b>Fast builds</b>\n<hr>\n";
        assert_eq!(undone(&[removal("Fast builds", 1)], shared, "<p>a</p>\n<hr>\n"), (shared.to_string(), false));
        let alone = "<h2>Fast builds</h2>\n<hr>\n";
        assert_eq!(undone(&[removal("Fast builds", 1)], alone, "<h2></h2>\n<hr>\n"), (alone.to_string(), false));
        assert_eq!(undone(&[removal("Fast builds", 1)], alone, "<hr>\n"), (alone.to_string(), false));
        let list = "const cards = [\n  { title: \"Fast builds\" },\n  { title: \"Other\" },\n];\n";
        assert_eq!(undone(&[removal("Fast builds", 2)], list, &list.replace("  { title: \"Fast builds\" },\n", "")), (list.to_string(), false));
        let long = list.replace("{ title: \"Fast builds\" }", "{\n    title: \"Fast builds\",\n  }");
        assert_eq!(undone(&[removal("Fast builds", 3)], &long, &list.replace("  { title: \"Fast builds\" },\n", "")), (long.clone(), true));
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
