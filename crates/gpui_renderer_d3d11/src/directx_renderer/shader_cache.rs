//! Keeps compiled effect shaders between runs. Direct3D's compiler has no cache of its own and spends seconds on the
//! shaders of an app.
//!
//! The cache can only save time: whatever is wrong with the directory or a file, the shader is compiled.

use std::{
    ffi::OsString,
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

use anyhow::{Context, Result};
use windows::{
    Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{
            FOLDERID_LocalAppData, FOLDERID_System, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
        },
    },
    core::GUID,
};

use super::effect_shaders::{COMPILE_FLAGS, COMPILER_LIBRARY, Translated};

/// Has to change with the content of the files.
const FORMAT: u32 = 1;
const EXTENSION: &str = ".dxbc";
/// When the files take more than this, the oldest are deleted until half is left.
const MAX_BYTES: u64 = 16 << 20;
/// A longer file isn't ours, and a shader that needs one isn't kept.
const MAX_FILE_BYTES: u64 = 4 << 20;

pub(super) struct ShaderCache {
    directory: PathBuf,
    compiler: CompilerFile,
    max_bytes: u64,
}

/// Tells versions of the compiler apart without loading it.
#[derive(Clone, Copy, Hash)]
struct CompilerFile {
    bytes: u64,
    modified: SystemTime,
}

impl ShaderCache {
    /// Opens the cache in `directory` and creates that if it is missing.
    pub(super) fn open(directory: &Path) -> Result<Self> {
        // Where others can write, they could have the graphics driver run their shaders in this process.
        let private = known_folder(&FOLDERID_LocalAppData)?.canonicalize()?;
        let refusal = "the directory isn't in the user's local application data";
        let directory = std::path::absolute(directory)?;
        // Look before creating anything, so that nothing appears in a place that is refused.
        let existing = directory
            .ancestors()
            .find_map(|parent| parent.canonicalize().ok());
        anyhow::ensure!(
            existing.is_some_and(|existing| existing.starts_with(&private)),
            refusal
        );
        std::fs::create_dir_all(&directory).context("creating the directory")?;
        let directory = directory.canonicalize()?;
        anyhow::ensure!(
            directory != private && directory.starts_with(&private),
            refusal
        );
        let compiler = std::fs::metadata(known_folder(&FOLDERID_System)?.join(COMPILER_LIBRARY))
            .context("looking at the compiler")?;
        Ok(Self {
            directory,
            compiler: CompilerFile {
                bytes: compiler.len(),
                modified: compiler.modified()?,
            },
            max_bytes: MAX_BYTES,
        })
    }

    /// Returns the bytecode of a shader. It is compiled only if there is no intact file with it.
    pub(super) fn bytecode(
        &self,
        shader: &Translated,
        compile: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let name = self.file_name(shader);
        if let Some(bytecode) = self.read(&name) {
            return Ok(bytecode);
        }
        let bytecode = compile()?;
        if let Err(error) = self.write(&name, &bytecode) {
            log::debug!("a compiled effect shader isn't kept: {error}");
        }
        Ok(bytecode)
    }

    /// The name stands for everything that the bytecode depends on.
    pub(super) fn file_name(&self, shader: &Translated) -> String {
        // A hasher from another version of Rust may give other names, and then the shaders are compiled once more.
        let hash = |half: u8| {
            let mut hasher = DefaultHasher::new();
            (half, FORMAT, self.compiler, COMPILE_FLAGS, shader).hash(&mut hasher);
            hasher.finish()
        };
        format!("{:016x}{:016x}{EXTENSION}", hash(0), hash(1))
    }

    fn read(&self, name: &str) -> Option<Vec<u8>> {
        let mut content = Vec::new();
        File::open(self.directory.join(name))
            .ok()?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut content)
            .ok()?;
        if content.len() as u64 > MAX_FILE_BYTES {
            return None;
        }
        let (expected, bytecode) = content.split_first_chunk()?;
        (checksum(name, bytecode) == *expected).then(|| bytecode.to_vec())
    }

    fn write(&self, name: &str, bytecode: &[u8]) -> io::Result<()> {
        static WRITTEN: AtomicU64 = AtomicU64::new(0);

        let content = [&checksum(name, bytecode), bytecode].concat();
        if content.len() as u64 > MAX_FILE_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        // Other threads and processes may read or write the same shader, so it appears under its name all at once.
        let unfinished = self.directory.join(format!(
            "{name}.{}-{}",
            std::process::id(),
            WRITTEN.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&unfinished, content)
            .and_then(|()| std::fs::rename(&unfinished, self.directory.join(name)))
            .inspect_err(|_| _ = std::fs::remove_file(&unfinished))?;
        self.make_room()
    }

    fn make_room(&self) -> io::Result<()> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&self.directory)?.flatten() {
            // What a process left unfinished when it was ended is ours too.
            let ours = entry.file_name().to_string_lossy().contains(EXTENSION);
            if ours && let Ok(metadata) = entry.metadata() {
                files.push((metadata.modified()?, metadata.len(), entry.path()));
            }
        }
        let mut bytes: u64 = files.iter().map(|(_, bytes, _)| bytes).sum();
        if bytes <= self.max_bytes {
            return Ok(());
        }
        files.sort();
        for (_, file_bytes, path) in files {
            if bytes <= self.max_bytes / 2 {
                break;
            }
            // Another process may be making room as well.
            if std::fs::remove_file(path).is_ok() {
                bytes -= file_bytes;
            }
        }
        Ok(())
    }
}

