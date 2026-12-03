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
