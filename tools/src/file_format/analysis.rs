use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;
#[cfg(not(target_arch = "wasm32"))]
use std::fs;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
use std::hash::Hash;
#[cfg(not(target_arch = "wasm32"))]
use std::io::BufRead;
#[cfg(not(target_arch = "wasm32"))]
use std::io::BufReader;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Read;
use std::marker::PhantomData;
use std::ops::Deref;

use itertools::Itertools;
use strum::EnumString;

#[cfg(not(target_arch = "wasm32"))]
use flate2::read::GzDecoder;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
#[cfg(not(target_arch = "wasm32"))]
use serde_json::from_str;
use serde_json::{Map, Value, from_value};
use serde_repr::*;

#[cfg(not(target_arch = "wasm32"))]
use ustr::{Ustr, UstrMap, ustr};
#[cfg(target_arch = "wasm32")]
type Ustr = String;

use super::ontology_pointer_kind::OntologyPointerKind;

#[cfg(not(target_arch = "wasm32"))]
use super::analysis_manglings::make_file_sym_from_path;

#[derive(Copy, Clone, Default, Eq, PartialEq, PartialOrd, Ord, Debug)]
pub struct Location {
    /// 1-base lined-number.
    pub lineno: u32,
    /// 0-based start column, inclusive.
    pub col_start: u32,
    /// 0-based end column, inclusive.
    pub col_end: u32,
}

impl Location {
    pub fn is_file_target(&self) -> bool {
        self.lineno == 1 && self.col_start == 0 && self.col_end == 0
    }
}

#[derive(Clone, Default, Eq, PartialEq, PartialOrd, Ord, Debug)]
pub struct LineRange {
    /// 1-based starting line-number
    pub start_lineno: u32,
    /// 1-based ending line number.
    pub end_lineno: u32,
}

impl LineRange {
    pub fn is_empty(&self) -> bool {
        (self.start_lineno == 0 && self.end_lineno == 0)
            || (self.start_lineno == u32::MAX && self.end_lineno == u32::MAX)
    }
}

#[derive(Clone, Default, Eq, PartialEq, PartialOrd, Ord, Debug)]
pub struct SourceRange {
    /// 1-based starting line number, inclusive.
    pub start_lineno: u32,
    /// 0-based starting column number, inclusive.
    pub start_col: u32,
    /// 1-based ending line number, inclusive.
    pub end_lineno: u32,
    /// 0-based ending column number, inclusive.
    pub end_col: u32,
}

impl SourceRange {
    pub fn is_empty(&self) -> bool {
        // we allow both 0 and u32::MAX as sentinel values.
        self.start_lineno == 0 || self.start_lineno == u32::MAX
    }
}

impl SourceRange {
    /// Union the other SourceRange into this SourceRange.
    pub fn union(&mut self, other: SourceRange) {
        // A start_lineno of 0 represents an empty/omitted range.  The range is best effort and
        // so one range might be empty and the other not.
        if other.start_lineno == 0 {
            // Nothing to do if the other range is empty.
            return;
        }
        if self.start_lineno == 0 {
            // Clobber this range with the other range if we were empty.
            self.start_lineno = other.start_lineno;
            self.start_col = other.start_col;
            self.end_lineno = other.end_lineno;
            self.end_col = other.end_col;
            return;
        }

        if other.start_lineno < self.start_lineno {
            self.start_lineno = other.start_lineno;
            self.start_col = other.start_col;
        } else if other.start_lineno == self.start_lineno && other.start_col < self.start_col {
            self.start_col = other.start_col;
        }

        if other.end_lineno > self.end_lineno {
            self.end_lineno = other.end_lineno;
            self.end_col = other.end_col;
        } else if other.end_lineno == self.end_lineno && other.end_col > self.end_col {
            self.end_col = other.end_col;
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WithLocation<T> {
    pub loc: Location,
    #[serde(flatten)]
    pub data: T,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnalysisKind {
    Use,
    Def,
    Assign,
    Decl,
    Forward,
    Idl,
    // Partial interface/namespace in IDL.
    Idlp,
    Glean,
    Alias,
    /// Something that's definitely documentation of the symbol (ex: a
    /// documentation label's target, or an `[SMDOC]` comment block), as
    /// opposed to a comment on a definition, which is part of the definition.
    #[serde(rename = "doc-def")]
    DocDef,
    /// Something that definitely refers to the symbol's documentation or to
    /// the symbol from documentation (ex: a Sphinx `{ref}`, or a spec URL in a
    /// comment), as opposed to a mention.
    #[serde(rename = "doc-use")]
    DocUse,
}

#[cfg(not(target_arch = "wasm32"))]
impl AnalysisKind {
    pub fn to_ustr(&self) -> Ustr {
        // We could obviously precompute/LAZY_STATIC these
        match self {
            AnalysisKind::Use => ustr("use"),
            AnalysisKind::Def => ustr("def"),
            AnalysisKind::Assign => ustr("assign"),
            AnalysisKind::Decl => ustr("decl"),
            AnalysisKind::Forward => ustr("forward"),
            AnalysisKind::Idl => ustr("idl"),
            AnalysisKind::Idlp => ustr("idlp"),
            AnalysisKind::Glean => ustr("glean"),
            AnalysisKind::Alias => ustr("alias"),
            AnalysisKind::DocDef => ustr("doc-def"),
            AnalysisKind::DocUse => ustr("doc-use"),
        }
    }
}

/// This is intended to help model the self-describing nature of analysis
/// records where we have `"target": 1` at the start of the field.  A normal
/// single-value enum should take up no space... hopefully that's the case for
/// this too despite the involvement of `serde_repr` to encode the value as an
/// int.
#[derive(Debug, PartialEq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum TargetTag {
    Target = 1,
}

/// We use this trait instead of From<&str> to avoid explicit lifetime.
pub trait FromStr {
    fn from(s: &str) -> Self;
}

#[cfg(not(target_arch = "wasm32"))]
impl FromStr for Ustr {
    fn from(s: &str) -> Self {
        ustr(s)
    }
}

impl FromStr for String {
    fn from(s: &str) -> Self {
        s.to_string()
    }
}

fn string_or_ustr_is_empty<StrT>(s: &StrT) -> bool
where
    StrT: Deref<Target = str>,
{
    s.is_empty()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AnalysisTarget<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    pub target: TargetTag,
    pub kind: AnalysisKind,
    #[serde(default)]
    pub pretty: StrT,
    #[serde(default)]
    pub sym: StrT,
    #[serde(default, skip_serializing_if = "string_or_ustr_is_empty")]
    pub context: StrT,
    #[serde(default, skip_serializing_if = "string_or_ustr_is_empty")]
    pub contextsym: StrT,
    #[serde(
        rename = "peekRange",
        default,
        skip_serializing_if = "LineRange::is_empty"
    )]
    pub peek_range: LineRange,
    #[serde(rename = "argRanges", default, skip_serializing_if = "Vec::is_empty")]
    pub arg_ranges: Vec<SourceRange>,
    /// For a use, the binding slot of its symbol which its context fills
    /// (ex: an observer topic's `send` slot, for a function notifying
    /// observers of the topic), which crossref adds to its symbol's
    /// structured record (without making the symbol its context's slot owner,
    /// since a context can fill slots of many symbols; see `Event`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<BindingSlotKind>,
    /// Where it is in its context, beyond the context symbol: for data, the
    /// keys from its context's entry to its own (ex: `["fetches",
    /// "toolchain"]` for a toolchain a task fetches), which aren't symbols
    /// (see semantic_analyzer's data scopes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ctxtra: Vec<StrT>,
    /// Its other contexts' symbols, for code that's several contexts' (ex: an
    /// IPDL union's variants' `case`s' shared statements, `case A: case B:
    /// f();`; see semantic_analyzer's `ClaimRegion`), which are its symbol's
    /// callers as its `contextsym` is.
    #[serde(
        rename = "alsocontextsyms",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub also_contextsyms: Vec<StrT>,
    /// For a definition, that its symbol has no name of its own: its
    /// pretty's last part is another symbol's name (ex: an IPDL union's
    /// variant's, its type's, whose name there is a use of the type; see
    /// ipdl-analyze), so it's an identifier only with its parent's (ex:
    /// "ServiceWorkerOpArgs::ServiceWorkerPushEventOpArgs", not
    /// "ServiceWorkerPushEventOpArgs", the type's), as C++ locals are (see
    /// crossref's identifiers).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nameless: bool,
}

/// See TargetTag for more info
#[derive(Clone, Debug, Eq, PartialEq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum StructuredTag {
    Structured = 1,
}

