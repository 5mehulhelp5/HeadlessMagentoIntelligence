use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use anyhow::Result;
use serde::Serialize;

use crate::php::symbols::{Kind, Located};

type ReadSymbols<'a> = dyn Fn(&str) -> Result<Vec<Located>> + 'a;

pub(super) struct Symbols<'a> {
    read: &'a ReadSymbols<'a>,
    cached: BTreeMap<String, Rc<Vec<Located>>>,
}

impl<'a> Symbols<'a> {
    pub(super) fn new(read: &'a ReadSymbols<'a>) -> Self {
        Self {
            read,
            cached: BTreeMap::new(),
        }
    }

    fn lookup(&mut self, name: &str) -> Result<Rc<Vec<Located>>> {
        let key = name.to_ascii_lowercase();
        match self.cached.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => Ok(Rc::clone(entry.get())),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let declarations = Rc::new((self.read)(entry.key())?);
                Ok(Rc::clone(entry.insert(declarations)))
            }
        }
    }

    pub(super) fn hierarchy(&mut self, target: &str) -> Result<Hierarchy> {
        let mut hierarchy = Hierarchy::default();
        let mut active = BTreeSet::new();
        hierarchy.found = hierarchy.visit(self, target, None, &mut active)?;
        let key = target.to_ascii_lowercase();
        hierarchy.root = hierarchy
            .types
            .get(&key)
            .map(|node| node.name.clone())
            .unwrap_or_else(|| target.to_owned());
        Ok(hierarchy)
    }

    pub(super) fn hooks(&mut self, class: &str, method: &str) -> Result<Hooks> {
        let mut hooks = Hooks::default();
        let mut methods = BTreeMap::new();
        let mut active = BTreeSet::new();
        let found = self.collect_methods(class, None, &mut active, &mut hooks, &mut methods)?;
        if found {
            hooks.matches = Some(
                methods
                    .into_values()
                    .filter_map(|member| {
                        let kind = hook_kind(&member.name, method)?;
                        (member.public && !member.abstract_method).then_some(Hook {
                            method: member.name,
                            plugin_kind: kind,
                            method_path: member.path,
                            method_line: member.line,
                        })
                    })
                    .collect(),
            );
            if let Some(matches) = hooks.matches.as_mut() {
                matches.sort_by(|a, b| a.method.cmp(&b.method));
            }
        }
        Ok(hooks)
    }

    fn collect_methods(
        &mut self,
        name: &str,
        caller: Option<(&str, Kind)>,
        active: &mut BTreeSet<String>,
        hooks: &mut Hooks,
        methods: &mut BTreeMap<String, Member>,
    ) -> Result<bool> {
        let key = name.to_ascii_lowercase();
        hooks.work += 1;
        if hooks.work > 2048 || active.len() >= 64 || !active.insert(key.clone()) {
            hooks
                .incomplete
                .extend(caller.map(|(path, _)| path.to_owned()));
            return Ok(false);
        }
        let symbols = self.lookup(name)?;
        let mut symbols = symbols
            .iter()
            .filter(|item| item.symbol.kind == caller.map_or(Kind::Class, |(_, kind)| kind));
        let found = if let Some(item) = symbols.next() {
            if item.symbol.conditional || symbols.next().is_some() {
                hooks.incomplete.insert(item.path.clone());
            }
            if let Some(base) = &item.symbol.base {
                self.collect_methods(
                    base,
                    Some((&item.path, Kind::Class)),
                    active,
                    hooks,
                    methods,
                )?;
            }
            let mut trait_methods = BTreeMap::new();
            for usage in &item.symbol.traits {
                if usage.adapted {
                    hooks.incomplete.insert(item.path.clone());
                    continue;
                }
                for name in &usage.names {
                    let mut declarations = BTreeMap::new();
                    self.collect_methods(
                        name,
                        Some((&item.path, Kind::Trait)),
                        active,
                        hooks,
                        &mut declarations,
                    )?;
                    for (key, member) in declarations {
                        use std::collections::btree_map::Entry;
                        match trait_methods.entry(key) {
                            Entry::Vacant(slot) => {
                                slot.insert(member);
                            }
                            Entry::Occupied(mut slot) if !member.abstract_method => {
                                if !slot.get().abstract_method {
                                    hooks.incomplete.insert(item.path.clone());
                                }
                                slot.insert(member);
                            }
                            Entry::Occupied(_) => {}
                        }
                    }
                }
            }
            for (key, member) in trait_methods {
                if member.abstract_method {
                    // A trait requirement preserves a concrete implementation from the parent.
                    methods.entry(key).or_insert(member);
                } else {
                    methods.insert(key, member);
                }
            }
            for method in &item.symbol.methods {
                methods.insert(
                    method.name.to_ascii_lowercase(),
                    Member {
                        name: method.name.clone(),
                        path: item.path.clone(),
                        line: method.line,
                        public: method.public,
                        abstract_method: method.abstract_method,
                    },
                );
            }
            true
        } else {
            hooks
                .incomplete
                .extend(caller.map(|(path, _)| path.to_owned()));
            hooks.missing = true;
            false
        };
        active.remove(&key);
        Ok(found)
    }
}

