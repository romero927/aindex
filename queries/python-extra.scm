; Functions passed as values: `map(parse, xs)`, `Thread(target=run)` is a keyword and skipped.
(argument_list (identifier) @name) @reference.value
; Methods read as values, not called: `map(self.parse, xs)`, `f = obj.parse`.
(argument_list (attribute attribute: (identifier) @name)) @reference.value
(assignment right: (attribute attribute: (identifier) @name)) @reference.value
