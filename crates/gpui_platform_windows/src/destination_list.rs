use std::{mem, path::PathBuf, sync::Arc};

use itertools::Itertools;
use parking_lot::Mutex;
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, PROPERTYKEY},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, StructuredStorage::PROPVARIANT},
        UI::Shell::{
            Common::{IObjectArray, IObjectCollection},
            DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW,
            PropertiesSystem::IPropertyStore,
            ShellLink,
        },
    },
    core::{GUID, HSTRING, Interface},
};

use gpui::{Action, BackgroundExecutor, MenuItem, SharedString, Task};
use gpui_util::ResultExt;

use crate::{platform::encode_arguments, util::ComApartment};

#[derive(Default)]
pub(crate) struct JumpList {
    actions: Vec<Box<dyn Action>>,
    dock_menus: Arc<Mutex<Vec<SharedString>>>,
    recent_folders: Arc<Mutex<RecentFolders>>,
    /// Held while an update builds and commits the native list.
    committing: Arc<Mutex<()>>,
}

#[derive(Default)]
struct RecentFolders {
    folders: Vec<SmallVec<[PathBuf; 2]>>,
    /// What the user removed that `update_jump_list` hasn't returned yet. Windows only
    /// reports it until the next jump list is committed.
    removed: Vec<SmallVec<[PathBuf; 2]>>,
}

impl RecentFolders {
    fn drop_removed(&mut self) {
        self.folders.retain(|folder| !self.removed.contains(folder));
    }
}

/// Commits the jump list without the folders the user removed from it. Returns those folders
/// only if `returns_removed`, so that a dock menu change doesn't lose them.
fn publish(
    recent_folders: &Mutex<RecentFolders>,
    returns_removed: bool,
    commit: impl FnOnce(&[SmallVec<[PathBuf; 2]>]) -> anyhow::Result<Vec<SmallVec<[PathBuf; 2]>>>,
) -> Vec<SmallVec<[PathBuf; 2]>> {
    let folders = {
        let mut recent_folders = recent_folders.lock();
        recent_folders.drop_removed();
        recent_folders.folders.clone()
    };
    let removed = commit(&folders).log_err().unwrap_or_default();
    let mut recent_folders = recent_folders.lock();
    recent_folders.removed.extend(removed);
    recent_folders.drop_removed();
    if returns_removed {
        mem::take(&mut recent_folders.removed)
    } else {
        Vec::new()
    }
}

impl JumpList {
    pub(crate) fn action(&self, index: usize) -> Option<Box<dyn Action>> {
        self.actions.get(index).map(|action| action.boxed_clone())
    }

    pub(crate) fn update(
        &mut self,
        executor: BackgroundExecutor,
        menus: Vec<MenuItem>,
        entries: Option<Vec<SmallVec<[PathBuf; 2]>>>,
    ) -> Task<Vec<SmallVec<[PathBuf; 2]>>> {
        let returns_removed = entries.is_some();
        if let Some(entries) = entries {
            self.recent_folders.lock().folders = entries;
        }
        let (names, actions): (Vec<_>, _) = menus
            .into_iter()
            .filter_map(|item| match item {
                // A jump list task can't be greyed out, so a disabled one is left out.
                MenuItem::Action {
                    name,
                    action,
                    os_action: _,
                    checked: _,
                    disabled,
                } => (!disabled).then_some((name, action)),
                #[expect(deprecated, reason = "Ignore legacy system menus too")]
                MenuItem::Separator | MenuItem::Submenu(_) | MenuItem::SystemMenu(_) => {
                    log::error!("Only `MenuItem::Action` is supported for dock menu on Windows.");
                    None
                }
            })
            .unzip();
        self.actions = actions;
        *self.dock_menus.lock() = names;
        let dock_menus = self.dock_menus.clone();
        let recent_folders = self.recent_folders.clone();
        let committing = self.committing.clone();
        executor.spawn(async move {
            // Updates can run in any order, so each one commits the latest contents.
            let _committing = committing.lock();
            let names = dock_menus.lock().clone();
            publish(&recent_folders, returns_removed, |folders| {
                update_jump_list(folders, &names)
            })
        })
    }
}