// Field-layout-only variant of AnalysisStructured for base classes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredLayoutOnlyInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    #[serde(default)]
    pub pretty: StrT,
    #[serde(rename = "sizeBytes")]
    pub size_bytes: Option<u32>,
    #[serde(rename = "alignmentBytes")]
    pub alignment_bytes: Option<u32>,
    #[serde(rename = "ownVFPtrBytes")]
    pub own_vf_ptr_bytes: Option<u32>,
    #[serde(default)]
    pub supers: Vec<StructuredSuperInfo<StrT>>,
    #[serde(default)]
    pub fields: Vec<StructuredFieldInfo<StrT>>,
}

/// A symbol's documentation on another site (see `AnalysisStructured::docs`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocLink<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    /// The site, ex: "mdn".
    pub site: StrT,
    pub url: StrT,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredSuperInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    #[serde(default)]
    pub sym: StrT,
    #[serde(rename = "offsetBytes", default)]
    pub offset_bytes: Option<u32>,
    #[serde(default)]
    pub props: Vec<StrT>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<StructuredLayoutOnlyInfo<StrT>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredArgInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    pub name: StrT,
    #[serde(rename = "type", default)]
    pub type_pretty: StrT,
    #[serde(rename = "typesym", default)]
    pub type_sym: StrT,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredMethodInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    #[serde(default)]
    pub pretty: StrT,
    #[serde(default)]
    pub sym: StrT,
    #[serde(default)]
    pub props: Vec<StrT>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub labels: BTreeSet<StrT>,
    #[serde(default)]
    pub args: Vec<StructuredArgInfo<StrT>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct StructuredBitPositionInfo {
    pub begin: u32,
    pub width: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredOverrideInfo<StrT = Ustr> {
    #[serde(default)]
    pub sym: StrT,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredFieldInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    /// The field definition's location in "PATH#line-line" or "PATH#line" format.
    ///
    /// If this field is defined in single line, "PATH#line" format is used,
    /// otherwise "PATH#line-line" format is used with first line and last line.
    ///
    /// If this field is defined in the same file as struct itself,
    /// PATH part is omitted.
    /// Otherwise PATH is the full path inside the repository.
    ///
    /// TODO: Use relative path from struct's file to reduce the size.
    #[serde(rename = "lineRange", default)]
    pub line_range: StrT,
    #[serde(default)]
    pub pretty: StrT,
    #[serde(default)]
    pub sym: StrT,
    #[serde(rename = "type", default)]
    pub type_pretty: StrT,
    #[serde(rename = "typesym", default)]
    pub type_sym: StrT,
    #[serde(rename = "offsetBytes", default)]
    pub offset_bytes: Option<u32>,
    #[serde(rename = "bitPositions")]
    pub bit_positions: Option<StructuredBitPositionInfo>,
    #[serde(rename = "sizeBytes")]
    pub size_bytes: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub labels: BTreeSet<StrT>,
    #[serde(default, rename = "pointerInfo", skip_serializing_if = "Vec::is_empty")]
    pub pointer_info: Vec<StructuredPointerInfo<StrT>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredPointerInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    pub kind: OntologyPointerKind,
    pub sym: StrT,
}

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize, EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum BindingSlotKind {
    /// A class that directly implements or will be subclassed.
    Class,
    /// An XPCOM interface name as reflected into language bindings.
    InterfaceName,
    /// Callable.
    Method,
    /// A attribute/property that has JS XPIDL or WebIDL semantics where we only
    /// have a single symbol name but it could correspond to a property or any
    /// combination of a getter/setter.
    Attribute,
    /// An enum/const which is expected to be a value somehow.
    Const,
    /// An attribute for which we have a distinct symbol for a getter.
    Getter,
    /// An attribute for which we have a distinct symbol for a setter.
    Setter,
    /// An RPC/IPC send method which will have a corresponding Recv counterpart.
    Send,
    /// An RPC/IPC receive method which will have a corresponding Send
    /// counterpart.
    Recv,
    /// A use of an event's value between its sends, which make it, and its
    /// receives, which end it (ex: a blob URL's, as an image's `src`, between
    /// `URL.createObjectURL` and `URL.revokeObjectURL`).
    Use,
    /// A WebIDL interface.
    Interface,
    /// A WebIDL namespace.
    Namespace,
    /// A WebIDL dictionary member.
    Member,
    /// A parameter of a method (ex: of an IPDL message's send and recv
    /// methods, for its parameter).
    Param,
    /// A constructor taking the owner's parts as its parameters (ex: an IPDL
    /// struct's generated constructors from its fields, in order).
    Constructor,
    /// Future: Pref symbol specified in a WebIDL `Pref="foo"` annotation.
    ///
    EnablingPref,
    /// Future: Symbol specified in a WebIDL `Func=Class::Method` annotation.
    EnablingFunc,
}

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum BindingSlotLang {
    Cpp,
    JS,
    Rust,
    Jvm,
    /// The web spec's definition which an IDL symbol reflects (in the tree's
    /// linked spec tree, see `linked_trees`), ex: the DOM Standard's
    /// `appendChild()` for Gecko's `Node.appendChild`, from a supplement
    /// record (see `AnalysisStructured::supplement`).
    Spec,
}

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum BindingOwnerLang {
    Idl,
    Glean,
    Prefs,
    /// CrashAnnotations.yaml's crash annotations.
    CrashAnnotation,
    /// Symbols whose slots are filled by their uses' contexts (see
    /// `AnalysisTarget::slot`), ex: an observer topic's `send` slots are the
    /// functions notifying observers of it, and its `recv` slots are the
    /// observers' methods comparing their topics with it; and a blob URL's
    /// `use` slots are the functions using one (ex: as an image's `src`).
    /// (Their structured records are crossref's, of kind "event", if their
    /// analysis has none.)
    Event,
    Cpp,
    JS,
    Rust,
    Jvm,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BindingImplKind {
    // The auto-generated binding.
    Binding,
    // The actual implementation called by the binding.
    Impl,
}

/// The binding slot mechanism is used to describe the exclusive relationship
/// between IDL symbols and their bindings as well as the non-exclusive
/// support relationships like enabling functions.
///
/// This type is used in 2 directions:
/// 1. From the IDL symbols via the "structured" `binding_slots` field.  In this
///    case the origin symbol will have an `impl_kind` of "idl" and the binding
///    slot target symbols will have non-idl values.
/// 2. On a exclusive symbol referenced via `binding_slots`, this type is also
///    used for the optional back-edge to the defining idl symbol.  This will
///    not be used for support slots like enabling functions where the tentative
///    plan is just to let the IDL file emit "uses" of the enabling func for
///    cross-reference purposes.  In this case the structure is indicating the
///    values which describe the relationship from the IDL symbol to the current
///    symbol.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct BindingSlotProps {
    #[serde(rename = "slotKind")]
    pub slot_kind: BindingSlotKind,
    #[serde(rename = "slotLang")]
    pub slot_lang: BindingSlotLang,
    #[serde(rename = "implKind", default)]
    pub impl_kind: Option<BindingImplKind>,
    #[serde(rename = "ownerLang")]
    pub owner_lang: BindingOwnerLang,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredBindingSlotInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    #[serde(flatten)]
    pub props: BindingSlotProps,
    #[serde(default)]
    pub sym: StrT,
    /// Instead of `sym`, the pretty name of the slotted symbol, for crossref
    /// to resolve (ex: from the semantic analyzer's mappings, whose bindings
    /// to generated C++ only know its names).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pretty: Option<StrT>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OntologySlotKind {
    /// For methods like nsIRunnable::Run, any overrides will have this slot
    /// which points at the constructors.  In the future this might be replaced
    /// or accompanied by a `RunnableDispatch` kind.
    ///
    /// Constructors will have the reciprocal `RunnableMethod` slot.
    ///
    /// The `syms` payload will be the list of symbols for the constructors
    /// for the immediate class.  We intentionally do not look up the superclass
    /// chain here, but that would likely be a side effect if the Run method
    /// calls its superclass run method.
    RunnableConstructor,
    /// For constructors of nsIRunnable/similar subclasses, this slot points at
    /// the run methods which will reference this constructor and its siblings
    /// via `RunnableConstructor`.
    RunnableMethod,
}

/// Evolving mechanism that allows trees to define high-level semantics that
/// allow eliding low-level implementation details in favor of expressing the
/// emergent control or data flow as humans understand it.  In particular, we
/// want simple annotations to provide a more useful understanding of the code
/// that raw static analysis would not be able to infer, at least on the level
/// we can currently implement it.
///
/// For example, nsIRunnable is a case where we know that overrides of the Run
/// method result from the construction of a runnable followed by its dispatch.
/// For now, we will just treat the creation of the runnable class as an implied
/// call to its Run method, but in the future with some static analysis combined
/// with limited symbolic execution, we could also track the code that hands
/// the runnable off to a more generic dispatch system.  (In general a core goal
/// is not to get tripped up by infrastructure code that touches everything.)
///
/// ### Ongoing Design Discussion
///
/// #### Locations / Existings Target Records
///
/// An question is how this mechanism should relate to target records which have
/// location information.  Currently these slots don't have any location info,
/// but effectively serve to repurpose existing records' symbols and contextsym.
/// Arguably the edges we are introducing exclusively for graphing purposes
/// should impact hit results in "search" style results.  For our current
/// "runnable" use case, this is something we can reasonably map to how we
/// handle subclasses/superclasses/overrides since we can straightforwardly map
/// to the entire kind slot of the related symbols.
///
/// But for something like handling preferences or observer notifications where
/// we are partitioning uses based on an argument, this would not be sufficient.
/// We would need a way to filter those hits either through labeling we do ahead
/// of time or that we can recompute on the fly from the `OntologySlotInfo` if
/// we use this model.  An alternate approach for those cases would be to
/// introduce synthetic symbols, which had been the hand-waving tentative plan
/// but which did not address the logistical glue layer and the relationship
/// between the low-level symbols versus the high-level symbols and hit results.
///
/// There is a spectrum in this space in terms of what low level symbols can be
/// usefully faceted versus situations where the results would be so voluminous
/// that normal faceting would likely be overwhelmed and there is an argument
/// for a different UI paradigm and pre-computation.  For example, observer
/// notifications have a sufficiently limited domain that faceting is
/// appropriate, but for preferences the domain is so huge and the usage so
/// extensive that a normal faceting UI would be of dubious utility because the
/// user should probably just keep typing if they are interested in a specific
/// preference.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OntologySlotInfo<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    #[serde(rename = "slotKind")]
    pub slot_kind: OntologySlotKind,
    /// The symbols
    pub syms: Vec<StrT>,
}

