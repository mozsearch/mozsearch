use std::collections::BTreeMap;
use std::path::Path;

use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use ustr::{Ustr, UstrMap, ustr};

use crate::abstract_server::Result;
use crate::utils::OverflowingVec;

use super::analysis::{AnalysisStructured, BindingSlotKind, BindingSlotLang, PathSearchResult};
use super::bisectable_mmap::BisectableMmap;
use super::config::TreeConfigPaths;
use super::crossref::CrossrefData;
use super::recency::{Recency, RecencyFrom};

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Jumps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idl: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glean: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "def")]
    pub definition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "decl")]
    pub declaration: Option<String>,
    /// The symbol's documentation, if it has one doc-def.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

impl Jumps {
    fn is_empty(&self) -> bool {
        matches!(
            self,
            Jumps {
                idl: None,
                glean: None,
                definition: None,
                declaration: None,
                doc: None,
            }
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JumprefData {
    pub sym: Ustr,
    pub pretty: Ustr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<AnalysisStructured>,
    #[serde(default, skip_serializing_if = "Jumps::is_empty")]
    pub jumps: Jumps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idl_syms: Option<Vec<Ustr>>,
    /// Candidate scip-typescript symbols if this is a js-analyze symbol
    #[serde(default, skip_serializing_if = "OverflowingVec::is_empty")]
    pub ts_syms: OverflowingVec<10, Ustr>,
    /// See `CrossrefData::recency`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recency: Option<Recency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recency_from: Option<RecencyFrom>,
    /// The tree whose data this is, if it's another tree's, whose files the
    /// jumps are to (see `TreeJumprefs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<Ustr>,
    /// A UI element's (a `UI_` symbol's) uses in tests' files, ex: tests'
    /// clicks of it (see ui_tests.toml), if it has any, so that the context
    /// menu offers "Tests clicking #id" only with results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_uses: Option<u32>,
    /// How many fields' types mention this type, if any (crossref's
    /// `field-type-uses`), so that the context menu offers "Fields of type
    /// Foo" only with results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_type_uses: Option<u32>,
    /// How many functions (or specs' algorithms) have a parameter whose type
    /// mentions this type, if any (crossref's `param-type-uses`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param_type_uses: Option<u32>,
    /// How many namespace-scope variables' types mention this type, if any
    /// (crossref's `var-type-uses`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub var_type_uses: Option<u32>,
    /// How many functions' return types mention this type, if any
    /// (crossref's `return-type-uses`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_type_uses: Option<u32>,
}

/// A tree's jumpref, with its linked trees' (see
/// `TreeConfigPaths::linked_trees`), whose data a symbol with one of their
/// prefixes gets instead, if they have it and the tree's own has no jumps (ex:
/// a web spec's definition, for a Gecko comment's citation of it, but not
/// for the spec's own tree, whose linked tree only has citations).
#[derive(Clone, Debug, Default)]
pub struct TreeJumprefs {
    pub own: Option<BisectableMmap<JumprefData>>,
    /// (prefix, tree, its jumpref)
    pub linked: Vec<(String, Ustr, BisectableMmap<JumprefData>)>,
    /// A try push's jumprefs for the symbols it changes (see
    /// `try_delta::TryDelta`), which replace the tree's own.
    pub delta: Option<BisectableMmap<JumprefData>>,
}

impl TreeJumprefs {
    /// The jumpref of the tree with `paths`, and of its linked trees, by
    /// their index paths, if they have them.
    pub fn open(paths: &TreeConfigPaths, tree_index_paths: &BTreeMap<String, String>) -> Self {
        // (A tree which isn't indexed (yet), ex: the tree itself, for
        // crossref, has no data.)
        let open = |index_path: &str| {
            let (inline, extra) = (
                format!("{}/jumpref", index_path),
                format!("{}/jumpref-extra", index_path),
            );
            if !Path::new(&inline).exists() || !Path::new(&extra).exists() {
                return None;
            }
            BisectableMmap::new(&inline, &extra)
        };
        let linked = paths
            .linked_trees
            .iter()
            .filter_map(|(prefix, tree)| {
                let index_path = tree_index_paths.get(tree)?;
                Some((prefix.clone(), ustr(tree), open(index_path)?))
            })
            .collect();
        TreeJumprefs {
            own: open(&paths.index_path),
            linked,
            delta: None,
        }
    }

    /// Add to the tree's data of a symbol the implementations in its linked
    /// trees (their metas' `impls`, see crossref's
    /// `add_spec_implementations`), with their trees, ex: to wubspecs' File
    /// System Standard's `getFile()`, firefox-disco's
    /// `mozilla::dom::FileSystemFileHandle::GetFile`.
    fn add_linked_impls(&self, sym: &str, data: &mut JumprefData) {
        let Some(meta) = data.meta.as_mut() else {
            return;
        };
        for (prefix, tree, jumpref) in &self.linked {
            if !sym.starts_with(prefix.as_str()) {
                continue;
            }
            let Ok(Some(linked)) = jumpref.lookup(sym) else {
                continue;
            };
            let Some(serde_json::Value::Array(impls)) = linked
                .meta
                .and_then(|mut linked| linked.extra.remove("impls"))
            else {
                continue;
            };
            let own = meta
                .extra
                .entry("impls")
                .or_insert_with(|| serde_json::Value::Array(vec![]));
            if let serde_json::Value::Array(own) = own {
                own.extend(impls.into_iter().map(|mut imp| {
                    imp["tree"] = serde_json::json!(tree.as_str());
                    imp
                }));
            }
        }
    }

    /// The data of the linked tree for the symbol's prefix, if it has it.
    pub fn lookup_linked(&self, sym: &str) -> Option<JumprefData> {
        self.linked.iter().find_map(|(prefix, tree, jumpref)| {
            if !sym.starts_with(prefix.as_str()) {
                return None;
            }
            let mut data = jumpref.lookup(sym).ok().flatten()?;
            data.tree = Some(*tree);
            Some(data)
        })
    }

    pub fn lookup(&self, sym: &str) -> Result<Option<JumprefData>> {
        let delta = match &self.delta {
            Some(delta) => delta.lookup(sym)?,
            None => None,
        };
        let mut own = match (delta, &self.own) {
            (Some(delta), _) => Some(delta),
            (None, Some(own)) => own.lookup(sym)?,
            (None, None) => None,
        };
        if let Some(data) = own.as_mut().filter(|data| !data.jumps.is_empty()) {
            self.add_linked_impls(sym, data);
            return Ok(own);
        }
        for (prefix, tree, jumpref) in &self.linked {
            if sym.starts_with(prefix.as_str())
                && let Ok(Some(mut data)) = jumpref.lookup(sym)
                && !data.jumps.is_empty()
            {
                data.tree = Some(*tree);
                return Ok(Some(data));
            }
        }
        Ok(own)
    }
}

/// Where a page's jumprefs come from (see `format::format_code`): a tree's
/// (see `TreeJumprefs`), or ones looked up ahead of time (ex: over a remote
/// tree's server; see `PrefetchedJumprefs`).
pub trait JumprefSource {
    fn lookup(&self, sym: &str) -> Result<Option<JumprefData>>;

    /// Add the data of `sym` to a SYM_INFO (see `format::format_code`), if it
    /// has it, with the data of the extra symbols the context menu uses for
    /// it (see `determine_desired_extra_syms_from_jumpref`), tracking the
    /// traversals made for them in `traversed`.
    fn add_sym_info(
        &self,
        sym: Ustr,
        sym_info: &mut BTreeMap<Ustr, Option<JumprefData>>,
        traversed: &mut UstrMap<JumprefTraversals>,
    ) {
        let Ok(jumpref) = self.lookup(&sym) else {
            return;
        };
        // See if there are any binding slot symbols that we should also
        // include.  This allows us to do things like, when presenting a
        // context menu for a synthetic XPIDL symbol, we can also provide an
        // option to go directly to the C++ binding definition.
        let mut extra_syms = determine_desired_extra_syms_from_jumpref(jumpref.as_ref());
        traversed
            .entry(sym)
            .and_modify(|t| *t |= JumprefTraversals::NormalExtra)
            .or_insert(JumprefTraversals::NormalExtra);
        while let Some((extra_sym, next_step)) = extra_syms.pop() {
            // No need to lookup and add what we already know if there is no
            // next step.  But if there is a next step, we potentially need to
            // look-up a third symbol which may not already have been loaded.)
            if let Some(extra_traversed) = traversed.get_mut(&extra_sym) {
                // The jumpref should already be in sym_info, it's just a
                // question if we need to run an extra traversal for it.
                if extra_traversed.contains(next_step) {
                    continue;
                }
                *extra_traversed |= next_step;
                if let Some(extra_jumpref) = sym_info.get(&extra_sym) {
                    extra_syms.extend(extra_syms_next_step_lookups(
                        extra_jumpref.as_ref(),
                        next_step,
                    ));
                }
            } else if let Ok(extra_jumpref) = self.lookup(&extra_sym) {
                // If there is a next step, process the info for what to
                // contribute to extra_syms before we consume the value by
                // storing it.
                if !next_step.is_empty() {
                    extra_syms.extend(extra_syms_next_step_lookups(
                        extra_jumpref.as_ref(),
                        next_step,
                    ));
                }
                traversed.insert(extra_sym, next_step);
                sym_info.insert(extra_sym, extra_jumpref);
            }
        }
        sym_info.insert(sym, jumpref);
    }
}

impl JumprefSource for TreeJumprefs {
    fn lookup(&self, sym: &str) -> Result<Option<JumprefData>> {
        TreeJumprefs::lookup(self, sym)
    }
}

/// Jumprefs looked up ahead of time, by symbol (`None` for symbols without
/// any), ex: a remote tree's for a page's symbols (see
/// `abstract_server::sym_info`).
#[derive(Default)]
pub struct PrefetchedJumprefs(pub BTreeMap<Ustr, Option<JumprefData>>);

impl JumprefSource for PrefetchedJumprefs {
    fn lookup(&self, sym: &str) -> Result<Option<JumprefData>> {
        Ok(self.0.get(&ustr(sym)).cloned().flatten())
    }
}

/// Transform a crossref data that will be written into crossref into the
/// digested representation we emit into the SYM_INFO structure for source
/// listings and diagrams.  This method also takes some fallback information for
/// population of the representation if the value lacks a "meta" key.
/// (Currently "meta" key contents only come from structured analysis records,
/// but this may change in the future.)
pub fn convert_crossref_value_to_sym_info_rep(
    cross_val: Option<CrossrefData>,
    sym: &Ustr,
    fallback_pretty: Option<Ustr>,
) -> JumprefData {
    let Some(cross_val) = cross_val else {
        return JumprefData {
            sym: *sym,
            pretty: fallback_pretty.unwrap_or(*sym),
            jumps: Jumps {
                idl: None,
                glean: None,
                definition: None,
                declaration: None,
                doc: None,
            },
            meta: None,
            idl_syms: None,
            ts_syms: Default::default(),
            recency: None,
            recency_from: None,
            tree: None,
            test_uses: None,
            field_type_uses: None,
            param_type_uses: None,
            var_type_uses: None,
            return_type_uses: None,
        };
    };

    // Turns a list of path results into a single result
    let jumpify = |path_hits: &Option<Vec<PathSearchResult>>| match path_hits.as_deref() {
        Some([path_hit]) => match &path_hit.lines[..] {
            [line_hit] => Some(format!("{}#{}", path_hit.path, line_hit.lineno)),
            _ => None,
        },
        _ => None,
    };

    let jumps = Jumps {
        idl: jumpify(&cross_val.idl),
        glean: jumpify(&cross_val.glean),
        definition: jumpify(&cross_val.definitions),
        declaration: jumpify(&cross_val.declarations),
        doc: jumpify(&cross_val.doc_defs),
    };

    let pretty = cross_val
        .meta
        .as_ref()
        .map(|meta| meta.pretty)
        .or(fallback_pretty)
        .unwrap_or(*sym);

    // (The jumps are to a linked tree's files if the definitions are its,
    // ex: a web spec's, for a Gecko comment citing it; see
    // `CrossrefData::add_linked`.)
    let tree = [
        &cross_val.definitions,
        &cross_val.declarations,
        &cross_val.idl,
        &cross_val.glean,
        &cross_val.doc_defs,
    ]
    .into_iter()
    .find_map(|hits| hits.as_ref()?.first().map(|hit| hit.tree))
    .flatten();

    let test_uses = match sym.starts_with("UI_") {
        true => cross_val
            .uses
            .iter()
            .flatten()
            .filter(|hit| hit.path_kind == "test")
            .map(|hit| hit.lines.len() as u32)
            .sum::<u32>(),
        false => 0,
    };

    // (How many fields and functions use a type, past the lists' caps too.)
    let count = |uses: &Option<Vec<Ustr>>, total: Option<usize>| {
        total
            .or(uses.as_ref().map(Vec::len))
            .filter(|n| *n > 0)
            .map(|n| n as u32)
    };
    let field_type_uses = count(&cross_val.field_type_uses, cross_val.field_type_uses_total);
    let param_type_uses = count(&cross_val.param_type_uses, cross_val.param_type_uses_total);
    let var_type_uses = count(&cross_val.var_type_uses, cross_val.var_type_uses_total);
    let return_type_uses = count(
        &cross_val.return_type_uses,
        cross_val.return_type_uses_total,
    );

    JumprefData {
        sym: *sym,
        pretty,
        jumps,
        meta: cross_val.meta,
        idl_syms: cross_val.idl_syms,
        ts_syms: cross_val.ts_syms.into(),
        recency: cross_val.recency,
        recency_from: cross_val.recency_from,
        tree,
        test_uses: (test_uses > 0).then_some(test_uses),
        field_type_uses,
        param_type_uses,
        var_type_uses,
        return_type_uses,
    }
}

bitflags! {
    #[derive(Clone, Copy)]
    /// Bitflag that allows us to express what additional traversals we want of
    /// a jumpref symbol as returned by
    /// `determine_desired_extra_syms_from_jumpref`.  And when populating such
    /// a map, the bitflags let us track what traversals we have already
    /// performed for a symbol.
    pub struct JumprefTraversals: u32 {
        /// We called `determine_desired_extra_syms_from_jumpref` and processed
        /// the results.
        const NormalExtra  = 0b00000001;
        /// We want to traverse any "recv" binding slots.
        const Receive      = 0b00000010;
        /// We want to traverse any overriddenBy values.
        const OverriddenBy = 0b00000100;
        /// We want to traverse any "spec" binding slots (the web spec
        /// definitions which a slot owner, ex: a WebIDL method, reflects).
        const SpecSlots    = 0b00001000;
    }
}

/// Helper that processes a jumpref-formatted Value in order to extract any
/// binding slot symbols that should also be looked up.
pub fn determine_desired_extra_syms_from_jumpref(
    jumpref: Option<&JumprefData>,
) -> Vec<(Ustr, JumprefTraversals)> {
    let Some(jumpref) = jumpref else {
        return Default::default();
    };

    let mut extra_syms = vec![];
    if let Some(idl_syms) = &jumpref.idl_syms {
        for sym in idl_syms {
            extra_syms.push((*sym, JumprefTraversals::NormalExtra));
        }
    }
    extra_syms.extend(
        jumpref
            .ts_syms
            .into_iter()
            .copied()
            .map(|sym| (sym, JumprefTraversals::NormalExtra)),
    );
    if let Some(owner) = jumpref
        .meta
        .as_ref()
        .and_then(|meta| meta.slot_owner.as_ref())
    {
        let next_step = match owner.props.slot_kind {
            BindingSlotKind::Send => JumprefTraversals::Receive,
            _ => JumprefTraversals::empty(),
        };
        // (And its spec definitions, ex: for a WebIDL method's C++
        // implementation, the web spec's method; see context-menu.js's
        // "Go to spec definition of ...".)
        extra_syms.push((owner.sym, next_step | JumprefTraversals::SpecSlots));
    }
    // (Events can have many senders and receivers, which the context menu
    // only links to if they're few; see `MAX_EVENT_SLOT_LINKS` in
    // context-menu.js.)
    const MAX_EVENT_SLOT_LINKS: usize = 10;
    if let Some(slots) = jumpref
        .meta
        .as_ref()
        .filter(|meta| meta.kind != "event" || meta.binding_slots.len() <= MAX_EVENT_SLOT_LINKS)
        .map(|meta| &meta.binding_slots)
    {
        for slot in slots {
            let next_step = match (slot.props.slot_kind, slot.props.slot_lang) {
                // For IDL symbols in an .idl file, this implies XPIDL (we could check more
                // thoroughly) and the binding slot will reference the pure virtual decl that
                // we upgrade to a def.  That's not useful, so we also want to traverse its
                // overridenBy edges so we can provide go to the actual impl definition.
                (BindingSlotKind::Method, BindingSlotLang::Cpp) => JumprefTraversals::OverriddenBy,
                _ => JumprefTraversals::empty(),
            };
            extra_syms.push((slot.sym, next_step));
        }
    }
    if let Some(overridden) = jumpref.meta.as_ref().map(|meta| &meta.overridden_by_syms) {
        // Keep in sync with overrideJumpifyHelper in context-menu.js
        const MAX_OVERRIDEN_BY_LINKS: usize = 10;

        for over_info in overridden.into_iter().take(MAX_OVERRIDEN_BY_LINKS) {
            // The override is all we need.
            extra_syms.push((*over_info, JumprefTraversals::empty()));
        }
    }
    extra_syms
}

/// Given a jumpref with a next step, return any additional symbols that should
/// be looked up.  Currently, we do not allow additional next steps to be
/// requested because normally we only need the level of indirection of traversing
/// to the binding slot owner and then via one of its binding slots, for example
/// to get from the IPC send method to the IPC receive method.
pub fn extra_syms_next_step_lookups(
    jumpref: Option<&JumprefData>,
    next_step: JumprefTraversals,
) -> Vec<(Ustr, JumprefTraversals)> {
    let Some(jumpref) = jumpref else {
        return Default::default();
    };

    let mut extra_syms = vec![];
    if next_step.contains(JumprefTraversals::Receive)
        && let Some(slots) = jumpref.meta.as_ref().map(|meta| &meta.binding_slots)
    {
        for slot in slots {
            if slot.props.slot_kind == BindingSlotKind::Recv {
                extra_syms.push((slot.sym, JumprefTraversals::empty()));
            }
        }
    }
    if next_step.contains(JumprefTraversals::SpecSlots)
        && let Some(slots) = jumpref.meta.as_ref().map(|meta| &meta.binding_slots)
    {
        for slot in slots {
            if slot.props.slot_lang == BindingSlotLang::Spec {
                extra_syms.push((slot.sym, JumprefTraversals::empty()));
            }
        }
    }
    if next_step.contains(JumprefTraversals::OverriddenBy) {
        // this is copied from the same logic in determine_desired_extra_syms_from_jumpref.
        if let Some(overridden) = jumpref.meta.as_ref().map(|meta| &meta.overridden_by_syms)
            && overridden.len() <= 2
        {
            for over_info in overridden {
                // The override is all we need.
                extra_syms.push((*over_info, JumprefTraversals::empty()));
            }
        }
    }

    extra_syms
}