// This code is based on the example from Microsoft:
// https://github.com/microsoft/Windows-classic-samples/blob/main/Samples/Win7Samples/winui/shell/appshellintegration/RecipePropertyHandler/RecipePropertyHandler.cpp
pub(crate) fn update_jump_list(
    recent_workspaces: &[SmallVec<[PathBuf; 2]>],
    dock_menus: &[SharedString],
) -> anyhow::Result<Vec<SmallVec<[PathBuf; 2]>>> {
    let _apartment = match ComApartment::new(windows::Win32::System::Com::COINIT_APARTMENTTHREADED)
    {
        Ok(apartment) => Some(apartment),
        Err(error) if error.code() == windows::Win32::Foundation::RPC_E_CHANGED_MODE => None,
        Err(error) => return Err(error.into()),
    };
    let (list, removed) = create_destination_list()?;
    fill_destination_list(&list, recent_workspaces, dock_menus, &removed)?;
    Ok(removed)
}

fn fill_destination_list(
    list: &ICustomDestinationList,
    recent_workspaces: &[SmallVec<[PathBuf; 2]>],
    dock_menus: &[SharedString],
    removed: &Vec<SmallVec<[PathBuf; 2]>>,
) -> anyhow::Result<()> {
    add_recent_folders(list, recent_workspaces, removed)?;
    add_dock_menu(list, dock_menus)?;
    unsafe { list.CommitList() }?;
    Ok(())
}

// Copied from:
// https://github.com/microsoft/windows-rs/blob/0fc3c2e5a13d4316d242bdeb0a52af611eba8bd4/crates/libs/windows/src/Windows/Win32/Storage/EnhancedStorage/mod.rs#L1881
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
    pid: 2,
};

fn create_destination_list() -> anyhow::Result<(ICustomDestinationList, Vec<SmallVec<[PathBuf; 2]>>)>
{
    let list: ICustomDestinationList =
        unsafe { CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER) }?;

    let mut slots = 0;
    let user_removed: IObjectArray = unsafe { list.BeginList(&mut slots) }?;

    let count = unsafe { user_removed.GetCount() }?;
    if count == 0 {
        return Ok((list, Vec::new()));
    }

    let mut removed = Vec::with_capacity(count as usize);
    for i in 0..count {
        let shell_link: IShellLinkW = unsafe { user_removed.GetAt(i)? };
        // The description would cut long paths, so two folders could look the same.
        let folders = folders_in_arguments(&link_arguments(&shell_link)?);
        if !folders.is_empty() {
            removed.push(folders);
        }
    }

    Ok((list, removed))
}

#[cfg(test)]
mod removed_folder_tests;

fn link_arguments(link: &IShellLinkW) -> anyhow::Result<Vec<u16>> {
    // A shortcut stores the length of its arguments in 16 bits.
    let mut buffer = vec![0; u16::MAX as usize + 1];
    // SAFETY: The link belongs to the calling thread's COM apartment.
    unsafe { link.GetArguments(&mut buffer)? };
    // Counted here rather than with ICU's `u_strlen`, which would make every app need
    // `icuuc.dll` to start, only for this.
    let length = buffer.iter().position(|&unit| unit == 0);
    buffer.truncate(length.unwrap_or(buffer.len()));
    Ok(buffer)
}

/// Reads the quoted paths that `add_recent_folders` writes. A path can't contain a quote, and
/// backslashes before the closing one may be doubled.
fn folders_in_arguments(arguments: &[u16]) -> SmallVec<[PathBuf; 2]> {
    use std::os::windows::ffi::OsStringExt as _;

    arguments
        .split(|&unit| unit == u16::from(b'"'))
        .skip(1)
        .step_by(2)
        .map(|path| {
            let backslashes = path
                .iter()
                .rev()
                .take_while(|&&unit| unit == u16::from(b'\\'))
                .count();
            std::ffi::OsString::from_wide(&path[..path.len() - backslashes / 2]).into()
        })
        .collect()
}

