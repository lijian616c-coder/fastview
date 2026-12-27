//! Windows 11 原生第一层现代右键菜单 COM 扩展（IExplorerCommand）
//! 配合 Sparse Package (`shell-pkg/AppxManifest.xml`)，直接将：
//! - 文件夹 / 文件夹空白处：「使用 FastView 极速图库打开」
//! - 支持的图片 / 视频 / PDF / CAD 文件：「使用 FastView 极速浏览打开 / 极速播放」
//! 提升至 Windows 11 第一层现代右键菜单（与 Bandizip / 终端 并列，无需点开“显示更多选项”），
//! 对非支持的无关文件（如 .exe / .txt / .xlsx）自动返回 ECS_HIDDEN，绝不污染右键菜单。

#[cfg(windows)]
pub mod win11_menu {
    use crate::com_server::{DLL_HMODULE, DLL_LOCKS};
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{
        CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOTIMPL, HMODULE,
    };
    use windows::Win32::System::Com::{
        CoTaskMemAlloc, CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl,
    };
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
    use windows::Win32::UI::Shell::{
        ECF_DEFAULT, ECS_ENABLED, ECS_HIDDEN, IEnumExplorerCommand, IExplorerCommand,
        IExplorerCommand_Impl, IShellItemArray, SIGDN_FILESYSPATH,
    };
    use windows_core::{BOOL, Error, GUID, IUnknown, Interface, PWSTR, Ref, Result, implement};

    /// Win11 一级右键菜单 CLSID（文件夹 / 目录空白处 -> 多核图库）: `{7F4E2B91-8A3C-4D6E-9B12-5C8A1E4F3D21}`
    pub const CLSID_FASTVIEW_MENU_DIR: GUID =
        GUID::from_u128(0x7F4E2B91_8A3C_4D6E_9B12_5C8A1E4F3D21);

    /// Win11 一级右键菜单 CLSID（图片/视频/PDF/CAD 文件 -> 极速打开）: `{7F4E2B91-8A3C-4D6E-9B12-5C8A1E4F3D22}`
    pub const CLSID_FASTVIEW_MENU_FILE: GUID =
        GUID::from_u128(0x7F4E2B91_8A3C_4D6E_9B12_5C8A1E4F3D22);

    const SUPPORTED_IMAGE_PDF_CAD_EXTS: &[&str] = &[
        "jpg", "jpeg", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "ico", "tga", "qoi",
        "hdr", "pbm", "pgm", "ppm", "pam", "svg", "heic", "heif", "hif", "avif", "pdf", "dwg",
        "dxf",
    ];

    const SUPPORTED_VIDEO_EXTS: &[&str] = &[
        "mp4", "m4v", "mpg", "mpeg", "mkv", "mov", "avi", "wmv", "flv", "webm", "ts", "mts",
        "m2ts", "rmvb", "3gp", "vob", "ogv", "f4v", "asf", "part", "crdownload", "td", "downloading",
    ];

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum MenuKind {
        Directory,
        File,
    }

    #[implement(IExplorerCommand)]
    struct FastViewExplorerCommand {
        kind: MenuKind,
    }

    impl FastViewExplorerCommand {
        fn new(kind: MenuKind) -> Self {
            DLL_LOCKS.fetch_add(1, Ordering::Relaxed);
            Self { kind }
        }
    }

