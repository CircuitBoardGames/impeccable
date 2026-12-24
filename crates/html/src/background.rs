//! Section 4 of `cli/engine/rules/checks.mjs`: the unified background walk
//! (`readOwnBackgroundColor`, `readCascadeBackgroundColor`,
//! `resolveBackgroundInfo`, `resolveBackground`, `resolveGradientStops`,
//! `compositeGradientStops`, `resolveBorderRadiusPx`), static-engine
//! branches only (`DETECTOR_IS_BROWSER === false`).

use ego_tree::NodeId;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::cascade::StyleValues;
use crate::dom::StaticElement;
use impeccable_core::checks::measures::{css_color_is_transparent, parse_color_resolved, parse_radius_to_px, CustomProps};
use impeccable_core::color::{
    composite_color_over, is_no_paint_color_value, parse_any_color, parse_gradient_colors,
    parse_rgb, split_top_level_commas, Rgba,
};
use impeccable_core::js;
use once_cell::sync::Lazy;
use regex::Regex;

/// `style.x || ''` on a computed style map.
pub fn sv<'a>(style: &'a StyleValues, key: &str) -> &'a str {
    style.get(key).map(|s| s.as_str()).unwrap_or("")
}

/// `style.x` as JS sees it: `None` for a key the style object never had.
pub fn sv_opt<'a>(style: &'a StyleValues, key: &str) -> Option<&'a str> {
    style.get(key).map(|s| s.as_str())
}

/// JS `c.a >= x` where `a` may be undefined (then false).
pub fn a_ge(c: &Rgba, x: f64) -> bool {
    c.a.is_some_and(|a| a >= x)
}
/// JS `c.a > x`.
pub fn a_gt(c: &Rgba, x: f64) -> bool {
    c.a.is_some_and(|a| a > x)
}
/// JS `c.a < x`.
pub fn a_lt(c: &Rgba, x: f64) -> bool {
    c.a.is_some_and(|a| a < x)
}

/// The static engine's `customPropMap` is always `null`; kept as a
/// parameter so the port mirrors the JS signatures.
pub type CustomPropMap<'a> = Option<&'a dyn CustomProps>;

static INLINE_BG_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"(?i)background(?:-color)?{ws}*:{ws}*([^;]+)",
        ws = js::WS
    ))
    .expect("INLINE_BG_RE")
});
static INLINE_BG_IMAGE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"(?i)background(?:-image)?{ws}*:{ws}*([^;]+)",
        ws = js::WS
    ))
    .expect("INLINE_BG_IMAGE_RE")
});
static GRADIENT_RE: Lazy<Regex> = Lazy::new(|| Regex::new("(?i)gradient").expect("GRADIENT_RE"));
static GRADIENT_CALL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(r"(?i)gradient{ws}*\(", ws = js::WS)).expect("GRADIENT_CALL_RE")
});
static URL_CALL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?i)url{ws}*\(", ws = js::WS)).expect("URL_CALL_RE"));
static URL_START_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?i)^{ws}*url{ws}*\(", ws = js::WS)).expect("URL_START_RE"));
static HEX_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)#([0-9a-f]{6}|[0-9a-f]{3})(?-u:\b)").expect("HEX_RE"));
static CURRENTCOLOR_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new("(?i)^currentcolor$").expect("CURRENTCOLOR_RE"));

/// `rawStyle.match(/background(?:-color)?\s*:\s*([^;]+)/i)` → trimmed value.
fn inline_bg(el: &StaticElement<'_>) -> String {
    let raw = el.get_attribute("style").unwrap_or("");
    INLINE_BG_RE
        .captures(raw)
        .map(|m| js::trim(&m[1]).to_string())
        .unwrap_or_default()
}

fn hex_to_rgba(h: &str) -> Rgba {
    let p = |s: &str| js::parse_int(s, 16);
    if h.len() == 6 {
        Rgba::new(p(&h[0..2]), p(&h[2..4]), p(&h[4..6]), 1.0)
    } else {
        let d = |i: usize| {
            let c = &h[i..i + 1];
            p(&format!("{c}{c}"))
        };
        Rgba::new(d(0), d(1), d(2), 1.0)
    }
}

/// JS: checks.mjs#readOwnBackgroundColor(el, computedStyle)
pub fn read_own_background_color(el: &StaticElement<'_>, style: &StyleValues) -> Option<Rgba> {
    let bgc = sv_opt(style, "backgroundColor");
    let bg = parse_rgb(bgc).or_else(|| parse_any_color(bgc));
    if bg.as_ref().is_some_and(|c| a_ge(c, 0.1)) {
        return bg;
    }
    let inline = inline_bg(el);
    if inline.is_empty() {
        return bg;
    }
    if GRADIENT_RE.is_match(&inline) || URL_CALL_RE.is_match(&inline) {
        return bg;
    }
    if let Some(from_rgb) = parse_rgb(Some(&inline)) {
        return Some(from_rgb);
    }
    if let Some(m) = HEX_RE.captures(&inline) {
        return Some(hex_to_rgba(&m[1]));
    }
    bg
}

