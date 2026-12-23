use crate::{
    AnyImageCache, App, AssetLogger, Global, Image, ImageAssetLoader, ImageCacheError,
    ImgResourceLoader, RenderImage, Resource, SharedString, SharedUri, Window,
    assets::image_loader::MemoryImageLoader,
};
use gpui_util::collections::FxHashMap;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// A source of image content.
#[derive(Clone)]
pub enum ImageSource {
    /// The image content will be loaded from some resource location
    Resource(Resource),
    /// Cached image data
    Render(Arc<RenderImage>),
    /// Cached image data
    Image(Arc<Image>),
    /// A custom loading function to use
    Custom(Arc<dyn Fn(&mut Window, &mut App) -> Option<Result<Arc<RenderImage>, ImageCacheError>>>),
}

impl From<SharedUri> for ImageSource {
    fn from(value: SharedUri) -> Self {
        Self::Resource(Resource::Uri(value))
    }
}

impl From<&str> for ImageSource {
    fn from(s: &str) -> Self {
        Self::from_string(s)
    }
}

impl From<String> for ImageSource {
    #[inline]
    fn from(s: String) -> Self {
        Self::from_string(s)
    }
}

impl From<SharedString> for ImageSource {
    fn from(s: SharedString) -> Self {
        Self::from_string(s)
    }
}

impl ImageSource {
    fn from_string(s: impl AsRef<str> + Into<SharedString>) -> Self {
        let text = s.as_ref();
        if text.contains(':') && url::Url::parse(text).is_ok() {
            Self::from(SharedUri::from(s))
        } else {
            Self::Resource(Resource::Embedded(s.into()))
        }
    }
}

impl From<&Path> for ImageSource {
    fn from(value: &Path) -> Self {
        Self::Resource(value.to_path_buf().into())
    }
}

impl From<Arc<Path>> for ImageSource {
    fn from(value: Arc<Path>) -> Self {
        Self::Resource(value.into())
    }
}

impl From<PathBuf> for ImageSource {
    fn from(value: PathBuf) -> Self {
        Self::Resource(value.into())
    }
}

impl From<Arc<RenderImage>> for ImageSource {
    fn from(value: Arc<RenderImage>) -> Self {
        Self::Render(value)
    }
}

impl From<Arc<Image>> for ImageSource {
    fn from(value: Arc<Image>) -> Self {
        Self::Image(value)
    }
}

impl<F> From<F> for ImageSource
where
    F: Fn(&mut Window, &mut App) -> Option<Result<Arc<RenderImage>, ImageCacheError>> + 'static,
{
    fn from(value: F) -> Self {
        Self::Custom(Arc::new(value))
    }
}

impl ImageSource {
    pub(crate) fn use_data(
        &self,
        cache: Option<AnyImageCache>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match self {
            ImageSource::Resource(resource) => {
                if let Some(cache) = cache {
                    cache.load(resource, window, cx)
                } else {
                    window.use_asset::<ImgResourceLoader>(resource, cx)
                }
            }
            ImageSource::Custom(loading_fn) => loading_fn(window, cx),
            ImageSource::Render(data) => Some(Ok(data.to_owned())),
            ImageSource::Image(data) => {
                window.use_asset::<AssetLogger<MemoryImageLoader>>(data, cx)
            }
        }
    }

    pub(crate) fn get_data(
        &self,
        cache: Option<AnyImageCache>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match self {
            ImageSource::Resource(resource) => {
                if let Some(cache) = cache {
                    cache.load(resource, window, cx)
                } else {
                    window.get_asset::<ImgResourceLoader>(resource, cx)
                }
            }
            ImageSource::Custom(loading_fn) => loading_fn(window, cx),
            ImageSource::Render(data) => Some(Ok(data.to_owned())),
            ImageSource::Image(data) => {
                window.get_asset::<AssetLogger<MemoryImageLoader>>(data, cx)
            }
        }
    }

    /// Remove this image source from the asset system and clear any claims on its image.
    pub fn remove_asset(&self, cx: &mut App) {
        match self {
            ImageSource::Resource(resource) => {
                cx.remove_asset::<ImgResourceLoader>(resource);
                cx.remove_asset::<ImageAssetLoader>(resource);
            }
            ImageSource::Custom(_) | ImageSource::Render(_) => {}
            ImageSource::Image(data) => {
                if cx.has_global::<ImageAssetClaims>() {
                    cx.global_mut::<ImageAssetClaims>().0.remove(&data.id);
                }
                cx.remove_asset::<AssetLogger<MemoryImageLoader>>(data);
            }
        }
    }

    /// Check whether this image source is present in the asset system (loading
    /// or loaded), without fetching it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_asset_cached(&self, cx: &App) -> bool {
        match self {
            ImageSource::Resource(resource) => {
                cx.has_asset::<ImgResourceLoader>(resource)
                    || cx.has_asset::<ImageAssetLoader>(resource)
            }
            ImageSource::Custom(_) | ImageSource::Render(_) => false,
            ImageSource::Image(data) => cx.has_asset::<AssetLogger<MemoryImageLoader>>(data),
        }
    }
}

#[derive(Default)]
struct ImageAssetClaims(FxHashMap<u64, usize>);

impl Global for ImageAssetClaims {}