/// The structured record type extracts out the necessary information to uniquely identify the
/// symbol and what is required for cross-referencing's establishment of hierarchy/links.  The rest
/// of the data in the JSON payload of the record (minus these fields) is re-encoded as a
/// JSON-formatted string.  It's fine to promote things out of the payload into the struct as
/// needed.
///
/// Structured records are merged by choosing one platform rep to be the canonical variant and
/// embedding the other variants observed under a `variants` attribute.  See `analysis.md` and
/// `merge-analyses.rs` for more details.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnalysisStructured<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    pub structured: StructuredTag,
    #[serde(default)]
    pub pretty: StrT,
    #[serde(default)]
    pub sym: StrT,
    /// For scip-typescript symbols, the equivalent js-analyze symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub js_sym: Option<StrT>,
    // XXX Adding this right now for scip-indexer because we're using the analysis
    // rep as the canonical info to provide to the source record, and right now this
    // only exists on source records and fields.
    // TODO: have crossref.rs promote info into this from the source record as
    // appropriate; especially because at least initially in C++ we'll only have
    // this data from the source record.
    // TODO: consider whether we should have type_sym here too.
    pub type_pretty: Option<StrT>,
    #[serde(default)]
    pub kind: StrT,
    // Comes from the ConcisePerFileInfo where the structured record was found.
    #[serde(default)]
    pub subsystem: Option<StrT>,

    #[serde(rename = "parentsym", skip_serializing_if = "Option::is_none")]
    pub parent_sym: Option<StrT>,
    #[serde(rename = "slotOwner", skip_serializing_if = "Option::is_none")]
    pub slot_owner: Option<StructuredBindingSlotInfo<StrT>>,

    #[serde(rename = "implKind", default)]
    pub impl_kind: StrT,

    #[serde(rename = "sizeBytes")]
    pub size_bytes: Option<u32>,
    #[serde(rename = "alignmentBytes")]
    pub alignment_bytes: Option<u32>,
    #[serde(rename = "ownVFPtrBytes")]
    pub own_vf_ptr_bytes: Option<u32>,

    #[serde(rename = "bindingSlots", default)]
    pub binding_slots: Vec<StructuredBindingSlotInfo<StrT>>,
    #[serde(rename = "ontologySlots", default)]
    pub ontology_slots: Vec<OntologySlotInfo<StrT>>,
    #[serde(default)]
    pub supers: Vec<StructuredSuperInfo<StrT>>,
    #[serde(default)]
    pub methods: Vec<StructuredMethodInfo<StrT>>,
    // TODO: This really needs to be the union of all fields across all variants
    // to begin with; right now for the layout table we do manual stuff, but
    // this really is not sufficient.
    #[serde(default)]
    pub fields: Vec<StructuredFieldInfo<StrT>>,
    #[serde(default)]
    pub overrides: Vec<StructuredOverrideInfo<StrT>>,
    /// The hooks it's a definition of (ex: a test's `testSteps`, which its
    /// harness calls by its name; see scip-typescript's --hooks): symbols
    /// without definitions of their own, whose definitions are those of the
    /// symbols which define them.  Calls-to traverses up from it to their
    /// uses, as it does to the methods it overrides, but calls-from doesn't
    /// go down from them, as they've no list of their definitions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<StrT>,
    #[serde(default)]
    pub props: Vec<StrT>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub labels: BTreeSet<StrT>,

    // Note: Originally these (subclasses, overriddenBy) were meant to hold
    // { pretty, sym } for symmetry, but now the code and docs do reflect these
    // as being symbol only.
    #[serde(rename = "subclasses", default, skip_serializing_if = "Vec::is_empty")]
    pub subclass_syms: Vec<StrT>,
    #[serde(
        rename = "overriddenBy",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub overridden_by_syms: Vec<StrT>,

    #[serde(default)]
    pub variants: Vec<AnalysisStructured<StrT>>,

    /// Whether this is a supplement to the symbol's structured record
    /// (another analyzer's, ex: webidl-analyze's), from an analyzer which
    /// doesn't own the symbol but knows more about it (ex: spec-analyze, which
    /// knows its spec's definition and documentation, from BCD): crossref adds
    /// its binding slots (as it does any record's) and `docs` to the symbol's
    /// meta, but never makes it the meta itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supplement: bool,
    /// The symbol's documentation on other sites (ex: MDN's page for a WebIDL
    /// method), only where we know it's there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub docs: Vec<DocLink<StrT>>,

    #[serde(flatten)]
    pub extra: Map<String, Value>,

    #[serde(rename = "canGC", skip_serializing_if = "Option::is_none")]
    pub can_gc: Option<bool>,
    #[serde(rename = "gcPath", skip_serializing_if = "Option::is_none")]
    pub gc_path: Option<StrT>,
}

