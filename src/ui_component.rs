use std::fmt::Write;

use serde_json::{Value, json};

use crate::{discovery::parse_xml, view_sources::Source};

pub(crate) const NAME: &str = "ui_component";
pub(crate) const INCOMPLETE: &str = "Some UI component definitions could not be read.";
pub(crate) const SCHEMA: &str = r#"queryType: ui_component
Finds UI component XML definitions by full or partial file name without the .xml extension.
Required: name. Use a component name such as product_form or a fragment such as product.
Example parametersJson:
{"name":"product_form"}

Text is the default. Add "format":"json" for source records, filters and pagination.
JSON filters: module (exact name), area (frontend, adminhtml or base), and path (project-relative file or directory).
Optional: limit (1-100, default 20) and cursor (nextCursor from the previous page).
Records describe whole files and report their root tag. Partial replies list incompleteSources."#;

pub(crate) fn root_tag(bytes: &[u8]) -> Option<String> {
    let source = std::str::from_utf8(bytes).ok()?;
    let document = parse_xml(source).ok()?;
    let start = document.root_element().range().start + 1;
    // The parsed name may be qualified. The source preserves the prefix exactly.
    let name = source
        .get(start..)?
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '/' | '>'))
        .next()?;
    Some(name.into())
}

pub(crate) struct Component {
    pub name: String,
    pub source: Source,
    pub root_tag: String,
}

impl Component {
    pub(crate) fn json(&self) -> Value {
        json!({
            "kind":"ui_component","key":self.name,"name":self.name,"path":self.source.path,
            "line":null,"module":self.source.module,"area":self.source.area,"rootTag":self.root_tag
        })
    }
}

pub(crate) struct IncompleteSource {
    pub source: Source,
    pub directory: bool,
}

pub(crate) fn render_text(
    name: &str,
    records: &[Component],
    partial: bool,
    limit: usize,
    hint: &str,
) -> String {
    if records.is_empty() {
        return if partial {
            INCOMPLETE.into()
        } else {
            format!("No UI components matched \"{name}\".")
        };
    }
    let mut text = format!(
        "Found {} UI component match(es) for \"{name}\".",
        records.len()
    );
    for record in records.iter().take(limit) {
        let _ = write!(
            text,
            "\n\n{}\nfile: {}\nrootTag: {}",
            record.name, record.source.path, record.root_tag
        );
    }
    if records.len() > limit {
        let _ = write!(text, "\n\n{hint}");
    }
    if partial {
        let _ = write!(text, "\n\n{INCOMPLETE}");
    }
    text
}