impl Image {
    /// Use the GPUI `use_asset` API to make this image renderable
    pub fn use_render_image(
        self: Arc<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Arc<RenderImage>> {
        ImageSource::Image(self)
            .use_data(None, window, cx)
            .and_then(|result| result.ok())
    }

    /// Use the GPUI `get_asset` API to make this image renderable
    pub fn get_render_image(
        self: Arc<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Arc<RenderImage>> {
        ImageSource::Image(self)
            .get_data(None, window, cx)
            .and_then(|result| result.ok())
    }

    /// Remove this image from the asset cache and clear all claims on it.
    pub fn remove_asset(self: Arc<Self>, cx: &mut App) {
        ImageSource::Image(self).remove_asset(cx);
    }

    /// Records a user of this image's decoded asset, so that [`Self::release_asset`] keeps
    /// the asset cached until every claim is released.
    pub fn claim_asset(&self, cx: &mut App) {
        *cx.default_global::<ImageAssetClaims>()
            .0
            .entry(self.id)
            .or_default() += 1;
    }

    /// Releases a claim from [`Self::claim_asset`], and removes the decoded asset once no
    /// claims remain.
    pub fn release_asset(self: Arc<Self>, cx: &mut App) {
        let claims = &mut cx.default_global::<ImageAssetClaims>().0;
        match claims.get_mut(&self.id) {
            Some(count) if *count > 1 => *count -= 1,
            _ => self.remove_asset(cx),
        }
    }

    /// Check whether this image is present in GPUI's asset cache (loading or
    /// loaded), without fetching it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_asset_cached(self: &Arc<Self>, cx: &App) -> bool {
        ImageSource::Image(self.clone()).is_asset_cached(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AssetSource, ImageDecodeLimits, ImageDecoder, ImageFormat, ImageFrame, NoopTextSystem,
        TestApp,
    };
    use std::{
        borrow::Cow,
        sync::atomic::{AtomicU8, Ordering},
        time::Duration,
    };

    #[test]
    fn removing_a_resource_reloads_it_through_both_image_loaders() {
        struct Assets(AtomicU8);

        impl AssetSource for Assets {
            fn load(&self, _: &str) -> crate::Result<Option<Cow<'static, [u8]>>> {
                Ok(Some(Cow::Owned(vec![self.0.load(Ordering::Relaxed)])))
            }

            fn list(&self, _: &str) -> crate::Result<Vec<SharedString>> {
                Ok(Vec::new())
            }
        }

        struct Decoder;

        impl ImageDecoder for Decoder {
            fn decode(
                &self,
                bytes: &[u8],
                _: Option<&ImageFormat>,
                _: ImageDecodeLimits,
            ) -> crate::Result<Option<RenderImage>> {
                let frame = ImageFrame::from_bgra(1, 1, vec![bytes[0], 0, 0, 255], Duration::ZERO)?;
                Ok(Some(RenderImage::from_frames([frame])))
            }
        }

        let assets = Arc::new(Assets(AtomicU8::new(17)));
        let mut app =
            TestApp::with_text_system_and_assets(Arc::new(NoopTextSystem), assets.clone());
        let resource = Resource::Embedded("logo.png".into());
        let source = ImageSource::Resource(resource.clone());
        let fetch = |cx: &mut App| {
            [
                cx.fetch_asset::<crate::ImageAssetLoader>(&resource),
                cx.fetch_asset::<ImgResourceLoader>(&resource),
            ]
            .map(|image| image.map(|image| image.unwrap().as_bytes(0).unwrap()[0]))
        };

        app.update(|cx| cx.set_image_decoder(Arc::new(Decoder)));
        assert_eq!(app.update(fetch), [None, None]);
        assets.0.store(29, Ordering::Relaxed);
        assert_eq!(app.update(fetch), [Some(17), Some(17)]);

        app.update(|cx| source.remove_asset(cx));
        app.update(fetch);
        assert_eq!(app.update(fetch), [Some(29), Some(29)]);

        app.update(|cx| {
            source.remove_asset(cx);
            assert!(!source.is_asset_cached(cx));
            assert!(
                cx.fetch_asset::<crate::ImageAssetLoader>(&resource)
                    .is_none()
            );
            assert!(source.is_asset_cached(cx));
        });
    }

    #[gpui::test]
    fn removing_an_image_resets_its_claims(cx: &mut crate::TestAppContext) {
        cx.update(|cx| {
            let image = Arc::new(Image::empty());
            image.clone().remove_asset(cx);
            assert!(!cx.has_global::<ImageAssetClaims>());

            cx.fetch_asset::<AssetLogger<MemoryImageLoader>>(&image);
            assert!(image.is_asset_cached(cx));
            image.claim_asset(cx);
            image.claim_asset(cx);
            ImageSource::Image(image.clone()).remove_asset(cx);
            assert!(!image.is_asset_cached(cx));

            cx.fetch_asset::<AssetLogger<MemoryImageLoader>>(&image);
            assert!(image.is_asset_cached(cx));
            image.claim_asset(cx);
            image.clone().release_asset(cx);
            assert!(!image.is_asset_cached(cx));
            assert!(cx.global::<ImageAssetClaims>().0.is_empty());
        });
    }

    #[test]
    fn image_source_reuses_shared_strings() {
        for (text, is_uri) in [
            ("assets/theme/backgrounds/wallpaper.png", false),
            ("assets/theme/backgrounds/a:b.png", false),
            ("https://example.com/backgrounds/wallpaper.png", true),
        ] {
            let name = SharedString::new(text);
            let source = ImageSource::from(name.clone());
            let actual = match &source {
                ImageSource::Resource(Resource::Uri(uri)) if is_uri => uri.as_str(),
                ImageSource::Resource(Resource::Embedded(path)) if !is_uri => path.as_str(),
                _ => panic!("unexpected resource for {text}"),
            };
            assert!(std::ptr::eq(actual, name.as_str()));
        }
    }
}
