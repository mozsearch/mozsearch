//! Where values go in a JS file (the `typescript` grammar's tree of it), for
//! uses whose values must be those of the file's other uses (see
//! `QueryRule::flows_from`, ex: a blob URL's use as an image's `src`, of a
//! URL `URL.createObjectURL(...)` made), and the event listeners which uses
//! are in (see `listener_of`, ex: an image's `load` listener revoking its
//! blob URL).
//!
//! A value (an origin: ex: a `URL.createObjectURL(...)` call) is carried by
//! what holds it, in the file:
//! - a variable it's assigned to (or declared with), by its declaration's
//!   scope (its function's, or the file's; ex: `const url = ...; img.src =
//!   url;`), or a parameter of the file's functions it's passed to (by their
//!   names, ex: `this.#setURL(URL.createObjectURL(blob))`);
//! - a member it's assigned to, of `this` in its class (ex: `this.url = ...`,
//!   in one method, and `img.src = this.url`, in another), or of a variable
//!   in the variable's scope;
//! - calls of the file's functions returning it (by their names, ex:
//!   `return URL.createObjectURL(blob)`);
//! - a container it's put in (`map.set(key, url)`, `list.push(url)`), whose
//!   `get(...)`, subscripts and `for ... of` variables hold it;
//! - and expressions made of it: `await`ed, in parentheses, a template
//!   string's substitution (ex: `` `url(${url})` ``), concatenated, or a
//!   branch of a conditional.
//!
//! (A syntactic approximation: block scopes are their functions', and calls
//! are by their functions' names in the file, whatever their objects.)

use std::collections::{HashMap, HashSet};

use tree_sitter::Node;

fn is_function(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "function_expression"
            | "function"
            | "arrow_function"
            | "method_definition"
            | "generator_function_declaration"
            | "generator_function"
    )
}

fn is_scope(kind: &str) -> bool {
    is_function(kind) || kind == "program"
}

fn text<'s>(node: &Node, source: &'s str) -> &'s str {
    &source[node.byte_range()]
}

/// The first named child (but a comment).
fn first_named(node: Node) -> Option<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| child.kind() != "comment")
}

/// A call's arguments (but comments).
fn arguments(call: Node) -> Vec<Node> {
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return vec![];
    };
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() != "comment")
        .collect()
}

/// A string literal's contents.
fn string_contents<'s>(node: Node, source: &'s str) -> Option<&'s str> {
    if node.kind() != "string" {
        return None;
    }
    match first_named(node) {
        Some(fragment) if fragment.kind() == "string_fragment" => Some(text(&fragment, source)),
        Some(_) => None,
        None => Some(""),
    }
}

/// The identifiers a pattern (ex: a declarator's name, or a parameter)
/// binds.
fn pattern_names<'s>(node: Node, source: &'s str, names: &mut Vec<&'s str>) {
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => names.push(text(&node, source)),
        // (Not their default values.)
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(left) = node.child_by_field_name("left") {
                pattern_names(left, source, names);
            }
        }
        "required_parameter" | "optional_parameter" => {
            if let Some(pattern) = node
                .child_by_field_name("pattern")
                .or_else(|| node.child_by_field_name("name"))
            {
                pattern_names(pattern, source, names);
            }
        }
        "pair_pattern" => {
            if let Some(value) = node.child_by_field_name("value") {
                pattern_names(value, source, names);
            }
        }
        "object_pattern" | "array_pattern" | "rest_pattern" | "formal_parameters" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                pattern_names(child, source, names);
            }
        }
        _ => {}
    }
}

/// A function's parameters' names, in order (None for a pattern's).
fn parameter_names<'s>(function: Node, source: &'s str) -> Vec<Option<&'s str>> {
    if let Some(parameter) = function.child_by_field_name("parameter") {
        return vec![Some(text(&parameter, source))];
    }
    let Some(parameters) = function.child_by_field_name("parameters") else {
        return vec![];
    };
    let mut cursor = parameters.walk();
    parameters
        .named_children(&mut cursor)
        .filter(|parameter| parameter.kind() != "comment")
        .map(|parameter| {
            let mut names = vec![];
            pattern_names(parameter, source, &mut names);
            match names[..] {
                [name] if parameter.kind() != "object_pattern" => Some(name),
                _ => None,
            }
        })
        .collect()
}