    impl Drop for FastViewExplorerCommand {
        fn drop(&mut self) {
            DLL_LOCKS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl IExplorerCommand_Impl for FastViewExplorerCommand_Impl {
        fn GetTitle(&self, psiitemarray: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
            let title = match self.kind {
                MenuKind::Directory => "使用 FastView 极速图库打开",
                MenuKind::File => {
                    if let Some(p) = first_item_path(&psiitemarray) {
                        if is_video_ext(&p) {
                            "使用 FastView 极速播放"
                        } else {
                            "使用 FastView 极速浏览打开"
                        }
                    } else {
                        "使用 FastView 极速浏览打开"
                    }
                }
            };
            alloc_com_pwstr(title)
        }

        fn GetIcon(&self, _psiitemarray: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
            if let Some(exe) = fastview_exe_path() {
                alloc_com_pwstr(&format!("{},0", exe.display()))
            } else {
                Err(Error::from(E_NOTIMPL))
            }
        }

        fn GetToolTip(&self, _psiitemarray: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
            let tip = match self.kind {
                MenuKind::Directory => "用 FastView 多核并发 GPU 网格图库瞬间浏览整个文件夹",
                MenuKind::File => "用 FastView 极速浏览打开此文件",
            };
            alloc_com_pwstr(tip)
        }

        fn GetCanonicalName(&self) -> Result<GUID> {
            Ok(match self.kind {
                MenuKind::Directory => CLSID_FASTVIEW_MENU_DIR,
                MenuKind::File => CLSID_FASTVIEW_MENU_FILE,
            })
        }

        fn GetState(
            &self,
            psiitemarray: Ref<'_, IShellItemArray>,
            _foktobeslow: BOOL,
        ) -> Result<u32> {
            match self.kind {
                MenuKind::Directory => Ok(ECS_ENABLED.0 as u32),
                MenuKind::File => {
                    let Some(p) = first_item_path(&psiitemarray) else {
                        return Ok(ECS_HIDDEN.0 as u32);
                    };
                    if is_supported_file_ext(&p) {
                        Ok(ECS_ENABLED.0 as u32)
                    } else {
                        Ok(ECS_HIDDEN.0 as u32)
                    }
                }
            }
        }

        fn Invoke(
            &self,
            psiitemarray: Ref<'_, IShellItemArray>,
            _pbc: Ref<'_, IBindCtx>,
        ) -> Result<()> {
            let Some(exe) = fastview_exe_path() else {
                return Err(Error::from(windows::Win32::Foundation::E_FAIL));
            };
            let mut cmd = std::process::Command::new(&exe);
            if let Some(target) = first_item_path(&psiitemarray) {
                cmd.arg(target);
            }
            cmd.spawn()
                .map_err(|_| Error::from(windows::Win32::Foundation::E_FAIL))?;
            Ok(())
        }

        fn GetFlags(&self) -> Result<u32> {
            Ok(ECF_DEFAULT.0 as u32)
        }

        fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
            Err(Error::from(E_NOTIMPL))
        }
    }

    #[implement(IClassFactory)]
    pub struct FastViewMenuFactory {
        kind: MenuKind,
    }

    impl FastViewMenuFactory {
        pub fn new(kind: MenuKind) -> Self {
            DLL_LOCKS.fetch_add(1, Ordering::Relaxed);
            Self { kind }
        }
    }