struct Member {
    name: String,
    path: String,
    line: usize,
    public: bool,
    abstract_method: bool,
}

#[derive(Default)]
pub(super) struct Hooks {
    pub matches: Option<Vec<Hook>>,
    pub incomplete: BTreeSet<String>,
    pub missing: bool,
    work: usize,
}

#[derive(Serialize, PartialEq, Eq, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct Hook {
    pub method: String,
    pub plugin_kind: &'static str,
    pub method_path: String,
    pub method_line: usize,
}

fn hook_kind(candidate: &str, method: &str) -> Option<&'static str> {
    // Match the exact hook names used by the inspection contract.
    let mut chars = method.chars();
    let first = chars.next()?;
    let suffix: String = first.to_uppercase().chain(chars).collect();
    ["before", "around", "after"].into_iter().find(|kind| {
        candidate
            .strip_prefix(kind)
            .is_some_and(|name| name == suffix)
    })
}

#[derive(Default)]
pub(super) struct Hierarchy {
    pub types: BTreeMap<String, Type>,
    pub order: Vec<String>,
    pub root: String,
    pub found: bool,
    pub incomplete: BTreeSet<String>,
    pub missing: bool,
}

pub(super) struct Type {
    pub name: String,
    // These are runtime relations. Standalone interfaces have no parent relations.
    pub parents: Vec<String>,
    interfaces: Vec<String>,
}

impl Hierarchy {
    fn visit(
        &mut self,
        symbols: &mut Symbols<'_>,
        name: &str,
        caller: Option<&str>,
        active: &mut BTreeSet<String>,
    ) -> Result<bool> {
        let key = name.to_ascii_lowercase();
        if active.len() >= 64 || self.types.len() >= 1024 || active.contains(&key) {
            self.incomplete.extend(caller.map(str::to_owned));
            return Ok(false);
        }
        if self.types.contains_key(&key) {
            return Ok(true);
        }
        active.insert(key.clone());
        let candidates = symbols.lookup(name)?;
        let mut candidates = candidates
            .iter()
            .filter(|item| item.symbol.kind != Kind::Trait);
        let mut ty = Type {
            name: name.to_owned(),
            parents: Vec::new(),
            interfaces: Vec::new(),
        };
        let found = if let Some(item) = candidates.next() {
            if item.symbol.conditional || candidates.next().is_some() {
                self.incomplete.insert(item.path.clone());
            }
            let symbol = &item.symbol;
            ty.name = symbol.name.clone();
            let base_key = symbol.base.as_ref().map(|base| base.to_ascii_lowercase());
            if let Some(base) = &symbol.base {
                self.visit(symbols, base, Some(&item.path), active)?;
            }
            let mut direct = Vec::new();
            let mut inherited = Vec::new();
            for interface in &symbol.interfaces {
                self.visit(symbols, interface, Some(&item.path), active)?;
                if let Some(interface) = self.types.get(&interface.to_ascii_lowercase()) {
                    direct.push(interface.name.clone());
                    // PHP appends each direct interface's inherited interfaces in reverse.
                    inherited.extend(interface.interfaces.iter().rev().cloned());
                }
            }
            let base = base_key.as_ref().and_then(|base| self.types.get(base));
            let base_interfaces = base
                .map(|base| base.interfaces.as_slice())
                .unwrap_or_default();
            let mut seen: BTreeSet<_> = base_interfaces.iter().cloned().collect();
            let introduced: Vec<_> = direct
                .into_iter()
                .chain(inherited)
                .filter(|interface| seen.insert(interface.clone()))
                .collect();
            ty.interfaces.extend_from_slice(base_interfaces);
            ty.interfaces.extend_from_slice(&introduced);
            if symbol.kind == Kind::Class {
                ty.parents.extend(base.map(|base| base.name.clone()));
                ty.parents.extend(introduced);
            }
            true
        } else {
            self.missing = true;
            self.incomplete.extend(caller.map(str::to_owned));
            false
        };
        self.order.push(ty.name.clone());
        self.types.insert(key.clone(), ty);
        active.remove(&key);
        Ok(found)
    }

    pub fn runtime_subjects(&self) -> BTreeSet<&str> {
        let mut subjects = BTreeSet::new();
        let mut pending = vec![self.root.as_str()];
        while let Some(subject) = pending.pop() {
            if subjects.insert(subject)
                && let Some(ty) = self.types.get(&subject.to_ascii_lowercase())
            {
                pending.extend(ty.parents.iter().map(String::as_str));
            }
        }
        subjects
    }
}
