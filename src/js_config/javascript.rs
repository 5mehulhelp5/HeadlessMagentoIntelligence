use std::time::{Duration, Instant};

use anyhow::Result;
use tree_sitter::{Node, ParseOptions, Parser, Tree};

use super::{Collector, Evidence, Usage, template_alias, template_property, usage};

pub(crate) struct Parsers {
    js: Parser,
    pub(super) html: Parser,
}

impl Parsers {
    pub(crate) fn new() -> Result<Self> {
        let mut js = Parser::new();
        js.set_language(&tree_sitter_javascript::LANGUAGE.into())?;
        let mut html = Parser::new();
        html.set_language(&tree_sitter_html::LANGUAGE.into())?;
        Ok(Self { js, html })
    }

    pub(super) fn javascript(
        &mut self,
        source: &str,
        config: bool,
        out: &mut Collector,
        expired: &dyn Fn() -> bool,
    ) -> bool {
        if !config
            && !source.contains('\\')
            && ![
                "component",
                "children",
                "template",
                "Template",
                "Tmpl",
                "displayArea",
                "getRegion",
            ]
            .iter()
            .any(|marker| source.contains(marker))
        {
            return true;
        }
        let Some(tree) = tree(&mut self.js, source, expired) else {
            return false;
        };
        if tree.root_node().has_error() {
            return false;
        }
        if config {
            requirejs(tree.root_node(), source, out, expired)
        } else {
            usages(tree.root_node(), source, out, |offset| offset, expired)
        }
    }

    pub(super) fn fragment(
        &mut self,
        text: &str,
        out: &mut Collector,
        offset: impl Fn(usize) -> usize,
        expired: &dyn Fn() -> bool,
    ) -> bool {
        // Binding lists and x-magento-init objects are JavaScript expression fragments.
        let candidate = format!("({text})");
        if let Some(tree) = tree(&mut self.js, &candidate, expired)
            && !tree.root_node().has_error()
        {
            return usages(
                tree.root_node(),
                &candidate,
                out,
                |index| offset(index.saturating_sub(1)),
                expired,
            );
        }
        let candidate = format!("({{{text}}})");
        if let Some(tree) = tree(&mut self.js, &candidate, expired)
            && !tree.root_node().has_error()
        {
            return usages(
                tree.root_node(),
                &candidate,
                out,
                |index| offset(index.saturating_sub(2)),
                expired,
            );
        }
        false
    }
}

pub(super) fn tree(parser: &mut Parser, source: &str, expired: &dyn Fn() -> bool) -> Option<Tree> {
    let started = Instant::now();
    let mut stop =
        |_: &tree_sitter::ParseState| expired() || started.elapsed() >= Duration::from_millis(250);
    let parsed = parser.parse_with_options(
        &mut |offset, _| source.as_bytes().get(offset..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut stop)),
    );
    if parsed.is_none() {
        parser.reset();
    }
    parsed
}

pub(super) fn nodes(root: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut stack = vec![root];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        let children: Vec<_> = node.named_children(&mut node.walk()).collect();
        stack.extend(children.into_iter().rev());
        Some(node)
    })
}

pub(super) fn contents<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

fn literal(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let raw = contents(node, source);
    let body = raw.get(1..raw.len().checked_sub(1)?)?;
    decode_string(body)
}

fn decode_string(body: &str) -> Option<String> {
    if !body.contains('\\') {
        return Some(body.to_owned());
    }
    let mut chars = body.chars().peekable();
    let mut decoded = Vec::new();
    while let Some(ch) = chars.next() {
        let ch = if ch != '\\' {
            ch
        } else {
            match chars.next()? {
                'u' if chars.peek() == Some(&'{') => {
                    chars.next();
                    let mut value = 0u32;
                    let mut closed = false;
                    for digit in chars.by_ref() {
                        if digit == '}' {
                            closed = true;
                            break;
                        }
                        value = value.checked_mul(16)?.checked_add(digit.to_digit(16)?)?;
                    }
                    if !closed {
                        return None;
                    }
                    char::from_u32(value)?
                }
                escape @ ('u' | 'x') => {
                    let mut value = 0u16;
                    for _ in 0..if escape == 'u' { 4 } else { 2 } {
                        value = value * 16 + chars.next()?.to_digit(16)? as u16;
                    }
                    decoded.push(value);
                    continue;
                }
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'v' => '\u{b}',
                '0' if chars.peek().is_none_or(|next| !next.is_ascii_digit()) => '\0',
                '\n' => continue,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    continue;
                }
                other if !other.is_ascii_digit() => other,
                _ => return None,
            }
        };
        decoded.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16(&decoded).ok()
}

