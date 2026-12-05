use std::fmt::Write;

use anyhow::Result;
use roxmltree::Node;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::discovery;

pub(crate) const NAME: &str = "di_config";
pub(crate) const INCOMPLETE: &str = "Some DI configuration files could not be read.";
pub(crate) const SCHEMA: &str = r#"queryType: di_config
Finds DI declarations related to a PHP class, interface, preference target, or virtual type.
Required: className. Use an exact name such as Magento\Catalog\Model\Product.
Reports preferences, types, declared argument names, virtual types, and plugin declarations from di.xml.
Example parametersJson:
{"className":"Magento\\Catalog\\Model\\Product"}

Text is the default. Add "format":"json" for source records, filters and pagination.
JSON filters: module (exact module name), area, and path (project-relative file or directory).
Optional: limit (1-100, default 20) and cursor (nextCursor from the previous page).
Replies identify the source file, line, owning module, and area. Partial replies list incompleteSources."#;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) enum Declaration {
    Preference {
        subject: Option<String>,
        implementation: Option<String>,
    },
    Type {
        name: String,
        arguments: Vec<String>,
    },
    VirtualType {
        name: Option<String>,
        base: Option<String>,
    },
    Plugin {
        target: String,
        name: String,
        implementation: Option<String>,
        sort_order: Option<i32>,
        disabled: Option<bool>,
    },
}

impl Declaration {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Preference { .. } => "preference",
            Self::Type { .. } => "type",
            Self::VirtualType { .. } => "virtualType",
            Self::Plugin { .. } => "plugin",
        }
    }

    pub(crate) fn lookups(&self) -> (Option<&str>, Option<&str>) {
        match self {
            Self::Preference {
                subject,
                implementation,
            } => (subject.as_deref(), implementation.as_deref()),
            Self::Type { name, .. } => (Some(name), None),
            Self::VirtualType { name, base } => (name.as_deref(), base.as_deref()),
            Self::Plugin { target, .. } => (Some(target), None),
        }
    }

    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Preference { .. } => None,
            Self::Type { name, .. } | Self::Plugin { name, .. } => Some(name),
            Self::VirtualType { name, .. } => name.as_deref(),
        }
    }
}

pub(crate) fn normalize_name(name: &str) -> &str {
    name.trim().trim_start_matches('\\')
}

