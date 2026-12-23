gpui: Keep live entity handles tracked when `AnyWeakEntity::assert_released`
and `WeakEntity::assert_released` panic, so subsequent leak assertions,
`App::assert_no_new_leaks`, teardown leak checks, and cloned handles retain
handle tracking and entity type names.
