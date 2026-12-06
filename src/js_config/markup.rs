use std::collections::HashMap;

use roxmltree::Node;
use tree_sitter::Node as HtmlNode;

use super::{
    Collector, Parsers, Usage,
    javascript::{contents, nodes, tree},
    template_alias, template_property, usage,
};

pub(super) fn xml(source: &str, out: &mut Collector, expired: &dyn Fn() -> bool) -> bool {
    let Ok(document) = crate::discovery::parse_xml(source) else {
        return false;
    };
    let mut fields = Vec::new();
    let mut scripts = HashMap::new();
    for node in document.descendants().filter(Node::is_element) {
        if expired() {
            return false;
        }
        let owner = node.ancestors().find(|&node| component_owner(node));
        let mut add = |kind, value: &str, offset| {
            let value = value.trim();
            if value.is_empty() {
                return;
            }
            if kind == Usage::UiComponentDeclaration
                && let Some(owner) = owner
            {
                scripts.insert(owner.id(), value.to_owned());
            }
            fields.push((kind, value.to_owned(), offset, owner));
        };
        for attr in node.attributes() {
            if attr.namespace().is_none()
                && let Some(kind) = field_kind(attr.name())
            {
                add(kind, attr.value(), attr.range_value().start);
            }
        }
        if node
            .attribute(("http://www.w3.org/2001/XMLSchema-instance", "type"))
            .is_none_or(|kind| kind == "string")
            && !node.children().any(|child| child.is_element())
            && let Some(child) = node.children().find(Node::is_text)
            && let Some(value) = child.text()
        {
            let in_templates = node.tag_name().name() == "item"
                && node
                    .parent_element()
                    .is_some_and(|parent| field_name(parent) == "templates");
            let kind = if in_templates {
                Some(Usage::UiTemplateDeclaration)
            } else {
                field_kind(field_name(node))
            };
            if let Some(kind) = kind {
                let range = child.range();
                let text = &source[range.clone()];
                let start = range.start + text.len() - text.trim_start().len();
                add(kind, value, start);
            }
        }
    }
    for (kind, value, offset, owner) in fields {
        let component_name = owner.map(|owner| {
            let mut names: Vec<_> = owner
                .ancestors()
                .filter(|&node| component_owner(node))
                .filter_map(|node| node.attribute("name"))
                .collect();
            names.reverse();
            names.join(".")
        });
        let script = if kind == Usage::UiComponentDeclaration {
            Some(value.clone())
        } else {
            owner.and_then(|owner| scripts.get(&owner.id()).cloned())
        };
        let value = if kind == Usage::UiTemplateDeclaration {
            let Some(value) = template_alias(&value) else {
                continue;
            };
            value
        } else {
            value
        };
        out.push(offset, usage(kind, &value, component_name, script));
    }
    true
}

fn field_kind(name: &str) -> Option<Usage> {
    match name {
        "component" => Some(Usage::UiComponentDeclaration),
        "displayArea" => Some(Usage::DisplayArea),
        name if template_property(name) => Some(Usage::UiTemplateDeclaration),
        _ => None,
    }
}

fn field_name<'a>(node: Node<'a, '_>) -> &'a str {
    let tag = node.tag_name().name();
    if matches!(tag, "item" | "argument") {
        node.attribute("name").unwrap_or(tag)
    } else {
        tag
    }
}

fn component_owner(node: Node<'_, '_>) -> bool {
    if !node.is_element() || node.attribute("name").is_none() {
        return false;
    }
    match node.tag_name().name() {
        "item" => node
            .parent_element()
            .is_some_and(|parent| matches!(field_name(parent), "components" | "children")),
        "form" | "listing" | "fieldset" | "field" | "container" | "columns" | "column"
        | "actionsColumn" | "selectionsColumn" | "massaction" | "filters" | "dataSource"
        | "listingToolbar" | "dynamicRows" | "insertListing" | "insertForm" => true,
        _ => node.attribute("component").is_some(),
    }
}

