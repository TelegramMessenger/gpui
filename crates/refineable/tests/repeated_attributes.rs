extern crate gpui_refineable as refineable;

use refineable::Refineable;

#[derive(Clone, Refineable)]
#[refineable(Debug)]
#[cfg_attr(all(), refineable(PartialEq))]
struct Label {
    size: u32,
}

#[test]
fn every_refineable_attribute_applies() {
    let label = Label { size: 12 };

    assert_eq!(
        label.subtract(&LabelRefinement { size: Some(12) }),
        LabelRefinement { size: None }
    );
}