impl<StrT> AnalysisStructured<StrT>
where
    StrT: Clone
        + Debug
        + serde::de::DeserializeOwned
        + Default
        + Deref<Target = str>
        + FromStr
        + Hash
        + Ord
        + PartialEq,
{
    // Retrieve the platforms from "extra" if present; this could arguably just
    // be serialized in the first place.
    pub fn platforms(&self) -> Vec<String> {
        match self.extra.get("platforms") {
            Some(val) => from_value(val.clone()).unwrap_or_default(),
            _ => vec![],
        }
    }

    pub fn per_platform(&self) -> Vec<(Option<String>, &Self)> {
        // XXX at least for things that are subclassed it seems like we can end up with multiple
        // structured representations right now, so we need to keep track of platforms we've seen
        // so we can avoid adding them a subsequent time.
        let mut seen = HashSet::new();

        let mut results = vec![];

        let main_platforms = self.platforms();
        if main_platforms.is_empty() {
            results.push((None, self));
        } else {
            for p in main_platforms {
                seen.insert(p.to_owned());
                results.push((Some(p.clone()), self));
            }
        }
        for v in &self.variants {
            for p in &v.platforms() {
                // Try and insert the platforms into the seen set; insert returns true
                // if the element is newly inserted.
                if !seen.insert(p.to_owned()) {
                    continue;
                }

                results.push((Some(p.clone()), v));
            }
        }
        results
    }
}

mod bool_as_int {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(b: &bool, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_i8(if *b { 1 } else { 0 })
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        let i = i8::deserialize(deserializer)?;
        Ok(i != 0)
    }
}

struct SerializeVecString<StrT>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    phantom: PhantomData<StrT>,
}

impl<StrT> SerializeVecString<StrT>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    pub fn serialize<S>(arr: &[StrT], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let s = SerializeVecString::<StrT>::join(arr);
        serializer.serialize_str(&s)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<StrT>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(s.split(',').map(|s| FromStr::from(s)).collect())
    }

    pub fn join(arr: &[StrT]) -> String {
        arr.iter()
            .map(|x| x.as_ref())
            .collect::<Vec<&str>>()
            .join(",")
    }
}

/// See TargetTag for more info
#[derive(Serialize_repr, Deserialize_repr, PartialEq, Debug, Clone)]
#[repr(u8)]
pub enum SourceTag {
    Source = 1,
}

fn bool_is_false(b: &bool) -> bool {
    !b
}

/// Maps tracking expansion information.
/// Both maps are keyd by `{symbol}(,{dependencies})*` then by platform.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExpansionInfo {
    ExpandsTo(BTreeMap<String, BTreeMap<String, String>>),
    InExpansionAt(BTreeMap<String, BTreeMap<String, Vec<usize>>>),
}

/// Confidence Level
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum ConfidenceLevel {
    CppTemplateHeuristic,
    Concrete,
}

enum ConfidenceIterator<'a> {
    Set(std::iter::Copied<std::slice::Iter<'a, ConfidenceLevel>>),
    Default(std::iter::RepeatN<ConfidenceLevel>),
}

impl Iterator for ConfidenceIterator<'_> {
    type Item = ConfidenceLevel;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Set(it) => it.next(),
            Self::Default(it) => it.next(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisSource<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    pub source: SourceTag,
    #[serde(
        serialize_with = "SerializeVecString::<StrT>::serialize",
        deserialize_with = "SerializeVecString::<StrT>::deserialize"
    )]
    pub syntax: Vec<StrT>,
    pub pretty: StrT,
    #[serde(
        serialize_with = "SerializeVecString::<StrT>::serialize",
        deserialize_with = "SerializeVecString::<StrT>::deserialize"
    )]
    pub sym: Vec<StrT>,
    #[serde(default, with = "bool_as_int", skip_serializing_if = "bool_is_false")]
    pub no_crossref: bool,
    #[serde(
        rename = "nestingRange",
        default,
        skip_serializing_if = "SourceRange::is_empty"
    )]
    pub nesting_range: SourceRange,
    /// For records that have an associated type (and aren't a type), this is the human-readable
    /// representation of the type that may have all kinds of qualifiers that searchfox otherwise
    /// ignores.  Not all records will have this type.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_pretty: Option<StrT>,
    /// For records that have an associated type, we may be able to map the type to a searchfox
    /// symbol, and if so, this is that.  Even if the record has a `type_pretty`, it may not have a
    /// type_sym.
    #[serde(rename = "typesym", skip_serializing_if = "Option::is_none")]
    pub type_sym: Option<StrT>,
    #[serde(rename = "argRanges", default, skip_serializing_if = "Vec::is_empty")]
    pub arg_ranges: Vec<SourceRange>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub expansion_info: Option<ExpansionInfo>,
    /// Confidence level for each symbol.
    /// When Some it should have the same length as sym and defines the confidence level for each symbol.
    /// When None all symbols are assumed to have the highest confidence level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Vec<ConfidenceLevel>>,
}

