sum_tree: `TreeMap::update` changes the value in place instead of rebuilding
the tree around it, so an update no longer clones the key and value or
allocates unless the map shares its nodes with a clone.
