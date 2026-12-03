; JSX (JavaScript and TSX only; plain TypeScript has no JSX nodes). Components rendered as
; elements: `<Header />`, `<UI.Header>`. Lowercase names are HTML tags.
(jsx_opening_element name: (identifier) @name (#match? @name "^[A-Z]")) @reference.jsx
(jsx_self_closing_element name: (identifier) @name (#match? @name "^[A-Z]")) @reference.jsx
(jsx_opening_element name: (member_expression property: (property_identifier) @name)) @reference.jsx
(jsx_self_closing_element name: (member_expression property: (property_identifier) @name)) @reference.jsx
; Values in expression containers: `onClick={onClick}`, `{c.render}`.
(jsx_expression (identifier) @name) @reference.value
(jsx_expression (member_expression property: (property_identifier) @name)) @reference.value
; Closing tags (issue #4), so a rename sees both lines: `</Header>`, `</Card.Body>`.
(jsx_closing_element name: (identifier) @name (#match? @name "^[A-Z]")) @reference.jsx-close
(jsx_closing_element name: (member_expression property: (property_identifier) @name)) @reference.jsx-close
; The object of a member-form tag: `Card` in `<Card.Body>` and `</Card.Body>`.
(jsx_opening_element name: (member_expression object: (identifier) @name)) @reference.jsx
(jsx_self_closing_element name: (member_expression object: (identifier) @name)) @reference.jsx
(jsx_closing_element name: (member_expression object: (identifier) @name)) @reference.jsx-close
