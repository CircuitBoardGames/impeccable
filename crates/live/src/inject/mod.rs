//! JS: live/frameworks/index.mjs. The live-mode framework registry: detection
//! order is injection priority (SvelteKit → Nuxt → TanStack Start → Astro →
//! Next → Vite → static HTML), source traits resolve by file extension.

pub mod astro;
pub mod detect_utils;
pub mod html;
pub mod next;
pub mod nuxt;
pub mod sveltekit;
pub mod tag_strategy;
pub mod tanstack;

use crate::config::LiveConfig;
use crate::util::jsp;
use serde_json::{json, Value};

/// The patch kind the generic tag strategy records in the journal.
pub const TAG_PATCH_KIND: &str = "live-tag";

/// A registry entry's name (also the `adapter` value in inject JSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameworkName {
    SvelteKit,
    Nuxt,
    TanStackStart,
    Astro,
    NextJs,
    ViteGeneric,
    StaticHtml,
}

impl FrameworkName {
    pub fn as_str(&self) -> &'static str {
        match self {
            FrameworkName::SvelteKit => "sveltekit",
            FrameworkName::Nuxt => "nuxt",
            FrameworkName::TanStackStart => "tanstack-start",
            FrameworkName::Astro => "astro",
            FrameworkName::NextJs => "nextjs",
            FrameworkName::ViteGeneric => "vite-generic",
            FrameworkName::StaticHtml => "static-html",
        }
    }
}

/// The detector's project descriptor.
#[derive(Debug, Clone)]
pub enum Project {
    SvelteKit(sveltekit::SvelteKitProject),
    Nuxt(nuxt::NuxtProject),
    TanStack(tanstack::TanStackProject),
    /// astro / nextjs / vite-generic / static-html descriptors (JSON, unused
    /// beyond truthiness).
    Generic(Value),
}

/// JS: `{ framework, project }` from resolveFramework.
#[derive(Debug, Clone)]
pub struct ResolvedFramework {
    pub name: FrameworkName,
    pub project: Project,
}

impl ResolvedFramework {
    /// JS: framework.inject.kind === 'adapter'
    pub fn is_adapter(&self) -> bool {
        matches!(
            self.name,
            FrameworkName::SvelteKit | FrameworkName::Nuxt | FrameworkName::TanStackStart
        )
    }
}

/// JS: resolveFramework(cwd, config). Never None while static-html is last.
pub fn resolve_framework(cwd: &str, config: Option<&LiveConfig>) -> Option<ResolvedFramework> {
    if let Some(p) = sveltekit::detect_sveltekit_project(cwd, config) {
        return Some(ResolvedFramework {
            name: FrameworkName::SvelteKit,
            project: Project::SvelteKit(p),
        });
    }
    if let Some(p) = nuxt::detect_nuxt_project(cwd) {
        return Some(ResolvedFramework {
            name: FrameworkName::Nuxt,
            project: Project::Nuxt(p),
        });
    }
    if let Some(p) = tanstack::detect_tanstack_start_project(cwd) {
        return Some(ResolvedFramework {
            name: FrameworkName::TanStackStart,
            project: Project::TanStack(p),
        });
    }
    if let Some(p) = astro::detect_astro_project(cwd, config) {
        return Some(ResolvedFramework {
            name: FrameworkName::Astro,
            project: Project::Generic(p),
        });
    }
    if let Some(p) = next::detect_next_project(cwd) {
        return Some(ResolvedFramework {
            name: FrameworkName::NextJs,
            project: Project::Generic(p),
        });
    }
    if let Some(p) = html::detect_vite_project(cwd) {
        return Some(ResolvedFramework {
            name: FrameworkName::ViteGeneric,
            project: Project::Generic(p),
        });
    }
    html::detect_static_html().map(|p| ResolvedFramework {
        name: FrameworkName::StaticHtml,
        project: Project::Generic(p),
    })
}

/// JS: SOURCE_TRAIT_DEFAULTS merged with the claiming entry's `source`.
#[derive(Debug, Clone)]
pub struct SourceTraits {
    pub framework: Option<FrameworkName>,
    pub preview: &'static str,
    pub style_mode: &'static str,
    pub style_tag: &'static str,
    /// The closing counterpart of `style_tag`.
    pub style_close: &'static str,
    pub comment_syntax: &'static str,
    pub inject_script_attrs: &'static str,
}

