use std::{io, ops::Range};

use serde::Serialize;
use serde_json::{Value, json};

use crate::discovery;

mod composer;

pub(crate) const NAME: &str = "module_dependencies";
pub(crate) const MAX_FILES: usize = 2_000;
pub(crate) const MAX_BYTES: usize = 262_144;
pub(crate) const MAX_EDGES: usize = 20_000;
pub(crate) const DETAIL_LIMIT: usize = 20;
pub(crate) const COVERAGE: &str = "Indexed module declarations and composer.json directly at each module root. sequence_after is ordering, not a hard dependency. Composer require and require-dev are distinct package declarations; targetModules maps only explicit module-root package names. No parent/multi-module package ownership inference, Composer solving, installed/enabled-state checks, transitive closure, effective load order, PHP or runtime validation. Source line/column are 1-based; offsets are UTF-16 with exclusive end. Missing declarations can still have inbound sequence references.";

pub(crate) const SCHEMA: &str = r#"queryType: module_dependencies
Inspect declared module sequence ordering and Composer requirements in either direction.
Required: moduleName (exact declaration name).
Optional: direction=dependencies|dependents|both (default both), limit=1..100 (JSON integer, default 20).
Returns JSON with sequence_after, composer_require, and composer_require_dev edges, exact source ranges, raw version constraints, explicit module-root package mappings, counts, truncation, and metadata problems.
Statuses include ok, partial, module_not_found, and invalid_request. Partial results mark malformed metadata or scan and result limits.
Limits: 2000 module files, 256 KiB per metadata file, 20000 edges, and 20 returned declarations and problems. Source lines and columns are 1-based. UTF-16 offsets include an exclusive end.
Example parametersJson:
{"moduleName":"Magento_Catalog","direction":"dependents","limit":20}"#;

pub(crate) struct Request<'a> {
    pub(crate) name: &'a str,
    pub(crate) direction: &'a str,
    pub(crate) limit: usize,
}

