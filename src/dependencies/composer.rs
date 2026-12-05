use std::{collections::BTreeSet, ops::Range};

use serde_json::Value;

use super::{Input, Location, MAX_BYTES, MAX_EDGES, Positions, Problem, normalize};

pub(super) struct Composer {
    pub(super) status: &'static str,
    pub(super) name: Option<String>,
    pub(super) requirements: Vec<Requirement>,
}

pub(super) struct Requirement {
    pub(super) kind: &'static str,
    pub(super) package: String,
    pub(super) constraint: String,
    pub(super) source: Location,
    pub(super) constraint_source: Location,
}

pub(super) fn read(input: Input<'_>, path: &str, problems: &mut Vec<Problem>) -> Composer {
    let empty = |status| Composer {
        status,
        name: None,
        requirements: Vec::new(),
    };
    let bytes = match input {
        Input::Absent => return empty("absent"),
        Input::TooLarge => {
            problems.push(Problem::new(
                "file_too_large",
                path,
                format!("Composer metadata exceeds {MAX_BYTES} bytes."),
            ));
            return empty("invalid");
        }
        Input::Invalid => {
            problems.push(Problem::new(
                "invalid_json",
                path,
                "Composer metadata is unreadable or outside the indexing scope.",
            ));
            return empty("invalid");
        }
        Input::Data(bytes) => bytes,
    };
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        problems.push(Problem::new(
            "invalid_json",
            path,
            "Composer JSON contains syntax errors.",
        ));
        return empty("invalid");
    };
    if !value.is_object() {
        problems.push(Problem::new(
            "invalid_composer",
            path,
            "Composer metadata must be a JSON object.",
        ));
        return empty("invalid");
    }
    let text = normalize(std::str::from_utf8(bytes).expect("parsed JSON is UTF-8"));
    let root = properties(&text, 0).expect("parsed JSON object");
    if duplicate_keys(&root) {
        problems.push(Problem::new(
            "ambiguous_composer",
            path,
            "Duplicate top-level Composer keys.",
        ));
        return empty("invalid");
    }
    let before = problems.len();
    let name = value["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned);
    if name.is_none() {
        problems.push(Problem::new(
            "missing_package_name",
            path,
            "Composer package name is missing; reverse package mapping is incomplete.",
        ));
    }
    let positions = Positions::new(&text);
    let mut requirements = Vec::new();
    for (section, kind) in [
        ("require", "composer_require"),
        ("require-dev", "composer_require_dev"),
    ] {
        let Some(property) = root.iter().find(|property| property.name == section) else {
            continue;
        };
        let Some(entries) =
            properties(&text, property.value.start).filter(|entries| !duplicate_keys(entries))
        else {
            problems.push(Problem::new(
                "invalid_requirements",
                path,
                format!("{section} must contain unique package keys and string constraints."),
            ));
            continue;
        };
        for entry in entries {
            let constraint = serde_json::from_str::<String>(&text[entry.value.clone()]).ok();
            let Some(constraint) = constraint.filter(|_| !entry.name.trim().is_empty()) else {
                problems.push(Problem::new(
                    "invalid_requirement",
                    path,
                    format!(
                        "{section} requirement must have a package name and string constraint."
                    ),
                ));
                continue;
            };
            if requirements.len() == MAX_EDGES {
                problems.push(Problem::new(
                    "requirement_limit",
                    path,
                    format!("Manifest exceeds {MAX_EDGES} requirements."),
                ));
                break;
            }
            requirements.push(Requirement {
                kind,
                package: entry.name,
                constraint,
                source: positions.locate(path, entry.key),
                constraint_source: positions.locate(path, entry.value),
            });
        }
    }
    Composer {
        status: if problems.len() == before {
            "ok"
        } else {
            "partial"
        },
        name,
        requirements,
    }
}

fn duplicate_keys(properties: &[Property]) -> bool {
    let mut names = BTreeSet::new();
    properties
        .iter()
        .any(|property| !names.insert(&property.name))
}

struct Property {
    name: String,
    key: Range<usize>,
    value: Range<usize>,
}

// Serde validates the document and decodes each selected string. Walking the
// validated tokens keeps quoted spans and duplicate keys for the report.
fn properties(text: &str, start: usize) -> Option<Vec<Property>> {
    let bytes = text.as_bytes();
    let mut pos = whitespace(bytes, start);
    if bytes[pos] != b'{' {
        return None;
    }
    pos = whitespace(bytes, pos + 1);
    let mut properties = Vec::new();
    while bytes[pos] != b'}' {
        let key = pos..string_end(bytes, pos);
        let colon = whitespace(bytes, key.end);
        let start = whitespace(bytes, colon + 1);
        let value = start..value_end(bytes, start);
        let name = serde_json::from_str(&text[key.clone()]).expect("parsed JSON key");
        pos = whitespace(bytes, value.end);
        properties.push(Property { name, key, value });
        if bytes[pos] == b',' {
            pos = whitespace(bytes, pos + 1);
        }
    }
    Some(properties)
}

fn whitespace(bytes: &[u8], mut pos: usize) -> usize {
    while bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
        pos += 1;
    }
    pos
}

fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut pos = start + 1;
    loop {
        match bytes[pos] {
            b'"' => return pos + 1,
            b'\\' => pos += 2,
            _ => pos += 1,
        }
    }
}

fn value_end(bytes: &[u8], start: usize) -> usize {
    match bytes[start] {
        b'"' => string_end(bytes, start),
        b'{' | b'[' => {
            let mut depth = 1;
            let mut pos = start + 1;
            while depth > 0 {
                match bytes[pos] {
                    b'"' => {
                        pos = string_end(bytes, pos);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                pos += 1;
            }
            pos
        }
        _ => {
            let mut pos = start + 1;
            while bytes
                .get(pos)
                .is_some_and(|byte| !byte.is_ascii_whitespace() && !b",]}".contains(byte))
            {
                pos += 1;
            }
            pos
        }
    }
}
