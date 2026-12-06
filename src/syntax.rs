use std::time::{Duration, Instant};

use tree_sitter::{Node, ParseOptions, Parser, Tree};

pub(crate) fn tree(parser: &mut Parser, source: &str, expired: &dyn Fn() -> bool) -> Option<Tree> {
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

pub(crate) fn nodes(root: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut stack = vec![root];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        let children: Vec<_> = node.named_children(&mut node.walk()).collect();
        stack.extend(children.into_iter().rev());
        Some(node)
    })
}

pub(crate) fn contents<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}
