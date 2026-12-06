use std::fmt::Write;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{discovery::XmlLines, view_sources::Source};

mod javascript;
mod markup;

pub(crate) use javascript::Parsers;

pub(crate) const NAME: &str = "js_config";
pub(crate) const INCOMPLETE: &str =
    "Some JavaScript configuration or UI declarations could not be fully indexed.";
pub(crate) const SCHEMA: &str = r#"queryType: js_config
Finds literal RequireJS mixins, map and paths entries, and UI component, template, displayArea and getRegion evidence in JavaScript, XML and HTML.
Required: name. Use an alias, module path, mixin path, template alias, component name or region name.
Example parametersJson:
{"name":"Magento_Checkout/js/action/place-order"}

Text is the default. Add "format":"json" for source records, filters and pagination.
JSON filters: module (exact name), area, and path (project-relative file or directory).
Optional: limit (1-100, default 20) and cursor (nextCursor from the previous page).
Candidate paths describe static files in the index. Partial replies list incompleteSources."#;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Usage {
    UiComponentDeclaration,
    UiTemplateDeclaration,
    KnockoutTemplate,
    DisplayArea,
    GetRegion,
}

impl Usage {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::UiComponentDeclaration => "ui_component_declaration",
            Self::UiTemplateDeclaration => "ui_template_declaration",
            Self::KnockoutTemplate => "knockout_template",
            Self::DisplayArea => "display_area",
            Self::GetRegion => "get_region",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Evidence {
    Mixin {
        target: String,
        mixin: String,
        enabled: bool,
    },
    Map {
        context: String,
        alias: String,
        target: String,
    },
    Path {
        alias: String,
        target: String,
    },
    Usage {
        kind: Usage,
        value: String,
        component_name: Option<String>,
        component_js: Option<String>,
    },
}

impl Evidence {
    pub(crate) fn group(&self) -> u8 {
        match self {
            Self::Mixin { .. } => 0,
            Self::Map { .. } => 1,
            Self::Path { .. } => 2,
            Self::Usage { .. } => 3,
        }
    }

    pub(crate) fn order(&self) -> (&str, &str, &str) {
        match self {
            Self::Mixin { target, mixin, .. } => ("", target, mixin),
            Self::Map { alias, target, .. } | Self::Path { alias, target } => ("", alias, target),
            Self::Usage { kind, value, .. } => (kind.name(), value, ""),
        }
    }

    pub(crate) fn search(&self) -> String {
        match self {
            Self::Mixin { target, mixin, .. } => search_terms([target.as_str(), mixin]),
            Self::Map {
                context,
                alias,
                target,
            } => search_terms([context.as_str(), alias, target]),
            Self::Path { alias, target } => search_terms([alias.as_str(), target]),
            Self::Usage {
                kind,
                value,
                component_name,
                component_js,
            } => {
                if matches!(
                    kind,
                    Usage::UiComponentDeclaration | Usage::UiTemplateDeclaration
                ) {
                    search_terms([
                        value.as_str(),
                        component_name.as_deref().unwrap_or_default(),
                        component_js.as_deref().unwrap_or_default(),
                    ])
                } else {
                    value.to_lowercase()
                }
            }
        }
    }
}

fn search_terms(terms: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    terms
        .into_iter()
        .map(|term| term.as_ref().to_lowercase())
        .collect::<Vec<_>>()
        .join("\0")
}

pub(crate) struct Extracted {
    pub facts: Vec<(usize, Evidence)>,
    pub complete: bool,
}

struct Collector {
    lines: XmlLines,
    extracted: Extracted,
}

impl Collector {
    fn new(source: &str) -> Self {
        Self {
            lines: XmlLines::new(source.as_bytes()),
            extracted: Extracted {
                facts: Vec::new(),
                complete: true,
            },
        }
    }