fn add_dock_menu(list: &ICustomDestinationList, dock_menus: &[SharedString]) -> anyhow::Result<()> {
    // `AddUserTasks` rejects an empty collection.
    if dock_menus.is_empty() {
        return Ok(());
    }
    unsafe {
        let tasks: IObjectCollection =
            CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
        for (idx, name) in dock_menus.iter().enumerate() {
            let argument = HSTRING::from(format!("--dock-action {idx}"));
            let display = name.as_str();
            let description = HSTRING::from(match display {
                "New Window" => "Opens a new window",
                name => name,
            });
            let task = create_shell_link(argument, description, None, display)?;
            tasks.AddObject(&task)?;
        }
        list.AddUserTasks(&tasks)?;
        Ok(())
    }
}

fn add_recent_folders(
    list: &ICustomDestinationList,
    entries: &[SmallVec<[PathBuf; 2]>],
    removed: &Vec<SmallVec<[PathBuf; 2]>>,
) -> anyhow::Result<()> {
    unsafe {
        let tasks: IObjectCollection =
            CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;

        for folder_path in entries.iter().filter(|path| !removed.contains(path)) {
            let argument = recent_folder_arguments(folder_path);

            let description = HSTRING::from(
                folder_path
                    .iter()
                    .map(|path| path.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            // simulate folder icon
            // https://github.com/microsoft/vscode/blob/7a5dc239516a8953105da34f84bae152421a8886/src/vs/platform/workspaces/electron-main/workspacesHistoryMainService.ts#L380
            let icon = HSTRING::from("explorer.exe");

            let display = folder_path
                .iter()
                .map(|p| {
                    p.file_name()
                        .map(|name| name.to_string_lossy())
                        .unwrap_or_else(|| p.to_string_lossy())
                })
                .join(", ");

            tasks.AddObject(&create_shell_link(
                argument,
                description,
                Some(icon),
                &display,
            )?)?;
        }

        if tasks.GetCount().unwrap_or(0) > 0 {
            match list.AppendCategory(&HSTRING::from("Recent Folders"), &tasks) {
                // Windows refuses categories while the user has recently opened items turned off,
                // but still accepts the dock menu.
                Err(error) if error.code() == E_ACCESSDENIED => {
                    log::info!("Windows refused the recent folders in the jump list: {error}");
                }
                result => result?,
            }
        }
        Ok(())
    }
}

fn recent_folder_arguments(folder_path: &[PathBuf]) -> HSTRING {
    HSTRING::from(encode_arguments(folder_path))
}

fn create_shell_link(
    argument: HSTRING,
    description: HSTRING,
    icon: Option<HSTRING>,
    display: &str,
) -> anyhow::Result<IShellLinkW> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let exe_path = HSTRING::from(std::env::current_exe()?.as_os_str());
        link.SetPath(&exe_path)?;
        link.SetArguments(&argument)?;
        link.SetDescription(&description)?;
        if let Some(icon) = icon {
            link.SetIconLocation(&icon, 0)?;
        }
        let store: IPropertyStore = link.cast()?;
        let title = PROPVARIANT::from(display);
        store.SetValue(&PKEY_TITLE, &title)?;
        store.Commit()?;

        Ok(link)
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc, time::Duration};

    use gpui::{
        ForegroundSession, MenuItem, NoAction, PlatformDispatcher, Priority, RunnableVariant,
        SharedString, ThreadPriority, Unbind,
    };
    use parking_lot::Mutex;
    use smallvec::{SmallVec, smallvec};
    use windows::Win32::{
        System::{
            Com::COINIT_APARTMENTTHREADED,
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_ALL_ACCESS, RegLoadAppKeyW, RegOverridePredefKey,
            },
        },
        UI::Shell::SetCurrentProcessExplicitAppUserModelID,
    };
    use windows::core::{HSTRING, w};

    use super::{JumpList, RecentFolders, publish, recent_folder_arguments, update_jump_list};
    use crate::util::ComApartment;

    #[test]
    fn folders_the_user_removed_reach_the_app_after_a_dock_menu_change() {
        let folder = |path: &str| -> SmallVec<[PathBuf; 2]> { smallvec![PathBuf::from(path)] };
        let (kept, removed) = (folder(r"C:\kept"), folder(r"C:\removed"));
        let recent_folders = Mutex::new(RecentFolders::default());

        // The app only changes its dock menu after the user removed a folder. Windows reports
        // the removal here and forgets it once this list is committed.
        let returned = publish(&recent_folders, false, |_| Ok(vec![removed.clone()]));
        assert!(returned.is_empty());

        recent_folders.lock().folders = vec![removed.clone(), kept.clone()];
        let returned = publish(&recent_folders, true, |folders| {
            assert_eq!(folders, std::slice::from_ref(&kept));
            Ok(Vec::new())
        });
        assert_eq!(returned, [removed]);

        publish(&recent_folders, false, |folders| {
            assert_eq!(folders, std::slice::from_ref(&kept));
            Ok(Vec::new())
        });
    }

    #[test]
    fn jump_list_without_dock_menu_is_committed() -> anyhow::Result<()> {
        let _serialized = crate::WindowsPlatform::lock_desktop_for_test();
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED)?;
        update_jump_list(&[], &[])?;
        Ok(())
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn jump_list_is_committed_while_recent_items_are_off() -> anyhow::Result<()> {
        const HIVE_ENV: &str = "GPUI_JUMP_LIST_HIVE";
        const COMPLETED: &str = "The jump list was committed";

        if let Some(hive) = std::env::var_os(HIVE_ENV) {
            // Give this process its own `HKEY_CURRENT_USER`, so the user's setting isn't touched.
            let mut key = HKEY::default();
            unsafe {
                RegLoadAppKeyW(&HSTRING::from(hive), &mut key, KEY_ALL_ACCESS.0, 0, None).ok()?;
                RegOverridePredefKey(HKEY_CURRENT_USER, Some(key)).ok()?;
            }
            windows_registry::CURRENT_USER
                .create(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced")?
                .set_u32("Start_TrackDocs", 0)?;

            let _com = ComApartment::new(COINIT_APARTMENTTHREADED)?;
            update_jump_list(
                &[smallvec![PathBuf::from(r"C:\App Data")]],
                &[SharedString::from("New Window")],
            )?;
            println!("{COMPLETED}");
            return Ok(());
        }

        let directory = std::env::temp_dir().join(format!("gpui-jump-list-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let output = gpui_util::new_std_command(std::env::current_exe()?)
            .args([
                "--exact",
                "destination_list::tests::jump_list_is_committed_while_recent_items_are_off",
                "--nocapture",
            ])
            .env(HIVE_ENV, directory.join("user.dat"))
            .output();
        std::fs::remove_dir_all(&directory)?;
        let output = output?;

        // libtest also exits successfully when the exact filter matches no tests.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(COMPLETED),
            "child test did not complete (status {:?})\nstdout:\n{stdout}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        Ok(())
    }

    /// Runs background work in the reverse order, as a busy thread pool can.
    #[derive(Default)]
    struct LastFirst(Mutex<Vec<RunnableVariant>>);

    impl PlatformDispatcher for LastFirst {
        fn is_main_thread(&self) -> bool {
            true
        }
        fn dispatch(&self, runnable: RunnableVariant, _: Priority) {
            self.0.lock().push(runnable);
        }
        fn dispatch_after(&self, _: Duration, _: RunnableVariant) {
            unreachable!()
        }
        fn spawn_dedicated_thread(
            &self,
            _: String,
            _: ThreadPriority,
            _: Box<dyn FnOnce() + Send>,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn last_jump_list_update_wins() -> anyhow::Result<()> {
        let _serialized = crate::WindowsPlatform::lock_desktop_for_test();
        // Tests in other processes commit the list of the test executable.
        // SAFETY: The shell copies the static, null-terminated string.
        unsafe { SetCurrentProcessExplicitAppUserModelID(w!("gpui.tests.jump-list"))? };
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED)?;
        let dispatcher = Arc::new(LastFirst::default());
        let session = ForegroundSession::with_wake(dispatcher.clone(), || unreachable!());
        let executor = session.executor();
        let mut jump_list = JumpList::default();
        let [older, newer] =
            ["older", "newer"].map(|name| format!("gpui-{name}-{}", std::process::id()));
        for name in [&older, &newer] {
            let menu = vec![MenuItem::action(name.clone(), NoAction {})];
            jump_list
                .update(executor.background_executor(), menu, None)
                .detach();
        }
        while let Some(runnable) = { dispatcher.0.lock().pop() } {
            runnable.run();
        }

        let folder = PathBuf::from(std::env::var("APPDATA")?)
            .join(r"Microsoft\Windows\Recent\CustomDestinations");
        let mut lists = Vec::new();
        for entry in std::fs::read_dir(folder)? {
            // The shell can replace the lists of other apps at any time.
            lists.extend(std::fs::read(entry?.path()));
        }
        let is_listed = |name: &str| {
            let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            lists
                .iter()
                .any(|list| list.windows(name.len()).any(|bytes| bytes == name))
        };
        assert!(is_listed(&newer));
        assert!(!is_listed(&older));
        Ok(())
    }

    #[test]
    fn dock_menu_leaves_out_disabled_items() {
        let session =
            ForegroundSession::with_wake(Arc::new(LastFirst::default()), || unreachable!());
        let executor = session.executor();
        let mut jump_list = JumpList::default();
        let menu = vec![
            MenuItem::action("Unavailable", NoAction {}).disabled(true),
            MenuItem::action("Available", Unbind("editor::Save".into())),
        ];
        // The dispatcher only queues the commit, so no jump list is written.
        jump_list
            .update(executor.background_executor(), menu, None)
            .detach();

        assert_eq!(*jump_list.dock_menus.lock(), ["Available"]);
        assert_eq!(
            jump_list.action(0).map(|action| action.name()),
            Some("gpui::Unbind")
        );
        assert!(jump_list.action(1).is_none());
    }

    #[test]
    fn recent_folder_arguments_keep_a_drive_root_intact() {
        let arguments =
            recent_folder_arguments(&[PathBuf::from(r"D:\"), PathBuf::from(r"C:\App Data")]);
        assert_eq!(arguments, HSTRING::from(r#""D:\\" "C:\App Data""#));
    }
}

#[cfg(test)]
mod category_tests {
    use std::{cell::RefCell, ffi::c_void, rc::Rc};

    use smallvec::smallvec;
    use windows::{
        Win32::{
            Foundation::{E_FAIL, E_NOTIMPL, HLOCAL, LocalFree, S_OK},
            System::Com::COINIT_MULTITHREADED,
            UI::Shell::{CommandLineToArgvW, ICustomDestinationList_Impl, KNOWNDESTCATEGORY},
        },
        core::{HRESULT, PCWSTR, Ref, Result, implement},
    };

    use super::*;
    use crate::util::ComApartment;

    /// A destination list that answers custom categories with `category_result` and records what it
    /// accepts.
    #[implement(ICustomDestinationList)]
    struct FakeList {
        category_result: HRESULT,
        accepted: Rc<RefCell<Vec<String>>>,
    }

    impl ICustomDestinationList_Impl for FakeList_Impl {
        fn AppendCategory(&self, _: &PCWSTR, links: Ref<IObjectArray>) -> Result<()> {
            self.category_result.ok()?;
            let links = links.ok()?;
            // SAFETY: The caller passes a live array of shell links.
            for index in 0..unsafe { links.GetCount()? } {
                let mut arguments = [0; 1024];
                unsafe {
                    let link: IShellLinkW = links.GetAt(index)?;
                    link.GetArguments(&mut arguments)?;
                }
                self.accepted
                    .borrow_mut()
                    .push(format!("{:?}", parse_arguments(&arguments)));
            }
            Ok(())
        }

        fn AddUserTasks(&self, tasks: Ref<IObjectArray>) -> Result<()> {
            // SAFETY: The caller passes a live array.
            let count = unsafe { tasks.ok()?.GetCount()? };
            self.accepted.borrow_mut().push(format!("{count} tasks"));
            Ok(())
        }

        fn CommitList(&self) -> Result<()> {
            self.accepted.borrow_mut().push("commit".into());
            Ok(())
        }

        fn SetAppID(&self, _: &PCWSTR) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn BeginList(&self, _: *mut u32, _: *const GUID, _: *mut *mut c_void) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn AppendKnownCategory(&self, _: KNOWNDESTCATEGORY) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn GetRemovedDestinations(&self, _: *const GUID, _: *mut *mut c_void) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn DeleteList(&self, _: &PCWSTR) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn AbortList(&self) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
    }

    /// The arguments an app started with this null-terminated command line receives.
    fn parse_arguments(arguments: &[u16]) -> Vec<String> {
        let command_line = [&*HSTRING::from("app.exe "), arguments].concat();
        let mut count = 0;
        // SAFETY: The command line is null-terminated. The returned array holds `count` strings and
        // is freed after they're copied.
        unsafe {
            let parsed = CommandLineToArgvW(PCWSTR(command_line.as_ptr()), &mut count);
            assert!(!parsed.is_null());
            let arguments = std::slice::from_raw_parts(parsed, count as usize)[1..]
                .iter()
                .map(|argument| argument.to_string().unwrap())
                .collect();
            LocalFree(Some(HLOCAL(parsed.cast())));
            arguments
        }
    }

    fn fill_fake_list(
        category_result: HRESULT,
        folders: SmallVec<[PathBuf; 2]>,
    ) -> (anyhow::Result<()>, Vec<String>) {
        let accepted = Rc::new(RefCell::new(Vec::new()));
        let list = FakeList {
            category_result,
            accepted: accepted.clone(),
        }
        .into();
        let result = fill_destination_list(&list, &[folders], &["New Window".into()], &Vec::new());
        (result, accepted.take())
    }

    #[test]
    fn dock_menu_is_kept_when_recent_items_are_turned_off() -> anyhow::Result<()> {
        let _apartment = ComApartment::new(COINIT_MULTITHREADED)?;
        let (result, accepted) = fill_fake_list(E_ACCESSDENIED, smallvec![r"C:\code".into()]);
        result?;
        assert_eq!(accepted, ["1 tasks", "commit"]);
        Ok(())
    }

    #[test]
    fn recent_folders_open_with_their_exact_paths() -> anyhow::Result<()> {
        let _apartment = ComApartment::new(COINIT_MULTITHREADED)?;
        for folders in [
            vec![r"C:\my code\project"],
            vec![r"D:\"],
            vec![r"D:\", r"\\server\share\", r"C:\code"],
        ] {
            let (result, accepted) =
                fill_fake_list(S_OK, folders.iter().map(PathBuf::from).collect());
            result?;
            assert_eq!(accepted, [&format!("{folders:?}"), "1 tasks", "commit"]);
        }
        Ok(())
    }

    #[test]
    fn other_category_errors_are_reported() -> anyhow::Result<()> {
        let _apartment = ComApartment::new(COINIT_MULTITHREADED)?;
        let (result, accepted) = fill_fake_list(E_FAIL, smallvec![r"C:\code".into()]);
        assert!(result.is_err());
        assert!(accepted.is_empty(), "{accepted:?}");
        Ok(())
    }

    #[test]
    fn jump_list_updates_on_a_thread_without_com() -> anyhow::Result<()> {
        // The list belongs to this test executable, and is deleted again below.
        let removed = std::thread::spawn(|| update_jump_list(&[], &["commit".into()]))
            .join()
            .unwrap()?;
        assert!(removed.is_empty(), "{removed:?}");

        let _apartment = ComApartment::new(COINIT_MULTITHREADED)?;
        // SAFETY: COM is initialized on this thread.
        unsafe {
            let list: ICustomDestinationList =
                CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
            list.DeleteList(None)?;
        }
        Ok(())
    }
}
