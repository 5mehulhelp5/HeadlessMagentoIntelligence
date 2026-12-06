use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

use anyhow::Result;
use serde_json::{Value, json};

use crate::{
    di::{Declaration, Record, Source},
    observers::ModuleOrder,
    php::symbols::Located,
};

mod symbols;

use symbols::{Hierarchy, Hooks, Symbols};

pub(crate) const NAME: &str = "plugins_for_method";
pub(crate) const SCHEMA: &str = r#"queryType: plugins_for_method
Finds plugin declarations and public before, around, and after hooks for a PHP class or interface method.
Required: className and methodName. Use a PHP FQN and a bare method name such as save.
Example parametersJson:
{"className":"Magento\\Catalog\\Api\\ProductRepositoryInterface","methodName":"save","effectiveArea":"adminhtml"}

Text is the default. Add "format":"json" for source records, filters and pagination.
area filters the source configuration area. effectiveArea chooses the runtime area after loading primary, global, and matching area configuration in enabled module order.
JSON filters: module (exact module name), area, and path (project-relative file or directory).
Optional: limit (1-100, default 20) and cursor (nextCursor from the previous page).
Records point to di.xml and include pluginMethodLocations for resolved public hooks. Missing or unsupported PHP symbols and module order leave coverage incomplete."#;
const DECLARATIONS: &str = "Declaration-only results. Specify effectiveArea to resolve overrides.";
const MISSING_ORDER: &str = "Cannot establish module load order from app/etc/config.php.";
pub(crate) const INCOMPLETE: &str = "Some DI configuration or PHP symbols could not be resolved.";

pub(crate) fn valid_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_' || byte >= 128)
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 128)
}

#[derive(Clone, Copy)]
pub(crate) struct Request<'a> {
    pub target: &'a str,
    pub method: &'a str,
    pub area: Option<&'a str>,
}

pub(crate) struct Resolution {
    pub records: Vec<Value>,
    pub mode: &'static str,
    pub order_unknown: bool,
    pub message: String,
    pub incomplete: BTreeSet<String>,
    pub di_incomplete: Vec<Source>,
}

