gpui: Detach evicted layout nodes from retained parents when cached view
recordings drop a shared layout scope. Debug builds could panic in Taffy
layout eviction, and release builds could keep a stale parent link on a node
queued for reuse.
