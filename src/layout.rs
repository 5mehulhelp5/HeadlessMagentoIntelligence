use std::{collections::HashSet, fmt::Write};

use anyhow::Result;
use serde_json::{Value, json};

use crate::discovery::{XmlLines, parse_xml};

mod registration;
pub(crate) mod sources;

pub(crate) const NAME: &str = "layout_entities";
pub(crate) const INCOMPLETE: &str = "Some layout declarations could not be read.";
pub(crate) const SCHEMA: &str = r#"queryType: layout_entities
Finds layout handles, block names, and container names by exact or partial name.
Required: name. Use a handle such as catalog_product_view, a declaration such as product.info.main, or a fragment such as checkout.
Example parametersJson:
{"name":"catalog_product_view"}

Text is the default. Add "format":"json" for source records, filters and pagination.
JSON filters: module (exact name), area (frontend, adminhtml or base), and path (project-relative file or directory).
Optional: limit (1-100, default 20) and cursor (nextCursor from the previous page).
Handle records have a null line. Block and container records identify their declaration line. Partial replies list incompleteSources."#;

pub(crate) struct Entity {
    pub kind: Kind,
    pub name: String,
    pub offset: usize,
    pub line: Option<usize>,
    pub first: Option<String>,
    pub second: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Handle,
    Block,
    Container,
}

impl Kind {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Handle => 0,
            Self::Block => 1,
            Self::Container => 2,
        }
    }

    pub(crate) fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Handle),
            1 => Some(Self::Block),
            2 => Some(Self::Container),
            _ => None,
        }
    }

    fn attributes(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Handle => None,
            Self::Block => Some(("class", "template")),
            Self::Container => Some(("htmlTag", "htmlClass")),
        }
    }
}

impl Entity {
    pub(crate) fn handle(name: String) -> Self {
        Self {
            kind: Kind::Handle,
            name,
            offset: 0,
            line: None,
            first: None,
            second: None,
        }
    }
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<Entity>> {
    let source = std::str::from_utf8(bytes)?;
    let document = parse_xml(source)?;
    let lines = XmlLines::new(bytes);
    let mut entities = Vec::new();
    for node in document
        .root_element()
        .descendants()
        .skip(1)
        .filter(|node| node.is_element() && node.tag_name().namespace().is_none())
    {
        let kind = match node.tag_name().name() {
            "block" => Kind::Block,
            "container" => Kind::Container,
            _ => continue,
        };
        let Some(name) = node.attribute("name").filter(|name| !name.is_empty()) else {
            continue;
        };
        let (first, second) = kind.attributes().expect("declarations have attribute keys");
        let offset = node.range().start;
        entities.push(Entity {
            kind,
            name: name.into(),
            offset,
            line: Some(lines.line_at(offset)),
            first: node.attribute(first).map(str::to_owned),
            second: node.attribute(second).map(str::to_owned),
        });
    }
    Ok(entities)
}

pub(crate) struct Source {
    pub path: String,
    pub area: Option<String>,
    pub module: Option<String>,
}

pub(crate) struct Record {
    pub source: Source,
    pub entity: Entity,
}

impl Record {
    pub(crate) fn json(&self) -> Value {
        let entity = &self.entity;
        let kind = match entity.kind {
            Kind::Handle => "layout_handle",
            Kind::Block => "block",
            Kind::Container => "container",
        };
        let mut row = json!({
            "kind":kind,"key":entity.name,"name":entity.name,"path":self.source.path,
            "line":entity.line,"module":self.source.module,"area":self.source.area
        });
        if let Some((first, second)) = entity.kind.attributes() {
            row[first] = json!(entity.first);
            row[second] = json!(entity.second);
        }
        row
    }
}

pub(crate) fn render_text(
    name: &str,
    records: &[Record],
    partial: bool,
    max_names: usize,
    hint: &str,
) -> String {
    if records.is_empty() {
        return if partial {
            INCOMPLETE.into()
        } else {
            format!("No layout handles, blocks, or containers matched \"{name}\".")
        };
    }
    const MAX_FILES: usize = 10;
    let mut text = format!("Layout entities for \"{name}\"");
    let mut truncated = false;
    for section in records.chunk_by(|a, b| a.entity.kind == b.entity.kind) {
        let kind = section[0].entity.kind;
        let title = match kind {
            Kind::Handle => "layout handles",
            Kind::Block => "blocks",
            Kind::Container => "containers",
        };
        let _ = write!(text, "\n\n{title}");
        let Some((first, second)) = kind.attributes() else {
            truncated |= section.len() > max_names;
            for row in section.iter().take(max_names) {
                let _ = write!(text, "\n{} -> {}", row.entity.name, row.source.path);
            }
            continue;
        };
        let groups = section.chunk_by(|a, b| a.entity.name == b.entity.name);
        truncated |= groups.clone().count() > max_names;
        for group in groups.take(max_names) {
            let mut seen = HashSet::new();
            let mut rows: Vec<_> = group
                .iter()
                .filter(|row| {
                    seen.insert((&row.source.path, &row.entity.first, &row.entity.second))
                })
                .collect();
            rows.sort_unstable_by_key(|row| {
                (&row.source.path, &row.entity.first, &row.entity.second)
            });
            truncated |= rows.len() > MAX_FILES;
            for row in rows.into_iter().take(MAX_FILES) {
                let _ = write!(
                    text,
                    "\n{} -> {} {first}={} {second}={}",
                    row.entity.name,
                    row.source.path,
                    row.entity.first.as_deref().unwrap_or("-"),
                    row.entity.second.as_deref().unwrap_or("-")
                );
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
