; Path calls (`Foo::new()`, `Self::build()`, `mod::f()`) and turbofish calls, which the
; upstream tags query does not cover.

(call_expression
    function: (scoped_identifier
        name: (identifier) @name)) @reference.call

(call_expression
    function: (generic_function
        function: (identifier) @name)) @reference.call

(call_expression
    function: (generic_function
        function: (scoped_identifier
            name: (identifier) @name))) @reference.call

(call_expression
    function: (generic_function
        function: (field_expression
            field: (field_identifier) @name))) @reference.call