/// The name of the function a call calls: an identifier's, or a member's
/// property's (ex: `getURL`, of `this.#cache.getURL(...)`).
fn called_name<'s>(call: Node, source: &'s str) -> Option<&'s str> {
    let function = call.child_by_field_name("function")?;
    match function.kind() {
        "identifier" => Some(text(&function, source)),
        "member_expression" => function
            .child_by_field_name("property")
            .map(|property| text(&property, source)),
        _ => None,
    }
}

/// What a value is put in, held by, or comes from, in a file (see the
/// module's comment).
enum Site<'t> {
    /// A declarator's name or an assignment's left side, and its value.
    Assign(Node<'t>, Node<'t>),
    /// A function, and a value it returns.
    Return(Node<'t>, Node<'t>),
    Call(Node<'t>),
    /// A `for ... of` loop's variables, and what it iterates over.
    ForOf(Node<'t>, Node<'t>),
}

/// The values a file's origins (nodes, ex: `URL.createObjectURL(...)` calls)
/// carry, and what holds them (see the module's comment).
pub struct ValueFlow<'t> {
    source: &'t str,
    root: Node<'t>,
    origins: HashSet<usize>,
    /// The names each scope (by its node's id) declares.
    declared: HashMap<usize, HashSet<&'t str>>,
    /// Holders, by their keys (a variable's name, or a member expression's
    /// normalized text, and their scope's node's id).
    values: HashSet<(String, usize)>,
    containers: HashSet<(String, usize)>,
    /// The names of the file's functions returning the values.
    returners: HashSet<&'t str>,
}