    impl Drop for FastViewMenuFactory {
        fn drop(&mut self) {
            DLL_LOCKS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl IClassFactory_Impl for FastViewMenuFactory_Impl {
        fn CreateInstance(
            &self,
            punkouter: Ref<'_, IUnknown>,
            riid: *const GUID,
            ppvobject: *mut *mut c_void,
        ) -> Result<()> {
            if ppvobject.is_null() || riid.is_null() {
                return Err(Error::from(E_INVALIDARG));
            }
            unsafe {
                *ppvobject = std::ptr::null_mut();
            }
            if punkouter.is_some() {
                return Err(Error::from(CLASS_E_NOAGGREGATION));
            }

            let cmd: IExplorerCommand = FastViewExplorerCommand::new(self.kind).into();
            let hr = unsafe { cmd.query(riid, ppvobject) };
            if hr.is_ok() {
                Ok(())
            } else {
                Err(Error::from(hr))
            }
        }

        fn LockServer(&self, flock: BOOL) -> Result<()> {
            if flock.as_bool() {
                DLL_LOCKS.fetch_add(1, Ordering::Relaxed);
            } else {
                DLL_LOCKS.fetch_sub(1, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    fn fastview_exe_path() -> Option<PathBuf> {
        let hmod_raw = DLL_HMODULE.load(Ordering::Relaxed);
        let hmod = if hmod_raw != 0 {
            Some(HMODULE(hmod_raw as *mut c_void))
        } else {
            None
        };
        let mut buf = vec![0u16; 1024];
        let len = unsafe { GetModuleFileNameW(hmod, &mut buf) } as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        let dll_path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        let exe = dll_path.parent()?.join("fastview.exe");
        if exe.is_file() { Some(exe) } else { None }
    }

    fn first_item_path(psiitemarray: &Ref<'_, IShellItemArray>) -> Option<PathBuf> {
        let arr = psiitemarray.as_ref()?;
        unsafe {
            let count = arr.GetCount().ok()?;
            if count == 0 {
                return None;
            }
            let item = arr.GetItemAt(0).ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            if pwstr.is_null() {
                return None;
            }
            let path_str = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            path_str.map(PathBuf::from)
        }
    }

    fn is_video_ext(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| SUPPORTED_VIDEO_EXTS.contains(&s.to_ascii_lowercase().as_str()))
            .unwrap_or(false)
    }

    fn is_supported_file_ext(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        let lower = ext.to_ascii_lowercase();
        SUPPORTED_IMAGE_PDF_CAD_EXTS.contains(&lower.as_str())
            || SUPPORTED_VIDEO_EXTS.contains(&lower.as_str())
    }

    fn alloc_com_pwstr(s: &str) -> Result<PWSTR> {
        let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * std::mem::size_of::<u16>();
        let raw = unsafe { CoTaskMemAlloc(byte_len) } as *mut u16;
        if raw.is_null() {
            return Err(Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len());
        }
        Ok(PWSTR(raw))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::com_server::{DllCanUnloadNow, DllGetClassObject};
        use windows::Win32::Foundation::S_OK;

        #[test]
        fn win11_explorer_command_com_factory_and_state() {
            let _guard = crate::com_server::COM_TEST_GUARD
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // 1. 测试文件夹图库命令 CLSID
            let mut factory_ptr: *mut c_void = std::ptr::null_mut();
            let hr = unsafe {
                DllGetClassObject(&CLSID_FASTVIEW_MENU_DIR, &IClassFactory::IID, &mut factory_ptr)
            };
            assert!(hr.is_ok(), "DllGetClassObject DIR failed: {:?}", hr);
            let factory: IClassFactory = unsafe { Interface::from_raw(factory_ptr) };
            let cmd: IExplorerCommand =
                unsafe { factory.CreateInstance(None) }.expect("CreateInstance DIR failed");

            let title_pw = unsafe { cmd.GetTitle(None) }.expect("GetTitle DIR failed");
            let title = unsafe { title_pw.to_string() }.expect("title utf16");
            unsafe { CoTaskMemFree(Some(title_pw.0 as *const c_void)) };
            assert_eq!(title, "使用 FastView 极速图库打开");

            let state = unsafe { cmd.GetState(None, false) }.expect("GetState DIR failed");
            assert_eq!(state, ECS_ENABLED.0 as u32);
            assert_eq!(unsafe { cmd.GetFlags() }.unwrap(), ECF_DEFAULT.0 as u32);

            drop(cmd);
            drop(factory);

            // 2. 测试文件右键命令 CLSID（支持格式判断）
            assert!(is_supported_file_ext(Path::new("photo.HEIC")));
            assert!(is_supported_file_ext(Path::new("movie.mp4")));
            assert!(is_supported_file_ext(Path::new("plan.DWG")));
            assert!(is_supported_file_ext(Path::new("doc.pdf")));
            assert!(!is_supported_file_ext(Path::new("notes.txt")));
            assert!(!is_supported_file_ext(Path::new("setup.exe")));

            let mut f2_ptr: *mut c_void = std::ptr::null_mut();
            let hr2 = unsafe {
                DllGetClassObject(&CLSID_FASTVIEW_MENU_FILE, &IClassFactory::IID, &mut f2_ptr)
            };
            assert!(hr2.is_ok());
            let f2: IClassFactory = unsafe { Interface::from_raw(f2_ptr) };
            let cmd2: IExplorerCommand =
                unsafe { f2.CreateInstance(None) }.expect("CreateInstance FILE failed");
            // 无选中文件时应返回 ECS_HIDDEN
            let st2 = unsafe { cmd2.GetState(None, false) }.expect("GetState FILE failed");
            assert_eq!(st2, ECS_HIDDEN.0 as u32);

            drop(cmd2);
            drop(f2);
            assert_eq!(unsafe { DllCanUnloadNow() }, S_OK);
        }
    }
}
