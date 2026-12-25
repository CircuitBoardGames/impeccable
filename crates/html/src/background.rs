//! Section 4 of `cli/engine/rules/checks.mjs`: the unified background walk
//! (`readOwnBackgroundColor`, `readCascadeBackgroundColor`,
//! `resolveBackgroundInfo`, `resolveBackground`, `resolveGradientStops`,
//! `compositeGradientStops`, `resolveBorderRadiusPx`), static-engine
//! branches only (`DETECTOR_IS_BROWSER === false`).

use crate::cascade::StyleValues;
use crate::dom::StaticElement;
use crate::quality::has_unresolved_var;
use ego_tree::NodeId;
use impeccable_core::checks::gradient_geometry as geo;
use impeccable_core::checks::measures::{
    css_color_is_transparent, parse_color_resolved, parse_radius_corner_px_em, parse_radius_corners_em, parse_radius_to_px,
    parse_radius_token_px, CustomProps, ROOT_FONT_SIZE_PX,
};
use impeccable_core::checks::rules::Corners;
use impeccable_core::color::{
    composite_color_over, is_no_paint_color_value, parse_any_color, parse_gradient_colors,
    parse_rgb, split_top_level_commas, Rgba,
};
use impeccable_core::js;
use once_cell::sync::Lazy;
use regex::Regex;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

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
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BackgroundInfo {
    pub color: Option<Rgba>,
    pub unresolved: bool,
}

/// The alpha a fill needs before the walk every rule but contrast shares
/// composites it. The contrast walk composites every fill that paints.
const LEGACY_MIN_FILL_ALPHA: f64 = 0.1;

/// The surface the contrast check reads text against, with what the walk
/// learned on the way. The browser engine's `TextSurface` without the
/// sampled gradient: this engine has no layout to sample it at.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TextSurface {
    pub info: BackgroundInfo,
    /// The box whose gradient is the surface.
    pub gradient_host: Option<NodeId>,
    /// [`surface_label`] of `gradient_host`.
    pub gradient_label: Option<String>,
    /// The box that ended the walk. `None` is the canvas.
    pub host: Option<NodeId>,
    /// The opaque colour at `host` before the fills above it.
    pub base: Option<Rgba>,
    /// The translucent fills between the text and `host`, innermost first.
    pub overlays: Vec<(NodeId, Rgba)>,
    /// Boxes whose gradient the walk read as absent because its tile cannot
    /// cover a line of the text.
    pub skipped_images: Vec<NodeId>,
}

struct Query<'a> {
    skip_image: &'a dyn Fn(&StaticElement<'_>) -> bool,
    min_fill_alpha: f64,
    /// The text's font size in px, for the size-only coverage test.
    font_size: Option<f64>,
}

/// Whether a box declares `display: contents`: it generates no box, so it
/// paints no background, and the walk reads past its fill.
fn paints_no_box(style: &StyleValues) -> bool {
    js::to_lower_case(js::trim(sv(style, "display"))) == "contents"
}

fn flatten(overlays: &[(NodeId, Rgba)], base: Rgba) -> Rgba {
    let mut acc = base;
    for (_, o) in overlays.iter().rev() {
        acc = composite_color_over(o, &acc);
    }
    acc
}

/// What the walks to the ancestors found for the elements of a document. Each element asks, so without it a page of nested elements
/// takes the square of its depth, and a long gradient is parsed for each element below it (impeccable#58, impeccable#143).
#[derive(Default)]
pub struct FromAbove {
    /// What each element paints by itself.
    paints: HashMap<NodeId, Rc<Paint>>,
    /// Whether the tile of an element's gradient misses a text of this font size (its bits).
    tiles: HashMap<(NodeId, u64), bool>,
    /// The first element, from this one up, that paints something.
    painted: HashMap<NodeId, Option<NodeId>>,
    font_sizes: HashMap<NodeId, f64>,
    /// The first element, from this one up, whose background color can be seen.
    colored: HashMap<NodeId, Option<NodeId>>,
    /// The first element, from this one up, whose opacity is not 1.
    faded: HashMap<NodeId, Option<NodeId>>,
}