impl<'t> ValueFlow<'t> {
    /// The values `origins` carry in the file whose tree's root is `root`.
    pub fn new(root: Node<'t>, source: &'t str, origins: &[Node<'t>]) -> ValueFlow<'t> {
        let mut flow = ValueFlow {
            source,
            root,
            origins: origins.iter().map(|node| node.id()).collect(),
            declared: HashMap::new(),
            values: HashSet::new(),
            containers: HashSet::new(),
            returners: HashSet::new(),
        };
        // The scopes' declarations, the sites, and the functions by their
        // names.
        let mut sites: Vec<Site> = vec![];
        let mut functions: HashMap<&str, Vec<Node>> = HashMap::new();
        let mut function_names: HashMap<usize, &str> = HashMap::new();
        let mut scopes: Vec<usize> = vec![];
        let mut cursor = root.walk();
        let mut entered = true;
        loop {
            let node = cursor.node();
            if entered {
                let kind = node.kind();
                let scope = scopes.last().copied().unwrap_or(root.id());
                let declare = |flow: &mut ValueFlow<'t>, scope: usize, names: Vec<&'t str>| {
                    flow.declared.entry(scope).or_default().extend(names);
                };
                match kind {
                    "variable_declarator" => {
                        if let Some(name) = node.child_by_field_name("name") {
                            let mut names = vec![];
                            pattern_names(name, source, &mut names);
                            declare(&mut flow, scope, names);
                            if let Some(value) = node.child_by_field_name("value") {
                                if name.kind() == "identifier" {
                                    sites.push(Site::Assign(name, value));
                                    if is_function(value.kind()) {
                                        let name = text(&name, source);
                                        functions.entry(name).or_default().push(value);
                                        function_names.insert(value.id(), name);
                                    }
                                }
                            }
                        }
                    }
                    "assignment_expression" => {
                        if let (Some(left), Some(right)) = (
                            node.child_by_field_name("left"),
                            node.child_by_field_name("right"),
                        ) {
                            sites.push(Site::Assign(left, right));
                            if is_function(right.kind())
                                && let Some(property) = left.child_by_field_name("property")
                            {
                                let name = text(&property, source);
                                functions.entry(name).or_default().push(right);
                                function_names.insert(right.id(), name);
                            }
                        }
                    }
                    "public_field_definition" => {
                        if let (Some(name), Some(value)) = (
                            node.child_by_field_name("name"),
                            node.child_by_field_name("value"),
                        ) {
                            sites.push(Site::Assign(name, value));
                        }
                    }
                    "pair" => {
                        if let (Some(key), Some(value)) = (
                            node.child_by_field_name("key"),
                            node.child_by_field_name("value"),
                        ) && is_function(value.kind())
                        {
                            let name = text(&key, source);
                            functions.entry(name).or_default().push(value);
                            function_names.insert(value.id(), name);
                        }
                    }
                    "function_declaration"
                    | "generator_function_declaration"
                    | "method_definition" => {
                        if let Some(name) = node.child_by_field_name("name") {
                            let name = text(&name, source);
                            if kind != "method_definition" {
                                declare(&mut flow, scope, vec![name]);
                            }
                            functions.entry(name).or_default().push(node);
                            function_names.insert(node.id(), name);
                        }
                    }
                    "class_declaration" => {
                        if let Some(name) = node.child_by_field_name("name") {
                            declare(&mut flow, scope, vec![text(&name, source)]);
                        }
                    }
                    "import_specifier" | "namespace_import" | "import_clause" => {
                        let mut cursor = node.walk();
                        let names: Vec<&str> = node
                            .named_children(&mut cursor)
                            .filter(|child| child.kind() == "identifier")
                            .map(|child| text(&child, source))
                            .collect();
                        declare(&mut flow, root.id(), names);
                    }
                    "catch_clause" => {
                        if let Some(parameter) = node.child_by_field_name("parameter") {
                            let mut names = vec![];
                            pattern_names(parameter, source, &mut names);
                            declare(&mut flow, scope, names);
                        }
                    }
                    "for_in_statement" => {
                        if let (Some(left), Some(right)) = (
                            node.child_by_field_name("left"),
                            node.child_by_field_name("right"),
                        ) {
                            if node.child_by_field_name("kind").is_some() {
                                let mut names = vec![];
                                pattern_names(left, source, &mut names);
                                declare(&mut flow, scope, names);
                            }
                            let of = node
                                .child_by_field_name("operator")
                                .is_some_and(|operator| text(&operator, source) == "of");
                            if of {
                                sites.push(Site::ForOf(left, right));
                            }
                        }
                    }
                    "return_statement" => {
                        if let (Some(value), Some(function)) = (
                            first_named(node),
                            scopes.last().and_then(|_| enclosing_function(node)),
                        ) {
                            sites.push(Site::Return(function, value));
                        }
                    }
                    "call_expression" => sites.push(Site::Call(node)),
                    _ => {}
                }
                if is_function(kind) {
                    // (Its parameters are its own.)
                    let names: Vec<&str> = parameter_names(node, source)
                        .into_iter()
                        .flatten()
                        .collect();
                    flow.declared.entry(node.id()).or_default().extend(names);
                    if kind == "arrow_function"
                        && let Some(body) = node.child_by_field_name("body")
                        && body.kind() != "statement_block"
                    {
                        sites.push(Site::Return(node, body));
                    }
                    scopes.push(node.id());
                }
            }
            if entered && cursor.goto_first_child() {
                continue;
            }
            if is_function(cursor.node().kind()) {
                scopes.pop();
            }
            if cursor.goto_next_sibling() {
                entered = true;
                continue;
            }
            if !cursor.goto_parent() {
                break;
            }
            entered = false;
        }

        // What holds the values, until nothing more does (each round adds
        // some of the file's finitely many holders).
        for _ in 0..16 {
            let mut more = false;
            for site in &sites {
                match *site {
                    Site::Assign(target, value) => {
                        if flow.carries(value)
                            && let Some(key) = flow.holder(target)
                        {
                            more |= flow.values.insert(key);
                        }
                    }
                    Site::Return(function, value) => {
                        if let Some(name) = function_names.get(&function.id())
                            && flow.carries(value)
                        {
                            more |= flow.returners.insert(*name);
                        }
                    }
                    Site::Call(call) => {
                        let args = arguments(call);
                        let function = call.child_by_field_name("function");
                        if let Some(function) = function
                            && function.kind() == "member_expression"
                            && let (Some(object), Some(property)) = (
                                function.child_by_field_name("object"),
                                function.child_by_field_name("property"),
                            )
                        {
                            let put = match text(&property, source) {
                                "set" => args.get(1).is_some_and(|arg| flow.carries(*arg)),
                                "push" | "add" | "unshift" => {
                                    args.iter().any(|arg| flow.carries(*arg))
                                }
                                _ => false,
                            };
                            if put && let Some(key) = flow.holder(object) {
                                more |= flow.containers.insert(key);
                            }
                        }
                        let Some(name) = called_name(call, source) else {
                            continue;
                        };
                        for function in functions.get(name).into_iter().flatten() {
                            for (arg, parameter) in
                                args.iter().zip(parameter_names(*function, source))
                            {
                                if let Some(parameter) = parameter
                                    && flow.carries(*arg)
                                {
                                    more |=
                                        flow.values.insert((parameter.to_string(), function.id()));
                                }
                            }
                        }
                    }
                    Site::ForOf(left, right) => {
                        let iterated = match right.kind() {
                            "call_expression" => right
                                .child_by_field_name("function")
                                .filter(|function| function.kind() == "member_expression")
                                .filter(|function| {
                                    function.child_by_field_name("property").is_some_and(
                                        |property| {
                                            matches!(text(&property, source), "values" | "entries")
                                        },
                                    )
                                })
                                .and_then(|function| function.child_by_field_name("object")),
                            _ => Some(right),
                        };
                        if iterated
                            .and_then(|node| flow.holder(node))
                            .is_some_and(|key| flow.containers.contains(&key))
                        {
                            let mut names = vec![];
                            pattern_names(left, source, &mut names);
                            for name in names {
                                let key = (name.to_string(), flow.declaring_scope(left, name));
                                more |= flow.values.insert(key);
                            }
                        }
                    }
                }
            }
            if !more {
                break;
            }
        }
        flow
    }

    /// The scope (its node's id) which declares `name` where `node` is: the
    /// innermost function (or the file) around it declaring it, or else the
    /// file.
    fn declaring_scope(&self, node: Node, name: &str) -> usize {
        let mut current = Some(node);
        while let Some(scope) = current {
            if is_scope(scope.kind())
                && self
                    .declared
                    .get(&scope.id())
                    .is_some_and(|names| names.contains(name))
            {
                return scope.id();
            }
            current = scope.parent();
        }
        self.root.id()
    }

    /// The key of what an expression holds, if it's a variable or a member
    /// (or a class field's definition, `this`'s member).
    fn holder(&self, node: Node) -> Option<(String, usize)> {
        match node.kind() {
            "identifier" | "shorthand_property_identifier" => {
                let name = text(&node, self.source);
                Some((name.to_string(), self.declaring_scope(node, name)))
            }
            "member_expression" => {
                let normalized: String = text(&node, self.source)
                    .chars()
                    .filter(|c| !c.is_whitespace() && *c != '?')
                    .collect();
                let mut object = node;
                while object.kind() == "member_expression" {
                    object = object.child_by_field_name("object")?;
                }
                let scope = match object.kind() {
                    "this" => enclosing_class(node).map_or(self.root.id(), |class| class.id()),
                    "identifier" => self.declaring_scope(object, text(&object, self.source)),
                    _ => self.root.id(),
                };
                Some((normalized, scope))
            }
            "property_identifier" | "private_property_identifier"
                if node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "public_field_definition") =>
            {
                let class = enclosing_class(node).map_or(self.root.id(), |class| class.id());
                Some((format!("this.{}", text(&node, self.source)), class))
            }
            "non_null_expression" | "parenthesized_expression" => self.holder(first_named(node)?),
            _ => None,
        }
    }

    /// Whether an expression's value is one of the origins'.
    pub fn carries(&self, node: Node) -> bool {
        self.carries_within(node, 0)
    }

    fn carries_within(&self, node: Node, depth: u32) -> bool {
        if self.origins.contains(&node.id()) {
            return true;
        }
        if depth > 32 {
            return false;
        }
        let within =
            |node: Option<Node>| node.is_some_and(|node| self.carries_within(node, depth + 1));
        match node.kind() {
            "await_expression"
            | "parenthesized_expression"
            | "as_expression"
            | "non_null_expression"
            | "satisfies_expression"
            | "type_assertion" => within(first_named(node)),
            "template_string" => {
                let mut cursor = node.walk();
                let substitutions: Vec<Node> = node
                    .named_children(&mut cursor)
                    .filter(|child| child.kind() == "template_substitution")
                    .collect();
                substitutions
                    .into_iter()
                    .any(|substitution| within(first_named(substitution)))
            }
            "binary_expression" => {
                let operator = node
                    .child_by_field_name("operator")
                    .map(|operator| text(&operator, self.source));
                matches!(operator, Some("+" | "||" | "??"))
                    && (within(node.child_by_field_name("left"))
                        || within(node.child_by_field_name("right")))
            }
            "ternary_expression" => {
                within(node.child_by_field_name("consequence"))
                    || within(node.child_by_field_name("alternative"))
            }
            "identifier" | "shorthand_property_identifier" | "member_expression" => self
                .holder(node)
                .is_some_and(|key| self.values.contains(&key)),
            "subscript_expression" => node
                .child_by_field_name("object")
                .and_then(|object| self.holder(object))
                .is_some_and(|key| self.containers.contains(&key)),
            "call_expression" => {
                if called_name(node, self.source).is_some_and(|name| self.returners.contains(name))
                {
                    return true;
                }
                let Some(function) = node
                    .child_by_field_name("function")
                    .filter(|function| function.kind() == "member_expression")
                else {
                    return false;
                };
                let gets = function
                    .child_by_field_name("property")
                    .is_some_and(|property| matches!(text(&property, self.source), "get" | "at"));
                gets && function
                    .child_by_field_name("object")
                    .and_then(|object| self.holder(object))
                    .is_some_and(|key| self.containers.contains(&key))
            }
            _ => false,
        }
    }
}

/// The innermost function around a node.
fn enclosing_function(node: Node) -> Option<Node> {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if is_function(ancestor.kind()) {
            return Some(ancestor);
        }
        current = ancestor.parent();
    }
    None
}

