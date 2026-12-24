use gpui::{Action as _, actions};

#[test]
fn a_namespace_named_by_a_keyword_has_no_raw_prefix() {
    actions!(r#match, [Next]);

    assert_eq!(Next::name_for_type(), "match::Next");
    assert_eq!(Next.name(), "match::Next");
}
