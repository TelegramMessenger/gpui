use crate::{
    self as gpui, Context, Entity, ImageSource, IntoElement, Render, Resource, RetainAllImageCache,
    TestAppContext, Window, img,
};
use http_client::FakeHttpClient;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const IMAGE_URI: &str = "https://example.com/image.png";

struct ImageView(Option<Entity<RetainAllImageCache>>);

impl Render for ImageView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        match &self.0 {
            Some(cache) => img(IMAGE_URI).image_cache(cache),
            None => img(IMAGE_URI),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Removal {
    RemoveAsset,
    Remove,
    Clear,
}

/// Removes the failed image as soon as it renders the error, at most `left` times.
struct ImpatientView {
    cache: Entity<RetainAllImageCache>,
    removal: Removal,
    left: usize,
}

impl Render for ImpatientView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let resource = Resource::Uri(IMAGE_URI.into());
        let source = ImageSource::Resource(resource.clone());
        let failed = match self.removal {
            Removal::RemoveAsset => matches!(source.use_data(None, window, cx), Some(Err(_))),
            Removal::Remove | Removal::Clear => self.cache.update(cx, |cache, cx| {
                matches!(cache.load(&resource, window, cx), Some(Err(_)))
            }),
        };
        if failed && self.left > 0 {
            self.left -= 1;
            match self.removal {
                Removal::RemoveAsset => source.remove_asset(cx),
                Removal::Remove => self
                    .cache
                    .update(cx, |cache, cx| cache.remove(&resource, window, cx)),
                Removal::Clear => self.cache.update(cx, |cache, cx| cache.clear(window, cx)),
            }
        }
        gpui::Empty
    }
}

#[gpui::test]
fn removing_a_failed_image_while_rendering_does_not_retry_without_end(cx: &mut TestAppContext) {
    for removal in [Removal::RemoveAsset, Removal::Remove, Removal::Clear] {
        let requests = Arc::new(AtomicUsize::new(0));
        cx.update(|cx| {
            let requests = requests.clone();
            cx.set_http_client(FakeHttpClient::create(move |_| {
                requests.fetch_add(1, Ordering::SeqCst);
                async { anyhow::bail!("offline") }
            }));
        });
        let cache = cx.update(RetainAllImageCache::new);
        let (_, window) = cx.add_window_view(|_, _| ImpatientView {
            cache,
            removal,
            left: 5,
        });
        for _ in 0..8 {
            window.run_until_parked_with_frame();
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{removal:?}");
    }
}

#[gpui::test]
fn removing_a_failed_image_loads_it_again(cx: &mut TestAppContext) {
    let requests = Arc::new(AtomicUsize::new(0));
    cx.update(|cx| {
        let requests = requests.clone();
        cx.set_http_client(FakeHttpClient::create(move |_| {
            requests.fetch_add(1, Ordering::SeqCst);
            async { anyhow::bail!("offline") }
        }));
    });
    let resource = Resource::Uri(IMAGE_URI.into());
    let source = ImageSource::Resource(resource.clone());
    let cache = cx.update(RetainAllImageCache::new);
    let mut retries = Vec::new();

    let (_, mut window) = cx.add_window_view(|_, _| ImageView(None));
    window.run_until_parked_with_frame();
    assert_eq!(requests.swap(0, Ordering::SeqCst), 1);
    window.update(|_, cx| source.remove_asset(cx));
    window.run_until_parked_with_frame();
    retries.push(requests.swap(0, Ordering::SeqCst));

    let (_, mut window) = cx.add_window_view(|_, _| ImageView(Some(cache.clone())));
    window.run_until_parked_with_frame();
    assert_eq!(requests.swap(0, Ordering::SeqCst), 1);
    for clear in [false, true] {
        window.update(|window, cx| {
            cache.update(cx, |cache, cx| {
                if clear {
                    cache.clear(window, cx);
                } else {
                    cache.remove(&resource, window, cx);
                }
            })
        });
        window.run_until_parked_with_frame();
        retries.push(requests.swap(0, Ordering::SeqCst));
    }

    assert_eq!(retries, [1, 1, 1], "after remove_asset, remove and clear");
}