impl<'a> Request<'a> {
    pub(crate) fn parse(value: &'a Value) -> Result<Self, &'static str> {
        let name = value["moduleName"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or(
                "Missing required parameter `moduleName` for queryType `module_dependencies`.",
            )?;
        if name.encode_utf16().count() > 256 || name.chars().any(char::is_control) {
            return Err(
                "moduleName must be an exact module declaration name of at most 256 characters.",
            );
        }
        let direction = value
            .get("direction")
            .map_or(Some("both"), Value::as_str)
            .filter(|direction| matches!(*direction, "dependencies" | "dependents" | "both"))
            .ok_or("direction must be dependencies, dependents, or both.")?;
        let limit = value
            .get("limit")
            .map_or(Some(20), Value::as_u64)
            .filter(|limit| (1..=100).contains(limit))
            .ok_or("limit must be a JSON integer between 1 and 100.")? as usize;
        Ok(Self {
            name,
            direction,
            limit,
        })
    }
}

pub(crate) fn error(status: &str, message: &str) -> String {
    json!({"queryType":NAME,"status":status,"successful":false,"complete":false,"message":message})
        .to_string()
}

#[derive(Clone, Copy)]
pub(crate) enum Input<'a> {
    Absent,
    Invalid,
    TooLarge,
    Data(&'a [u8]),
}

impl<'a> Input<'a> {
    pub(crate) fn read(input: &'a io::Result<Vec<u8>>) -> Self {
        match input {
            Ok(bytes) if bytes.len() <= MAX_BYTES => Self::Data(bytes),
            Ok(_) => Self::TooLarge,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Self::TooLarge,
            Err(_) => Self::Invalid,
        }
    }

    pub(crate) fn fingerprint(self, hash: &mut impl sha2::Digest) {
        let (tag, bytes) = match self {
            Self::Absent => (0, &[][..]),
            Self::Invalid => (1, &[][..]),
            Self::TooLarge => (2, &[][..]),
            Self::Data(bytes) => (3, bytes),
        };
        hash.update([tag]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Location {
    pub(crate) path: String,
    line: usize,
    column: usize,
    pub(crate) start_offset: usize,
    end_offset: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Declaration {
    pub(crate) name: String,
    pub(crate) package_name: Option<String>,
    root: String,
    composer_status: &'static str,
    source: Location,
}

pub(crate) struct Edge {
    pub(crate) kind: &'static str,
    pub(crate) from: String,
    pub(crate) target: String,
    pub(crate) source: Location,
    composer: Option<ComposerEdge>,
}

struct ComposerEdge {
    package: Option<String>,
    constraint: String,
    constraint_source: Location,
}

impl Edge {
    pub(crate) fn report(&self) -> Value {
        let mut edge = json!({"kind":self.kind,"fromModule":self.from,"source":self.source});
        if let Some(composer) = &self.composer {
            edge["fromPackage"] = json!(composer.package);
            edge["toPackage"] = json!(self.target);
            edge["versionConstraint"] = json!(composer.constraint);
            edge["constraintSource"] = json!(composer.constraint_source);
        } else {
            edge["toModule"] = json!(self.target);
        }
        edge
    }
}

#[derive(Serialize)]
pub(crate) struct Problem {
    code: &'static str,
    path: String,
    message: String,
}

impl Problem {
    fn new(code: &'static str, path: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Facts {
    pub(crate) declarations: Vec<Declaration>,
    pub(crate) edges: Vec<Edge>,
    pub(crate) problems: Vec<Problem>,
    pub(crate) composer_present: bool,
    pub(crate) bounded: bool,
}

impl Facts {
    fn edge(&mut self, edge: Edge, budget: usize) {
        if self.edges.len() < budget {
            self.edges.push(edge);
        } else {
            self.bounded = true;
        }
    }
}

pub(crate) fn facts(
    root: &str,
    xml_path: &str,
    xml_input: Input<'_>,
    composer_path: &str,
    composer_input: Input<'_>,
    budget: usize,
) -> Facts {
    let mut facts = Facts::default();
    let xml = match xml_input {
        Input::TooLarge => {
            facts.problems.push(Problem::new(
                "file_too_large",
                xml_path,
                format!("Module declaration exceeds {MAX_BYTES} bytes."),
            ));
            return facts;
        }
        Input::Data(bytes) => std::str::from_utf8(bytes).ok().map(normalize),
        _ => None,
    };
    let parsed = xml
        .as_ref()
        .and_then(|xml| discovery::parse_module_xml(xml).ok());
    let Some(document) = parsed else {
        facts.problems.push(Problem::new(
            "invalid_xml",
            xml_path,
            "Module XML is unreadable or contains syntax errors.",
        ));
        return facts;
    };
    let config = document.root_element();
    if config.tag_name().name() != "config" || config.tag_name().namespace().is_some() {
        return facts;
    }
    let xml = xml.as_deref().expect("parsed XML source");
    let positions = Positions::new(xml);
    let composer = composer::read(composer_input, composer_path, &mut facts.problems);
    facts.composer_present = !matches!(composer_input, Input::Absent);
    for module in config
        .children()
        .filter(|node| node.has_tag_name("module") && node.tag_name().namespace().is_none())
    {
        let Some(name) = module
            .attribute_node("name")
            .filter(|name| !name.value().trim().is_empty())
        else {
            facts.problems.push(Problem::new(
                "invalid_module_name",
                xml_path,
                "Module declaration has no name.",
            ));
            continue;
        };
        let from = name.value();
        facts.declarations.push(Declaration {
            name: from.into(),
            package_name: composer.name.clone(),
            root: root.into(),
            composer_status: composer.status,
            source: positions.locate(xml_path, quoted_value(xml, &name)),
        });
        for sequence in module
            .children()
            .filter(|node| node.has_tag_name("sequence") && node.tag_name().namespace().is_none())
        {
            for target in sequence
                .children()
                .filter(|node| node.has_tag_name("module") && node.tag_name().namespace().is_none())
            {
                let Some(target) = target
                    .attribute_node("name")
                    .filter(|name| !name.value().trim().is_empty())
                else {
                    facts.problems.push(Problem::new(
                        "invalid_sequence",
                        xml_path,
                        "Sequence declaration has no module name.",
                    ));
                    continue;
                };
                facts.edge(
                    Edge {
                        kind: "sequence_after",
                        from: from.into(),
                        target: target.value().into(),
                        source: positions.locate(xml_path, quoted_value(xml, &target)),
                        composer: None,
                    },
                    budget,
                );
            }
        }
        for requirement in &composer.requirements {
            if facts.edges.len() == budget {
                facts.bounded = true;
                break;
            }
            facts.edge(
                Edge {
                    kind: requirement.kind,
                    from: from.into(),
                    target: requirement.package.clone(),
                    source: requirement.source.clone(),
                    composer: Some(ComposerEdge {
                        package: composer.name.clone(),
                        constraint: requirement.constraint.clone(),
                        constraint_source: requirement.constraint_source.clone(),
                    }),
                },
                budget,
            );
        }
    }
    facts
}

fn quoted_value(xml: &str, attribute: &roxmltree::Attribute<'_, '_>) -> Range<usize> {
    let span = attribute.range();
    let quote = xml[span.clone()]
        .find(['\'', '"'])
        .expect("parsed attribute has quotes");
    span.start + quote..span.end
}

fn normalize(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text.into()
    }
}

struct Positions {
    utf16: Vec<usize>,
    lines: Vec<usize>,
}

impl Positions {
    fn new(text: &str) -> Self {
        let mut utf16 = vec![0; text.len() + 1];
        let mut lines = vec![0];
        let mut offset = 0;
        for (byte, ch) in text.char_indices() {
            utf16[byte] = offset;
            offset += ch.len_utf16();
            if ch == '\n' {
                lines.push(byte + 1);
            }
        }
        utf16[text.len()] = offset;
        Self { utf16, lines }
    }

    fn locate(&self, path: &str, span: Range<usize>) -> Location {
        let line = self.lines.partition_point(|start| *start <= span.start);
        let start = self.utf16[span.start];
        Location {
            path: path.into(),
            line,
            column: start - self.utf16[self.lines[line - 1]] + 1,
            start_offset: start,
            end_offset: self.utf16[span.end],
        }
    }
}
