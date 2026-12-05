use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    path::Path,
};

use anyhow::Result;
use serde_json::{Value, json};

use crate::discovery;

mod module_order;

pub(crate) const NAME: &str = "observers_for_event";
pub(crate) const SCHEMA: &str = r#"queryType: observers_for_event
Lists observer declarations by default. With effectiveArea, merges applicable observer configuration in enabled module order from app/etc/config.php.
Required: eventName. Use a full name such as catalog_product_save_after or a partial name such as product_save.
area filters the source area after resolution. effectiveArea chooses the runtime area.
Example parametersJson:
{"eventName":"catalog_product_save_after","effectiveArea":"frontend","area":"global"}

Text is the default. Add "format":"json" for source records, filters and pagination.
JSON filters: module (exact module name), area, and path (project-relative file or directory).
Optional: limit (1-100, default 20) and cursor (nextCursor from the previous page).
Replies report declarations, effective decisions or candidates. Missing module order or unreadable sources leave coverage incomplete.
Example parametersJson:
{"eventName":"catalog_product_save_after","format":"json","limit":50}"#;
pub(crate) const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

const DECLARATIONS: &str = "Declaration-only results. Specify effectiveArea to resolve overrides.";
const MISSING_ORDER: &str = "Cannot establish module load order from app/etc/config.php.";
pub(crate) const INCOMPLETE: &str = "Some observer declarations could not be read.";

pub(crate) type ModuleOrder = Vec<(String, bool)>;

pub(crate) struct Declaration {
    pub name: String,
    pub line: usize,
    pub instance: Option<String>,
    pub disabled: Option<bool>,
}

pub(crate) struct Event {
    pub name: String,
    pub observers: Vec<Declaration>,
}

pub(crate) struct Record {
    pub event: String,
    pub lookup_key: String,
    pub declaration: Declaration,
    pub path: String,
    pub area: String,
    pub module: Option<String>,
}

pub(crate) struct EventOrigin {
    pub name: String,
    pub lookup_key: String,
    pub position: usize,
    pub path: String,
    pub area: String,
    pub module: Option<String>,
}

pub(crate) struct IncompleteSource {
    pub path: String,
    pub area: Option<String>,
    pub module: Option<String>,
}

pub(crate) struct Snapshot {
    pub records: Vec<Record>,
    pub events: Vec<EventOrigin>,
    pub incomplete: Vec<IncompleteSource>,
    pub order: Option<ModuleOrder>,
}

pub(crate) fn parse_order(bytes: &[u8]) -> Option<ModuleOrder> {
    module_order::parse(std::str::from_utf8(bytes).ok()?)
}

pub(crate) fn is_area_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) fn parse_events(bytes: &[u8]) -> Result<Vec<Event>> {
    let xml = std::str::from_utf8(bytes)?;
    let document = discovery::parse_xml(xml)?;
    let root = document.root_element();
    let mut events = Vec::new();
    let has_tag = |node: roxmltree::Node<'_, '_>, name| {
        node.has_tag_name(name) && node.tag_name().namespace().is_none()
    };
    if !has_tag(root, "config") {
        return Ok(events);
    }
    let mut line = 1;
    let mut from = 0;
    for event in root.children().filter(|node| has_tag(*node, "event")) {
        let Some(event_name) = event.attribute("name") else {
            continue;
        };
        let mut observers = Vec::new();
        for node in event.children().filter(|node| has_tag(*node, "observer")) {
            let start = node.range().start;
            line += xml.as_bytes()[from..start]
                .iter()
                .enumerate()
                .filter(|(index, byte)| {
                    **byte == b'\n'
                        || (**byte == b'\r' && xml.as_bytes().get(from + index + 1) != Some(&b'\n'))
                })
                .count();
            from = start;
            observers.push(Declaration {
                name: node.attribute("name").unwrap_or("-").into(),
                line,
                instance: node
                    .attribute("instance")
                    .map(|name| name.trim().strip_prefix('\\').unwrap_or(name.trim()))
                    .filter(|name| !name.is_empty() && *name != "-")
                    .map(str::to_owned),
                disabled: node.attribute("disabled").map(|value| value == "true"),
            });
        }
        events.push(Event {
            name: event_name.into(),
            observers,
        });
    }
    Ok(events)
}

pub(crate) struct Decision<'a> {
    pub source: &'a Record,
    status: &'static str,
    decided_by: Option<&'a str>,
    instance: Option<&'a str>,
    instance_file: Option<&'a str>,
}

impl<'a> Decision<'a> {
    fn new(source: &'a Record, status: &'static str) -> Self {
        let instance = source.declaration.instance.as_deref();
        Self {
            source,
            status,
            decided_by: None,
            instance,
            instance_file: instance.map(|_| source.path.as_str()),
        }
    }

