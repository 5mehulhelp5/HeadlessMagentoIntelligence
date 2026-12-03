use std::{
    borrow::Cow,
    collections::HashSet,
    io,
    ops::Range,
    path::{Component, Path},
};

use roxmltree::{Document, Node, ParsingOptions};
use serde_json::{Value, json};

use crate::{discovery, project::Project};

const MAX_FILE_BYTES: u64 = 1_048_576;
const MAX_XML_NODES: u32 = 50_000;
const MAX_FINDINGS: usize = 1_000;
const DEFAULT_LIMIT: u64 = 25;
const MAX_LIMIT: u64 = 100;
const COVERAGE: &str = "Selected XML inspections only; default severities; no editor profile, schema or PHP semantic validation. Ranges are 1-based line/column and UTF-16 offsets; end is exclusive.";

enum Check {
    ModuleDeclaration,
    LayoutCache,
}

struct Rule {
    id: &'static str,
    severity: &'static str,
    file: &'static str,
    directory: &'static str,
    explanation: &'static str,
    check: Check,
}

const RULES: &[Rule] = &[
    Rule {
        id: "ModuleDeclarationInModuleXmlInspection",
        severity: "error",
        file: "module.xml",
        directory: "etc",
        explanation: "Checks the declared module name against its editable module directory; ignores dependency sequence names and vendor modules.",
        check: Check::ModuleDeclaration,
    },
    Rule {
        id: "CacheableFalseInDefaultLayoutInspection",
        severity: "warning",
        file: "default.xml",
        directory: "layout",
        explanation: "Flags cacheable=false on block/referenceBlock in default.xml because it disables full-page caching across pages using this handle.",
        check: Check::LayoutCache,
    },
];

pub(crate) fn execute(project: &Project, args: &Value) -> Value {
    match args["mode"].as_str().unwrap_or("help") {
        "help" => help(),
        "check" => check(project, args),
        _ => failure("invalid_request", "mode must be help or check."),
    }
}

fn help() -> Value {
    let rules: Vec<_> = RULES
        .iter()
        .map(|rule| {
            json!({"ruleId":rule.id,"severity":rule.severity,"explanation":rule.explanation,
                   "fileName":rule.file,"parentDirectory":rule.directory})
        })
        .collect();
    json!({
        "tool":"magento_diagnostics","modes":["help","check"],"rules":rules,
        "scope":"One saved project-relative XML file. Reports findings without editing the file.",
        "limits":{"fileBytes":MAX_FILE_BYTES,"xmlNodes":MAX_XML_NODES,"collectedFindings":MAX_FINDINGS,
                  "returnedFindings":format!("limit: 1..{MAX_LIMIT}, default {DEFAULT_LIMIT}")},
        "coverage":COVERAGE
    })
}

fn failure(status: &str, message: &str) -> Value {
    json!({"status":status,"successful":false,"complete":false,"readOnly":true,
           "message":message,"diagnostics":[]})
}