pub(crate) fn resolve(
    request: Request<'_>,
    lookup: impl Fn(&str) -> Result<Vec<Located>>,
    declarations: impl Fn(&[String]) -> Result<(Vec<Record>, Vec<Source>)>,
    order: Option<ModuleOrder>,
    unreadable_php: impl FnOnce() -> Result<Vec<String>>,
    declaration_coverage: impl Fn(&Source) -> bool,
) -> Result<Resolution> {
    let Request {
        target,
        method,
        area,
    } = request;
    let mut symbols = Symbols::new(&lookup);
    let hierarchy = symbols.hierarchy(target)?;
    if !hierarchy.found {
        return Ok(Resolution {
            records: Vec::new(),
            mode: "unresolved_target",
            order_unknown: false,
            message: format!("Could not resolve target class \"{target}\"."),
            incomplete: unreadable_php()?.into_iter().collect(),
            di_incomplete: Vec::new(),
        });
    }

    let subjects = area.map(|_| hierarchy.runtime_subjects());
    let names: Vec<_> = hierarchy
        .order
        .iter()
        .filter(|name| {
            subjects
                .as_ref()
                .is_none_or(|subjects| subjects.contains(name.as_str()))
        })
        .cloned()
        .collect();
    let (declarations, mut di_incomplete) = declarations(&names)?;
    let modules = order.as_ref().map(|order| {
        order
            .iter()
            .enumerate()
            .map(|(i, (name, enabled))| (name.as_str(), (i, *enabled)))
            .collect::<BTreeMap<_, _>>()
    });
    if let Some(area) = area {
        di_incomplete.retain(|source| {
            applicable(source, area)
                && source.module.as_deref().is_none_or(|module| {
                    modules.as_ref().is_none_or(|modules| {
                        modules.get(module).is_some_and(|(_, enabled)| *enabled)
                    })
                })
        });
    }

    let order_unknown = area.is_some() && modules.is_none();
    let (mode, message) = match (area, &modules) {
        (None, _) => ("declarations", DECLARATIONS.to_owned()),
        (Some(_), None) => ("candidates", MISSING_ORDER.to_owned()),
        (Some(_), Some(_)) if !hierarchy.incomplete.is_empty() => (
            "candidates",
            "Cannot resolve the full PHP target hierarchy.".to_owned(),
        ),
        (Some(area), Some(_)) => (
            "effective",
            format!("Configuration resolved for area {area}."),
        ),
    };
    let mut groups = BTreeMap::<&str, Vec<Row<'_>>>::new();
    let mut hook_cache = BTreeMap::new();
    for record in &declarations {
        if let Declaration::Plugin {
            target,
            name,
            implementation,
            disabled,
            sort_order,
        } = &record.declaration
        {
            if let Some(class) = implementation
                && !hook_cache.contains_key(class.as_str())
            {
                hook_cache.insert(class.as_str(), symbols.hooks(class, method)?);
            }
            groups.entry(name).or_default().push(Row {
                target,
                name,
                instance: implementation.as_deref(),
                disabled: *disabled,
                sort: *sort_order,
                record,
            });
        }
    }

    let mut coverage = Coverage {
        sources: hierarchy.incomplete.clone(),
        missing: hierarchy.missing,
    };
    let mut records = Vec::new();
    let rank: BTreeMap<_, _> = names
        .iter()
        .enumerate()
        .map(|(index, subject)| (subject.as_str(), index))
        .collect();
    // Keep override evidence even when a replacing implementation has no matching hook.
    let rows: Vec<_> = groups
        .into_values()
        .filter(|group| {
            group.iter().filter_map(|row| row.instance).any(|name| {
                let hooks = &hook_cache[name];
                !hooks.incomplete.is_empty()
                    || hooks.matches.as_ref().is_none_or(|hooks| !hooks.is_empty())
            })
        })
        .flatten()
        .collect();
    let decisions = match (area, modules.as_ref()) {
        (Some(area), Some(modules)) if mode == "effective" => {
            merge(&rows, &hierarchy, area, modules, &rank)
        }
        (area, _) => rows
            .iter()
            .map(|row| {
                let status = match area {
                    None => "declaration",
                    Some(area) => eligibility(row, area, modules.as_ref()).unwrap_or("candidate"),
                };
                Decision::new(row, status)
            })
            .collect(),
    };
    for mut decision in decisions {
        let hooks = decision
            .instance
            .map(|row| &hook_cache[row.instance.expect("instance donor")]);
        let resolved = decision.status == "applies";
        let check_hooks = resolved
            || decision.status == "candidate"
            || (decision.status == "declaration"
                && declaration_coverage(&decision.row.record.source));
        if check_hooks {
            if let Some(hooks) = hooks {
                coverage.sources.extend(hooks.incomplete.iter().cloned());
                coverage.missing |= hooks.missing;
                if hooks.missing {
                    coverage
                        .sources
                        .insert(decision.row.record.source.path.clone());
                }
            }
            if resolved {
                decision.status = match hooks {
                    Some(hooks) if !hooks.incomplete.is_empty() || hooks.matches.is_none() => {
                        "unresolved_class"
                    }
                    Some(hooks) if hooks.matches.as_ref().is_some_and(Vec::is_empty) => {
                        "no_interceptor"
                    }
                    _ => "applies",
                };
            }
        }
        let position = (decision.status == "applies")
            .then_some(decision.position)
            .flatten()
            .unwrap_or(usize::MAX);
        let order = order_key(&decision.row, &rank, modules.as_ref());
        records.push((
            position,
            decision.sort.unwrap_or_default(),
            order,
            decision.json(method, hooks),
        ));
    }
    records.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    if coverage.missing {
        coverage.sources.extend(unreadable_php()?);
    }
    Ok(Resolution {
        records: records.into_iter().map(|(_, _, _, row)| row).collect(),
        mode,
        order_unknown,
        message,
        incomplete: coverage.sources,
        di_incomplete,
    })
}

