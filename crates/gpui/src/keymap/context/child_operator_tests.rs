use super::{KeyBindingContextPredicate, KeyBindingContextPredicate::*};

#[test]
fn child_operator_needs_no_spaces() {
    let parse = |source: &str| KeyBindingContextPredicate::parse(source).unwrap();
    for source in ["Workspace>Editor", "Workspace> Editor", "Workspace >Editor"] {
        assert_eq!(parse(source), parse("Workspace > Editor"), "{source:?}");
    }
    assert_eq!(parse("a>!b>(c||d)"), parse("a > !b > (c || d)"));

    // Vim operators can end with the same character.
    for operator in [">", "g>", "g?", "g~"] {
        let expected = Equal("vim_operator".into(), operator.into());
        assert_eq!(parse(&format!("vim_operator == {operator}")), expected);
        assert_eq!(
            parse(&format!("(vim_operator == {operator}) && Editor")),
            And(Box::new(expected), Box::new(Identifier("Editor".into())))
        );
    }
    assert_eq!(parse("g> != a"), NotEqual("g>".into(), "a".into()));
}