impl Parsers {
    pub(super) fn html(
        &mut self,
        source: &str,
        out: &mut Collector,
        expired: &dyn Fn() -> bool,
    ) -> bool {
        if ![
            "getRegion",
            "template",
            "displayArea",
            "component",
            "x-magento-init",
            "&#",
            "\\",
        ]
        .iter()
        .any(|marker| source.contains(marker))
        {
            return true;
        }
        let Some(tree) = tree(&mut self.html, source, expired) else {
            return false;
        };
        let root = tree.root_node();
        let mut complete = !root.has_error();
        for node in nodes(root) {
            if expired() {
                return false;
            }
            let binding = match node.kind() {
                "comment" => {
                    let text = contents(node, source);
                    let Some(body) = text
                        .strip_prefix("<!--")
                        .and_then(|text| text.strip_suffix("-->"))
                    else {
                        continue;
                    };
                    body.trim_start()
                        .strip_prefix("ko")
                        .filter(|text| text.starts_with(char::is_whitespace))
                        .map(|text| (text, node.end_byte() - 3 - text.len()))
                }
                "attribute" => attribute(node, source).and_then(|(name, value)| {
                    let (text, start) = attribute_value(value, source);
                    let binding = match name {
                        "data-bind" | "data-mage-init" => Some(text),
                        "args" | "each" | "foreach" | "render" | "if" | "ifnot" | "with"
                        | "scope" | "text" | "html" | "visible"
                            if text.contains("getRegion") || text.contains('&') =>
                        {
                            Some(text)
                        }
                        _ => None,
                    };
                    binding.map(|text| (text, start))
                }),
                "script_element" => {
                    let mut children = node.walk();
                    let tag = node
                        .named_children(&mut children)
                        .find(|node| node.kind() == "start_tag");
                    let magento_init = tag.is_some_and(|tag| {
                        tag.named_children(&mut tag.walk())
                            .filter_map(|node| attribute(node, source))
                            .any(|(name, value)| {
                                name == "type"
                                    && attribute_value(value, source).0 == "text/x-magento-init"
                            })
                    });
                    if magento_init {
                        node.named_children(&mut children)
                            .find(|node| node.kind() == "raw_text")
                            .map(|node| (contents(node, source), node.start_byte()))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((text, start)) = binding
                && !text.trim().is_empty()
            {
                let (decoded, positions) = decode_entities(text);
                complete &= self.fragment(
                    &decoded,
                    out,
                    |offset| start + positions.get(offset).copied().unwrap_or(text.len()),
                    expired,
                );
            }
        }
        complete
    }
}

fn attribute<'a>(node: HtmlNode<'a>, source: &'a str) -> Option<(&'a str, HtmlNode<'a>)> {
    if node.kind() != "attribute" {
        return None;
    }
    let mut cursor = node.walk();
    let mut children = node.named_children(&mut cursor);
    let name = contents(children.next()?, source);
    Some((name, children.next()?))
}

fn attribute_value<'a>(node: HtmlNode<'_>, source: &'a str) -> (&'a str, usize) {
    let text = contents(node, source);
    if node.kind() == "quoted_attribute_value" && text.len() >= 2 {
        (&text[1..text.len() - 1], node.start_byte() + 1)
    } else {
        (text, node.start_byte())
    }
}

fn decode_entities(text: &str) -> (String, Vec<usize>) {
    let mut decoded = String::new();
    let mut positions = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch == '&'
            && let Some((end, ch)) = decode_entity(&text[start + 1..], start)
        {
            while chars.peek().is_some_and(|&(offset, _)| offset <= end) {
                chars.next();
            }
            decoded.push(ch);
            positions.extend(std::iter::repeat_n(start, ch.len_utf8()));
        } else {
            decoded.push(ch);
            positions.extend(start..start + ch.len_utf8());
        }
    }
    (decoded, positions)
}

fn decode_entity(value: &str, start: usize) -> Option<(usize, char)> {
    let semicolon = value
        .as_bytes()
        .iter()
        .take(16)
        .position(|&byte| byte == b';')?;
    let entity = &value[..semicolon];
    let ch = match entity {
        "quot" => '"',
        "apos" => '\'',
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        _ => {
            let number = entity.strip_prefix('#')?;
            let code = if let Some(hex) = number.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                number.parse().ok()?
            };
            char::from_u32(code)?
        }
    };
    Some((start + 1 + semicolon, ch))
}