impl<StrT> AnalysisSource<StrT>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    /// Merges the `syntax`, `sym`, `no_crossref`, and `nesting_range` fields from `other`
    /// into `self`. The `no_crossref` field can be different sometimes
    /// with different versions of clang being used across different
    /// platforms; in this case we only set `no_crossref` if all the versions
    /// being merged have the `no_crossref` field set.  The `nesting_range` can
    /// vary due to use of the pre-processor, including an extreme case where the
    /// ranges are non-overlapping.  We choose to union these ranges because
    /// `merge-analyses.rs` only merges adjacent source entries so the space
    /// between the ranges should simply be preprocessor directives.
    ///
    /// Also asserts that the `pretty` field is the same because otherwise
    /// the merge doesn't really make sense.
    pub fn merge(&mut self, mut other: AnalysisSource<StrT>) {
        assert_eq!(self.pretty, other.pretty);
        // de-duplicate symbols without sorting the symbol list so we can maintain the original
        // ordering which can allow the symbols to go from most-specific to least-specific.  In
        // the face of multiple platforms with completely platform-specific symbols and where each
        // platform has more than one symbol, this doesn't maintain a useful overall order, but the
        // first symbol can still remain useful.  (And given in-order processing of platforms, the
        // choice of first symbol remains stable as long as the indexer's symbol ordering remains
        // stable.)
        //
        // This currently will give precedence to the order in "other" rather than "self", but
        // it's still consistent.
        if self.confidence.is_none() && other.confidence.is_none() {
            let mut sym = std::mem::take(&mut other.sym);
            sym.append(&mut self.sym);
            self.sym.extend(sym.into_iter().unique());
            // self.confidence stays None, everything is assumed to be Concrete
        } else {
            let confidence: Vec<_> = other.confidences().chain(self.confidences()).collect();

            let mut sym = std::mem::take(&mut other.sym);
            sym.append(&mut self.sym);

            let mut confidences = HashMap::<StrT, ConfidenceLevel>::new();
            for (sym, confidence) in sym.into_iter().zip(confidence.into_iter()) {
                let entry = confidences.entry(sym);
                entry
                    .and_modify(|existing_confidence| {
                        *existing_confidence = confidence.max(*existing_confidence)
                    })
                    .or_insert_with_key(|sym| {
                        self.sym.push(sym.clone());
                        confidence
                    });
            }
            self.confidence = Some(self.sym.iter().map(|sym| confidences[sym]).collect());
        }

        self.merge_other_fields(other);
        self.syntax.sort();
        self.syntax.dedup();
    }

    /// `merge` each of `others` in turn, with the same result, but in time
    /// linear in their symbols: a location's records can be many, ex: a
    /// macro's local in a header (`MOZ_LOG`'s `moz_real_module` in
    /// xpcom/base/Logging.h: 61322 records of 7978 symbols over firefox's
    /// platforms), and `merge` de-duplicates the symbols so far each time.
    /// (Merging in turn, each merge's symbols come before the ones so far: so
    /// the symbols are those of the records' symbols, the last record's first,
    /// in their first occurrences' order, with their highest confidences.)
    pub fn merge_all(&mut self, mut others: Vec<AnalysisSource<StrT>>) {
        for other in &others {
            assert_eq!(self.pretty, other.pretty);
        }
        let with_confidence =
            self.confidence.is_some() || others.iter().any(|other| other.confidence.is_some());
        let mut syms: Vec<StrT> = vec![];
        let mut confidences = HashMap::<StrT, ConfidenceLevel>::new();
        for record in others.iter_mut().rev().chain(std::iter::once(&mut *self)) {
            // (As `merge`, which only pairs symbols with confidences when some
            // record has them.)
            let levels: Vec<ConfidenceLevel> = if with_confidence {
                record.confidences().collect()
            } else {
                vec![ConfidenceLevel::Concrete; record.sym.len()]
            };
            for (sym, level) in std::mem::take(&mut record.sym).into_iter().zip(levels) {
                confidences
                    .entry(sym)
                    .and_modify(|existing| *existing = level.max(*existing))
                    .or_insert_with_key(|sym| {
                        syms.push(sym.clone());
                        level
                    });
            }
        }
        self.confidence =
            with_confidence.then(|| syms.iter().map(|sym| confidences[sym]).collect());
        self.sym = syms;

        for other in others {
            self.merge_other_fields(other);
        }
        self.syntax.sort();
        self.syntax.dedup();
    }

    /// `merge`'s merging of the fields but the symbols (and their
    /// confidences), but for sorting the syntax.
    fn merge_other_fields(&mut self, mut other: AnalysisSource<StrT>) {
        self.no_crossref &= other.no_crossref;
        self.syntax.append(&mut other.syntax);
        self.nesting_range.union(other.nesting_range);
        // We regrettably have no guarantee that the types are the same, so just pick a type when
        // we have it.
        // I tried to make this idiomatic using "or" to overwrite the type, but it got ugly.
        if let Some(type_pretty) = other.type_pretty {
            self.type_pretty.get_or_insert(type_pretty);
        }
        if let Some(type_sym) = other.type_sym {
            self.type_sym.get_or_insert(type_sym);
        }

        use ExpansionInfo::*;
        match (&mut self.expansion_info, &mut other.expansion_info) {
            (_, None) => {}
            (expansion_info @ &mut None, m) => *expansion_info = m.take(),
            (Some(ExpandsTo(_)), Some(InExpansionAt(_)))
            | (Some(InExpansionAt(_)), Some(ExpandsTo(_))) => {
                panic!("Trying to merge an expansion and an expanded symbol.")
            }
            (&mut Some(ExpandsTo(ref mut a)), &mut Some(ExpandsTo(ref mut b))) => {
                for (k, mut v) in core::mem::take(b) {
                    a.entry(k).and_modify(|a_v| a_v.append(&mut v)).or_insert(v);
                }
            }
            (&mut Some(InExpansionAt(ref mut a)), &mut Some(InExpansionAt(ref mut b))) => {
                for (k, mut v) in core::mem::take(b) {
                    a.entry(k)
                        .and_modify(|a_v| {
                            for (k0, mut v0) in core::mem::take(&mut v) {
                                a_v.entry(k0)
                                    .and_modify(|a_v0| a_v0.append(&mut v0))
                                    .or_insert(v0);
                            }
                        })
                        .or_insert(v);
                }
            }
        }
    }

    pub fn confidences(&self) -> impl Iterator<Item = ConfidenceLevel> + use<'_, StrT> {
        match &self.confidence {
            Some(confidence) => ConfidenceIterator::Set(confidence.iter().copied()),
            None => ConfidenceIterator::Default(std::iter::repeat_n(
                ConfidenceLevel::Concrete,
                self.sym.len(),
            )),
        }
    }

    /// Source records' "pretty" field is prefixed with their SyntaxKind.  It's also placed in the
    /// "syntax" sorted array, but that string/array ends up empty when no_crossref is set, so
    /// it's currently easiest to get it from here.
    ///
    /// XXX note that the clang indexer can generate "enum constant" syntax kinds that possess a
    /// space, but that just means we lose the "constant" bit, not that we get confused about the
    /// pretty name.
    pub fn get_syntax_kind(&self) -> Option<&str> {
        // It's a given that we're using a standard ASCII space character.
        self.pretty.split(' ').next()
    }

    /// Returns the `sym` array joined with ",".  This convenience method exists
    /// because join() doesn't currently work on Ustr.
    pub fn get_joined_syms(&self) -> String {
        SerializeVecString::<StrT>::join(&self.sym)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnalysisUnion<StrT = Ustr>
where
    StrT: Clone + Debug + Default + Deref<Target = str> + FromStr + Hash + Ord + PartialEq,
{
    Target(AnalysisTarget<StrT>),
    Source(AnalysisSource<StrT>),
    Structured(AnalysisStructured<StrT>),
}

pub fn parse_location(loc: &str) -> Location {
    let v: Vec<&str> = loc.split(":").collect();
    let lineno = v[0].parse::<u32>().unwrap();
    let (col_start, col_end) = if v[1].contains("-") {
        let v: Vec<&str> = v[1].split("-").collect();
        (v[0], v[1])
    } else {
        (v[1], v[1])
    };
    let col_start = col_start.parse::<u32>().unwrap();
    let col_end = col_end.parse::<u32>().unwrap();
    Location {
        lineno,
        col_start,
        col_end,
    }
}

impl Serialize for Location {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let s = if self.col_start == self.col_end {
            format!("{:05}:{}", self.lineno, self.col_start)
        } else {
            format!("{:05}:{}-{}", self.lineno, self.col_start, self.col_end)
        };
        serializer.serialize_str(&s)
    }
}

