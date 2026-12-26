//! The drop handler that Explorer creates for every paste and drop.
//!
//! Explorer first describes the drop with [`IShellExtInit`], then asks for items of its menu with [`IContextMenu`],
//! and at last runs the item that the user chose or the default one.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::{fs, process};

use anyhow::Context as _;
use cli_tools_filemove::Operation;
use cli_tools_filemove::explorer::ShellSettings;
use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOTIMPL};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl, IDataObject};
use windows::Win32::System::Registry::HKEY;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_NOVERBS, CMINVOKECOMMANDINFO, GPFIDL_DEFAULT, IContextMenu, IContextMenu_Impl, IShellExtInit,
    IShellExtInit_Impl, SHGetPathFromIDListEx,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GMDI_USEDISABLED, GetMenuDefaultItem, HMENU, InsertMenuW, MF_BYPOSITION, MF_STRING, SetMenuDefaultItem,
};
use windows_core::{BOOL, Error, GUID, HRESULT, HSTRING, IUnknown, Interface as _, PSTR, Ref, Result, implement};

use crate::data_object::{has_shell_items, report_taken_move, sources};
use crate::decision::Offer;
use crate::guard;

/// Longest path in UTF-16 units, including the zero that ends it.
const PATH_CAPACITY: usize = 0x8000;

/// Creates a handler per drop.
#[implement(IClassFactory)]
pub struct HandlerFactory;

/// Takes one drop, or leaves it to Explorer.
// The registration names the apartment of Explorer, so COM uses a handler only on the thread that made it.
#[implement(IShellExtInit, IContextMenu, Agile = false)]
pub struct DropHandler {
    /// The settings that `filemove register` stored. Without them no drop is taken.
    settings: Option<ShellSettings>,
    /// What Explorer said about the drop.
    dropped: Mutex<Option<DroppedData>>,
    /// The transfer behind the menu item.
    transfer: Mutex<Option<Transfer>>,
}

/// The data of a drop with the folder below it.
#[derive(Clone)]
struct DroppedData {
    /// The files, and who wants to hear about them.
    data: ApartmentBound,
    /// The folder, unless it is not one of the file system.
    target: Option<PathBuf>,
}

/// A data object that is used only on the thread of its handler.
#[derive(Clone)]
struct ApartmentBound(IDataObject);

/// A transfer for the window program.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Transfer {
    /// Whether the sources are kept.
    operation: Operation,
    /// The files and directories.
    sources: Vec<PathBuf>,
    /// The folder that receives them.
    target: PathBuf,
}

impl DropHandler {
    /// A handler with these settings.
    const fn new(settings: Option<ShellSettings>) -> Self {
        Self {
            settings,
            dropped: Mutex::new(None),
            transfer: Mutex::new(None),
        }
    }

    /// Decide about the drop, and add an item to the menu when it is taken. Returns the number of items.
    fn add_menu_item(&self, menu: HMENU, position: u32, first_id: u32) -> Result<u16> {
        *lock(&self.transfer) = None;
        // Explorer can call the handler again while the data is read, so the lock is not held.
        let dropped = lock(&self.dropped).clone();
        let (Some(settings), Some(dropped)) = (&self.settings, dropped) else {
            return Ok(0);
        };
        #[expect(unsafe_code, reason = "calls the Win32 menu API")]
        // SAFETY: Explorer passes its open menu.
        let default_item = unsafe { GetMenuDefaultItem(menu, 0, GMDI_USEDISABLED) };
        let offer = Offer {
            // The function returns -1 when there is no default.
            default_item: (default_item != u32::MAX).then_some(default_item),
            has_shell_items: has_shell_items(&dropped.data.0),
            sources: sources(&dropped.data.0),
            target: dropped.target,
            is_bypassed: is_key_held(settings.bypass_key),
            has_program: settings.gui.is_file(),
        };
        let (Ok(operation), Some(target)) = (offer.decide(), offer.target.clone()) else {
            return Ok(0);
        };
        let label = match operation {
            Operation::Copy => "Copy with Filemove",
            Operation::Move => "Move with Filemove",
        };
        #[expect(unsafe_code, reason = "calls the Win32 menu API")]
        // SAFETY: Explorer passes its open menu, and the label outlives the call that copies it.
        unsafe {
            InsertMenuW(
                menu,
                position,
                MF_BYPOSITION | MF_STRING,
                first_id as usize,
                &HSTRING::from(label),
            )?;
            // When this fails the item is still there to be chosen in the menu of a right button drag.
            let _ = SetMenuDefaultItem(menu, first_id, 0);
        }
        *lock(&self.transfer) = Some(Transfer {
            operation,
            sources: offer.sources,
            target,
        });
        Ok(1)
    }

