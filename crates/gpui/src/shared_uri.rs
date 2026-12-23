use derive_more::{Deref, DerefMut};

use crate::SharedString;

/// A [`SharedString`] containing a URI.
#[derive(Deref, DerefMut, Default, PartialEq, Eq, Hash, Clone)]
pub struct SharedUri(SharedString);

impl std::fmt::Debug for SharedUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Display for SharedUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl<T: Into<SharedString>> From<T> for SharedUri {
    fn from(value: T) -> Self {
        Self(value.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_strings_are_formatted_like_str() {
        let string = SharedString::from("zed");
        let uri = SharedUri::from("zed");
        assert_eq!(
            format!("{string:>5}|{string:-<5}|{string:.1}"),
            "  zed|zed--|z"
        );
        assert_eq!(format!("{uri:>5}|{uri:-<5}|{uri:.1}"), "  zed|zed--|z");
    }
}
