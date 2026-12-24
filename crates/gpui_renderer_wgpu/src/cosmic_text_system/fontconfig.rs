//! Asks Fontconfig for the user's default family.

use fontconfig_sys::{
    FcConfigDestroy, FcConfigReference, FcConfigSubstitute, FcDefaultSubstitute, FcFontList,
    FcFontSet, FcFontSetDestroy, FcFontSort, FcMatchPattern, FcNameParse, FcObjectSetAdd,
    FcObjectSetCreate, FcObjectSetDestroy, FcPattern, FcPatternAddString, FcPatternCreate,
    FcPatternDestroy, FcPatternGetInteger, FcPatternGetString, FcResultMatch,
};
use std::{
    ffi::{CStr, OsStr},
    os::unix::ffi::OsStrExt as _,
    ptr,
};

/// The family that Fontconfig prefers for `sans-serif`, by the name in its font file.
///
/// font-kit answers this too, but it loads a configuration of its own while Fontconfig loads the
/// process's one for the functions that don't take any. This only uses the latter, and can go when
/// font-kit loads the configuration once.
pub(super) fn sans_serif_family() -> Option<String> {
    // SAFETY: Every pointer is checked before it is used, and each `Owned` lives longer than what
    // is read from it. The reference keeps the configuration alive if another thread replaces it,
    // except while Fontconfig before 2.13.93 takes it.
    let file = unsafe {
        let config = Owned::new(FcConfigReference(ptr::null_mut()), FcConfigDestroy)?;

        // Like `fc-match sans-serif`. Fontconfig takes what follows the hyphen for a size and looks
        // for `sans`, which its default rules turn into `sans-serif`.
        let wanted = Owned::new(FcNameParse(c"sans-serif".as_ptr().cast()), FcPatternDestroy)?;
        if FcConfigSubstitute(config.0, wanted.0, FcMatchPattern) == 0 {
            return None;
        }
        FcDefaultSubstitute(wanted.0);
        let mut result = FcResultMatch;
        let sorted = FcFontSort(config.0, wanted.0, 1, ptr::null_mut(), &mut result);
        let sorted = Owned::new(sorted, FcFontSetDestroy)?;
        let family = string(first(&sorted)?, c"family")?;

        let member = Owned::new(FcPatternCreate(), FcPatternDestroy)?;
        let properties = Owned::new(FcObjectSetCreate(), FcObjectSetDestroy)?;
        if FcPatternAddString(member.0, c"family".as_ptr(), family.as_ptr().cast()) == 0
            || FcObjectSetAdd(properties.0, c"file".as_ptr()) == 0
            || FcObjectSetAdd(properties.0, c"index".as_ptr()) == 0
        {
            return None;
        }
        let members = FcFontList(config.0, member.0, properties.0);
        let members = Owned::new(members, FcFontSetDestroy)?;
        let face = first(&members)?;
        let mut index = 0;
        if FcPatternGetInteger(face, c"index".as_ptr(), 0, &mut index) != FcResultMatch {
            return None;
        }
        let path = OsStr::from_bytes(string(face, c"file")?.to_bytes());
        font_kit::handle::Handle::from_path(path.into(), index.try_into().ok()?)
    };
    Some(file.load().ok()?.family_name())
}

/// A Fontconfig object with the function that frees it.
struct Owned<T>(*mut T, unsafe extern "C" fn(*mut T));

impl<T> Owned<T> {
    fn new(object: *mut T, free: unsafe extern "C" fn(*mut T)) -> Option<Self> {
        (!object.is_null()).then(|| Self(object, free))
    }
}

impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: `new` got an object that isn't null, and nothing else frees it.
        unsafe { (self.1)(self.0) }
    }
}

/// # Safety
///
/// `set` must hold a valid font set.
unsafe fn first(set: &Owned<FcFontSet>) -> Option<*mut FcPattern> {
    let set = unsafe { &*set.0 };
    (set.nfont > 0 && !set.fonts.is_null()).then(|| unsafe { *set.fonts })
}

/// # Safety
///
/// `pattern` must be valid for as long as the string is used.
unsafe fn string<'a>(pattern: *mut FcPattern, property: &CStr) -> Option<&'a CStr> {
    let mut value = ptr::null_mut();
    let result = unsafe { FcPatternGetString(pattern, property.as_ptr(), 0, &mut value) };
    (result == FcResultMatch && !value.is_null()).then(|| unsafe { CStr::from_ptr(value.cast()) })
}
