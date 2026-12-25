use std::marker::PhantomData;

use gpui::Render as RenderTrait;
use gpui_macros::Render;

#[test]
fn test_derive_render() {
    #[derive(Render)]
    struct _Element;
}

#[test]
fn test_derive_render_generics() {
    trait Assoc {
        type Item: ?Sized;
    }
    impl Assoc for i32 {
        type Item = u64;
    }

    #[derive(Render)]
    struct Generic<T>(PhantomData<T>);

    #[derive(Render)]
    struct Lifetime<'a>(PhantomData<&'a ()>);

    #[derive(Render)]
    struct UnsizedField<T: ?Sized> {
        _value: T,
    }

    #[derive(Render)]
    struct UnsizedPhantom<T: ?Sized>(PhantomData<T>);

    #[derive(Render)]
    struct WithAssoc<T: Assoc> {
        _item: T::Item,
    }

    #[derive(Render)]
    struct WithWhere<'a, T, const N: usize>(PhantomData<(&'a T, [u8; N])>)
    where
        T: Clone;

    fn assert_render<V: RenderTrait>() {}
    fn assert_generic<T: 'static>() {
        assert_render::<Generic<T>>();
        assert_render::<UnsizedField<T>>();
    }
    fn assert_unsized<T: ?Sized + 'static>() {
        assert_render::<UnsizedPhantom<T>>();
    }
    fn assert_lifetime<'a: 'static>() {
        assert_render::<Lifetime<'a>>();
    }

    assert_generic::<String>();
    assert_unsized::<str>();
    assert_lifetime::<'static>();
    assert_render::<WithAssoc<i32>>();
    assert_render::<WithWhere<'static, String, 2>>();
}