fn key(node: Node<'_>, source: &str) -> Option<String> {
    let name = node.child_by_field_name("key")?;
    match name.kind() {
        "property_identifier" | "number" => decode_string(contents(name, source)),
        _ => literal(name, source),
    }
}

fn pairs(node: Node<'_>) -> Vec<Node<'_>> {
    if node.kind() != "object" {
        return Vec::new();
    }
    node.named_children(&mut node.walk())
        .filter(|node| node.kind() == "pair")
        .collect()
}

fn property<'a>(node: Node<'a>, name: &str, source: &str) -> Option<Node<'a>> {
    pairs(node)
        .into_iter()
        .find(|pair| key(*pair, source).as_deref() == Some(name))?
        .child_by_field_name("value")
}

fn string_property(node: Node<'_>, name: &str, source: &str) -> Option<String> {
    literal(property(node, name, source)?, source).filter(|value| !value.trim().is_empty())
}

fn requirejs(
    root: Node<'_>,
    source: &str,
    out: &mut Collector,
    expired: &dyn Fn() -> bool,
) -> bool {
    let mut configs = Vec::new();
    let mut fallback = None;
    for node in nodes(root) {
        if expired() {
            return false;
        }
        let fields = match node.kind() {
            "variable_declarator" => Some(("name", "value")),
            "assignment_expression" => Some(("left", "right")),
            _ => None,
        };
        if let Some((name, value)) = fields
            && node.child_by_field_name(name).is_some_and(|node| {
                node.kind() == "identifier" && contents(node, source) == "config"
            })
            && let Some(object) = node
                .child_by_field_name(value)
                .filter(|node| node.kind() == "object")
        {
            configs.push(object);
        }
        if fallback.is_none()
            && node.kind() == "object"
            && node.parent().is_none_or(|parent| parent.kind() != "pair")
            && ["map", "paths", "config"]
                .iter()
                .any(|name| property(node, name, source).is_some())
        {
            fallback = Some(node);
        }
    }
    if configs.is_empty() {
        configs.extend(fallback);
    }
    for root in configs {
        if let Some(map) = property(root, "map", source) {
            for context in pairs(map) {
                let (Some(name), Some(object)) =
                    (key(context, source), context.child_by_field_name("value"))
                else {
                    continue;
                };
                for pair in pairs(object) {
                    if let Some((alias, target)) = mapping(pair, source) {
                        out.push(
                            pair.start_byte(),
                            Evidence::Map {
                                context: name.clone(),
                                alias,
                                target,
                            },
                        );
                    }
                }
            }
        }
        if let Some(paths) = property(root, "paths", source) {
            for pair in pairs(paths) {
                if let Some((alias, target)) = mapping(pair, source) {
                    out.push(pair.start_byte(), Evidence::Path { alias, target });
                }
            }
        }
        if let Some(mixins) =
            property(root, "config", source).and_then(|config| property(config, "mixins", source))
        {
            for target in pairs(mixins) {
                let (Some(name), Some(entries)) =
                    (key(target, source), target.child_by_field_name("value"))
                else {
                    continue;
                };
                if name.trim().is_empty() {
                    continue;
                }
                for entry in pairs(entries) {
                    let Some(mixin) = key(entry, source).filter(|value| !value.trim().is_empty())
                    else {
                        continue;
                    };
                    let Some(value) = entry.child_by_field_name("value") else {
                        continue;
                    };
                    let enabled = match value.kind() {
                        "true" => true,
                        "false" => false,
                        _ => continue,
                    };
                    out.push(
                        entry.start_byte(),
                        Evidence::Mixin {
                            target: name.trim().into(),
                            mixin: mixin.trim().into(),
                            enabled,
                        },
                    );
                }
            }
        }
    }
    true
}

fn mapping(pair: Node<'_>, source: &str) -> Option<(String, String)> {
    let alias = key(pair, source)?;
    let target = literal(pair.child_by_field_name("value")?, source)?;
    (!alias.trim().is_empty() && !target.trim().is_empty()).then(|| (alias, target.trim().into()))
}

fn collection_name(pair: Node<'_>, source: &str) -> Option<String> {
    key(pair.parent()?.parent()?, source)
}

