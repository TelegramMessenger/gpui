use gpui::{AbsoluteLength, DefiniteLength, Length};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{from_value, json, to_value};

#[test]
fn lengths_preserve_their_units_and_diagnostics() {
    fn check<T: DeserializeOwned + Serialize + std::fmt::Debug>(
        valid: &[&str],
        invalid: &str,
        expected: &str,
    ) {
        for value in valid {
            let parsed = from_value::<T>(json!(value)).unwrap();
            assert_eq!(to_value(parsed).unwrap(), json!(value));
        }
        let error = from_value::<T>(json!(123)).unwrap_err();
        assert!(error.to_string().ends_with(expected));
        assert!(from_value::<T>(json!(invalid)).is_err());
    }

    check::<AbsoluteLength>(
        &["-2.5px", "1.25rem"],
        "25%",
        "number with 'px' or 'rem' suffix",
    );
    check::<DefiniteLength>(
        &["3rem", "12.5%"],
        "auto",
        "number with 'px', 'rem', or '%' suffix",
    );
    check::<Length>(
        &["auto", "11px", "50%"],
        "12pt",
        "'auto' or number with 'px', 'rem', or '%' suffix",
    );
}
