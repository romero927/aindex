; Function literals passed to a call: `http.HandleFunc("/", func(w, r) { ... })`, `t.Run(name, func(t) {})`.
(call_expression
  function: (_) @callee
  arguments: (argument_list (func_literal) @scope))