/// Includes the name, so that a file doesn't pass for another one.
fn checksum(name: &str, bytecode: &[u8]) -> [u8; 8] {
    let mut hasher = DefaultHasher::new();
    (name, bytecode).hash(&mut hasher);
    hasher.finish().to_le_bytes()
}

fn known_folder(id: &GUID) -> Result<PathBuf> {
    // SAFETY: the id outlives the call, which returns a null-terminated path for the caller to free.
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        anyhow::ensure!(!path.is_null(), "Windows gave no path");
        let folder = OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.as_ptr().cast()));
        Ok(folder.into())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{ops::Deref, time::Duration};

    use super::*;

    /// A directory that a test may use as a cache.
    pub(crate) struct TestDirectory(PathBuf);

    impl TestDirectory {
        pub(crate) fn new(test: &str) -> Result<Self> {
            let name = format!("gpui-{test}-{}", std::process::id());
            Ok(Self(known_folder(&FOLDERID_LocalAppData)?.join(name)))
        }

        fn names(&self) -> Vec<String> {
            let entries = std::fs::read_dir(&self.0).unwrap();
            let mut names: Vec<_> = entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Deref for TestDirectory {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn shader(hlsl: &str) -> Translated {
        Translated {
            hlsl: hlsl.to_owned(),
            entry_point: "main".to_owned(),
            target: c"ps_5_0",
        }
    }

    fn compiled(cache: &ShaderCache, shader: &Translated) -> bool {
        let mut compiled = false;
        let bytecode = cache.bytecode(shader, || {
            compiled = true;
            Ok(shader.hlsl.repeat(100).into_bytes())
        });
        assert_eq!(bytecode.unwrap(), shader.hlsl.repeat(100).into_bytes());
        compiled
    }

    #[test]
    fn a_shader_is_compiled_again_only_if_something_about_it_changes() -> Result<()> {
        let directory = TestDirectory::new("changed-shader")?;
        let cache = ShaderCache::open(&directory)?;
        assert!(compiled(&cache, &shader("first")));
        assert!(!compiled(&cache, &shader("first")));
        assert!(!compiled(&ShaderCache::open(&directory)?, &shader("first")));

        assert!(compiled(&cache, &shader("second")));
        let mut other = shader("first");
        other.entry_point = "other".to_owned();
        assert!(compiled(&cache, &other));
        let mut other = shader("first");
        other.target = c"vs_5_0";
        assert!(compiled(&cache, &other));

        let mut updated = ShaderCache::open(&directory)?;
        updated.compiler.bytes += 1;
        assert!(compiled(&updated, &shader("first")));
        let mut updated = ShaderCache::open(&directory)?;
        updated.compiler.modified += Duration::from_secs(1);
        assert!(compiled(&updated, &shader("first")));
        assert!(!compiled(&cache, &shader("first")));
        Ok(())
    }

    #[test]
    fn a_damaged_file_is_replaced() -> Result<()> {
        let directory = TestDirectory::new("damaged-shader")?;
        let cache = ShaderCache::open(&directory)?;
        let (shader, other) = (shader("shader"), shader("other"));
        assert!(compiled(&cache, &shader) && compiled(&cache, &other));
        let path = directory.join(cache.file_name(&shader));
        let intact = std::fs::read(&path)?;
        let mut changed = intact.clone();
        changed[intact.len() / 2] ^= 1;
        let longer = [intact.as_slice(), &[0]].concat();
        let foreign = std::fs::read(directory.join(cache.file_name(&other)))?;
        for damaged in [
            &intact[..0],
            &intact[..4],
            &intact[..8],
            &intact[..intact.len() - 1],
            &longer,
            &changed,
            &foreign,
        ] {
            std::fs::write(&path, damaged)?;
            assert!(compiled(&cache, &shader), "{} bytes", damaged.len());
            assert_eq!(std::fs::read(&path)?, intact);
            assert!(!compiled(&cache, &shader));
        }
        Ok(())
    }

    #[test]
    fn a_file_that_is_too_long_is_neither_read_nor_written() -> Result<()> {
        let directory = TestDirectory::new("long-shader")?;
        let cache = ShaderCache::open(&directory)?;
        let name = cache.file_name(&shader("long"));
        let mut bytecode = vec![7; MAX_FILE_BYTES as usize - checksum(&name, &[]).len()];
        cache.write(&name, &bytecode)?;
        assert!(cache.read(&name).as_ref() == Some(&bytecode));

        let path = directory.join(&name);
        let longer = [std::fs::read(&path)?.as_slice(), &[7]].concat();
        std::fs::write(&path, longer)?;
        assert!(cache.read(&name).is_none());

        std::fs::remove_file(&path)?;
        bytecode.push(7);
        assert!(cache.write(&name, &bytecode).is_err());
        assert!(directory.names().is_empty());
        Ok(())
    }

    #[test]
    fn caches_in_one_directory_do_not_disturb_each_other() -> Result<()> {
        let directory = TestDirectory::new("shared-shaders")?;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let cache = ShaderCache::open(&directory).unwrap();
                    let shader = shader("shared");
                    let name = cache.file_name(&shader);
                    for _ in 0..10 {
                        compiled(&cache, &shader);
                        assert!(cache.read(&name).is_some());
                        _ = cache.write(&name, &shader.hlsl.repeat(100).into_bytes());
                    }
                });
            }
        });
        assert_eq!(directory.names().len(), 1, "{:?}", directory.names());

        // A process that is reading a file gets all of it, even if another one replaces the file.
        let cache = ShaderCache::open(&directory)?;
        let shader = shader("replaced");
        assert!(compiled(&cache, &shader));
        let path = directory.join(cache.file_name(&shader));
        let intact = std::fs::read(&path)?;
        let mut reader = File::open(&path)?;
        cache.write(&cache.file_name(&shader), b"new")?;
        assert_ne!(std::fs::read(&path)?, intact);
        let mut read = Vec::new();
        reader.read_to_end(&mut read)?;
        assert_eq!(read, intact);
        Ok(())
    }

    #[test]
    fn the_oldest_files_make_room() -> Result<()> {
        let directory = TestDirectory::new("many-shaders")?;
        let mut cache = ShaderCache::open(&directory)?;
        cache.max_bytes = 4000;
        let shaders = ["1", "2", "3", "4", "5", "6"].map(|number| shader(&number.repeat(10)));
        std::fs::write(directory.join("notes.txt"), [0; 8000])?;
        let made_older = |name: &str, seconds| {
            let file = File::options().write(true).open(directory.join(name))?;
            file.set_modified(SystemTime::now() - Duration::from_secs(seconds))
        };
        let unfinished = format!("{}.1-0", cache.file_name(&shaders[0]));
        std::fs::write(directory.join(&unfinished), [0; 900])?;
        made_older(&unfinished, 100)?;
        for (shader, age) in shaders.iter().zip([60, 50, 40, 30, 20, 10]) {
            assert!(compiled(&cache, shader));
            made_older(&cache.file_name(shader), age)?;
        }
        let mut expected = [3, 4, 5]
            .map(|kept| cache.file_name(&shaders[kept]))
            .to_vec();
        expected.push("notes.txt".to_owned());
        expected.sort();
        assert_eq!(directory.names(), expected);
        Ok(())
    }

    #[test]
    fn a_shader_that_cannot_be_kept_is_compiled() -> Result<()> {
        let directory = TestDirectory::new("missing-directory")?;
        let cache = ShaderCache::open(&directory)?;
        std::fs::remove_dir_all(&*directory)?;
        assert!(compiled(&cache, &shader("shader")));
        assert!(compiled(&cache, &shader("shader")));
        assert!(
            cache
                .bytecode(&shader("shader"), || anyhow::bail!("wrong"))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn only_the_users_local_application_data_is_trusted() -> Result<()> {
        let local = known_folder(&FOLDERID_LocalAppData)?;
        let system = known_folder(&FOLDERID_System)?;
        for directory in [&local, &local.join(".."), &system] {
            assert!(ShaderCache::open(directory).is_err(), "{directory:?}");
        }
        let elsewhere = format!("../gpui-elsewhere-{}", std::process::id());
        let elsewhere = TestDirectory(local.join(elsewhere));
        for directory in [&*elsewhere, &elsewhere.join("shaders")] {
            assert!(ShaderCache::open(directory).is_err(), "{directory:?}");
            assert!(!elsewhere.exists(), "a refused directory was created");
        }
        let file = TestDirectory::new("file-instead-of-directory")?;
        std::fs::create_dir(&*file)?;
        std::fs::write(file.join("file"), [])?;
        assert!(ShaderCache::open(&file.join("file")).is_err());
        assert!(ShaderCache::open(&file).is_ok());
        Ok(())
    }
}