    fn with_instance(mut self, donor: Option<&'a Record>) -> Self {
        self.instance = donor.and_then(|row| row.declaration.instance.as_deref());
        self.instance_file = donor.map(|row| row.path.as_str());
        self
    }

    pub(crate) fn json(&self) -> Value {
        let source = self.source;
        let declaration = &source.declaration;
        json!({
            "kind":"observer","key":source.event,"target":source.event,
            "path":source.path,"line":declaration.line,"area":source.area,"module":source.module,
            "name":declaration.name,"observerName":declaration.name,"status":self.status,
            "decidedBy":self.decided_by,"instance":self.instance,"instanceFile":self.instance_file,
            "declaredDisabled":declaration.disabled,"disabled":declaration.disabled.unwrap_or(false),
            "sortOrder":null
        })
    }

    fn text(&self) -> String {
        let mut fields = self.json();
        fields["file"] = fields["path"].take();
        if fields["module"].is_null() {
            fields["module"] = json!("null");
        }
        let fields = fields
            .as_object_mut()
            .expect("observer fields are an object");
        for key in ["key", "kind", "line", "path"] {
            fields.remove(key);
        }
        fields
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| {
                let value = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                format!("{key}={value}")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub(crate) struct Resolution<'a> {
    pub mode: &'static str,
    pub message: String,
    pub complete: bool,
    pub decisions: Vec<Decision<'a>>,
    pub incomplete: Vec<&'a IncompleteSource>,
}

pub(crate) fn resolve<'a>(snapshot: &'a Snapshot, effective_area: Option<&str>) -> Resolution<'a> {
    let Some(area) = effective_area else {
        return Resolution {
            mode: "declarations",
            message: DECLARATIONS.into(),
            complete: true,
            decisions: snapshot
                .records
                .iter()
                .map(|row| Decision::new(row, "declaration"))
                .collect(),
            incomplete: snapshot.incomplete.iter().collect(),
        };
    };
    let order = snapshot.order.as_ref().map(|modules| {
        modules
            .iter()
            .enumerate()
            .map(|(rank, (module, enabled))| (module.as_str(), (rank, *enabled)))
            .collect::<BTreeMap<_, _>>()
    });
    let mut decisions = Vec::new();
    let winning_events = order
        .as_ref()
        .map(|order| scope_event_winners(&snapshot.events, area, order))
        .unwrap_or_default();
    for records in snapshot
        .records
        .chunk_by(|a, b| a.lookup_key == b.lookup_key)
    {
        let mut by_name = HashMap::new();
        let mut groups = Vec::<Vec<&Record>>::new();
        for row in records {
            let index = *by_name
                .entry(row.declaration.name.as_str())
                .or_insert_with(|| {
                    groups.push(Vec::new());
                    groups.len() - 1
                });
            groups[index].push(row);
        }
        for group in groups {
            merge_group(group, area, order.as_ref(), &winning_events, &mut decisions);
        }
    }
    decisions.sort_by_key(|decision| decision.status != "applies");
    let known = order.is_some();
    Resolution {
        mode: if known { "effective" } else { "candidates" },
        message: if known {
            format!("Configuration resolved for area {area}.")
        } else {
            MISSING_ORDER.into()
        },
        complete: known,
        decisions,
        incomplete: snapshot
            .incomplete
            .iter()
            .filter(|source| {
                applicable(&source.path, source.area.as_deref(), area)
                    && match (&order, source.module.as_deref()) {
                        (Some(order), Some(module)) => {
                            order.get(module).is_some_and(|&(_, enabled)| enabled)
                        }
                        _ => true,
                    }
            })
            .collect(),
    }
}

type ScopeEvents<'a> = HashMap<(&'a str, &'a str), &'a EventOrigin>;

fn scope_event_winners<'a>(
    events: &'a [EventOrigin],
    area: &str,
    order: &BTreeMap<&str, (usize, bool)>,
) -> ScopeEvents<'a> {
    let mut loaded: Vec<_> = events
        .iter()
        .filter_map(|event| {
            let &(rank, enabled) = order.get(event.module.as_deref()?)?;
            (enabled && applicable(&event.path, Some(&event.area), area)).then_some((rank, event))
        })
        .collect();
    loaded.sort_unstable_by_key(|(rank, event)| (*rank, event.path.as_str(), event.position));

    // XML merges by the original name while keeping each node's first position.
    // The converter then replaces the whole observer map for a lowercase key.
    let mut inserted = HashSet::new();
    let mut winners = HashMap::new();
    for (_, event) in loaded {
        let scope = event.area.as_str();
        if inserted.insert((scope, event.name.as_str())) {
            winners.insert((scope, event.lookup_key.as_str()), event);
        }
    }
    winners
}

