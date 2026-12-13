;; PHP containers, for the history tokenizer (see cst_tokenizer.rs), with
;; tree-sitter-php: classes, interfaces, traits and enums, their methods,
;; properties, constants and enum cases, and functions.  (Namespaces are
;; containers only in their block form, `namespace Foo { ... }`; the statement
;; form, `namespace Foo;`, isn't a block.  Closures and arrow functions, which
;; have no names, aren't containers.)

(([
  (class_declaration name: (name) @name)
  (interface_declaration name: (name) @name)
  (trait_declaration name: (name) @name)
] @container)
  (#set! structure.kind "class"))

(((enum_declaration
    name: (name) @name) @container)
  (#set! structure.kind "enum"))

(([
  (method_declaration name: (name) @name)
  (function_definition name: (name) @name)
] @container)
  (#set! structure.kind "method"))

;; (With more than one element, ex: `private $a, $b;`, the first names it, as
;; Java's fields' first declarator does.  The name is the variable's without
;; its `$`.)
(((property_declaration
    (property_element
      name: (variable_name (name) @name))) @container)
  (#set! structure.kind "field"))

(((const_declaration
    (const_element (name) @name)) @container)
  (#set! structure.kind "field"))

(((enum_case
    name: (name) @name) @container)
  (#set! structure.kind "field"))

(((namespace_definition
    name: (namespace_name) @name
    body: (compound_statement)) @container)
  (#set! structure.kind "namespace"))
