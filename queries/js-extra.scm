; Functions passed as values: `addEventListener('resize', resize)`, `arr.map(format)`.
(arguments (identifier) @name) @reference.value
; Methods and properties read as values, not called (issue #1): `assert.notCalled(c.fetch)`,
; `const fn = c.fetch`, `x = c.fetch`.
(arguments (member_expression property: (property_identifier) @name)) @reference.value
(variable_declarator value: (member_expression property: (property_identifier) @name)) @reference.value
(assignment_expression right: (member_expression property: (property_identifier) @name)) @reference.value
; Destructured: `const { fetch } = c`, `const { fetch: f } = c`. The receiver isn't next to the
; name, so aindex treats it as unknown.
(object_pattern (shorthand_property_identifier_pattern) @name) @reference.destructure
(object_pattern (pair_pattern key: (property_identifier) @name)) @reference.destructure
; Plain identifiers used as values (issue #3): `const h = helper`, `x = helper`, `return helper`,
; `{ helper }`, `{ cb: helper }`, `{ cb: c.fetch }`, `return c.fetch`.
(variable_declarator value: (identifier) @name) @reference.value
(assignment_expression right: (identifier) @name) @reference.value
(return_statement (identifier) @name) @reference.value
(return_statement (member_expression property: (property_identifier) @name)) @reference.value
(object (shorthand_property_identifier) @name) @reference.value
(pair value: (identifier) @name) @reference.value
(pair value: (member_expression property: (property_identifier) @name)) @reference.value
; A property in the middle of a chain: `stub.createSite.resolves()`, `a.b.c`.
(member_expression object: (member_expression property: (property_identifier) @name)) @reference.value
; Imports and exports: `import Header`, `import { Header as H2 }`, `export { Header }`,
; `export default Header`.
(import_clause (identifier) @name) @reference.import
(import_specifier name: (identifier) @name) @reference.import
(export_specifier name: (identifier) @name) @reference.export
(export_statement value: (identifier) @name) @reference.export
; A capitalized object used as a namespace or class (issue #4): `Card` in `Card.Body({})`,
; `Widget.create()`. Lowercase objects (`console.log`, `x.y`) are left out to keep the index small.
(member_expression object: (identifier) @name (#match? @name "^[A-Z]")) @reference.object
; Top-level variables (issue #18): `const search = { ... }`, `export const LIMIT = 10`, so a
; file's own `module.exports = { search }` binds to it. Function values are already tagged as
; functions by the upstream query, which wins; `const x = require('y')` is an import, not a
; definition.
(program (lexical_declaration (variable_declarator name: (identifier) @name value: (_)) @definition.constant) (#not-match? @definition.constant "^[\\w$]+\\s*=\\s*require\\s*\\("))
(program (variable_declaration (variable_declarator name: (identifier) @name value: (_)) @definition.constant) (#not-match? @definition.constant "^[\\w$]+\\s*=\\s*require\\s*\\("))
(program (export_statement declaration: (lexical_declaration (variable_declarator name: (identifier) @name value: (_)) @definition.constant)) (#not-match? @definition.constant "^[\\w$]+\\s*=\\s*require\\s*\\("))
