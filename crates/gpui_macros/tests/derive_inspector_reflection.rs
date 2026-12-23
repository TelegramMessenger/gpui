//! This code was generated using Zed Agent with Claude Opus 4.

// gate on rust-analyzer so rust-analyzer never needs to expand this macro, it takes up to 10 seconds to expand due to inefficiencies in rust-analyzers proc-macro srv
#[cfg_attr(not(rust_analyzer), gpui_macros::derive_inspector_reflection)]
trait Transform: Clone {
    /// Doubles the value
    fn double(self) -> Self;

    /// Triples the value
    fn triple(self) -> Self;

    /// Increments the value by one
    ///
    /// This method has a default implementation
    fn increment(self) -> Self {
        // Default implementation
        self.add_one()
    }

    /// Quadruples the value by doubling twice
    fn quadruple(self) -> Self {
        // Default implementation with mut self
        self.double().double()
    }

    // These methods will be filtered out:
    #[allow(dead_code)]
    fn add(&self, other: &Self) -> Self;
    #[allow(dead_code)]
    fn set_value(&mut self, value: i32);
    #[allow(dead_code)]
    fn get_value(&self) -> i32;

    /// Adds one to the value
    fn add_one(self) -> Self;
}

#[derive(Debug, Clone, PartialEq)]
struct Number(i32);

impl Transform for Number {
    fn double(self) -> Self {
        Number(self.0 * 2)
    }

    fn triple(self) -> Self {
        Number(self.0 * 3)
    }

    fn add(&self, other: &Self) -> Self {
        Number(self.0 + other.0)
    }

    fn set_value(&mut self, value: i32) {
        self.0 = value;
    }

    fn get_value(&self) -> i32 {
        self.0
    }

    fn add_one(self) -> Self {
        Number(self.0 + 1)
    }
}

#[cfg_attr(not(rust_analyzer), gpui_macros::derive_inspector_reflection)]
trait Motion: Sized {
    fn r#move(self) -> Self;
}

impl Motion for Number {
    fn r#move(self) -> Self {
        Number(self.0 + 1)
    }
}

#[test]
fn methods_named_like_keywords_are_found_without_the_raw_prefix() {
    let method = motion_reflection::find_method::<Number>("move").unwrap();
    assert_eq!(method.name, "move");
    assert_eq!(method.invoke(Number(1)), Number(2));
}

#[test]
fn test_derive_inspector_reflection() {
    use transform_reflection::*;

    // Get all methods that match the pattern fn(self) -> Self or fn(mut self) -> Self
    let methods = methods::<Number>();

    assert_eq!(methods.len(), 5);
    let method_names: Vec<_> = methods.iter().map(|m| m.name).collect();
    assert!(method_names.contains(&"double"));
    assert!(method_names.contains(&"triple"));
    assert!(method_names.contains(&"increment"));
    assert!(method_names.contains(&"quadruple"));
    assert!(method_names.contains(&"add_one"));

    // Invoke methods by name
    let num = Number(5);

    let doubled = find_method::<Number>("double").unwrap().invoke(num.clone());
    assert_eq!(doubled, Number(10));

    let tripled = find_method::<Number>("triple").unwrap().invoke(num.clone());
    assert_eq!(tripled, Number(15));

    let incremented = find_method::<Number>("increment")
        .unwrap()
        .invoke(num.clone());
    assert_eq!(incremented, Number(6));

    let quadrupled = find_method::<Number>("quadruple").unwrap().invoke(num);
    assert_eq!(quadrupled, Number(20));

    // Try to invoke a non-existent method
    let result = find_method::<Number>("nonexistent");
    assert!(result.is_none());

    // Chain operations
    let num = Number(10);
    let result = find_method::<Number>("double")
        .map(|m| m.invoke(num))
        .and_then(|n| find_method::<Number>("increment").map(|m| m.invoke(n)))
        .and_then(|n| find_method::<Number>("triple").map(|m| m.invoke(n)));

    assert_eq!(result, Some(Number(63))); // (10 * 2 + 1) * 3 = 63

    // Test documentationumentation capture
    let double_method = find_method::<Number>("double").unwrap();
    assert_eq!(double_method.documentation, Some("Doubles the value"));

    let triple_method = find_method::<Number>("triple").unwrap();
    assert_eq!(triple_method.documentation, Some("Triples the value"));

    let increment_method = find_method::<Number>("increment").unwrap();
    assert_eq!(
        increment_method.documentation,
        Some("Increments the value by one\n\nThis method has a default implementation")
    );

    let quadruple_method = find_method::<Number>("quadruple").unwrap();
    assert_eq!(
        quadruple_method.documentation,
        Some("Quadruples the value by doubling twice")
    );

    let add_one_method = find_method::<Number>("add_one").unwrap();
    assert_eq!(add_one_method.documentation, Some("Adds one to the value"));
}

#[cfg_attr(not(rust_analyzer), gpui_macros::derive_inspector_reflection)]
trait Tag: Sized {
    fn tagged(self) -> Self;
    #[allow(dead_code)]
    fn tagged_with<T: 'static>(self) -> Self;
    #[allow(dead_code)]
    fn repeated<const COUNT: usize>(self) -> Self;
}

impl Tag for Number {
    fn tagged(self) -> Self {
        self
    }

    fn tagged_with<T: 'static>(self) -> Self {
        self
    }

    fn repeated<const COUNT: usize>(self) -> Self {
        self
    }
}

#[test]
fn methods_that_need_type_or_const_arguments_are_not_reflected() {
    let methods = tag_reflection::methods::<Number>();
    let method_names: Vec<_> = methods.iter().map(|m| m.name).collect();
    assert_eq!(method_names, ["tagged"]);
}

#[cfg_attr(not(rust_analyzer), gpui_macros::derive_inspector_reflection)]
trait FilteredSignatures: Clone {
    fn by_value(self) -> Self {
        self
    }
    #[allow(clippy::needless_arbitrary_self_type)]
    fn explicit_self(self: Self) -> Self {
        self
    }
    #[allow(async_fn_in_trait, dead_code)]
    async fn async_method(self) -> Self {
        self
    }
    #[allow(dead_code, clippy::needless_arbitrary_self_type)]
    fn borrowed_self(self: &Self) -> Self {
        self.clone()
    }
    #[allow(dead_code, clippy::needless_arbitrary_self_type)]
    fn mut_borrowed_self(self: &mut Self) -> Self {
        self.clone()
    }
    #[allow(dead_code)]
    fn boxed_self(self: Box<Self>) -> Self {
        *self
    }
    #[allow(dead_code)]
    fn arc_self(self: std::sync::Arc<Self>) -> Self {
        (*self).clone()
    }
    #[allow(dead_code)]
    fn rc_self(self: std::rc::Rc<Self>) -> Self {
        (*self).clone()
    }
    #[allow(dead_code)]
    fn pinned_self(self: std::pin::Pin<&mut Self>) -> Self {
        (*self).clone()
    }
}

impl FilteredSignatures for Number {}

#[test]
fn async_and_non_self_typed_receivers_are_not_reflected() {
    let methods = filtered_signatures_reflection::methods::<Number>();
    let method_names: Vec<_> = methods.iter().map(|m| m.name).collect();
    assert_eq!(method_names, ["by_value", "explicit_self"]);
    assert_eq!(
        filtered_signatures_reflection::find_method::<Number>("by_value")
            .unwrap()
            .invoke(Number(1)),
        Number(1)
    );
    assert_eq!(
        filtered_signatures_reflection::find_method::<Number>("explicit_self")
            .unwrap()
            .invoke(Number(1)),
        Number(1)
    );
}