struct Coverage {
    sources: BTreeSet<String>,
    missing: bool,
}

#[derive(Clone, Copy)]
struct Row<'a> {
    target: &'a str,
    name: &'a str,
    instance: Option<&'a str>,
    disabled: Option<bool>,
    sort: Option<i32>,
    record: &'a Record,
}

impl Row<'_> {
    fn area(&self) -> &str {
        self.record.source.area.as_deref().unwrap_or_default()
    }
}

struct Decision<'a> {
    row: Row<'a>,
    status: &'static str,
    position: Option<usize>,
    decided_by: Option<&'a str>,
    instance: Option<Row<'a>>,
    sort: Option<i32>,
}

impl<'a> Decision<'a> {
    fn new(row: &Row<'a>, status: &'static str) -> Self {
        Self {
            row: *row,
            status,
            position: None,
            decided_by: None,
            instance: row.instance.map(|_| *row),
            sort: row.sort,
        }
    }

    fn json(&self, method: &str, hooks: Option<&Hooks>) -> Value {
        let row = &self.row.record;
        let methods = hooks.and_then(|hooks| hooks.matches.as_ref());
        json!({
            "kind":"plugin","key":self.row.target,"path":row.source.path,"line":row.line,
            "module":row.source.module,"area":row.source.area,
            "target":self.row.target,"name":self.row.name,"status":self.status,"decidedBy":self.decided_by,
            "instance":self.instance.and_then(|row| row.instance),
            "instanceFile":self.instance.map(|row| row.record.source.path.as_str()),
            "declaredDisabled":self.row.disabled,"sortOrder":self.sort,"method":method,
            "pluginMethods":methods.map(|hooks| hooks.iter().map(|hook| &hook.method).collect::<Vec<_>>()),
            "pluginMethodLocations":methods,
        })
    }
}

type ModuleRanks<'a> = BTreeMap<&'a str, (usize, bool)>;

fn applicable(source: &Source, area: &str) -> bool {
    // The global scope loads etc/di.xml directly.
    !std::path::Path::new(&source.path).ends_with("etc/global/di.xml")
        && source
            .area
            .as_deref()
            .is_none_or(|source| matches!(source, "primary" | "global") || source == area)
}

fn eligibility(
    row: &Row<'_>,
    area: &str,
    modules: Option<&ModuleRanks<'_>>,
) -> Option<&'static str> {
    if !applicable(&row.record.source, area) {
        return Some("not_loaded");
    }
    if row.area() == "primary" {
        return None;
    }
    let Some(owner) = row.record.source.module.as_deref() else {
        return Some("not_loaded");
    };
    match modules.map(|modules| modules.get(owner)) {
        Some(None) => Some("not_loaded"),
        Some(Some((_, false))) => Some("disabled_module"),
        _ => None,
    }
}

fn area_rank(area: &str) -> usize {
    match area {
        "primary" => 0,
        "global" => 1,
        _ => 2,
    }
}

fn order_key<'a>(
    row: &Row<'a>,
    rank: &BTreeMap<&str, usize>,
    modules: Option<&ModuleRanks<'_>>,
) -> (usize, usize, usize, &'a str, usize, i64) {
    let source = &row.record.source;
    let module = modules
        .and_then(|modules| modules.get(source.module.as_deref()?))
        .map_or(0, |(position, _)| *position);
    (
        rank[row.target],
        area_rank(row.area()),
        module,
        &source.path,
        row.record.line,
        row.record.id,
    )
}

#[derive(Clone, Copy)]
struct Merged<'a> {
    instance: Option<Row<'a>>,
    disabled: Option<Row<'a>>,
    sort: i32,
    winner: Row<'a>,
}

#[derive(Default)]
struct Chain<'a> {
    plugins: Vec<Merged<'a>>,
    positions: BTreeMap<&'a str, usize>,
}

