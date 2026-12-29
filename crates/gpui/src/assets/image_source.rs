use crate::{
    AnyImageCache, App, AssetLogger, Global, Image, ImageCacheError, ImgResourceLoader,
    RenderImage, Resource, SharedString, SharedUri, Window,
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
        let is_windows_drive_path = matches!(
            text.as_bytes(),
            [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic()
        );
        if !is_windows_drive_path && text.contains(':') && url::Url::parse(text).is_ok() {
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
            ImageSource::Image(image) => {
                window.use_asset::<AssetLogger<MemoryImageLoader>>(image, cx)
            }
        }
    }

    /// Remove this image source from the asset system and clear any claims on its image.
    pub fn remove_asset(&self, cx: &mut App) {
        let loaded = match self {
            ImageSource::Resource(resource) => cx.loaded_asset::<ImgResourceLoader>(resource),
            ImageSource::Custom(_) | ImageSource::Render(_) => None,
            ImageSource::Image(data) => cx.loaded_asset::<AssetLogger<MemoryImageLoader>>(data),
        };
        if let Some(Err(_)) = loaded {
            cx.redraw_failed_images();
        }
        match self {
            ImageSource::Resource(resource) => {
                cx.remove_asset::<ImgResourceLoader>(resource);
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
            ImageSource::Resource(resource) => cx.has_asset::<ImgResourceLoader>(resource),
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
        window
            .get_asset::<AssetLogger<MemoryImageLoader>>(&self, cx)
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

    #[test]
    fn windows_drive_paths_stay_embedded_resources() {
        assert!(matches!(
            ImageSource::from(r"C:\images\foo.png"),
            ImageSource::Resource(Resource::Embedded(_))
        ));
        assert!(matches!(
            ImageSource::from("C:/images/foo.png"),
            ImageSource::Resource(Resource::Embedded(_))
        ));
        assert!(matches!(
            ImageSource::from("https://example.com/foo.png"),
            ImageSource::Resource(Resource::Uri(_))
        ));
    }

}