    fn push(&mut self, offset: usize, evidence: Evidence) {
        if self.extracted.facts.len() >= 4096 {
            self.extracted.complete = false;
        } else {
            self.extracted
                .facts
                .push((self.lines.line_at(offset), evidence));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    RequireJs,
    JavaScript,
    Xml,
    Html,
}

pub(crate) fn parse(
    parsers: &mut Parsers,
    bytes: &[u8],
    kind: FileKind,
    expired: &dyn Fn() -> bool,
) -> Option<Extracted> {
    let source = std::str::from_utf8(bytes).ok()?;
    let mut collector = Collector::new(source);
    let valid = match kind {
        FileKind::RequireJs | FileKind::JavaScript => {
            parsers.javascript(source, kind == FileKind::RequireJs, &mut collector, expired)
        }
        FileKind::Xml => markup::xml(source, &mut collector, expired),
        FileKind::Html => parsers.html(source, &mut collector, expired),
    };
    collector.extracted.complete &= valid;
    Some(collector.extracted)
}

pub(crate) struct Incomplete {
    pub source: Source,
    pub directory: bool,
}

pub(crate) struct Record {
    pub source: Source,
    pub line: usize,
    pub evidence: Evidence,
    pub file_component: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Asset {
    JavaScript,
    Template,
}

impl Record {
    pub(crate) fn json(
        &self,
        mut resolve: impl FnMut(Asset, &str) -> Result<Vec<String>>,
    ) -> Result<Value> {
        let mut row = json!({"path":self.source.path,"line":self.line,"module":self.source.module,"area":self.source.area});
        let fields = match &self.evidence {
            Evidence::Mixin {
                target,
                mixin,
                enabled,
            } => json!({
                "kind":"js_mixin","key":target,"target":target,"mixin":mixin,"enabled":enabled,
                "targetFiles":resolve(Asset::JavaScript,target)?,"mixinFiles":resolve(Asset::JavaScript,mixin)?
            }),
            Evidence::Map {
                context,
                alias,
                target,
            } => json!({
                "kind":"requirejs_map","key":alias,"context":context,"alias":alias,"target":target,
                "targetFiles":resolve(Asset::JavaScript,target)?
            }),
            Evidence::Path { alias, target } => json!({
                "kind":"requirejs_path","key":alias,"alias":alias,"target":target,"targetFiles":resolve(Asset::JavaScript,target)?
            }),
            Evidence::Usage {
                kind,
                value,
                component_name,
                component_js,
            } => {
                let script = component_js.as_deref().or(self.file_component.as_deref());
                let value = if *kind == Usage::UiComponentDeclaration {
                    script.unwrap_or(value)
                } else {
                    value
                };
                let candidates = match kind {
                    Usage::UiComponentDeclaration => match script {
                        Some(script) => resolve(Asset::JavaScript, script)?,
                        None => Vec::new(),
                    },
                    Usage::UiTemplateDeclaration | Usage::KnockoutTemplate => {
                        resolve(Asset::Template, value)?
                    }
                    _ => Vec::new(),
                };
                let mut fields =
                    json!({"kind":kind.name(),"key":value,"value":value,"candidates":candidates});
                if matches!(
                    kind,
                    Usage::UiComponentDeclaration
                        | Usage::UiTemplateDeclaration
                        | Usage::DisplayArea
                ) {
                    if let Some(name) = component_name.as_deref().or(self.file_component.as_deref())
                    {
                        fields["componentName"] = json!(name);
                    }
                    if let Some(script) = script {
                        fields["componentJsPath"] = json!(script);
                    }
                }
                fields
            }
        };
        if let Value::Object(fields) = fields {
            row.as_object_mut().expect("record object").extend(fields);
        }
        Ok(row)
    }
}

pub(crate) fn render_text(
    query: &str,
    rows: &[Record],
    partial: bool,
    limit: usize,
    hint: &str,
) -> String {
    if rows.is_empty() {
        return if partial {
            INCOMPLETE.into()
        } else {
            format!(
                "No RequireJS configurations or JS UI component/template declarations matched \"{query}\"."
            )
        };
    }
    let headings = ["mixins", "map", "paths", "ui components and templates"];
    let mut text = format!("JS configuration and UI declarations for \"{query}\"");
    let mut truncated = false;
    for section in rows.chunk_by(|a, b| a.evidence.group() == b.evidence.group()) {
        let _ = write!(
            text,
            "\n\n{}",
            headings[usize::from(section[0].evidence.group())]
        );
        truncated |= section.len() > limit;
        for row in section.iter().take(limit) {
            let path = &row.source.path;
            let line = row.line;
            match &row.evidence {
                Evidence::Mixin {
                    target,
                    mixin,
                    enabled,
                } => {
                    let state = if *enabled { "enabled" } else { "disabled" };
                    let _ = write!(
                        text,
                        "\n{target} -> mixin={mixin} ({state}) file={path}:{line}"
                    );
                }
                Evidence::Map {
                    context,
                    alias,
                    target,
                } => {
                    let _ = write!(text, "\n[{context}] {alias} -> {target} file={path}:{line}");
                }
                Evidence::Path { alias, target } => {
                    let _ = write!(text, "\n{alias} -> {target} file={path}:{line}");
                }
                Evidence::Usage {
                    kind,
                    value,
                    component_js,
                    ..
                } => {
                    let value = if *kind == Usage::UiComponentDeclaration {
                        component_js
                            .as_deref()
                            .or(row.file_component.as_deref())
                            .unwrap_or(value)
                    } else {
                        value
                    };
                    let _ = write!(text, "\n{}: {value} -> file={path}:{line}", kind.name());
                }
            }
        }
    }
    if truncated {
        let _ = write!(text, "\n\n{hint}");
    }
    if partial {
        let _ = write!(text, "\n\n{INCOMPLETE}");
    }
    text
}

fn usage(kind: Usage, value: &str, name: Option<String>, script: Option<String>) -> Evidence {
    Evidence::Usage {
        kind,
        value: value.to_owned(),
        component_name: name,
        component_js: script,
    }
}

fn template_alias(value: &str) -> Option<String> {
    crate::ui_template::Request::parse(value)
        .ok()
        .map(|request| request.normalized)
}

fn template_property(name: &str) -> bool {
    matches!(
        name,
        "template" | "childTemplate" | "elementTmpl" | "templates"
    )
}
