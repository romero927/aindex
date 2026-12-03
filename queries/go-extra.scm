; Functions passed as values: `http.HandleFunc("/", handle)`, `sort.Slice(xs, less)`.
(argument_list (identifier) @name) @reference.value
; Methods read as values, not called: `register(w.Run)`, `f := w.Run`, `f = w.Run`.
(argument_list (selector_expression field: (field_identifier) @name)) @reference.value
(short_var_declaration right: (expression_list (selector_expression field: (field_identifier) @name))) @reference.value
(assignment_statement right: (expression_list (selector_expression field: (field_identifier) @name))) @reference.value