    /// Hand the transfer to the window program, and tell the source of the files.
    fn start_transfer(&self) -> Result<()> {
        let transfer = lock(&self.transfer).take();
        let (Some(settings), Some(transfer)) = (&self.settings, transfer) else {
            return Err(E_FAIL.into());
        };
        transfer
            .start(&settings.gui)
            .map_err(|error| Error::new(E_FAIL, format!("{error:#}")))?;
        let dropped = lock(&self.dropped).clone();
        if transfer.operation == Operation::Move
            && let Some(dropped) = dropped
        {
            // Sources that do not take these formats do not delete anything either.
            let _ = report_taken_move(&dropped.data.0);
        }
        Ok(())
    }
}

#[expect(
    unsafe_code,
    clippy::non_send_fields_in_send_ty,
    reason = "COM keeps the object on its thread, which the compiler cannot see"
)]
// SAFETY: The class is registered for a single threaded apartment and its objects are not agile.
// COM therefore calls and releases a handler only on the thread that created it.
unsafe impl Send for ApartmentBound {}

impl Transfer {
    /// Start the window program with a list of the sources, which a command line could be too short for.
    fn start(&self, program: &Path) -> anyhow::Result<()> {
        let list = self.write_list(&std::env::temp_dir())?;
        let command = match self.operation {
            Operation::Copy => "copy-list",
            Operation::Move => "move-list",
        };
        let mut process = Command::new(program);
        process.arg(command).arg(&list).arg(&self.target);
        process.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(directory) = program.parent() {
            // Without this the program would keep the current folder of Explorer in use.
            process.current_dir(directory);
        }
        process
            .spawn()
            .map(drop)
            .inspect_err(|_| {
                let _ = fs::remove_file(&list);
            })
            .context("Failed to start the window program")
    }

    /// Write the sources to a new file, one per line. The window program deletes it.
    fn write_list(&self, directory: &Path) -> anyhow::Result<PathBuf> {
        static NEXT_NUMBER: AtomicU32 = AtomicU32::new(0);
        let mut content = String::new();
        for source in &self.sources {
            content.push_str(source.to_str().context("A path is not valid Unicode")?);
            content.push('\n');
        }
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        let list = directory.join(format!("filemove-{}-{number}.txt", process::id()));
        fs::write(&list, content).context("Failed to write the list of files")?;
        Ok(list)
    }
}

impl IClassFactory_Impl for HandlerFactory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, interface: *const GUID, object: *mut *mut c_void) -> Result<()> {
        guard(|| {
            if outer.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let handler = IShellExtInit::from(DropHandler::new(ShellSettings::load()));
            #[expect(unsafe_code, reason = "hands the object to COM")]
            // SAFETY: COM passes a valid identifier and a valid place for the result.
            unsafe { handler.query(interface, object) }.ok()
        })
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        // The library stays loaded anyway.
        Ok(())
    }
}

impl IShellExtInit_Impl for DropHandler_Impl {
    fn Initialize(&self, folder: *const ITEMIDLIST, data: Ref<IDataObject>, _: HKEY) -> Result<()> {
        guard(|| {
            let data = ApartmentBound(data.ok()?.clone());
            let target = folder_path(folder);
            *lock(&self.dropped) = Some(DroppedData { data, target });
            Ok(())
        })
    }
}