impl<'de> Deserialize<'de> for Location {
    fn deserialize<D>(deserializer: D) -> Result<Location, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(parse_location(&s))
    }
}

fn parse_line_range(range: &str) -> LineRange {
    let v: Vec<&str> = range.split("-").collect();
    if v.len() != 2 {
        return LineRange::default();
    }
    let start_lineno = v[0].parse::<u32>().unwrap();
    let end_lineno = v[1].parse::<u32>().unwrap();
    LineRange {
        start_lineno,
        end_lineno,
    }
}

impl Serialize for LineRange {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("{}-{}", self.start_lineno, self.end_lineno))
    }
}

impl<'de> Deserialize<'de> for LineRange {
    fn deserialize<D>(deserializer: D) -> Result<LineRange, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(parse_line_range(&s))
    }
}

fn parse_source_range(range: &str) -> SourceRange {
    let v: Vec<&str> = range.split(&['-', ':'][..]).collect();
    if v.len() != 4 {
        return SourceRange::default();
    }
    let start_lineno = v[0].parse::<u32>().unwrap();
    let start_col = v[1].parse::<u32>().unwrap();
    let end_lineno = v[2].parse::<u32>().unwrap();
    let end_col = v[3].parse::<u32>().unwrap();
    SourceRange {
        start_lineno,
        start_col,
        end_lineno,
        end_col,
    }
}

impl Serialize for SourceRange {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!(
            "{}:{}-{}:{}",
            self.start_lineno, self.start_col, self.end_lineno, self.end_col
        ))
    }
}

impl<'de> Deserialize<'de> for SourceRange {
    fn deserialize<D>(deserializer: D) -> Result<SourceRange, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(parse_source_range(&s))
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_analysis<T>(
    filename: &str,
    filter: &mut dyn FnMut(Value, &Location, usize) -> Option<T>,
) -> Vec<WithLocation<Vec<T>>> {
    read_analyses(vec![filename.to_string()].as_slice(), filter)
}

/// A file's analysis records, as `read_analyses` reads them (with commas in
/// symbols escaped, and locals' symbols processed; see `local_symbols`), or
/// None if it can't be opened.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_analysis_values(used_filename: &str) -> Option<Vec<Value>> {
    let file = match File::open(used_filename) {
        Ok(f) => f,
        Err(_) => {
            // TODO: This should be a warning again or have more explicit
            // propagation of this case to callers.  This was reduced from
            // a warning because we have a bunch of cases from
            // mozsearch-mozilla/shared/collapse-generated-files.sh being
            // invoked on "analysis-*/etc" expansions that don't match and
            // so are passed through directly because we're not using
            // "shopt -s nullglob" there.  Also crossref seems to sometimes
            // end up trying to ingest files that aren't there?  Both of
            // these things should be addressed if we want to turn this back
            // into a warning.
            info!("Error trying to open analysis file [{}]", used_filename);
            return None;
        }
    };
    // An analysis file that ends in .gz is compressed and should be
    // dynamically decompressed.
    let reader: Box<dyn Read> = if used_filename.ends_with(".gz") {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    Some(analysis_values_from(BufReader::new(reader), used_filename))
}

/// The analysis records of a file's lines (as `read_analysis_values` reads
/// them, from a file named `used_filename`, for warnings).
#[cfg(not(target_arch = "wasm32"))]
pub fn analysis_values_from(reader: impl BufRead, used_filename: &str) -> Vec<Value> {
    let mut lineno = 0;
    let mut values = vec![];
    for line in reader.lines() {
        let line = line.unwrap();
        lineno += 1;
        let data: serde_json::Result<Value> = from_str(&line);
        let mut data = match data {
            Ok(data) => data,
            Err(e) => {
                warn!(
                    "Error [{}] trying to read analysis from file [{}] line [{}]: [{}]",
                    e, used_filename, lineno, &line
                );
                continue;
            }
        };
        // (Whatever produced the file, its symbols have no commas; see
        // `escape_record_symbol_commas`.)
        super::analysis_manglings::escape_record_symbol_commas(&mut data);
        values.push(data);
    }
    // (Locals' and parameters' symbols are unified and get target
    // records; see `local_symbols`.)
    super::local_symbols::process_local_symbols(&mut values);
    values
}

/// Load analysis data for one or more files, sorting and grouping by location, with data payloads
/// transformed via the provided `filter`, resulting in either AnalysisSource records being
/// returned (if `read_source` is provided) or AnalysisTarget (if `read_target`) and other record
/// types being ignored.
///
/// Analysis files ending in .gz will be automatically decompressed as they are
/// read.
///
/// Note that the filter function is invoked as records are read in, which means
/// that the sort order seen by the filter function is the order the file
/// already had.  It's only the return value that's sorted and grouped.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_analyses<T>(
    filenames: &[String],
    filter: &mut dyn FnMut(Value, &Location, usize) -> Option<T>,
) -> Vec<WithLocation<Vec<T>>> {
    let mut result = Vec::new();
    for (i_file, filename) in filenames.iter().enumerate() {
        let used_filename = if filename.ends_with(".gz") && !fs::exists(filename).unwrap_or(false) {
            &filename[..filename.len() - 3]
        } else {
            filename.as_str()
        };

        // (A record at a time, rather than `read_analysis_values`'s
        // whole file of them.)
        for_each_analysis_value(used_filename, &mut |value| {
            filter_analysis_value(value, i_file, filter, &mut result);
        });
    }

    group_by_location(result)
}

/// A file's analysis records, as `read_analysis_values` makes them (with
/// locals' symbols processed; see `local_symbols`), one at a time, without
/// holding all of them as `Value`s, which cost several times their text:
/// files without locals' records are read a line at a time; the others'
/// lines are kept as text, the records `local_symbols` plans its edits from
/// (see `plans_from`) are parsed for it first, and then each line is parsed
/// again and edited as it's given out.  (Holding whole files' values made
/// crossref's and output-file's threads need GBs each for firefox's biggest
/// files.)  Returns false if the file couldn't be read.
#[cfg(not(target_arch = "wasm32"))]
pub fn for_each_analysis_value(used_filename: &str, out: &mut dyn FnMut(Value)) -> bool {
    for_each_analysis_line(used_filename, &mut |line| match line {
        AnalysisLine::Unedited { lineno, line } => {
            if let Some(data) = parse_analysis_line(used_filename, lineno, line) {
                out(data);
            }
        }
        AnalysisLine::Edited(data) => out(data),
    })
}

/// A line of an analysis file, as `for_each_analysis_line` gives them out.
pub enum AnalysisLine<'a> {
    /// A line whose record is as it is (`parse_analysis_line` parses it).
    Unedited { lineno: usize, line: &'a str },
    /// A record as `local_symbols` edited it (or a target record it added).
    Edited(Value),
}

/// An analysis file's line's record, with its symbols' commas escaped (see
/// `analysis_manglings`), or None (with a warning) if it's not JSON.
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_analysis_line(used_filename: &str, lineno: usize, line: &str) -> Option<Value> {
    match from_str::<Value>(line) {
        Ok(mut data) => {
            super::analysis_manglings::escape_record_symbol_commas(&mut data);
            Some(data)
        }
        Err(e) => {
            warn!(
                "Error [{}] trying to read analysis from file [{}] line [{}]: [{}]",
                e, used_filename, lineno, line
            );
            None
        }
    }
}

