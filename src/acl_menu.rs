use std::{collections::HashSet, fmt::Write};

use anyhow::Result;
use roxmltree::Node;
use serde::Serialize;
use serde_json::{Value, json};

use crate::discovery::{XmlLines, parse_xml};

pub(crate) const NAME: &str = "acl_or_menu";
pub(crate) const INCOMPLETE: &str = "Some ACL or menu declarations could not be fully indexed.";
pub(crate) const SCHEMA: &str = r#"queryType: acl_or_menu
Finds ACL resource declarations and admin menu additions by exact or partial identifier.
Required: identifier. Use a resource or menu ID such as Magento_Catalog::catalog, or a fragment such as catalog.
Example parametersJson:
{"identifier":"Magento_Catalog::catalog"}

Text is the default. Add "format":"json" for source records, filters and pagination.
JSON filters: module (exact name), area, and path (project-relative file or directory).
Optional: limit (1-100, default 20) and cursor (nextCursor from the previous page).
ACL records report ancestry within their source file up to 64 levels. Menu records report declared resource, parent and action.
Partial replies list incompleteSources."#;

const MAX_DEPTH: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum Kind {
    Resource,
    Menu,
}

impl Kind {
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Resource => 0,
            Self::Menu => 1,
        }
    }

    pub(crate) fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Resource),
            1 => Some(Self::Menu),
            _ => None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Declaration {
    pub kind: Kind,
    pub id: String,
    pub line: usize,
    pub position: usize,
    pub title: Option<String>,
    pub ancestor: Option<usize>,
    pub resource: Option<String>,
    pub parent: Option<String>,
    pub action: Option<String>,
}

pub(crate) struct Parsed {
    pub declarations: Vec<Declaration>,
    pub complete: bool,
}

pub(crate) fn parse(bytes: &[u8], kind: Kind) -> Result<Parsed> {
    let source = std::str::from_utf8(bytes)?;
    let document = parse_xml(source)?;
    let root = document.root_element();
    let mut parsed = Parsed {
        declarations: Vec::new(),
        complete: true,
    };
    if !tag(root, "config") {
        return Ok(parsed);
    }
    let lines = XmlLines::new(bytes);
    match kind {
        Kind::Resource => {
            if let Some(resources) = child(root, "acl").and_then(|acl| child(acl, "resources")) {
                let mut pending = Vec::new();
                pending.extend(
                    resources
                        .children()
                        .filter(|node| tag(*node, "resource"))
                        .map(|node| (node, None, 1)),
                );
                while let Some((node, ancestor, depth)) = pending.pop() {
                    let Some(record) = declaration(node, kind, ancestor, &lines) else {
                        continue;
                    };
                    if depth > MAX_DEPTH {
                        parsed.complete = false;
                        continue;
                    }
                    let position = record.position;
                    parsed.declarations.push(record);
                    pending.extend(
                        node.children()
                            .filter(|node| tag(*node, "resource"))
                            .map(|child| (child, Some(position), depth + 1)),
                    );
                }
            }
        }
        Kind::Menu => {
            if let Some(menu) = child(root, "menu") {
                parsed.declarations.extend(
                    menu.children()
                        .filter(|node| tag(*node, "add"))
                        .filter_map(|node| declaration(node, kind, None, &lines)),
                );
            }
        }
    }
    Ok(parsed)
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|node| tag(*node, name))
}

fn tag(node: Node<'_, '_>, name: &str) -> bool {
    node.has_tag_name(name) && node.tag_name().namespace().is_none()
}

fn declaration(
    node: Node<'_, '_>,
    kind: Kind,
    ancestor: Option<usize>,
    lines: &XmlLines,
) -> Option<Declaration> {
    let id = node.attribute("id")?.to_owned();
    let position = node.range().start;
    let attribute = |name| node.attribute(name).map(str::to_owned);
    let menu_attribute = |name| {
        if kind == Kind::Menu {
            attribute(name)
        } else {
            None
        }
    };
    Some(Declaration {
        kind,
        id,
        line: lines.line_at(position),
        position,
        title: attribute("title"),
        ancestor,
        resource: menu_attribute("resource"),
        parent: menu_attribute("parent"),
        action: menu_attribute("action"),
    })
}