impl IContextMenu_Impl for DropHandler_Impl {
    fn QueryContextMenu(&self, menu: HMENU, position: u32, first_id: u32, last_id: u32, flags: u32) -> HRESULT {
        if flags & CMF_NOVERBS != 0 || first_id > last_id {
            return HRESULT(0);
        }
        // The result tells how many identifiers are in use. A failure takes none and leaves the menu as it is.
        guard(|| self.add_menu_item(menu, position, first_id))
            .map_or_else(|error| error.code(), |count| HRESULT(i32::from(count)))
    }

    fn InvokeCommand(&self, info: *const CMINVOKECOMMANDINFO) -> Result<()> {
        guard(|| {
            #[expect(unsafe_code, reason = "reads the structure that Explorer passes")]
            // SAFETY: Explorer passes a valid structure or null.
            let info = unsafe { info.as_ref() }.ok_or(E_INVALIDARG)?;
            // The only item has the number 0. Anything else is the name of a command, which this handler has none of.
            if !info.lpVerb.is_null() {
                return Err(E_INVALIDARG.into());
            }
            self.start_transfer()
        })
    }

    fn GetCommandString(&self, _: usize, _: u32, _: *const u32, _: PSTR, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

/// Path of a folder, unless it is not one of the file system.
fn folder_path(folder: *const ITEMIDLIST) -> Option<PathBuf> {
    if folder.is_null() {
        return None;
    }
    let mut buffer = vec![0; PATH_CAPACITY];
    #[expect(unsafe_code, reason = "calls the Win32 shell API")]
    // SAFETY: Explorer passes a valid identifier list, and the function gets the size of the buffer with it.
    let is_found = unsafe { SHGetPathFromIDListEx(folder, &mut buffer, GPFIDL_DEFAULT) }.as_bool();
    let path = buffer.split(|unit| *unit == 0).next()?;
    let path = String::from_utf16(path).ok()?;
    (is_found && !path.is_empty()).then(|| PathBuf::from(path))
}

/// Lock a value, also after a panic, since every value is replaced as a whole.
fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a key is down right now. No key has the number 0.
fn is_key_held(virtual_key: u32) -> bool {
    let Ok(virtual_key @ 1..) = i32::try_from(virtual_key) else {
        return false;
    };
    #[expect(unsafe_code, reason = "calls the Win32 keyboard API")]
    // SAFETY: The call only reads the state of a key.
    let state = unsafe { GetAsyncKeyState(virtual_key) };
    // The highest bit is set while the key is down.
    state < 0
}

#[cfg(test)]
mod test_handler {
    use std::ptr;

    use cli_tools_common::test_support::TempTree;
    use cli_tools_filemove::file_list::PREFERRED_DROP_EFFECT;
    use windows::Win32::Foundation::CLASS_E_CLASSNOTAVAILABLE;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows::Win32::UI::Shell::{
        BHID_DataObject, ILFree, IShellItem, SHCreateItemFromParsingName, SHGetIDListFromObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, CreatePopupMenu, DestroyMenu, GetMenuItemCount};

    use super::*;
    use crate::data_object::{read_effect, write};
    use crate::decision::{EXPLORER_COPY_ITEM, EXPLORER_MOVE_ITEM};
    use crate::{DllGetClassObject, HANDLER_CLASS};

    /// First identifier that Explorer leaves to the handlers.
    const FIRST_ID: u32 = 4096;

    /// A menu like the one of Explorer.
    struct DropMenu(HMENU);

    impl DropMenu {
        fn new(default_item: u32) -> Self {
            #[expect(unsafe_code, reason = "calls the Win32 menu API")]
            // SAFETY: The menu is destroyed with the value.
            unsafe {
                let menu = CreatePopupMenu().unwrap();
                for id in [EXPLORER_COPY_ITEM, EXPLORER_MOVE_ITEM, 3] {
                    AppendMenuW(menu, MF_STRING, id as usize, &HSTRING::from("item")).unwrap();
                }
                SetMenuDefaultItem(menu, default_item, 0).unwrap();
                Self(menu)
            }
        }

        /// The default item and the number of items.
        fn state(&self) -> (u32, i32) {
            #[expect(unsafe_code, reason = "calls the Win32 menu API")]
            // SAFETY: The menu is open.
            unsafe {
                (
                    GetMenuDefaultItem(self.0, 0, GMDI_USEDISABLED),
                    GetMenuItemCount(Some(self.0)),
                )
            }
        }
    }

    impl Drop for DropMenu {
        fn drop(&mut self) {
            #[expect(unsafe_code, reason = "calls the Win32 menu API")]
            // SAFETY: Nothing uses the menu anymore.
            let _ = unsafe { DestroyMenu(self.0) };
        }
    }

    /// The item of the shell for a path.
    fn shell_item(path: &Path) -> IShellItem {
        // The shell knows only backslashes.
        let path = std::path::absolute(path).unwrap();
        #[expect(unsafe_code, reason = "calls the Win32 shell API")]
        // SAFETY: Initializing COM twice on a thread is allowed, and the path outlives the call.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            SHCreateItemFromParsingName(&HSTRING::from(path.as_path()), None).unwrap()
        }
    }

    /// The data that Explorer offers for a file.
    fn data_object(path: &Path) -> IDataObject {
        #[expect(unsafe_code, reason = "calls the Win32 shell API")]
        // SAFETY: The identifier is a constant.
        unsafe { shell_item(path).BindToHandler(None, &BHID_DataObject) }.unwrap()
    }

    /// Drop a file on a folder, and return the menu of the handler.
    fn drop_file(settings: Option<ShellSettings>, file: &Path, folder: &Path) -> IContextMenu {
        let handler: IShellExtInit = DropHandler::new(settings).into();
        let data = data_object(file);
        #[expect(unsafe_code, reason = "calls the Win32 shell API")]
        // SAFETY: The identifier list is freed after its last use.
        unsafe {
            let folder = SHGetIDListFromObject(&shell_item(folder)).unwrap();
            handler.Initialize(Some(folder), &data, None).unwrap();
            ILFree(Some(folder));
        }
        handler.cast().unwrap()
    }

    /// Ask the handler for its items.
    fn query(handler: &IContextMenu, menu: &DropMenu, flags: u32) -> i32 {
        #[expect(unsafe_code, reason = "calls the handler")]
        // SAFETY: The menu is open.
        unsafe { handler.QueryContextMenu(menu.0, 0, FIRST_ID, 0x7fff, flags) }.0
    }

    /// Run the item of the handler.
    fn invoke(handler: &IContextMenu) -> Result<()> {
        #[expect(unsafe_code, reason = "calls the handler")]
        // SAFETY: The structure outlives the call.
        unsafe {
            handler.InvokeCommand(&CMINVOKECOMMANDINFO::default())
        }
    }

    /// Delete the lists that the program of [`settings`] leaves behind.
    fn delete_lists() {
        let prefix = format!("filemove-{}-", process::id());
        for entry in fs::read_dir(std::env::temp_dir()).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                fs::remove_file(entry.path()).unwrap();
            }
        }
    }

    /// Settings with a program that ends at once and ignores its arguments.
    fn settings() -> ShellSettings {
        ShellSettings {
            gui: PathBuf::from(r"C:\Windows\System32\whoami.exe"),
            bypass_key: 0,
        }
    }

    #[test]
    fn the_library_creates_only_its_own_class() {
        let create = |class: GUID| {
            let mut object = ptr::null_mut();
            #[expect(unsafe_code, reason = "calls the export")]
            // SAFETY: Every pointer is valid during the call, and the object is released by its new owner.
            unsafe {
                let result = DllGetClassObject(&raw const class, &IClassFactory::IID, &raw mut object);
                result.ok().map(|()| IClassFactory::from_raw(object))
            }
        };
        let factory = create(HANDLER_CLASS).unwrap();
        #[expect(unsafe_code, reason = "calls the factory")]
        // SAFETY: The factory is alive.
        unsafe { factory.CreateInstance::<_, IContextMenu>(None) }.unwrap();
        assert_eq!(
            create(IClassFactory::IID).unwrap_err().code(),
            CLASS_E_CLASSNOTAVAILABLE
        );
    }

    #[test]
    fn a_taken_drop_becomes_the_default_item() {
        let tree = TempTree::new();
        let file = tree.file("from/one.txt");
        let target = tree.dir("to");
        for (default_item, operation) in [
            (EXPLORER_COPY_ITEM, Operation::Copy),
            (EXPLORER_MOVE_ITEM, Operation::Move),
        ] {
            let handler = drop_file(Some(settings()), &file, &target);
            let menu = DropMenu::new(default_item);
            assert_eq!(query(&handler, &menu, 0), 1);
            assert_eq!(menu.state(), (FIRST_ID, 4));
            let object = handler.cast_object_ref::<DropHandler>().unwrap();
            let expected = Transfer {
                operation,
                sources: vec![file.clone()],
                target: target.clone(),
            };
            assert_eq!(*lock(&object.transfer), Some(expected));
        }
    }

    #[test]
    fn a_declined_drop_leaves_the_menu_alone() {
        let tree = TempTree::new();
        let file = tree.file("from/one.txt");
        let target = tree.dir("to");
        let missing = ShellSettings {
            gui: tree.join("missing.exe"),
            bypass_key: 0,
        };
        for (settings, folder, default_item) in [
            (None, target.as_path(), EXPLORER_MOVE_ITEM),
            (Some(missing), target.as_path(), EXPLORER_MOVE_ITEM),
            (Some(settings()), target.as_path(), 3),
            (Some(settings()), &tree.join("from"), EXPLORER_MOVE_ITEM),
        ] {
            let handler = drop_file(settings, &file, folder);
            let menu = DropMenu::new(default_item);
            assert_eq!(query(&handler, &menu, 0), 0);
            assert_eq!(menu.state(), (default_item, 3));
            invoke(&handler).unwrap_err();
        }
        let handler = drop_file(Some(settings()), &file, &target);
        let menu = DropMenu::new(EXPLORER_MOVE_ITEM);
        assert_eq!(query(&handler, &menu, CMF_NOVERBS), 0);
        assert_eq!(menu.state(), (EXPLORER_MOVE_ITEM, 3));
    }

    #[test]
    fn a_taken_move_is_reported_once_and_keeps_the_source() {
        let tree = TempTree::new();
        let file = tree.file("from/one.txt");
        let target = tree.dir("to");
        for is_cut in [false, true] {
            let handler = drop_file(Some(settings()), &file, &target);
            let object = handler.cast_object_ref::<DropHandler>().unwrap();
            let data = lock(&object.dropped).as_ref().unwrap().data.0.clone();
            if is_cut {
                write(&data, &HSTRING::from(PREFERRED_DROP_EFFECT), 2).unwrap();
            }
            query(&handler, &DropMenu::new(EXPLORER_MOVE_ITEM), 0);
            invoke(&handler).unwrap();
            assert_eq!(read_effect(&data, "Performed DropEffect"), Some(0));
            assert_eq!(read_effect(&data, "Logical Performed DropEffect"), Some(2));
            assert_eq!(read_effect(&data, "Paste Succeeded"), None);
            // The data objects of the shell delete their files when they are told to.
            assert!(file.exists());
            invoke(&handler).unwrap_err();
        }
        delete_lists();
    }

    #[test]
    fn the_list_names_every_source() {
        let tree = TempTree::new();
        let transfer = Transfer {
            operation: Operation::Copy,
            sources: vec![PathBuf::from(r"C:\ä one.txt"), PathBuf::from(r"C:\two")],
            target: PathBuf::from(r"D:\"),
        };
        let lists = [0, 1].map(|_| transfer.write_list(tree.path()).unwrap());
        assert_ne!(lists[0], lists[1]);
        assert_eq!(fs::read_to_string(&lists[0]).unwrap(), "C:\\ä one.txt\nC:\\two\n");
    }
}