const DEFAULT_STYLE_TAG: &str = "<style data-impeccable-css=\"SESSION_ID\">";

/// JS: resolveSourceTraits(filePath)
pub fn resolve_source_traits(file_path: &str) -> SourceTraits {
    let ext = jsp::extname(file_path).to_lowercase();
    let base = SourceTraits {
        framework: None,
        preview: "source",
        style_mode: "scoped",
        style_tag: DEFAULT_STYLE_TAG,
        style_close: "</style>",
        comment_syntax: "html",
        inject_script_attrs: "",
    };
    match ext.as_str() {
        ".svelte" => SourceTraits {
            framework: Some(FrameworkName::SvelteKit),
            preview: "component",
            ..base
        },
        ".vue" => SourceTraits {
            framework: Some(FrameworkName::Nuxt),
            // Vue's template compiler drops a `<style>` element inside
            // `<template>` (a hard transform error under plugin-vue 6);
            // `<component is="style">` renders as the same element.
            style_tag: "<component is=\"style\" data-impeccable-css=\"SESSION_ID\">",
            style_close: "</component>",
            ..base
        },
        ".tsx" | ".jsx" => SourceTraits {
            framework: Some(FrameworkName::TanStackStart),
            comment_syntax: "jsx",
            ..base
        },
        ".astro" => SourceTraits {
            framework: Some(FrameworkName::Astro),
            style_mode: "astro-global-prefixed",
            style_tag: "<style is:inline data-impeccable-css=\"SESSION_ID\">",
            inject_script_attrs: "is:inline ",
            ..base
        },
        ".html" | ".htm" => SourceTraits {
            framework: Some(FrameworkName::StaticHtml),
            ..base
        },
        _ => base,
    }
}

/// JS: frameworkIgnorePatterns(resolved)
pub fn framework_ignore_patterns(resolved: Option<&ResolvedFramework>) -> Vec<String> {
    match resolved.map(|r| &r.project) {
        Some(Project::Nuxt(p)) if !p.plugin_file.is_empty() => vec![p.plugin_file.clone()],
        Some(Project::TanStack(p)) if !p.component_file.is_empty() => {
            vec![p.component_file.clone()]
        }
        _ => vec![],
    }
}

/// JS: describeInjectArtifacts(resolved, { cwd, files })
pub fn describe_inject_artifacts(
    resolved: Option<&ResolvedFramework>,
    files: &[String],
) -> Vec<Value> {
    let Some(resolved) = resolved else {
        return vec![];
    };
    let list: Vec<Value> = match &resolved.project {
        Project::SvelteKit(p) => sveltekit::sveltekit_artifacts(p),
        Project::Nuxt(p) => nuxt::nuxt_artifacts(p),
        Project::TanStack(p) => tanstack::tanstack_artifacts(p),
        Project::Generic(_) => {
            return files
                .iter()
                .map(|f| json!({ "kind": "patched", "path": f, "patch": TAG_PATCH_KIND, "markers": tag_strategy::TAG_PATCH_MARKERS }))
                .collect()
        }
    };
    list.into_iter()
        .filter(|a| {
            a.get("path")
                .and_then(|p| p.as_str())
                .map(|p| !p.is_empty())
                .unwrap_or(false)
        })
        .collect()
}

/// impeccable#119: what is in a file that live mode makes, by the name it gives that file. A checkout can commit the journal,
/// so neither the name nor the marker is taken from a record of it.
pub fn own_file_marker(name: &str) -> Option<&'static str> {
    match name {
        "ImpeccableLiveRoot.svelte" => Some(sveltekit::SVELTE_COMPONENT_MARKER),
        "ImpeccableLiveRoot.tsx" | "ImpeccableLiveRoot.jsx" => Some(tanstack::TANSTACK_COMPONENT_MARKER),
        nuxt::NUXT_PLUGIN_NAME => Some(nuxt::NUXT_PLUGIN_MARKER),
        _ => None,
    }
}