/// JS: checks.mjs#readCascadeBackgroundColor(current, style, customPropMap)
pub fn read_cascade_background_color(
    current: &StaticElement<'_>,
    style: &StyleValues,
    custom_props: CustomPropMap<'_>,
) -> Option<Rgba> {
    let bgc = sv_opt(style, "backgroundColor");
    let mut bg = parse_rgb(bgc).or_else(|| parse_any_color(bgc));
    if bg.is_none() || bg.as_ref().is_some_and(|c| a_lt(c, 0.1)) {
        if let Some(map) = custom_props {
            bg = parse_color_resolved(bgc, Some(map));
        }
        if bg.is_none() || bg.as_ref().is_some_and(|c| a_lt(c, 0.1)) {
            let inline = inline_bg(current);
            if !inline.is_empty()
                && !GRADIENT_RE.is_match(&inline)
                && !URL_CALL_RE.is_match(&inline)
            {
                bg = parse_color_resolved(Some(&inline), custom_props)
                    .or_else(|| parse_any_color(Some(&inline)));
            }
        }
    }
    bg
}

/// `{ color, unresolved }` from `resolveBackgroundInfo`.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundInfo {
    pub color: Option<Rgba>,
    pub unresolved: bool,
}

fn flatten(overlays: &[Rgba], base: Rgba) -> Rgba {
    let mut acc = base;
    for o in overlays.iter().rev() {
        acc = composite_color_over(o, &acc);
    }
    acc
}

/// What the walks to the ancestors found for the elements of a document. Each element asks, so without it a page of nested elements
/// takes the square of its depth, and a long gradient is parsed for each element below it (impeccable#58, impeccable#143).
#[derive(Default)]
pub struct FromAbove {
    infos: HashMap<NodeId, BackgroundInfo>,
    gradients: HashMap<NodeId, Option<Gradient>>,
    /// An element with a color that is seen through, over a gradient, and the next such one above it.
    overlays: HashMap<NodeId, (Rgba, Option<NodeId>)>,
    font_sizes: HashMap<NodeId, f64>,
    /// The first element, from this one up, whose background color can be seen.
    colored: HashMap<NodeId, Option<NodeId>>,
    /// The first element, from this one up, whose opacity is not 1.
    faded: HashMap<NodeId, Option<NodeId>>,
}

/// The first element, from `el` up, that is `one`.
fn first_up<'a>(
    el: &StaticElement<'a>,
    map: fn(&mut FromAbove) -> &mut HashMap<NodeId, Option<NodeId>>,
    one: impl Fn(&StaticElement<'_>) -> bool,
) -> Option<StaticElement<'a>> {
    let kept = &el.doc.from_above;
    let id = from_above(
        el,
        None,
        |id| map(&mut kept.borrow_mut()).get(&id).copied(),
        |cur| if one(cur) { Own::Is(Some(cur.id())) } else { Own::Nothing },
        |_, _, found| found,
        |id, found| {
            map(&mut kept.borrow_mut()).insert(id, *found);
        },
    )?;
    el.doc.element(id)
}

/// The first ancestor of `el` whose background color can be seen.
pub fn colored_ancestor<'a>(el: &StaticElement<'a>) -> Option<StaticElement<'a>> {
    first_up(&el.parent_element()?, |kept| &mut kept.colored, |cur| {
        !css_color_is_transparent(Some(sv(cur.style(), "backgroundColor")))
    })
}

/// The opacity that `el` says, where none is 1.
pub fn own_opacity(el: &StaticElement<'_>) -> f64 {
    let own = sv(el.style(), "opacity");
    js::parse_float(if own.is_empty() { "1" } else { own })
}

/// The first element, from `el` up, whose opacity is not 1.
pub fn faded_from<'a>(el: &StaticElement<'a>) -> Option<StaticElement<'a>> {
    first_up(el, |kept| &mut kept.faded, |cur| own_opacity(cur) != 1.0)
}

/// JS: checks.mjs#resolveFontSizePx(el, win)
pub fn resolve_font_size_px(el: &StaticElement<'_>) -> f64 {
    let kept = &el.doc.from_above;
    let known = |id: NodeId| kept.borrow().font_sizes.get(&id).copied();
    let mut below = Vec::new();
    let mut current = Some(*el);
    let mut px = 16.0;
    while let Some(cur) = current {
        if let Some(known) = known(cur.id()) {
            px = known;
            break;
        }
        below.push(cur);
        current = cur.parent_element();
    }
    while let Some(cur) = below.pop() {
        px = font_size_in(sv(cur.style(), "fontSize"), px);
        kept.borrow_mut().font_sizes.insert(cur.id(), px);
    }
    px
}

