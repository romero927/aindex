; Anonymous functions passed to a call: `onMount(() => { ... })`, `app.get('/', function () {})`.
; Tagged as a "callback" definition whose @name is the function itself; aindex names it after
; the callee (`onMount callback`) and only uses it to say which code a reference sits in.
(call_expression
  arguments: (arguments [(arrow_function) (function_expression)] @name)) @definition.callback