fn merge_group<'a>(
    records: Vec<&'a Record>,
    area: &str,
    order: Option<&BTreeMap<&str, (usize, bool)>>,
    winning_events: &ScopeEvents<'a>,
    decisions: &mut Vec<Decision<'a>>,
) {
    let mut loaded = Vec::new();
    for row in records {
        let status = match row.module.as_deref() {
            Some(module) if applicable(&row.path, Some(&row.area), area) => match order {
                None => "candidate",
                Some(order) => match order.get(module) {
                    Some(&(rank, true)) => {
                        let winner =
                            winning_events.get(&(row.area.as_str(), row.lookup_key.as_str()));
                        if let Some(winner) = winner.filter(|event| event.name != row.event) {
                            let mut decision = Decision::new(row, "overridden");
                            decision.decided_by = Some(&winner.path);
                            decisions.push(decision);
                        } else {
                            loaded.push((row.area != "global", rank, row));
                        }
                        continue;
                    }
                    Some(&(_, false)) => "disabled_module",
                    None => "not_loaded",
                },
            },
            _ => "not_loaded",
        };
        decisions.push(Decision::new(row, status));
    }
    loaded.sort_by_key(|(local, rank, _)| (*local, *rank));
    let Some(&(_, _, winner)) = loaded.last() else {
        return;
    };
    let mut disabled = None;
    for scope in loaded.chunk_by(|first, second| first.0 == second.0) {
        // Within a scope the last explicit value wins. Between scopes Magento
        // converts explicit false to an absent value before merging.
        if let Some((_, _, row)) = scope
            .iter()
            .rfind(|entry| entry.2.declaration.disabled.is_some())
            .filter(|entry| entry.2.declaration.disabled == Some(true))
        {
            disabled = Some(row.path.as_str());
        }
    }
    let mut next_instance = None;
    let mut merged = Vec::with_capacity(loaded.len());
    let last_instance = loaded
        .iter()
        .rev()
        .map(|entry| entry.2)
        .find(|row| row.declaration.instance.is_some());
    for (index, &(_, _, row)) in loaded.iter().enumerate().rev() {
        let decision = if let Some(path) = disabled {
            let donor = if row.declaration.instance.is_some() {
                Some(row)
            } else {
                last_instance
            };
            let mut decision = Decision::new(row, "disabled").with_instance(donor);
            decision.decided_by = Some(path);
            decision
        } else if index + 1 < loaded.len() {
            let mut decision = Decision::new(row, "overridden");
            decision.decided_by = Some(next_instance.unwrap_or(winner).path.as_str());
            decision
        } else if last_instance.is_some() {
            Decision::new(row, "applies").with_instance(last_instance)
        } else {
            Decision::new(row, "not_loaded")
        };
        if row.declaration.instance.is_some() {
            next_instance = Some(row);
        }
        merged.push(decision);
    }
    decisions.extend(merged.into_iter().rev());
}

fn applicable(path: &str, source: Option<&str>, effective: &str) -> bool {
    // The global scope loads etc/events.xml. Keep misplaced files as source evidence.
    !Path::new(path).ends_with("etc/global/events.xml")
        && source.is_none_or(|area| area == "global" || area == effective)
}

pub(crate) fn render_text(
    event: &str,
    decisions: &[Decision<'_>],
    effective: bool,
    message: &str,
    partial: bool,
    truncated_hint: &str,
) -> String {
    if effective {
        let mut text = message.to_owned();
        for decision in decisions.iter().take(200) {
            let _ = write!(text, "\n{}", decision.text());
        }
        if decisions.len() > 200 {
            let _ = write!(
                text,
                "\nShowing 200 of {} records.\n{truncated_hint}",
                decisions.len()
            );
        }
        return text;
    }
    if decisions.is_empty() {
        return if partial {
            message.into()
        } else {
            format!("No Magento events matched \"{event}\".")
        };
    }
    let groups = decisions.chunk_by(|a, b| a.source.event == b.source.event);
    let count = groups.clone().count();
    let mut text = format!("Found {count} event match(es) for \"{event}\".");
    let mut truncated = count > 20;
    for group in groups.take(20) {
        let _ = write!(text, "\n\n{}", group[0].source.event);
        truncated |= group.len() > 10;
        for decision in group.iter().take(10) {
            let source = decision.source;
            let _ = write!(
                text,
                "\nfile: {} observer={} instance={} disabled={}",
                source.path,
                source.declaration.name,
                decision.instance.unwrap_or("-"),
                source.declaration.disabled.unwrap_or(false)
            );
        }
    }
    if truncated {
        let _ = write!(text, "\n\n{truncated_hint}");
    }
    if partial {
        let _ = write!(text, "\n\n{message}");
    }
    text
}