fn check(project: &Project, args: &Value) -> Value {
    let settings = match project.load() {
        Ok(settings) => settings,
        Err(error) => return failure("invalid_configuration", &error.to_string()),
    };
    if !settings.enabled {
        return failure(
            "disabled",
            "Enable Magento integration with configure_magento_project.",
        );
    }
    let Some(root) = settings
        .magento_path
        .and_then(|path| discovery::resolve_root(&project.path, &path).ok())
    else {
        return failure(
            "invalid_configuration",
            "Configure an existing Magento root inside this project.",
        );
    };

    let limit = args
        .get("limit")
        .map_or(DEFAULT_LIMIT, |value| value.as_u64().unwrap_or(0));
    if !(1..=MAX_LIMIT).contains(&limit) {
        return failure("invalid_request", "limit must be between 1 and 100.");
    }
    let rule_ids = args["ruleIds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if rule_ids
        .iter()
        .any(|id| !RULES.iter().any(|rule| id == rule.id))
    {
        return failure(
            "invalid_request",
            "Unknown ruleId. Use mode=help for supported rules.",
        );
    }

    let requested = args["filePath"].as_str().unwrap_or_default();
    let relative = Path::new(requested);
    if requested.trim().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return failure(
            "invalid_request",
            "filePath must be a project-relative file path without parent traversal.",
        );
    }
    let path: std::path::PathBuf = relative
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    let target = match project.path.join(&path).canonicalize() {
        Ok(target) if target.starts_with(&project.path) && target.is_file() => target,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return failure("file_unavailable", "Cannot access the requested file.");
        }
        _ => {
            return failure(
                "invalid_request",
                "File must exist inside the opened project.",
            );
        }
    };
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
    {
        return failure("unsupported_file", "Select an XML file.");
    }
    let bytes = match discovery::read_limited(&target, MAX_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return failure(
                "file_too_large",
                &format!("File exceeds the {MAX_FILE_BYTES} byte diagnostic limit."),
            );
        }
        Err(error) => return failure("file_unavailable", &error.to_string()),
    };
    let Ok(xml) = std::str::from_utf8(&bytes) else {
        return failure("invalid_xml", "XML must be valid UTF-8.");
    };
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    // Locations refer to the document text with normalized line endings.
    let xml = if xml.contains('\r') {
        Cow::Owned(xml.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(xml)
    };
    let (applicable, skipped): (Vec<_>, Vec<_>) = RULES
        .iter()
        .filter(|rule| rule_ids.is_empty() || rule_ids.iter().any(|id| id == rule.id))
        .partition(|rule| {
            path.file_name().is_some_and(|name| name == rule.file)
                && path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == rule.directory)
        });
    let document = Document::parse_with_options(
        &xml,
        ParsingOptions {
            nodes_limit: MAX_XML_NODES,
            ..ParsingOptions::default()
        },
    );
    let scan = match document {
        Ok(document) => match applicable.first() {
            Some(rule) => collect(
                &document,
                rule,
                &path,
                editable_module_name(&root, &target).as_deref(),
                limit as usize,
            ),
            None => Scan {
                processed: document.descendants().count(),
                ..Scan::default()
            },
        },
        Err(roxmltree::Error::NodesLimitReached) => Scan {
            truncated: true,
            ..Scan::default()
        },
        Err(_) => {
            return failure(
                "invalid_xml",
                "XML contains syntax errors or unsupported constructs. Diagnostics are incomplete.",
            );
        }
    };
    json!({
        "status":if scan.truncated {"partial"} else {"ok"},
        "successful":!scan.truncated,"complete":!scan.truncated,"readOnly":true,
        "truncated":scan.truncated,"processedElements":scan.processed,"collectedFindings":scan.findings,
        "ruleIds":applicable.iter().map(|rule| rule.id).collect::<Vec<_>>(),
        "skippedRules":skipped.iter().map(|rule| json!({"ruleId":rule.id,"reason":"not_applicable"})).collect::<Vec<_>>(),
        "coverage":COVERAGE,"diagnostics":scan.diagnostics,
    })
}

fn editable_module_name(root: &Path, file: &Path) -> Option<String> {
    let module = file.parent()?.parent()?;
    let vendor = module.parent()?;
    let editable = ["app/code", "app/design"].iter().any(|folder| {
        vendor
            .strip_prefix(root.join(folder))
            .is_ok_and(|suffix| !suffix.as_os_str().is_empty())
    });
    if !editable {
        return None;
    }
    Some(format!(
        "{}_{}",
        vendor.file_name()?.to_str()?,
        module.file_name()?.to_str()?
    ))
}

struct Finding {
    span: Range<usize>,
    message: Cow<'static, str>,
}