#[derive(Serialize)]
pub(crate) struct Source {
    pub path: String,
    pub area: Option<String>,
    pub module: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Record {
    pub source: Source,
    pub declaration: Declaration,
    // Source bytes bind a cursor to changes in ancestors outside its query.
    pub fingerprint: Vec<u8>,
}

#[derive(Serialize)]
pub(crate) struct TreeNode {
    pub id: String,
    pub title: Option<String>,
}

impl Record {
    pub(crate) fn json(&self, tree: &[TreeNode]) -> Value {
        let row = &self.declaration;
        let kind = match row.kind {
            Kind::Resource => "acl_resource",
            Kind::Menu => "menu_entry",
        };
        let mut result = json!({
            "kind":kind,"key":row.id,"id":row.id,"line":row.line,"path":self.source.path,
            "module":self.source.module,"area":self.source.area
        });
        match row.kind {
            Kind::Resource => {
                result["title"] = json!(row.title);
                result["tree"] = json!(tree);
            }
            Kind::Menu => {
                result["title"] = json!(display(&row.title));
                result["resource"] = json!(display(&row.resource));
                result["parent"] = json!(display(&row.parent));
                result["action"] = json!(display(&row.action));
            }
        }
        result
    }
}

pub(crate) fn render_text(
    query: &str,
    rows: &[Record],
    incomplete: bool,
    max_names: usize,
    hint: &str,
    tree: impl Fn(&Record) -> Result<Vec<TreeNode>>,
) -> Result<String> {
    if rows.is_empty() {
        return Ok(if incomplete {
            INCOMPLETE.into()
        } else {
            format!("No ACL resources or menu entries matched \"{query}\".")
        });
    }
    const MAX_FILES: usize = 10;
    let mut text = format!("ACL and menu matches for \"{query}\"");
    let mut truncated = false;
    for section in rows.chunk_by(|a, b| a.declaration.kind == b.declaration.kind) {
        let kind = section[0].declaration.kind;
        let label = match kind {
            Kind::Resource => "acl resources",
            Kind::Menu => "menu entries",
        };
        let _ = write!(text, "\n\n{label}");
        let groups = section.chunk_by(|a, b| a.declaration.id == b.declaration.id);
        truncated |= groups.clone().count() > max_names;
        for group in groups.take(max_names) {
            let first = &group[0];
            truncated |= group.len() > MAX_FILES;
            if kind == Kind::Resource {
                let mut seen = HashSet::new();
                let titles = group
                    .iter()
                    .filter_map(|row| row.declaration.title.as_deref())
                    .filter(|title| seen.insert(*title))
                    .collect::<Vec<_>>()
                    .join(", ");
                let ancestry = tree(first)?
                    .iter()
                    .map(|node| format!("{}({})", node.id, display(&node.title)))
                    .collect::<Vec<_>>()
                    .join(" > ");
                let title = if titles.is_empty() { "-" } else { &titles };
                let _ = write!(
                    text,
                    "\n{} -> title={title}\ntree: {ancestry}",
                    first.declaration.id
                );
            }
            for row in group.iter().take(MAX_FILES) {
                if kind == Kind::Menu {
                    let decl = &row.declaration;
                    let _ = write!(
                        text,
                        "\n{} -> title={} resource={} parent={} action={}",
                        decl.id,
                        display(&decl.title),
                        display(&decl.resource),
                        display(&decl.parent),
                        display(&decl.action)
                    );
                }
                let _ = write!(text, "\nfile: {}", row.source.path);
            }
        }
    }
    if truncated {
        let _ = write!(text, "\n\n{hint}");
    }
    if incomplete {
        let _ = write!(text, "\n\n{INCOMPLETE}");
    }
    Ok(text)
}

fn display(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("-")
}