/// impeccable#119: whether the file `name` is one that live mode patched so. The marker alone does not say it: notes about
/// live mode have it too, and the undo of a tag takes out all that is between the marks.
pub fn is_patched(patch: &str, name: &str, content: &str) -> bool {
    match patch {
        TAG_PATCH_KIND => {
            tag_strategy::TAG_PATCH_MARKERS.iter().any(|marker| content.contains(marker)) && tag_strategy::holds_only_own_tags(content)
        }
        "sveltekit-layout" => name == "+layout.svelte" && content.contains(sveltekit::SVELTE_LAYOUT_MARKER_OPEN),
        "tanstack-root" => tanstack::is_root_route(name) && content.contains(tanstack::TANSTACK_MARKER_OPEN),
        _ => false,
    }
}

/// JS: PATCH_UNDOERS[patch]
pub fn undo_patch(patch: &str, content: &str) -> Option<String> {
    match patch {
        "live-tag" => Some(tag_strategy::unpatch_tag_file(content)),
        "sveltekit-layout" => Some(sveltekit::unpatch_svelte_layout(content)),
        "tanstack-root" => Some(tanstack::unpatch_tanstack_root(content)),
        _ => None,
    }
}

/// impeccable#112: an adapter writes, patches and deletes files at fixed paths, and a checkout can commit a link there. Each
/// of its files must be one that `may_name` allows, as the pages of the config must. One that live mode makes and deletes is
/// no link itself either: it would go over whatever file the link leads to, an untracked one of the project too. One that it
/// patches may be a link to a file of its own kind, and is text: what is written back is what was read as text. If one file
/// is refused, the adapter touches none. `left` says what that means for the insert or the removal.
fn adapter_refusal(resolved: &ResolvedFramework, cwd: &str, left: &str) -> Option<Value> {
    let artifacts = describe_inject_artifacts(Some(resolved), &[]);
    let files: Vec<&str> = artifacts.iter().filter_map(|a| a["path"].as_str()).collect();
    artifacts.iter().find_map(|artifact| {
        let file = artifact["path"].as_str()?;
        let at = jsp::join(&[cwd, file]);
        let is_link = std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_symlink());
        let other_kind = || std::fs::canonicalize(&at).map_or(true, |to| to.extension() != std::path::Path::new(file).extension());
        let not_text = || std::fs::read_to_string(&at).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound);
        let (error, why) = if !crate::source_search::may_name(file, cwd) {
            ("file_outside_project", "leads out of the project and its git repository, or to nothing")
        } else if is_link && (artifact["kind"] == "created" || other_kind()) {
            ("file_is_a_link", "is a link where live mode needs a file of its own, or leads to a file of another kind")
        } else if artifact["kind"] == "patched" && not_text() {
            ("file_not_text", "cannot be read as UTF-8 text")
        } else {
            return None;
        };
        // The checkout names some of them.
        let hint = crate::instructions::one_line(&format!("{file} {why}. {left}: {}.", files.join(", ")));
        Some(json!({ "file": file, "adapter": resolved.name.as_str(), "error": error, "hint": hint }))
    })
}

/// JS: framework.inject.apply(...) for adapters. `Value::Null` mirrors an
/// adapter returning null.
pub fn adapter_apply(
    resolved: &ResolvedFramework,
    cwd: &str,
    port: i64,
    token: Option<&str>,
) -> Value {
    if let Some(refusal) = adapter_refusal(resolved, cwd, "None of the adapter's files was written") {
        return refusal;
    }
    match &resolved.project {
        Project::SvelteKit(p) => sveltekit::apply_sveltekit_live_adapter(cwd, port, token, p),
        Project::Nuxt(p) => nuxt::apply_nuxt_live_adapter(cwd, port, token, p),
        Project::TanStack(p) => tanstack::apply_tanstack_live_adapter(cwd, port, token, p),
        Project::Generic(_) => Value::Null,
    }
}

/// JS: framework.inject.remove(...) for adapters.
pub fn adapter_remove(
    resolved: &ResolvedFramework,
    cwd: &str,
) -> Value {
    if let Some(refusal) = adapter_refusal(resolved, cwd, "The adapter took nothing out. Live mode's code may still be in these files; tell the user, and ask before you edit one that is not in the project") {
        return refusal;
    }
    match &resolved.project {
        Project::SvelteKit(p) => sveltekit::remove_sveltekit_live_adapter(cwd, p),
        Project::Nuxt(p) => nuxt::remove_nuxt_live_adapter(cwd, p),
        Project::TanStack(p) => tanstack::remove_tanstack_live_adapter(cwd, p),
        Project::Generic(_) => Value::Null,
    }
}