/// The first element, from `el` up, that is `one`.
fn first_up<'a>(
    el: &StaticElement<'a>,
    kept: &RefCell<FromAbove>,
    map: fn(&mut FromAbove) -> &mut HashMap<NodeId, Option<NodeId>>,
    one: impl Fn(&StaticElement<'_>) -> bool,
) -> Option<StaticElement<'a>> {
    let mut below = Vec::new();
    let mut current = Some(*el);
    let found = loop {
        let Some(cur) = current else { break None };
        let known = map(&mut kept.borrow_mut()).get(&cur.id()).copied();
        if let Some(known) = known {
            break known;
        }
        below.push(cur.id());
        if one(&cur) {
            break Some(cur.id());
        }
        current = cur.parent_element();
    };
    map(&mut kept.borrow_mut()).extend(below.into_iter().map(|id| (id, found)));
    el.doc.element(found?)
}

/// The first ancestor of `el` whose background color can be seen.
pub fn colored_ancestor<'a>(el: &StaticElement<'a>) -> Option<StaticElement<'a>> {
    first_up(&el.parent_element()?, &el.doc.from_above, |kept| &mut kept.colored, |cur| {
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
    first_up(el, &el.doc.from_above, |kept| &mut kept.faded, |cur| own_opacity(cur) != 1.0)
}

/// JS: checks.mjs#resolveFontSizePx(el, win). `None` when the font size is
/// an unresolved var() (not defined in any stylesheet this engine read): the
/// inherited size is not the element's, so nothing may be built on it.
pub fn resolve_font_size_px(el: &StaticElement<'_>) -> Option<f64> {
    if has_unresolved_var(sv(el.style(), "fontSize")) {
        return None;
    }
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
    Some(px)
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

/// What an element paints by itself, whoever asks.
#[derive(Default)]
struct Paint {
    /// The fill, with the color that `currentcolor` stands for.
    fill: Option<Rgba>,
    /// The fill is a value that this engine cannot read.
    unknown_fill: bool,
    /// The fill without `currentcolor`, as the walk for the stops reads it.
    cascade_fill: Option<Rgba>,
    image: Option<Image>,
    /// A `url()` is among the images.
    url: bool,
    /// The stops of its gradient. They are there once, as a page can have thousands of them.
    stops: Option<Rc<Vec<Rgba>>>,
}

#[derive(Clone, Copy)]
enum Image {
    /// A picture is seen, or can be.
    Unresolved,
    Gradient,
}

impl Paint {
    fn is_something(&self) -> bool {
        self.fill.is_some() || self.unknown_fill || self.cascade_fill.is_some() || self.image.is_some() || self.url || self.stops.is_some()
    }
}

fn own_paint(cur: &StaticElement<'_>, custom_props: CustomPropMap<'_>) -> Paint {
    let style = cur.style();
    if paints_no_box(style) {
        return Paint::default();
    }
    let bg_image = Some(sv(style, "backgroundImage")).filter(|image| !image.is_empty() && *image != "none");
    let url = bg_image.is_some_and(|image| URL_CALL_RE.is_match(image));
    let gradient = bg_image.is_some_and(|image| GRADIENT_RE.is_match(image));

    let cascade_fill = read_cascade_background_color(cur, style, custom_props);
    let mut fill = cascade_fill;
    if (fill.is_none() || fill.as_ref().is_some_and(|c| a_lt(c, 0.1)))
        && CURRENTCOLOR_RE.is_match(js::trim(sv(style, "backgroundColor")))
    {
        let color = sv_opt(style, "color");
        fill = parse_rgb(color).or_else(|| parse_color_resolved(color, custom_props));
    }
    let seen = |fill: Option<Rgba>| fill.filter(|c| a_gt(c, 0.0));
    let parsed = |image: &str| Some(parse_gradient_colors(Some(image))).filter(|stops| !stops.is_empty());
    // With a `url()` nobody asks for the stops.
    let stops = bg_image.filter(|_| gradient && !url).and_then(parsed).or_else(|| {
        let raw = cur.get_attribute("style").filter(|_| !url)?;
        let inline = INLINE_BG_IMAGE_RE.captures(raw)?;
        Some(inline.get(1)?.as_str()).filter(|image| GRADIENT_RE.is_match(image)).and_then(parsed)
    });
    Paint {
        fill: seen(fill),
        unknown_fill: fill.is_none() && !is_no_paint_color_value(sv_opt(style, "backgroundColor")),
        cascade_fill: seen(cascade_fill),
        image: bg_image.filter(|_| gradient || url).map(own_image),
        url,
        stops: stops.map(Rc::new),
    }
}

fn own_image(bg_image: &str) -> Image {
    let layers = split_top_level_commas(bg_image);
    let top_paint_layer = layers
        .iter()
        .find(|layer| GRADIENT_CALL_RE.is_match(layer) || URL_CALL_RE.is_match(layer));
    let Some(top) = top_paint_layer.filter(|layer| GRADIENT_CALL_RE.is_match(layer) && !URL_START_RE.is_match(layer)) else {
        return Image::Unresolved;
    };
    let url_beneath = layers.iter().any(|layer| layer != top && URL_CALL_RE.is_match(layer));
    if url_beneath {
        let top_stops = parse_gradient_colors(Some(top));
        let provably_opaque = !top_stops.is_empty() && top_stops.iter().all(|s| s.alpha_or_one() >= 0.99);
        if !provably_opaque {
            return Image::Unresolved;
        }
    }
    Image::Gradient
}

/// What a walk asks for, and what is known of the elements that it passes.
struct Walk<'q> {
    q: &'q Query<'q>,
    custom_props: CustomPropMap<'q>,
    kept: &'q RefCell<FromAbove>,
}

impl Walk<'_> {
    fn paint(&self, el: &StaticElement<'_>) -> Rc<Paint> {
        let known = self.kept.borrow().paints.get(&el.id()).cloned();
        known.unwrap_or_else(|| {
            let paint = Rc::new(own_paint(el, self.custom_props));
            self.kept.borrow_mut().paints.insert(el.id(), paint.clone());
            paint
        })
    }

    /// The first element, from `el` up, that paints something. What paints nothing is nothing to any query.
    fn painted_from<'a>(&self, el: Option<StaticElement<'a>>) -> Option<StaticElement<'a>> {
        first_up(&el?, self.kept, |kept| &mut kept.painted, |cur| self.paint(cur).is_something())
    }

    fn tile_misses(&self, el: &StaticElement<'_>, font_size: f64) -> bool {
        let key = (el.id(), font_size.to_bits());
        let known = self.kept.borrow().tiles.get(&key).copied();
        known.unwrap_or_else(|| {
            let style = el.style();
            let misses = gradient_tile_misses(style, sv(style, "backgroundImage"), font_size);
            self.kept.borrow_mut().tiles.insert(key, misses);
            misses
        })
    }
}