fn class_attribute(node: Node<'_, '_>, name: &str) -> Option<String> {
    node.attribute(name)
        .map(normalize_name)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<(usize, Declaration)>> {
    let source = std::str::from_utf8(bytes)?;
    let document = discovery::parse_xml(source)?;
    let root = document.root_element();
    let mut records = Vec::new();
    if !tag(root, "config") {
        return Ok(records);
    }
    let line_breaks: Vec<_> = bytes
        .iter()
        .enumerate()
        .filter(|&(offset, byte)| {
            *byte == b'\n' || (*byte == b'\r' && bytes.get(offset + 1) != Some(&b'\n'))
        })
        .map(|(offset, _)| offset)
        .collect();
    let line =
        |node: Node<'_, '_>| line_breaks.partition_point(|&offset| offset < node.range().start) + 1;
    for node in root
        .children()
        .filter(|node| node.is_element() && node.tag_name().namespace().is_none())
    {
        let declaration = match node.tag_name().name() {
            "preference" => Declaration::Preference {
                subject: class_attribute(node, "for"),
                implementation: class_attribute(node, "type"),
            },
            "virtualType" => Declaration::VirtualType {
                name: class_attribute(node, "name"),
                base: class_attribute(node, "type"),
            },
            "type" => {
                let Some(name) = class_attribute(node, "name") else {
                    continue;
                };
                for plugin in node.children().filter(|child| tag(*child, "plugin")) {
                    records.push((
                        line(plugin),
                        Declaration::Plugin {
                            target: name.clone(),
                            name: plugin.attribute("name").unwrap_or("-").into(),
                            implementation: class_attribute(plugin, "type"),
                            sort_order: plugin
                                .attribute("sortOrder")
                                .and_then(|value| value.parse().ok()),
                            disabled: plugin
                                .attribute("disabled")
                                .map(|value| value == "1" || value.eq_ignore_ascii_case("true")),
                        },
                    ));
                }
                let arguments = node
                    .children()
                    .find(|child| tag(*child, "arguments"))
                    .into_iter()
                    .flat_map(|node| node.children())
                    .filter(|child| tag(*child, "argument"))
                    .filter_map(|arg| arg.attribute("name").map(str::to_owned))
                    .collect();
                Declaration::Type { name, arguments }
            }
            _ => continue,
        };
        records.push((line(node), declaration));
    }
    Ok(records)
}

fn tag(node: Node<'_, '_>, name: &str) -> bool {
    node.has_tag_name(name) && node.tag_name().namespace().is_none()
}

pub(crate) struct Source {
    pub path: String,
    pub area: Option<String>,
    pub module: Option<String>,
}

pub(crate) struct Record {
    pub id: i64,
    pub source: Source,
    pub line: usize,
    pub role: Option<String>,
    pub declaration: Declaration,
}

impl Record {
    pub(crate) fn json(&self, key: &str) -> Value {
        let mut row = json!({
            "kind":self.declaration.kind(),"key":key,"path":self.source.path,"line":self.line,
            "module":self.source.module,"area":self.source.area
        });
        match &self.declaration {
            Declaration::Preference {
                subject,
                implementation,
            } => {
                row["role"] = json!(self.role);
                row["for"] = json!(subject);
                row["type"] = json!(implementation);
            }
            Declaration::Type { name, arguments } => {
                row["name"] = json!(name);
                row["arguments"] = json!(arguments);
            }
            Declaration::VirtualType { name, base } => {
                row["name"] = json!(name);
                row["type"] = json!(base);
            }
            Declaration::Plugin {
                name,
                implementation,
                sort_order,
                disabled,
                ..
            } => {
                row["name"] = json!(name);
                row["type"] = json!(implementation);
                row["sortOrder"] = json!(sort_order.unwrap_or_default());
                row["disabled"] = json!(disabled.unwrap_or_default());
            }
        }
        row
    }

    fn section(&self) -> usize {
        match self.declaration {
            Declaration::Preference { .. } => usize::from(self.role.as_deref() == Some("type")),
            Declaration::Type { .. } => 2,
            Declaration::VirtualType { .. } => 3,
            Declaration::Plugin { .. } => 4,
        }
    }
}

pub(crate) fn render_text(
    key: &str,
    records: &[Record],
    partial: bool,
    limit: usize,
    hint: &str,
) -> String {
    if records.is_empty() {
        return if partial {
            INCOMPLETE.into()
        } else {
            format!("No DI configuration matched \"{key}\".")
        };
    }
    let titles = [
        "preferences for class",
        "preferences using class as implementation",
        "type declarations",
        "virtual type declarations",
        "plugin declarations",
    ];
    let mut sections: [_; 5] = std::array::from_fn(|_| Vec::new());
    for row in records {
        sections[row.section()].push(row);
    }
    let mut text = format!("DI configuration for \"{key}\"");
    let mut truncated = false;
    for (title, rows) in titles.into_iter().zip(&mut sections) {
        if rows.is_empty() {
            continue;
        }
        rows.sort_unstable_by_key(|row| {
            let priority = matches!(&row.declaration, Declaration::VirtualType { name, .. } if name.as_deref() != Some(key));
            let (area, order) = match &row.declaration {
                Declaration::Plugin { sort_order, .. } => (row.source.area.as_deref(), *sort_order),
                _ => (None, None),
            };
            (priority, area, order, row.source.path.as_str(), row.line, row.id)
        });
        let _ = write!(text, "\n\n{title}");
        truncated |= rows.len() > limit;
        for row in rows.iter().take(limit) {
            let _ = write!(text, "\n{} -> ", row.source.path);
            match &row.declaration {
                Declaration::Preference {
                    subject,
                    implementation,
                } => {
                    let _ = write!(
                        text,
                        "preference for={} type={}",
                        show(subject),
                        show(implementation)
                    );
                }
                Declaration::Type { name, arguments } => {
                    let _ = write!(text, "type name={name}");
                    if !arguments.is_empty() {
                        let _ = write!(text, " arguments={}", arguments.join(", "));
                    }
                }
                Declaration::VirtualType { name, base } => {
                    let _ = write!(text, "virtualType name={} type={}", show(name), show(base));
                }
                Declaration::Plugin {
                    name,
                    implementation,
                    sort_order,
                    disabled,
                    ..
                } => {
                    let _ = write!(
                        text,
                        "plugin name={name} type={} sortOrder={} disabled={} scope={}",
                        show(implementation),
                        sort_order.unwrap_or_default(),
                        disabled.unwrap_or_default(),
                        row.source.area.as_deref().unwrap_or("global")
                    );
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

fn show(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("-")
}