/// The innermost class around a node.
fn enclosing_class(node: Node) -> Option<Node> {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if matches!(ancestor.kind(), "class_declaration" | "class") {
            return Some(ancestor);
        }
        current = ancestor.parent();
    }
    None
}

/// The event listener a node is in, if it's in a function listening for an
/// event (or in a function in one, as a callback, but not a method or named
/// function): `target.addEventListener("load", () => ...)`'s, or
/// `target.onload = () => ...`'s; as its event's name and its target's text
/// (ex: "load" and "img").
pub fn listener_of<'s>(node: Node, source: &'s str) -> Option<(&'s str, &'s str)> {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        match ancestor.kind() {
            "method_definition" | "function_declaration" | "generator_function_declaration" => {
                return None;
            }
            "arrow_function" | "function_expression" | "function" => {
                let parent = ancestor.parent()?;
                if parent.kind() == "arguments"
                    && let Some(call) = parent.parent()
                    && call.kind() == "call_expression"
                    && let Some(function) = call.child_by_field_name("function")
                    && function.kind() == "member_expression"
                    && function
                        .child_by_field_name("property")
                        .is_some_and(|property| text(&property, source) == "addEventListener")
                    && let [event, listener, ..] = arguments(call)[..]
                    && listener.id() == ancestor.id()
                    && let Some(event) = string_contents(event, source)
                    && let Some(target) = function.child_by_field_name("object")
                {
                    return Some((event, text(&target, source)));
                }
                if parent.kind() == "assignment_expression"
                    && let Some(left) = parent.child_by_field_name("left")
                    && left.kind() == "member_expression"
                    && let (Some(property), Some(target)) = (
                        left.child_by_field_name("property"),
                        left.child_by_field_name("object"),
                    )
                    && let Some(event) = text(&property, source).strip_prefix("on")
                    && !event.is_empty()
                {
                    return Some((event, text(&target, source)));
                }
            }
            _ => {}
        }
        current = ancestor.parent();
    }
    None
}