/// What is found is kept for the document without a map only, as another map is another answer.
fn with_walk<T>(el: &StaticElement<'_>, custom_props: CustomPropMap<'_>, q: &Query<'_>, ask: impl FnOnce(&Walk<'_>) -> T) -> T {
    let of_this_call = RefCell::default();
    let kept = if custom_props.is_none() { &el.doc.from_above } else { &of_this_call };
    ask(&Walk { q, custom_props, kept })
}

/// JS: checks.mjs#resolveBackgroundInfo(el, win, customPropMap)
pub fn resolve_background_info(
    el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
) -> BackgroundInfo {
    resolve_background_info_skipping_images(el, custom_props, &|_| false)
}

/// [`resolve_background_info`] with the background images of the boxes
/// `skip_image` names read as `none`. The SAFE_TAGS text path uses it for an
/// icon on the link or its list item: the walk gives up on any raster image,
/// and an external-link mark or an arrow bullet is not the surface the words
/// are read against.
pub fn resolve_background_info_skipping_images(
    el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
    skip_image: &dyn Fn(&StaticElement<'_>) -> bool,
) -> BackgroundInfo {
    let query = Query {
        skip_image,
        min_fill_alpha: LEGACY_MIN_FILL_ALPHA,
        font_size: None,
    };
    with_walk(el, custom_props, &query, |walk| walk_surface(el, walk)).info
}

/// The surface under an element's text for the contrast check: the shared
/// walk compositing every translucent fill that paints, and reading past a
/// gradient whose tile cannot cover a line of the text (an underline drawn
/// as `linear-gradient(#000, #000) no-repeat 0 100% / 0% 2px`). This engine
/// has no layout, so a gradient that does cover stays the surface and the
/// caller scores its worst stop.
pub fn resolve_text_surface(
    el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
    skip_image: &dyn Fn(&StaticElement<'_>) -> bool,
    font_size: f64,
) -> TextSurface {
    let query = Query {
        skip_image,
        min_fill_alpha: 0.0,
        font_size: Some(font_size),
    };
    with_walk(el, custom_props, &query, |walk| walk_surface(el, walk))
}

/// Whether a box's gradient tile, from its size and repeat alone, cannot
/// cover a line of text. The cascade carries the `background-size` and
/// `background-repeat` longhands an author declared; a `background`
/// shorthand arrives whole in `backgroundImage`, and its size and repeat
/// are read out of it.
fn gradient_tile_misses(style: &StyleValues, bg_image: &str, font_size: f64) -> bool {
    if !GRADIENT_RE.is_match(bg_image) || URL_CALL_RE.is_match(bg_image) {
        return false;
    }
    let first_layer = split_top_level_commas(bg_image).into_iter().next().unwrap_or_default();
    let size = match js::trim(sv(style, "backgroundSize")) {
        "" => geo::parse_shorthand_layer(&first_layer).size.unwrap_or_default(),
        declared => declared.to_string(),
    };
    let repeat = geo::repeat_from(sv(style, "backgroundRepeat"), bg_image);
    geo::gradient_tile_misses_text(&size, repeat, font_size)
}

fn walk_surface(el: &StaticElement<'_>, walk: &Walk<'_>) -> TextSurface {
    let q = walk.q;
    let mut out = TextSurface::default();
    let mut current = walk.painted_from(Some(*el));
    while let Some(cur) = current {
        let paint = walk.paint(&cur);
        if let Some(c) = paint.fill.filter(|c| a_gt(c, q.min_fill_alpha)) {
            if a_ge(&c, 0.99) {
                out.info = BackgroundInfo {
                    color: Some(flatten(&out.overlays, c)),
                    unresolved: false,
                };
                out.host = Some(cur.id());
                out.base = Some(c);
                return out;
            }
            out.overlays.push((cur.id(), c));
        } else if paint.unknown_fill {
            out.info = BackgroundInfo {
                color: None,
                unresolved: true,
            };
            out.host = Some(cur.id());
            return out;
        }
        if let Some(image) = paint.image.filter(|_| !(q.skip_image)(&cur)) {
            if q.font_size.is_some_and(|f| walk.tile_misses(&cur, f)) {
                out.skipped_images.push(cur.id());
                current = walk.painted_from(cur.parent_element());
                continue;
            }
            out.host = Some(cur.id());
            let unresolved = matches!(image, Image::Unresolved);
            if !unresolved {
                out.gradient_host = Some(cur.id());
                out.gradient_label = Some(surface_label(&cur));
            }
            out.info = BackgroundInfo {
                color: None,
                unresolved,
            };
            return out;
        }
        current = walk.painted_from(cur.parent_element());
    }
    let canvas = Rgba::new(255.0, 255.0, 255.0, 1.0);
    out.info = BackgroundInfo {
        color: Some(flatten(&out.overlays, canvas)),
        unresolved: false,
    };
    out.base = Some(canvas);
    out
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
    let query = Query {
        skip_image: &|_| false,
        min_fill_alpha: LEGACY_MIN_FILL_ALPHA,
        font_size: None,
    };
    with_walk(el, custom_props, &query, |walk| gradient_stops_walk(el, walk))
}

/// Every stop of the gradient a contrast surface walk stopped on: the stops
/// walk with the contrast walk's fill threshold, reading the gradients it
/// skipped as absent.
pub fn resolve_text_gradient_stops(
    el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
    surface: &TextSurface,
) -> Option<Vec<Rgba>> {
    let skipped = |c: &StaticElement<'_>| surface.skipped_images.contains(&c.id());
    let query = Query {
        skip_image: &skipped,
        min_fill_alpha: 0.0,
        font_size: None,
    };
    with_walk(el, custom_props, &query, |walk| gradient_stops_walk(el, walk))
}

fn gradient_stops_walk(el: &StaticElement<'_>, walk: &Walk<'_>) -> Option<Vec<Rgba>> {
    let mut current = walk.painted_from(Some(*el));
    let mut overlays: Vec<(NodeId, Rgba)> = Vec::new();
    while let Some(cur) = current {
        let paint = walk.paint(&cur);
        if (paint.url || paint.stops.is_some()) && !(walk.q.skip_image)(&cur) {
            let stops = composite_stops(paint.stops.as_ref().filter(|_| !paint.url)?, &cur, walk)?;
            return Some(stops.into_iter().map(|stop| flatten(&overlays, stop)).collect());
        }
        if let Some(c) = paint.cascade_fill.filter(|c| a_gt(c, walk.q.min_fill_alpha)) {
            if a_ge(&c, 0.99) {
                return None;
            }
            overlays.push((cur.id(), c));
        }
        current = walk.painted_from(cur.parent_element());
    }
    None
}

/// JS: checks.mjs#compositeGradientStops(stops, gradientEl, win, customPropMap)
pub fn composite_gradient_stops(
    stops: &[Rgba],
    gradient_el: &StaticElement<'_>,
    custom_props: CustomPropMap<'_>,
) -> Option<Vec<Rgba>> {
    let query = Query {
        skip_image: &|_| false,
        min_fill_alpha: LEGACY_MIN_FILL_ALPHA,
        font_size: None,
    };
    with_walk(gradient_el, custom_props, &query, |walk| composite_stops(stops, gradient_el, walk))
}

fn composite_stops(
    stops: &[Rgba],
    gradient_el: &StaticElement<'_>,
    walk: &Walk<'_>,
) -> Option<Vec<Rgba>> {
    let has_alpha = stops.iter().any(|s| s.alpha_or_one() < 0.99);
    if !has_alpha {
        return Some(stops.to_vec());
    }
    let base_el = gradient_el.parent_element().unwrap_or(*gradient_el);
    let base = walk_surface(&base_el, walk).info.color;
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

/// A short name for the box that painted a surface, for a snippet: the tag
/// with its id, else with its first class.
pub fn surface_label(el: &StaticElement<'_>) -> String {
    let tag = el.tag_lower();
    let id = js::trim(el.id_attr());
    if !id.is_empty() && !id.chars().any(|c| c.is_ascii_whitespace()) {
        return format!("{tag}#{id}");
    }
    match el.class_name().split_ascii_whitespace().next() {
        Some(first) => format!("{tag}.{first}"),
        None => tag,
    }
}

/// JS: checks.mjs#resolveBorderRadiusPx(el, style, widthPx, win)
pub fn resolve_border_radius_px(style: &StyleValues, width_px: f64) -> f64 {
    parse_radius_to_px(sv_opt(style, "borderRadius"), width_px).unwrap_or(0.0)
}

/// The element's font size in px, what an `em` radius resolves against.
fn em_px(style: &StyleValues) -> f64 {
    let size = impeccable_core::js::parse_float(sv(style, "fontSize"));
    if size.is_finite() && size > 0.0 {
        size
    } else {
        ROOT_FONT_SIZE_PX
    }
}

/// The radius the border snippet reports, in px: the first horizontal radius
/// of the shorthand with `em` / `rem` converted, which is what the browser's
/// computed style prints. A token that does not convert (a `calc()`) keeps
/// [`resolve_border_radius_px`]'s unitless reading.
pub fn resolve_border_radius_scalar_px(style: &StyleValues, width_px: f64) -> f64 {
    let first = sv_opt(style, "borderRadius")
        .and_then(|v| v.split('/').next())
        .and_then(|h| h.split_whitespace().next());
    first
        .and_then(|token| parse_radius_token_px(token, width_px, em_px(style)))
        .unwrap_or_else(|| resolve_border_radius_px(style, width_px))
}

/// The four corner radii in px, read from the `border-<corner>-radius`
/// longhands. The cascade expands every `border-radius` shorthand into those
/// longhands with the shorthand's own cascade order, so a longhand declared
/// after the shorthand wins its corner and a shorthand declared after a
/// longhand resets it, the way the browser resolves them. `None` when a
/// corner carries a value the parser cannot resolve, so the caller keeps
/// reporting instead of reading the box as square.
///
/// A shorthand built from `var()` cannot be split before it resolves, so the
/// cascade hands every corner the whole value. A corner still carrying the
/// resolved shorthand (its value equals `borderRadius`) reads its own
/// position of it: `--r: 0 12px 12px 0` rounds the right corners only. The
/// one case this misreads is a two-value longhand spelled exactly like the
/// shorthand before it.
pub fn resolve_border_radius_corners(style: &StyleValues, width_px: f64) -> Option<Corners> {
    let em = em_px(style);
    let shorthand = sv_opt(style, "borderRadius");
    let whole = || parse_radius_corners_em(shorthand, width_px, em);
    let corner = |prop: &str, pick: fn(&Corners) -> f64| {
        let value = sv_opt(style, prop);
        if value.is_some() && value == shorthand {
            whole().map(|c| pick(&c))
        } else {
            parse_radius_corner_px_em(value, width_px, em)
        }
    };
    Some(Corners {
        top_left: corner("borderTopLeftRadius", |c| c.top_left)?,
        top_right: corner("borderTopRightRadius", |c| c.top_right)?,
        bottom_right: corner("borderBottomRightRadius", |c| c.bottom_right)?,
        bottom_left: corner("borderBottomLeftRadius", |c| c.bottom_left)?,
    })
}

/// The corners the side-accent gate reads for an element. The cascade is
/// the answer only where it could see every radius that reaches the element,
/// and everywhere else the corners are unknown, which keeps the finding:
///
/// - a radius the cascade could not apply may reach the element (a nested
///   rule, a rule inside `@container` or an unknown at-rule, a selector the
///   matcher refuses);
/// - no applied declaration gave the element a radius, but its classes name
///   one the page compiles at runtime (`rounded-lg` with no stylesheet rule
///   for it): the utility classes decide, an unknown size stays unknown;
/// - no applied declaration gave the element a radius and the page links a
///   stylesheet the engine did not read.
///
/// Only a radius the engine reads, or the initial `0` of a box every
/// stylesheet of which it read, silences a side accent.
pub fn resolve_side_accent_corners(
    el: &StaticElement<'_>,
    style: &StyleValues,
    width_px: f64,
) -> Option<Corners> {
    if el.radius_unseen() {
        return None;
    }
    if !el.radius_declared() {
        let classes = impeccable_core::checks::rules::tailwind_declared_corners(el.class_name());
        if classes.declared() {
            return classes.to_corners();
        }
        if el.page_has_unread_stylesheet() {
            return None;
        }
    }
    resolve_border_radius_corners(style, width_px)
}
