extern crate gpui_refineable as refineable;

use refineable::Refineable;

#[derive(Clone, Refineable)]
#[refineable(Debug, PartialEq)]
#[cfg_attr(all(), refineable(PartialEq, Eq))]
struct Label {
    size: u32,
}

#[test]
fn every_refineable_attribute_applies() {
    let label = Label { size: 12 };
    fn requires_eq<T: Eq>(_: &T) {}
    requires_eq(&LabelRefinement::default());

    assert_eq!(
        label.subtract(&LabelRefinement { size: Some(12) }),
        LabelRefinement { size: None }
    );
}