fn component_collection(name: &str) -> bool {
    matches!(name, "children" | "components")
}

fn component_context(object: Node<'_>, source: &str) -> (Option<String>, Option<String>) {
    let mut names = Vec::new();
    let mut script = None;
    let mut current = Some(object);
    while let Some(object) = current.filter(|node| node.kind() == "object") {
        let parent = object.parent().filter(|node| node.kind() == "pair");
        let path = string_property(object, "component", source);
        let child = parent
            .and_then(|pair| collection_name(pair, source))
            .is_some_and(|name| component_collection(&name));
        if path.is_some() || child {
            if let Some(name) = string_property(object, "name", source)
                .or_else(|| parent.and_then(|pair| key(pair, source)))
                .filter(|name| !name.trim().is_empty())
            {
                names.push(name);
            }
            script = script.or(path);
        }
        current = parent.and_then(|pair| pair.parent());
    }
    names.reverse();
    ((!names.is_empty()).then(|| names.join(".")), script)
}

fn implicit_component(pair: Node<'_>, object: Node<'_>, source: &str) -> Option<Evidence> {
    if !collection_name(pair, source).is_some_and(|name| component_collection(&name))
        || string_property(object, "component", source).is_some()
        || !pairs(object)
            .into_iter()
            .filter_map(|pair| key(pair, source))
            .any(|name| {
                component_collection(&name)
                    || template_property(&name)
                    || matches!(name.as_str(), "component" | "config" | "displayArea")
            })
    {
        return None;
    }
    let (name, _) = component_context(object, source);
    let name = name?;
    Some(usage(
        Usage::UiComponentDeclaration,
        &name,
        Some(name.clone()),
        None,
    ))
}

fn usages(
    root: Node<'_>,
    source: &str,
    out: &mut Collector,
    offset: impl Fn(usize) -> usize,
    expired: &dyn Fn() -> bool,
) -> bool {
    for node in nodes(root) {
        if expired() {
            return false;
        }
        match node.kind() {
            "call_expression" => {
                if let Some((value, position)) = get_region(node, source) {
                    out.push(
                        offset(position),
                        usage(Usage::GetRegion, value.trim(), None, None),
                    );
                }
            }
            "pair" => {
                let Some(name) = key(node, source) else {
                    continue;
                };
                let Some(value_node) = node.child_by_field_name("value") else {
                    continue;
                };
                if value_node.kind() == "object" {
                    if let Some(evidence) = implicit_component(node, value_node, source) {
                        out.push(offset(node.start_byte()), evidence);
                    }
                    continue;
                }
                let in_templates = collection_name(node, source).as_deref() == Some("templates");
                let kind = match name.as_str() {
                    _ if in_templates => Usage::UiTemplateDeclaration,
                    "component" => Usage::UiComponentDeclaration,
                    "displayArea" => Usage::DisplayArea,
                    name if template_property(name) => Usage::UiTemplateDeclaration,
                    _ => continue,
                };
                let Some(value) =
                    literal(value_node, source).filter(|value| !value.trim().is_empty())
                else {
                    continue;
                };
                let (component_name, component_js) = node
                    .parent()
                    .map(|object| component_context(object, source))
                    .unwrap_or_default();
                let position = offset(value_node.start_byte() + 1);
                if kind == Usage::UiTemplateDeclaration {
                    if let Some(alias) = template_alias(&value) {
                        out.push(position, usage(kind, &alias, component_name, component_js));
                        out.push(position, usage(Usage::KnockoutTemplate, &alias, None, None));
                    }
                } else {
                    let component_js = if kind == Usage::UiComponentDeclaration {
                        Some(value.trim().to_owned())
                    } else {
                        component_js
                    };
                    out.push(
                        position,
                        usage(kind, value.trim(), component_name, component_js),
                    );
                }
            }
            _ => {}
        }
    }
    true
}

fn get_region(call: Node<'_>, source: &str) -> Option<(String, usize)> {
    let function = call.child_by_field_name("function")?;
    let name = if function.kind() == "member_expression" {
        function.child_by_field_name("property")?
    } else {
        function
    };
    if contents(name, source) != "getRegion" {
        return None;
    }
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let mut args = arguments
        .named_children(&mut cursor)
        .filter(|node| node.kind() != "comment");
    let arg = args.next()?;
    if args.next().is_some() {
        return None;
    }
    let value = literal(arg, source)?;
    (!value.trim().is_empty()).then_some((value, arg.start_byte() + 1))
}
