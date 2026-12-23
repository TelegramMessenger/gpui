gpui: Release an entity whose last handle was owned by an emitted event at the
end of the same update. `on_release` and `observe_release` callbacks no longer
wait for the next, unrelated update.
