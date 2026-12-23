extern crate gpui_refineable as refineable;

#[derive(Clone, refineable::Refineable)]
struct Padding {
    left: u32,
}

#[derive(Clone, refineable::Refineable)]
struct Label {
    size: u32,
    #[refineable]
    padding: Padding,
}

#[test]
fn the_derive_can_be_named_by_path() {
    let label = refineable::Refineable::refined(
        Label {
            size: 12,
            padding: Padding { left: 4 },
        },
        LabelRefinement {
            size: None,
            padding: PaddingRefinement { left: Some(8) },
        },
    );

    assert_eq!(label.size, 12);
    assert_eq!(label.padding.left, 8);
}
