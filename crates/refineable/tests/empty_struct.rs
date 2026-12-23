extern crate gpui_refineable as refineable;

use refineable::{IsEmpty, Refineable};

#[derive(Clone, Refineable)]
struct PlatformOptions {
    #[cfg(any())]
    platform_only: u32,
}

#[test]
fn cfg_emptied_struct_refinement_is_empty() {
    let _ = PlatformOptions {};
    assert!(PlatformOptionsRefinement {}.is_empty());
}