impl<'a> Chain<'a> {
    fn get(&self, name: &str) -> Option<Merged<'a>> {
        self.positions
            .get(name)
            .map(|&position| self.plugins[position])
    }

    fn set(&mut self, plugin: Merged<'a>) {
        use std::collections::btree_map::Entry;
        match self.positions.entry(plugin.winner.name) {
            Entry::Occupied(entry) => self.plugins[*entry.get()] = plugin,
            Entry::Vacant(entry) => {
                entry.insert(self.plugins.len());
                self.plugins.push(plugin);
            }
        }
    }

    fn finish(mut self) -> Vec<Merged<'a>> {
        self.plugins.retain(|plugin| plugin.instance.is_some());
        // Magento sorts at each ancestor. Stable sorting preserves the inherited insertion order for ties.
        self.plugins.sort_by_key(|plugin| plugin.sort);
        self.plugins
    }
}

fn merge<'a>(
    rows: &[Row<'a>],
    hierarchy: &Hierarchy,
    area: &str,
    modules: &ModuleRanks<'_>,
    rank: &BTreeMap<&str, usize>,
) -> Vec<Decision<'a>> {
    let mut by_subject = BTreeMap::<&str, Vec<Row<'a>>>::new();
    let mut decisions = Vec::new();
    for row in rows {
        if let Some(status) = eligibility(row, area, Some(modules)) {
            decisions.push(Decision::new(row, status));
        } else {
            by_subject.entry(row.target).or_default().push(*row);
        }
    }
    let mut loaded = Vec::new();
    let mut inherited = BTreeMap::<&str, Vec<Merged<'a>>>::new();
    for name in &hierarchy.order {
        let ty = &hierarchy.types[&name.to_ascii_lowercase()];
        let mut chain = Chain::default();
        for parent in &ty.parents {
            for plugin in inherited.get(parent.as_str()).into_iter().flatten() {
                let previous = chain.get(plugin.winner.name);
                chain.set(Merged {
                    disabled: plugin
                        .disabled
                        .or(previous.and_then(|plugin| plugin.disabled)),
                    ..*plugin
                });
            }
        }
        let mut local = by_subject.remove(name.as_str()).unwrap_or_default();
        local.sort_by(|a, b| {
            order_key(a, rank, Some(modules)).cmp(&order_key(b, rank, Some(modules)))
        });
        for scope in local.chunk_by(|a, b| a.area() == b.area()) {
            let mut converted = BTreeSet::new();
            for row in scope {
                let previous = chain.get(row.name);
                // XML merges attributes within a scope before conversion supplies the default.
                let first_in_scope = converted.insert(row.name);
                let sort = row.sort.unwrap_or_else(|| {
                    if first_in_scope {
                        0
                    } else {
                        previous.map_or(0, |plugin| plugin.sort)
                    }
                });
                chain.set(Merged {
                    instance: row
                        .instance
                        .map(|_| *row)
                        .or(previous.and_then(|plugin| plugin.instance)),
                    disabled: row
                        .disabled
                        .map(|_| *row)
                        .or(previous.and_then(|plugin| plugin.disabled)),
                    sort,
                    winner: *row,
                });
            }
        }
        for row in local {
            if chain
                .get(row.name)
                .is_some_and(|plugin| plugin.instance.is_some())
            {
                loaded.push(row);
            } else {
                decisions.push(Decision::new(&row, "not_loaded"));
            }
        }
        inherited.insert(name, chain.finish());
    }

    let final_chain: BTreeMap<_, _> = inherited
        .remove(hierarchy.root.as_str())
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(position, plugin)| (plugin.winner.name, (position, plugin)))
        .collect();
    for row in &loaded {
        let mut decision = Decision::new(row, "not_loaded");
        if let Some(&(position, plugin)) = final_chain.get(row.name) {
            if let Some(disabled) = plugin.disabled.filter(|row| row.disabled == Some(true)) {
                decision.status = "disabled";
                decision.decided_by = Some(&disabled.record.source.path);
                decision.instance = decision.instance.or(plugin.instance);
            } else if row.record.id == plugin.winner.record.id {
                decision.status = "applies";
                decision.position = Some(position);
                decision.instance = plugin.instance;
                decision.sort = Some(plugin.sort);
            } else {
                decision.status = "overridden";
                decision.decided_by = Some(&plugin.winner.record.source.path);
            }
        }
        decisions.push(decision);
    }
    decisions
}

