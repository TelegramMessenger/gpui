use gpui::Action;

#[test]
fn boxed_action_clone_preserves_the_payload() {
    #[derive(Action, Clone, Debug, PartialEq)]
    #[action(no_json, no_register)]
    struct CopySelection {
        include_formatting: bool,
    }

    impl CopySelection {
        fn clone(&self) -> Self {
            Self {
                include_formatting: false,
            }
        }
    }

    let original = CopySelection {
        include_formatting: true,
    };
    assert!(!original.clone().include_formatting);

    let action: &dyn Action = &original;
    let cloned = action.boxed_clone();
    assert_eq!(
        cloned.as_any().downcast_ref::<CopySelection>(),
        Some(&original)
    );
}