/// The id an element-getting call gets: `getElementById("ID")`'s, or
/// `querySelector("#ID")`'s (an id selector's, alone).
fn got_element_id(node: Node, source: &str) -> Option<String> {
    if node.kind() != "call_expression" {
        return None;
    }
    let name = called_name(node, source)?;
    let first = *arguments(node).first()?;
    let text = string_contents(first, source)?;
    match name {
        "getElementById" => Some(text.to_string()),
        "querySelector" => {
            let id = text.strip_prefix('#')?;
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b':')
                .then(|| id.to_string())
        }
        _ => None,
    }
}

/// The id of the element an expression is (ex: the `target` of
/// `target.addEventListener("click", ...)`): an element-getting call's (see
/// `got_element_id`), or what holds one, in the file: a variable declared
/// with or assigned one (in the innermost function around it which assigns
/// it, or else anywhere in the file), or a member of `this` assigned one
/// (ex: a lazy getter's `return (this._button =
/// document.getElementById("ID"))`), or a getter of that name returning one
/// (ex: `get _identityPopup() { return document.getElementById(...) }`).
pub fn element_id_of(node: Node, root: Node, source: &str) -> Option<String> {
    element_id_within(node, root, source, 0)
}

fn element_id_within(node: Node, root: Node, source: &str, depth: u32) -> Option<String> {
    if depth > 4 {
        return None;
    }
    if let Some(id) = got_element_id(node, source) {
        return Some(id);
    }
    let unwrapped = match node.kind() {
        "parenthesized_expression" | "non_null_expression" | "await_expression" => {
            return element_id_within(first_named(node)?, root, source, depth + 1);
        }
        "identifier" | "member_expression" => node,
        _ => return None,
    };
    let wanted: String = text(&unwrapped, source)
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '?')
        .collect();
    // (The file's assignments to it, and getters of its name, nearest the
    // expression's function first.)
    let getter_name = match unwrapped.kind() {
        "member_expression" if wanted.starts_with("this.") => unwrapped
            .child_by_field_name("property")
            .map(|property| text(&property, source).to_string()),
        _ => None,
    };
    let scopes: Vec<Node> = match unwrapped.kind() {
        "identifier" => {
            let mut scopes = vec![];
            let mut current = enclosing_function(unwrapped);
            while let Some(function) = current {
                scopes.push(function);
                current = enclosing_function(function);
            }
            scopes.push(root);
            scopes
        }
        _ => vec![root],
    };
    for scope in scopes {
        let mut found = None;
        let mut cursor = scope.walk();
        'walk: loop {
            let current = cursor.node();
            let assigned = match current.kind() {
                "variable_declarator" => current
                    .child_by_field_name("name")
                    .zip(current.child_by_field_name("value")),
                "assignment_expression" => current
                    .child_by_field_name("left")
                    .zip(current.child_by_field_name("right")),
                _ => None,
            };
            if let Some((target, value)) = assigned {
                let target_text: String = text(&target, source)
                    .chars()
                    .filter(|c| !c.is_whitespace() && *c != '?')
                    .collect();
                if target_text == wanted
                    && value.id() != node.id()
                    && let Some(id) = element_id_within(value, root, source, depth + 1)
                {
                    found = Some(id);
                    break 'walk;
                }
            }
            if let Some(name) = &getter_name
                && current.kind() == "method_definition"
                && current
                    .child_by_field_name("name")
                    .is_some_and(|method| text(&method, source) == name)
                && text(&current, source).trim_start().starts_with("get ")
                && let Some(body) = current.child_by_field_name("body")
            {
                let mut body_cursor = body.walk();
                let returns: Vec<Node> = body
                    .named_children(&mut body_cursor)
                    .filter(|statement| statement.kind() == "return_statement")
                    .filter_map(first_named)
                    .collect();
                for value in returns {
                    let value = match value.kind() {
                        "parenthesized_expression" => first_named(value).unwrap_or(value),
                        _ => value,
                    };
                    let value = match value.kind() {
                        "assignment_expression" => {
                            value.child_by_field_name("right").unwrap_or(value)
                        }
                        _ => value,
                    };
                    if let Some(id) = element_id_within(value, root, source, depth + 1) {
                        found = Some(id);
                        break 'walk;
                    }
                }
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() || cursor.node().id() == scope.id() {
                    break 'walk;
                }
            }
        }
        if found.is_some() {
            return found;
        }
    }
    None
}