impl Rule {
    fn find(&self, node: Node<'_, '_>, expected: Option<&str>) -> Option<Finding> {
        match self.check {
            Check::ModuleDeclaration => {
                let expected = expected?;
                if node.parent() != Some(node.document().root_element())
                    || !unprefixed_tag(node, "module")
                {
                    return None;
                }
                let name = node.attribute_node("name")?;
                let actual = name.value();
                if actual == expected || actual.trim().is_empty() {
                    return None;
                }
                let span = name.range_value();
                Some(Finding {
                    span: span.start - 1..span.end + 1,
                    message: format!(
                        "Provided module name \"{actual}\" does not match expected \"{expected}\""
                    )
                    .into(),
                })
            }
            Check::LayoutCache => {
                if !unprefixed_tag(node, "block") && !unprefixed_tag(node, "referenceBlock") {
                    return None;
                }
                let attribute = node
                    .attribute_node("cacheable")
                    .filter(|attr| attr.value() == "false")?;
                Some(Finding {
                    span: attribute.range(),
                    message: "Cacheable false attribute on the default layout will disable cache site-wide".into(),
                })
            }
        }
    }
}

fn unprefixed_tag(node: Node<'_, '_>, name: &str) -> bool {
    node.has_tag_name(name)
        && node.document().input_text()[node.range().start + 1..]
            .strip_prefix(name)
            .is_some_and(|suffix| suffix.starts_with([' ', '\n', '\t', '/', '>']))
}

#[derive(Default)]
struct Scan {
    processed: usize,
    findings: usize,
    truncated: bool,
    diagnostics: Vec<Value>,
}

fn collect(
    doc: &Document<'_>,
    rule: &Rule,
    file: &Path,
    expected: Option<&str>,
    limit: usize,
) -> Scan {
    let mut scan = Scan::default();
    let mut positions = Positions {
        text: doc.input_text(),
        byte: 0,
        offset: 0,
        line: 1,
        column: 1,
    };
    let mut suppressed = HashSet::new();
    let mut raw_findings = 0;
    for node in doc.descendants() {
        if raw_findings == MAX_FINDINGS {
            scan.truncated = true;
            break;
        }
        scan.processed += 1;
        if !node.is_element() {
            continue;
        }
        let suppress = node
            .parent()
            .is_some_and(|parent| suppressed.contains(&parent.id()))
            || suppression_comment(node, rule.id);
        if suppress {
            suppressed.insert(node.id());
        }
        let Some(finding) = rule.find(node, expected) else {
            continue;
        };
        raw_findings += 1;
        if suppress {
            continue;
        }
        scan.findings += 1;
        if scan.diagnostics.len() < limit {
            scan.diagnostics.push(json!({
                "ruleId":rule.id,"severity":rule.severity,"path":file,
                "message":finding.message,"explanation":rule.explanation,
                "range":{"start":positions.at(finding.span.start),"end":positions.at(finding.span.end)}
            }));
        }
    }
    scan.truncated |= scan.findings > limit;
    scan
}

fn suppression_comment(node: Node<'_, '_>, rule_id: &str) -> bool {
    node.prev_siblings()
        .skip(1)
        .find(|sibling| {
            !sibling.is_text() || sibling.text().is_some_and(|text| !text.trim().is_empty())
        })
        .filter(Node::is_comment)
        .and_then(|comment| comment.text())
        .and_then(|comment| comment.trim_start().strip_prefix("suppress"))
        .filter(|ids| ids.starts_with(char::is_whitespace))
        .is_some_and(|ids| {
            ids.split(',')
                .filter_map(|entry| entry.split_whitespace().next())
                .any(|id| id == rule_id || id.eq_ignore_ascii_case("ALL"))
        })
}

struct Positions<'a> {
    text: &'a str,
    byte: usize,
    offset: usize,
    line: usize,
    column: usize,
}

impl Positions<'_> {
    fn at(&mut self, byte: usize) -> Value {
        for ch in self.text[self.byte..byte].chars() {
            self.offset += ch.len_utf16();
            if ch == '\n' {
                self.line += 1;
                self.column = 1;
            } else {
                self.column += ch.len_utf16();
            }
        }
        self.byte = byte;
        json!({"offset":self.offset,"line":self.line,"column":self.column})
    }
}