/// `for_each_analysis_value`, but giving out the lines whose records aren't
/// edited as their text, so a caller can parse a line once for all of its
/// occurrences (ex: `merger::merge_files`, as most lines are the same in each
/// platform's analysis of a file).
#[cfg(not(target_arch = "wasm32"))]
pub fn for_each_analysis_line(used_filename: &str, out: &mut dyn FnMut(AnalysisLine)) -> bool {
    use super::local_symbols::{apply_local_edit, may_plan_from, plan_local_edits_of, plans_from};
    let Ok(file) = File::open(used_filename) else {
        // (As `read_analysis_values`.)
        info!("Error trying to open analysis file [{}]", used_filename);
        return false;
    };
    let reader: Box<dyn Read> = if used_filename.ends_with(".gz") {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let lines: Vec<String> = BufReader::new(reader)
        .lines()
        .map(|line| line.unwrap())
        .collect();
    if !lines.iter().any(|line| line.contains("\"V_")) {
        for (i, line) in lines.iter().enumerate() {
            out(AnalysisLine::Unedited {
                lineno: i + 1,
                line,
            });
        }
        return true;
    }
    let (mut indices, mut planned) = (vec![], vec![]);
    for (i, line) in lines.iter().enumerate() {
        // (Only the lines it could use, without the warnings of a second
        // parse.)
        if may_plan_from(line)
            && let Ok(mut data) = from_str::<Value>(line)
        {
            super::analysis_manglings::escape_record_symbol_commas(&mut data);
            if plans_from(&data) {
                indices.push(i);
                planned.push(data);
            }
        }
    }
    let mut edits = plan_local_edits_of(&indices, &planned);
    drop(planned);
    for (i, line) in lines.iter().enumerate() {
        match edits.remove(&i) {
            Some(edit) => {
                let Some(data) = parse_analysis_line(used_filename, i + 1, line) else {
                    continue;
                };
                apply_local_edit(*edit, data, &mut |data| out(AnalysisLine::Edited(data)));
            }
            None => out(AnalysisLine::Unedited {
                lineno: i + 1,
                line,
            }),
        }
    }
    true
}

/// A file's analysis records (ex: as `AbstractServer::fetch_raw_analysis`
/// returns them, which `read_analysis_values` read), as `read_analysis`
/// reads them from its file.
pub fn analysis_from_values<T>(
    values: Vec<Value>,
    filter: &mut dyn FnMut(Value, &Location, usize) -> Option<T>,
) -> Vec<WithLocation<Vec<T>>> {
    let mut result = Vec::new();
    filter_analysis_values(values, 0, filter, &mut result);
    group_by_location(result)
}

fn filter_analysis_values<T>(
    values: Vec<Value>,
    i_file: usize,
    filter: &mut dyn FnMut(Value, &Location, usize) -> Option<T>,
    result: &mut Vec<WithLocation<T>>,
) {
    for data in values {
        filter_analysis_value(data, i_file, filter, result);
    }
}

pub(crate) fn filter_analysis_value<T>(
    mut data: Value,
    i_file: usize,
    filter: &mut dyn FnMut(Value, &Location, usize) -> Option<T>,
    result: &mut Vec<WithLocation<T>>,
) {
    let Some(obj) = data.as_object_mut() else {
        return;
    };
    // Destructively pull the "loc" out before passing it into the filter.  This is for
    // read_structured which stores everything it doesn't directly process in `payload`.
    let Some(loc) = obj.remove("loc") else {
        return;
    };
    let loc = parse_location(loc.as_str().unwrap_or_default());
    if let Some(v) = filter(data, &loc, i_file) {
        result.push(WithLocation { data: v, loc })
    }
}

/// Records sorted by their locations, and grouped by them.
pub(crate) fn group_by_location<T>(mut result: Vec<WithLocation<T>>) -> Vec<WithLocation<Vec<T>>> {
    result.sort_by(|x1, x2| x1.loc.cmp(&x2.loc));

    let mut result2 = Vec::new();
    let mut last_loc = None;
    let mut last_vec = Vec::new();
    for r in result {
        match last_loc {
            Some(ll) => {
                if ll == r.loc {
                    last_loc = Some(ll);
                } else {
                    result2.push(WithLocation {
                        loc: ll,
                        data: last_vec,
                    });
                    last_vec = Vec::new();
                    last_loc = Some(r.loc);
                }
            }
            None => {
                last_loc = Some(r.loc);
            }
        }
        last_vec.push(r.data);
    }

    if let Some(ll) = last_loc {
        result2.push(WithLocation {
            loc: ll,
            data: last_vec,
        })
    }

    result2
}

pub fn read_target(obj: Value, _loc: &Location, _i_size: usize) -> Option<AnalysisTarget<Ustr>> {
    // XXX this shouldn't be necessary thanks to our tag, so this should be removable
    obj.get("target")?;

    from_value(obj).ok()
}

pub fn read_structured(
    obj: Value,
    _loc: &Location,
    _i_size: usize,
) -> Option<AnalysisStructured<Ustr>> {
    // XXX this shouldn't be necessary thanks to our tag, so this should be removable
    obj.get("structured")?;

    from_value(obj).ok()
}

pub fn read_source(obj: Value, _loc: &Location, _i_size: usize) -> Option<AnalysisSource<Ustr>> {
    // XXX this shouldn't be necessary thanks to our tag, so this should be removable
    obj.get("source")?;

    from_value(obj).ok()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Jump {
    pub id: Ustr,
    pub path: String,
    pub lineno: u64,
    pub pretty: String,
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_jumps(filename: &str) -> UstrMap<Jump> {
    let file = File::open(filename).unwrap();
    let reader = BufReader::new(&file);
    let mut result = UstrMap::default();
    let mut lineno = 1;
    for line in reader.lines() {
        let line = line.unwrap();
        let data: serde_json::Result<Value> = from_str(&line);
        let data = match data {
            Ok(data) => data,
            Err(_) => panic!("error on line {}: {}", lineno, &line),
        };
        lineno += 1;

        let array = data.as_array().unwrap();
        let id = ustr(array[0].as_str().unwrap());
        let data = Jump {
            id,
            path: array[1].as_str().unwrap().to_string(),
            lineno: array[2].as_u64().unwrap(),
            pretty: array[3].as_str().unwrap().to_string(),
        };

        result.insert(id, data);
    }
    result
}

/// This is the representation format for the path-lines per-kind results we
/// emit into the crossref database.  It is generic over `T` so that we can use
/// T=`Ustr` for easy string-interning in crossref.rs but so that we can also
/// deserialize the results as T=`String` in `cmd_compile_results` where we
/// ingest this format and the manual parsing logic ends up very verbose.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SearchResult {
    #[serde(rename = "lno")]
    pub lineno: u32,
    pub bounds: (u32, u32),
    pub line: String,
    pub context: Ustr,
    pub contextsym: Ustr,
    // We used to build up "peekLines" which we excerpted from the file here, but
    // this was never surfaced to users.  The plan at the time had been to try
    // and store specific file offsets that could be directly mapped/seeked, but
    // between effective caching of dynamic search results and good experiences
    // with lol_html, it seems like we will soon be able to just excerpt the
    // statically produced HTML efficiently enough through dynamic HTML
    // filtering.
    #[serde(
        rename = "peekRange",
        default,
        skip_serializing_if = "LineRange::is_empty"
    )]
    pub peek_range: LineRange,
    /// For C-family languages, the preprocessor conditionals' branches the
    /// line is in, outermost first, not counting include guards (see
    /// `ConditionalStacks`), joined by newlines (which they can't contain),
    /// so that it's one interned string; an array in JSON.  See `pp_stack`.
    #[serde(default, skip_serializing_if = "Ustr::is_empty", with = "pp_stack")]
    pub pp: Ustr,
    /// Where it is in its context, beyond the context symbol (see
    /// `AnalysisTarget::ctxtra`), joined by newlines like `pp`.
    #[serde(default, skip_serializing_if = "Ustr::is_empty", with = "pp_stack")]
    pub ctxtra: Ustr,
    /// For a C-family result inside macros' expansions (ex: a function that
    /// MOZ_ASSERT's expansion calls, at the MOZ_ASSERT), if each expansion
    /// (each platform's) has a macro defined in a preprocessor conditional's
    /// branch, the key of their conditions in the tree's `pp-expansions.json`
    /// (see `PpExpansions`, `PpAssumptions::excludes_expansions`).  A key the
    /// tree's table doesn't have (ex: a try push's result's) says nothing.
    /// (While crossref reads the analysis, the expansions' macros instead,
    /// each expansion's comma-separated, joined by newlines.)
    #[serde(default, skip_serializing_if = "Ustr::is_empty")]
    pub ppx: Ustr,
    /// Its other contexts' symbols (see `AnalysisTarget::also_contextsyms`),
    /// joined by newlines like `pp`; an array in JSON.
    #[serde(
        rename = "alsocontextsyms",
        default,
        skip_serializing_if = "Ustr::is_empty",
        with = "pp_stack"
    )]
    pub also_contextsyms: Ustr,
}

