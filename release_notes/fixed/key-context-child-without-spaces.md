gpui: Read `>` in a key context predicate as the child operator without spaces
around it too. `Workspace>Editor` was one identifier that no context has, so
the binding never ran.