pub(crate) fn render_text(
    target: &str,
    method: &str,
    rows: &[Value],
    mode: &str,
    message: &str,
    limit: usize,
    hint: &str,
) -> String {
    if mode == "unresolved_target" {
        return message.to_owned();
    }
    let mut text = message.to_owned();
    if mode == "declarations" {
        let mut hooks = Vec::new();
        for row in rows.iter().filter(|row| row["declaredDisabled"] != true) {
            for hook in row["pluginMethodLocations"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let kind = field(hook, "pluginKind");
                let rank = match kind {
                    "before" => 0,
                    "around" => 1,
                    _ => 2,
                };
                hooks.push((
                    rank,
                    area_rank(field(row, "area")),
                    row["sortOrder"].as_i64().unwrap_or_default(),
                    field(row, "instance"),
                    field(hook, "method"),
                    row,
                    hook,
                ));
            }
        }
        hooks.sort_by(|a, b| (&a.0, &a.1, &a.2, &a.3, &a.4).cmp(&(&b.0, &b.1, &b.2, &b.3, &b.4)));
        hooks.dedup_by(|a, b| {
            a.0 == b.0
                && a.2 == b.2
                && a.3 == b.3
                && a.4 == b.4
                && a.5["target"] == b.5["target"]
                && a.5["area"] == b.5["area"]
                && a.6 == b.6
        });
        if hooks.is_empty() {
            let _ = write!(text, "\nNo plugins matched {target}::{method}().");
        } else {
            let _ = write!(
                text,
                "\nFound {} plugin method match(es) for {target}::{method}().",
                hooks.len()
            );
        }
        for (_, _, sort, instance, hook_name, row, hook) in hooks.iter().take(limit) {
            let _ = write!(
                text,
                "\n\n{} plugin\ntarget: {}::{method}()\npluginClass: {instance}\npluginMethod: {hook_name}()\nscope: {}\nsortOrder: {sort}\nfile: {}",
                field(hook, "pluginKind"),
                field(row, "target"),
                field(row, "area"),
                field(hook, "methodPath"),
            );
        }
        if hooks.len() > limit {
            let _ = write!(text, "\n\n{hint}");
        }
        return text;
    }

    let limit = 200;
    for row in rows.iter().take(limit) {
        text.push('\n');
        let keys = [
            "area",
            "decidedBy",
            "declaredDisabled",
            "file",
            "instance",
            "instanceFile",
            "method",
            "module",
            "name",
            "pluginMethods",
            "sortOrder",
            "status",
            "target",
        ];
        let fields = keys.into_iter().filter_map(|key| {
            let value = &row[if key == "file" { "path" } else { key }];
            (!value.is_null() || key == "module").then_some((key, value))
        });
        for (index, (key, value)) in fields.enumerate() {
            if index > 0 {
                text.push(' ');
            }
            let _ = write!(text, "{key}=");
            if let Some(methods) = value.as_array() {
                let names: Vec<_> = methods.iter().filter_map(Value::as_str).collect();
                let _ = write!(text, "[{}]", names.join(", "));
            } else if let Some(value) = value.as_str() {
                text.push_str(value);
            } else {
                let _ = write!(text, "{value}");
            }
        }
    }
    if rows.len() > limit {
        let _ = write!(text, "\nShowing {limit} of {} records.\n{hint}", rows.len());
    }
    text
}

fn field<'a>(row: &'a Value, name: &str) -> &'a str {
    row[name].as_str().unwrap_or_default()
}