/// What `size` is where the parent has `px`.
fn font_size_in(size: &str, px: f64) -> f64 {
    let num = js::parse_float(size);
    if size.is_empty() || size == "inherit" || num.is_nan() {
        px
    } else if size.ends_with("px") {
        num
    } else if size.ends_with("rem") {
        num * 16.0
    } else if size.ends_with("em") {
        px * num
    } else if size.ends_with('%') {
        px * (num / 100.0)
    } else {
        num
    }
}

/// The gradient behind an element. Its stops are there once, as a page can have thousands of them.
#[derive(Clone)]
struct Gradient {
    stops: Rc<Vec<Rgba>>,
    /// The first element with a color over it, from this one up.
    overlay: Option<NodeId>,
}

/// What an element says of the background that is seen in it.
enum Own<T> {
    Is(T),
    /// This color over what the parent has.
    Over(Rgba),
    /// What the parent has.
    Nothing,
}

/// Walks from `el` up to the first element that is `known` or says it itself, and goes back down to `el`.
fn from_above<T: Clone>(
    el: &StaticElement<'_>,
    at_the_top: T,
    known: impl Fn(NodeId) -> Option<T>,
    own: impl Fn(&StaticElement<'_>) -> Own<T>,
    over: impl Fn(NodeId, Rgba, T) -> T,
    keep: impl Fn(NodeId, &T),
) -> T {
    let mut below: Vec<(NodeId, Option<Rgba>)> = Vec::new();
    let mut current = Some(*el);
    let mut found = loop {
        let Some(cur) = current else { break at_the_top };
        if let Some(known) = known(cur.id()) {
            break known;
        }
        match own(&cur) {
            Own::Is(found) => {
                keep(cur.id(), &found);
                break found;
            }
            Own::Over(color) => below.push((cur.id(), Some(color))),
            Own::Nothing => below.push((cur.id(), None)),
        }
        current = cur.parent_element();
    };
    while let Some((id, color)) = below.pop() {
        if let Some(color) = color {
            found = over(id, color, found);
        }
        keep(id, &found);
    }
    found
}

/// JS: checks.mjs#resolveBackgroundInfo(el, win, customPropMap)
pub fn resolve_background_info(
    el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
) -> BackgroundInfo {
    // Kept for the document without a map only, as another map is another answer.
    let of_this_call = RefCell::default();
    let kept: &RefCell<FromAbove> = if custom_props.is_none() { &el.doc.from_above } else { &of_this_call };
    from_above(
        el,
        BackgroundInfo {
            color: Some(Rgba::new(255.0, 255.0, 255.0, 1.0)),
            unresolved: false,
        },
        |id| kept.borrow().infos.get(&id).cloned(),
        |cur| own_background_info(cur, custom_props),
        |_, color, info| BackgroundInfo {
            color: info.color.map(|under| composite_color_over(&color, &under)),
            ..info
        },
        |id, info| {
            kept.borrow_mut().infos.insert(id, info.clone());
        },
    )
}

fn own_background_info(cur: &StaticElement<'_>, custom_props: CustomPropMap<'_>) -> Own<BackgroundInfo> {
    let is = |color: Option<Rgba>, unresolved: bool| Own::Is(BackgroundInfo { color, unresolved });
    let style = cur.style();
    let bg_image = sv(style, "backgroundImage");
    let has_gradient_or_url = !bg_image.is_empty()
        && bg_image != "none"
        && (GRADIENT_RE.is_match(bg_image) || URL_CALL_RE.is_match(bg_image));

    let mut bg = read_cascade_background_color(cur, style, custom_props);

    if (bg.is_none() || bg.as_ref().is_some_and(|c| a_lt(c, 0.1)))
        && CURRENTCOLOR_RE.is_match(js::trim(sv(style, "backgroundColor")))
    {
        let color = sv_opt(style, "color");
        bg = parse_rgb(color).or_else(|| parse_color_resolved(color, custom_props));
    }

    let painted = bg.filter(|c| a_gt(c, 0.1));
    if painted.as_ref().is_some_and(|c| a_ge(c, 0.99)) {
        return is(painted, false);
    }
    if bg.is_none() && !is_no_paint_color_value(sv_opt(style, "backgroundColor")) {
        return is(None, true);
    }
    if has_gradient_or_url {
        let layers = split_top_level_commas(bg_image);
        let top_paint_layer = layers
            .iter()
            .find(|layer| GRADIENT_CALL_RE.is_match(layer) || URL_CALL_RE.is_match(layer));
        let gradient_on_top = top_paint_layer.is_some_and(|layer| {
            GRADIENT_CALL_RE.is_match(layer) && !URL_START_RE.is_match(layer)
        });
        if !gradient_on_top {
            return is(None, true);
        }
        let top = top_paint_layer.unwrap();
        let url_beneath = layers
            .iter()
            .any(|layer| layer != top && URL_CALL_RE.is_match(layer));
        if url_beneath {
            let top_stops = parse_gradient_colors(Some(top));
            let provably_opaque =
                !top_stops.is_empty() && top_stops.iter().all(|s| s.alpha_or_one() >= 0.99);
            if !provably_opaque {
                return is(None, true);
            }
        }
        return is(None, false);
    }
    painted.map_or(Own::Nothing, Own::Over)
}

/// JS: checks.mjs#resolveBackground(el, win, customPropMap)
pub fn resolve_background(el: &StaticElement<'_>, custom_props: CustomPropMap<'_>) -> Option<Rgba> {
    resolve_background_info(el, custom_props).color
}

/// JS: checks.mjs#resolveGradientStops(el, win, customPropMap)
pub fn resolve_gradient_stops(
    el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
) -> Option<Vec<Rgba>> {
    let of_this_call = RefCell::default();
    let kept: &RefCell<FromAbove> = if custom_props.is_none() { &el.doc.from_above } else { &of_this_call };
    let gradient = from_above(
        el,
        None,
        |id| kept.borrow().gradients.get(&id).cloned(),
        |cur| own_gradient(cur, custom_props),
        |id, color, gradient: Option<Gradient>| {
            gradient.map(|gradient| {
                kept.borrow_mut().overlays.insert(id, (color, gradient.overlay));
                Gradient { overlay: Some(id), ..gradient }
            })
        },
        |id, gradient| {
            kept.borrow_mut().gradients.insert(id, gradient.clone());
        },
    )?;
    let kept = kept.borrow();
    let mut overlays: Vec<Rgba> = Vec::new();
    let mut next = gradient.overlay;
    while let Some((color, above)) = next.and_then(|id| kept.overlays.get(&id)) {
        overlays.push(*color);
        next = *above;
    }
    Some(gradient.stops.iter().map(|stop| flatten(&overlays, *stop)).collect())
}

fn own_gradient(cur: &StaticElement<'_>, custom_props: CustomPropMap<'_>) -> Own<Option<Gradient>> {
    let style = cur.style();
    let bg_image = sv(style, "backgroundImage");
    if !bg_image.is_empty() && bg_image != "none" && URL_CALL_RE.is_match(bg_image) {
        return Own::Is(None);
    }
    let mut stops: Option<Vec<Rgba>> = None;
    if !bg_image.is_empty() && bg_image != "none" && GRADIENT_RE.is_match(bg_image) {
        let parsed = parse_gradient_colors(Some(bg_image));
        if !parsed.is_empty() {
            stops = Some(parsed);
        }
    }
    if stops.is_none() {
        let raw = cur.get_attribute("style").unwrap_or("");
        if let Some(m) = INLINE_BG_IMAGE_RE.captures(raw) {
            if GRADIENT_RE.is_match(&m[1]) {
                let parsed = parse_gradient_colors(Some(&m[1]));
                if !parsed.is_empty() {
                    stops = Some(parsed);
                }
            }
        }
    }
    if let Some(stops) = stops {
        let composited = composite_gradient_stops(&stops, cur, custom_props);
        return Own::Is(composited.map(|stops| Gradient { stops: Rc::new(stops), overlay: None }));
    }
    match read_cascade_background_color(cur, style, custom_props).filter(|c| a_gt(c, 0.1)) {
        Some(c) if a_ge(&c, 0.99) => Own::Is(None),
        Some(c) => Own::Over(c),
        None => Own::Nothing,
    }
}

/// JS: checks.mjs#compositeGradientStops(stops, gradientEl, win, customPropMap)
pub fn composite_gradient_stops(
    stops: &[Rgba],
    gradient_el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
) -> Option<Vec<Rgba>> {
    let has_alpha = stops.iter().any(|s| s.alpha_or_one() < 0.99);
    if !has_alpha {
        return Some(stops.to_vec());
    }
    let base_el = gradient_el.parent_element().unwrap_or(*gradient_el);
    let base = resolve_background(&base_el, custom_props);
    let mut out: Vec<Rgba> = Vec::new();
    for s in stops {
        let a = s.alpha_or_one();
        if a >= 0.99 {
            out.push(*s);
            continue;
        }
        if let Some(base) = base.as_ref() {
            out.push(composite_color_over(s, base));
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// JS: checks.mjs#resolveBorderRadiusPx(el, style, widthPx, win)
pub fn resolve_border_radius_px(style: &StyleValues, width_px: f64) -> f64 {
    parse_radius_to_px(sv_opt(style, "borderRadius"), width_px).unwrap_or(0.0)
}
