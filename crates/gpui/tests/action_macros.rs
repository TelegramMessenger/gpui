use gpui::{Action, actions};
use gpui_macros::register_action;
use schemars::JsonSchema;
use serde::Deserialize;

#[test]
fn test_action_macros() {
    actions!(
        test_only,
        [
            SomeAction,
            /// Documented action
            SomeActionWithDocs,
        ]
    );

    #[derive(PartialEq, Clone, Deserialize, JsonSchema, Action)]
    #[action(namespace = test_only)]
    #[serde(deny_unknown_fields)]
    struct AnotherAction;

    #[derive(PartialEq, Clone, Action)]
    #[action(namespace = test_only)]
    struct BracedAction {}

    #[derive(PartialEq, Clone, Action)]
    #[action(namespace = test_only)]
    struct TupleAction();

    for action in [
        BracedAction::build(serde_json::Value::Null),
        TupleAction::build(serde_json::Value::Null),
    ] {
        assert!(action.is_ok());
    }

    #[derive(PartialEq, Clone, gpui::private::serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RegisterableAction {}

    register_action!(RegisterableAction);

    impl gpui::Action for RegisterableAction {
        fn boxed_clone(&self) -> Box<dyn gpui::Action> {
            unimplemented!()
        }

        fn partial_eq(&self, _action: &dyn gpui::Action) -> bool {
            unimplemented!()
        }

        fn name(&self) -> &'static str {
            unimplemented!()
        }

        fn name_for_type() -> &'static str
        where
            Self: Sized,
        {
            "RegisterableAction"
        }

        fn build(_value: serde_json::Value) -> anyhow::Result<Box<dyn gpui::Action>>
        where
            Self: Sized,
        {
            unimplemented!()
        }
    }

    actions!(outer::inner, [NestedUnitAction]);

    #[derive(PartialEq, Clone, Deserialize, JsonSchema, Action)]
    #[action(namespace = outer::inner, name = "NestedDataAction")]
    struct DataAction {
        value: String,
    }

    assert_eq!(
        NestedUnitAction::name_for_type(),
        "outer::inner::NestedUnitAction"
    );
    assert_eq!(
        DataAction::name_for_type(),
        "outer::inner::NestedDataAction"
    );
    let unit = NestedUnitAction::build(serde_json::json!({})).unwrap();
    let data = DataAction::build(serde_json::json!({"value": "value"})).unwrap();
    assert_eq!(unit.name(), NestedUnitAction::name_for_type());
    assert_eq!(data.name(), DataAction::name_for_type());
    assert_eq!(BracedAction::name_for_type(), "test_only::BracedAction");

    let registered_actions = gpui::generate_list_of_all_registered_actions().collect::<Vec<_>>();
    assert!(
        registered_actions
            .iter()
            .any(|action| action.name == "outer::inner::NestedUnitAction")
    );
    assert!(
        registered_actions
            .iter()
            .any(|action| action.name == "outer::inner::NestedDataAction")
    );
}

#[test]
fn action_documentation_keeps_the_indentation_of_its_lines() {
    /// Runs a task:
    /// - by name
    ///   - with arguments
    ///
    /// ```json
    /// {
    ///   "name": "build"
    /// }
    /// ```
    #[derive(PartialEq, Clone, Action)]
    #[action(namespace = test_only)]
    struct RunTask;

    assert_eq!(
        RunTask::documentation(),
        Some(
            "Runs a task:\n- by name\n  - with arguments\n\n```json\n{\n  \"name\": \"build\"\n}\n```"
        )
    );
}

#[test]
fn a_namespace_named_by_a_keyword_has_no_raw_prefix() {
    actions!(r#match, [Next]);
    actions!(outer::r#loop, [Previous]);

    assert_eq!(Next::name_for_type(), "match::Next");
    assert_eq!(Previous::name_for_type(), "outer::loop::Previous");
}
