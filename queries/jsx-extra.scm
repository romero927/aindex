; JSX (JavaScript and TSX only; plain TypeScript has no JSX nodes). Components rendered as
; elements: `<Header />`, `<UI.Header>`. Lowercase names are HTML tags.
(jsx_opening_element name: (identifier) @name (#match? @name "^[A-Z]")) @reference.jsx
(jsx_self_closing_element name: (identifier) @name (#match? @name "^[A-Z]")) @reference.jsx
(jsx_opening_element name: (member_expression property: (property_identifier) @name)) @reference.jsx
(jsx_self_closing_element name: (member_expression property: (property_identifier) @name)) @reference.jsx
; Values in expression containers: `onClick={onClick}`, `{c.render}`.
(jsx_expression (identifier) @name) @reference.value
(jsx_expression (member_expression property: (property_identifier) @name)) @reference.value
