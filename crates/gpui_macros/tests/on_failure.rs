extern crate self as hooks;

fn r#type() {
    panic!("failure handler called");
}

#[gpui::test(on_failure = "::hooks::r#type")]
#[should_panic(expected = "failure handler called")]
fn calls_handler_with_absolute_path_and_raw_identifier() {
    panic!("test failed");
}
