use crate::{
    Empty, KeyDownEvent, Keystroke, PromptButton, PromptLevel, TestAppContext,
    fallback_prompt_renderer,
};

#[gpui::test]
fn escape_answers_the_fallback_prompt_with_its_cancel_button(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_prompt_builder(fallback_prompt_renderer));
    for (last_button, keys, expected) in [
        (PromptButton::cancel("Отмена"), "escape", Some(1)),
        (PromptButton::cancel("Cancel"), "tab escape", Some(1)),
        (PromptButton::cancel("Cancel"), "ctrl-escape", None),
        (PromptButton::new("No"), "escape", None),
    ] {
        let (_, ref mut cx) = cx.add_window_view(|_, _| Empty);
        let mut answer = cx.update(|window, cx| {
            let answers = [PromptButton::ok("Save"), last_button.clone()];
            window.prompt(PromptLevel::Info, "Save?", None, &answers, cx)
        });
        cx.run_until_parked();
        // The press that opened the prompt can still repeat.
        cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("escape").unwrap(),
            is_held: true,
            prefer_character_input: false,
        });
        assert_eq!(answer.try_recv(), Ok(None));
        cx.simulate_keystrokes(keys);
        assert_eq!(answer.try_recv(), Ok(expected), "{last_button:?}, {keys}");
        cx.update(|window, _| {
            assert_eq!(window.has_active_prompt(), expected.is_none());
        });
    }
}
