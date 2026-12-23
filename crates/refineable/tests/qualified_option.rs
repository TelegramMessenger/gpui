extern crate gpui_refineable as refineable;

use refineable::Refineable;

mod custom {
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Option(pub u32);
}

#[derive(Clone, Refineable)]
struct Label {
    size: std::option::Option<u32>,
    color: ::core::option::Option<u32>,
    marker: custom::Option,
}

#[test]
fn qualified_optional_fields_keep_one_layer_of_option() {
    let mut label = Label {
        size: Some(12),
        color: Some(7),
        marker: custom::Option(1),
    };
    let patch = LabelRefinement {
        size: Some(16),
        color: None,
        marker: Some(custom::Option(2)),
    };
    label.refine(&patch);
    assert_eq!(label.size, Some(16));
    assert_eq!(label.color, Some(7));
    assert_eq!(label.marker, custom::Option(2));
    assert!(label.is_superset_of(&patch));
    let rest = label.subtract(&patch);
    assert_eq!(rest.size, None);
    assert_eq!(rest.color, Some(7));
    assert_eq!(rest.marker, None);
}
