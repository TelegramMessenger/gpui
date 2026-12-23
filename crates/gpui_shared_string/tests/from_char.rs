use gpui_shared_string::SharedString;

#[test]
fn single_character_preserves_utf8_at_each_length_boundary() {
    for scalar in [0, 0x7f, 0x80, 0x7ff, 0x800, 0xffff, 0x10000, 0x10ffff] {
        let ch = char::from_u32(scalar).expect("допустимое скалярное значение Unicode");
        let text = SharedString::from(ch);
        assert_eq!(text.as_str(), ch.to_string());
    }
}