impl SearchResult {
    /// `also_contextsyms`' symbols.
    pub fn also_contexts(&self) -> impl Iterator<Item = Ustr> + '_ {
        self.also_contextsyms
            .split('\n')
            .filter(|sym| !sym.is_empty())
            .map(<Ustr as From<&str>>::from)
    }

    /// `ctxtra`'s keys.
    pub fn ctxtra_stack(&self) -> Vec<String> {
        if self.ctxtra.is_empty() {
            return vec![];
        }
        self.ctxtra.split('\n').map(str::to_string).collect()
    }

    /// `pp`'s conditions.
    pub fn pp_stack(&self) -> Vec<String> {
        if self.pp.is_empty() {
            return vec![];
        }
        self.pp.split('\n').map(str::to_string).collect()
    }
}

/// `SearchResult::pp` as a JSON array.
mod pp_stack {
    use super::Ustr;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(pp: &Ustr, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(pp.split('\n'))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Ustr, D::Error> {
        let stack: Vec<String> = Vec::deserialize(deserializer)?;
        Ok(Ustr::from(stack.join("\n").as_str()))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PathSearchResult {
    pub path: Ustr,
    pub path_kind: Ustr,
    pub lines: Vec<SearchResult>,
    /// The tree whose file it is, if it's a linked tree's (see
    /// `CrossrefData::add_linked`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<Ustr>,
}

#[cfg(not(target_arch = "wasm32"))]
pub fn collect_file_syms_from_target(
    path: &str,
    analysis: &[WithLocation<Vec<AnalysisTarget>>],
) -> Vec<String> {
    let mut file_syms = vec![];
    for datum in analysis {
        if datum.loc.lineno != 1 {
            continue;
        }

        for piece in &datum.data {
            if piece.kind != AnalysisKind::Def {
                continue;
            }
            if !piece.sym.starts_with("FILE_") {
                continue;
            }
            file_syms.push(piece.sym.to_string());
        }
    }
    if file_syms.is_empty() {
        file_syms.push(make_file_sym_from_path(path));
    }
    file_syms
}

#[cfg(not(target_arch = "wasm32"))]
pub fn collect_file_syms_from_source(
    path: &str,
    analysis: &[WithLocation<Vec<AnalysisSource>>],
) -> Vec<String> {
    let mut file_syms = vec![];
    for datum in analysis {
        if datum.loc.lineno != 1 {
            continue;
        }

        for piece in &datum.data {
            if piece.syntax.len() != 2 {
                continue;
            }
            if piece.syntax[0] != "def" {
                continue;
            }
            if piece.syntax[1] != "file" {
                continue;
            }

            for sym in &piece.sym {
                if !sym.starts_with("FILE_") {
                    continue;
                }
                file_syms.push(sym.to_string());
            }
        }
    }
    if file_syms.is_empty() {
        file_syms.push(make_file_sym_from_path(path));
    }
    file_syms
}

#[cfg(test)]
mod merge_tests {
    use super::*;
    use serde_json::json;

    fn source(value: Value) -> AnalysisSource {
        from_value(value).unwrap()
    }

    /// `merge_all` makes what `merge`ing each in turn does.
    fn assert_merges_alike(records: Vec<AnalysisSource>) {
        let mut in_turn = records[0].clone();
        for other in &records[1..] {
            in_turn.merge(other.clone());
        }
        let mut all = records[0].clone();
        all.merge_all(records[1..].to_vec());
        assert_eq!(
            serde_json::to_string(&in_turn).unwrap(),
            serde_json::to_string(&all).unwrap()
        );
    }

    #[test]
    fn test_merge_all() {
        // (Symbols repeated within and across records, syntax, `no_crossref`,
        // types (the first record's with one), and platforms' expansions.)
        let records = vec![
            source(
                json!({"source": 1, "syntax": "use,variable", "pretty": "variable x",
                          "sym": "a,b,a", "no_crossref": 1}),
            ),
            source(
                json!({"source": 1, "syntax": "variable", "pretty": "variable x",
                          "sym": "c,a", "type": "int",
                          "expandsTo": {"M_1": {"linux64": "1"}}}),
            ),
            source(
                json!({"source": 1, "syntax": "def,variable", "pretty": "variable x",
                          "sym": "d,b", "type": "long", "typesym": "T_long",
                          "expandsTo": {"M_1": {"win64": "2"}, "M_2": {"win64": "3"}}}),
            ),
            source(
                json!({"source": 1, "syntax": "use,variable", "pretty": "variable x",
                          "sym": "c", "no_crossref": 1,
                          "expandsTo": {"M_1": {"linux64": "4"}}}),
            ),
        ];
        assert_merges_alike(records.clone());
        assert_merges_alike(records[..2].to_vec());
        // (Confidences: some records' (each symbol at its highest), and none.)
        let mut confident = records.clone();
        confident[1].confidence = Some(vec![
            ConfidenceLevel::CppTemplateHeuristic,
            ConfidenceLevel::CppTemplateHeuristic,
        ]);
        confident[2].confidence = Some(vec![
            ConfidenceLevel::Concrete,
            ConfidenceLevel::CppTemplateHeuristic,
        ]);
        assert_merges_alike(confident.clone());
        assert_merges_alike(confident[1..].to_vec());
        let mut all = confident[0].clone();
        all.merge_all(confident[1..].to_vec());
        assert_eq!(all.sym, ["c", "d", "b", "a"].map(ustr::ustr));
        assert_eq!(
            all.confidence,
            Some(vec![
                ConfidenceLevel::Concrete,
                ConfidenceLevel::Concrete,
                ConfidenceLevel::Concrete,
                ConfidenceLevel::Concrete,
            ])
        );
        // (The record with the macro's local's 3 symbols at a location: one
        // per expansion, many times over.)
        let many: Vec<AnalysisSource> = (0..300)
            .map(|i| {
                source(
                    json!({"source": 1, "syntax": "variable", "pretty": "variable m",
                              "sym": format!("V_{}", i % 3)}),
                )
            })
            .collect();
        assert_merges_alike(many);
    }
}
