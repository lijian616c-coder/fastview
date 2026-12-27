//! FastView 原生 Windows 资源管理器缩略图扩展（COM In-Proc Server DLL）
//! 实现微软标准 `IInitializeWithStream` + `IThumbnailProvider` 接口，
//! 运行于 Windows 官方隔离代理进程 `dllhost.exe` 中，零后台驻留、零内核驱动、纯 HKCU 绿色注册。

mod cad_thumb;
mod context_menu;
mod decoders;
mod pdf_thumb;

#[cfg(windows)]
pub mod com_server {
    use crate::context_menu::win11_menu::{
        CLSID_FASTVIEW_MENU_DIR, CLSID_FASTVIEW_MENU_FILE, FastViewMenuFactory, MenuKind,
    };
    use crate::decoders::{ThumbPixels, decode_stream_thumbnail};
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, S_FALSE, S_OK,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, HBITMAP,
    };
    use windows::Win32::System::Com::{
        IClassFactory, IClassFactory_Impl, IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IInitializeWithStream, IInitializeWithStream_Impl,
    };
    use windows::Win32::UI::Shell::{
        IThumbnailProvider, IThumbnailProvider_Impl, WTS_ALPHATYPE, WTSAT_ARGB, WTSAT_RGB,
    };
    use windows_core::{BOOL, Error, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

    /// FastView Thumbnail Provider 固定 CLSID: `{7F4E2B91-8A3C-4D6E-9B12-5C8A1E4F3D20}`
    pub const CLSID_FASTVIEW_THUMB: GUID =
        GUID::from_u128(0x7F4E2B91_8A3C_4D6E_9B12_5C8A1E4F3D20);

    /// 单文件内存读取保护上限（128 MB，避免异常超大文件在 dllhost 中撑爆内存）
    const MAX_STREAM_BYTES: usize = 128 * 1024 * 1024;

    /// 活动 COM 对象 + LockServer 引用计数（供 DllCanUnloadNow 判断何时可安全卸载 DLL）
    pub static DLL_LOCKS: AtomicUsize = AtomicUsize::new(0);
    /// 本 DLL 的 HMODULE 句柄（在 DllMain 中记录，供 IExplorerCommand 定位同目录 fastview.exe）
    pub static DLL_HMODULE: AtomicUsize = AtomicUsize::new(0);

    #[no_mangle]
    pub unsafe extern "system" fn DllMain(
        hinst: *mut c_void,
        reason: u32,
        _reserved: *mut c_void,
    ) -> BOOL {
        if reason == 1 /* DLL_PROCESS_ATTACH */ {
            DLL_HMODULE.store(hinst as usize, Ordering::Relaxed);
        }
        BOOL(1)
    }

    #[implement(IInitializeWithStream, IThumbnailProvider)]
    struct FastViewThumbProvider {
        data: Mutex<Option<Vec<u8>>>,
    }

    impl FastViewThumbProvider {
        fn new() -> Self {
            DLL_LOCKS.fetch_add(1, Ordering::Relaxed);
            Self {
                data: Mutex::new(None),
            }
        }
    }

    impl Drop for FastViewThumbProvider {
        fn drop(&mut self) {
            DLL_LOCKS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl IInitializeWithStream_Impl for FastViewThumbProvider_Impl {
        fn Initialize(&self, pstream: Ref<'_, IStream>, _grfmode: u32) -> Result<()> {
            let stream = pstream.ok()?;
            let bytes = read_istream_bounded(stream, MAX_STREAM_BYTES)
                .map_err(|_| Error::from(E_FAIL))?;
            if let Ok(mut guard) = self.data.lock() {
                *guard = Some(bytes);
                Ok(())
            } else {
                Err(Error::from(E_FAIL))
            }
        }
    }

    impl IThumbnailProvider_Impl for FastViewThumbProvider_Impl {
        fn GetThumbnail(
            &self,
            cx: u32,
            phbmp: *mut HBITMAP,
            pdwalpha: *mut WTS_ALPHATYPE,
        ) -> Result<()> {
            if phbmp.is_null() || pdwalpha.is_null() {
                return Err(Error::from(E_INVALIDARG));
            }
            unsafe {
                *phbmp = HBITMAP::default();
                *pdwalpha = WTSAT_RGB;
            }

            let bytes = {
                let guard = self.data.lock().map_err(|_| Error::from(E_FAIL))?;
                match guard.as_ref() {
                    Some(b) => b.clone(),
                    None => return Err(Error::from(E_FAIL)),
                }
            };

            let target = cx.clamp(16, 1024);
            let thumb = decode_stream_thumbnail(&bytes, target).map_err(|_| Error::from(E_FAIL))?;
            let (hbmp, alpha) = create_top_down_dib(&thumb).map_err(|_| Error::from(E_FAIL))?;

            unsafe {
                *phbmp = hbmp;
                *pdwalpha = alpha;
            }
            Ok(())
        }
    }

    #[implement(IClassFactory)]
    struct FastViewThumbFactory;

    impl FastViewThumbFactory {
        fn new() -> Self {
            DLL_LOCKS.fetch_add(1, Ordering::Relaxed);
            Self
        }
    }

    impl Drop for FastViewThumbFactory {
        fn drop(&mut self) {
            DLL_LOCKS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl IClassFactory_Impl for FastViewThumbFactory_Impl {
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

            let provider: IThumbnailProvider = FastViewThumbProvider::new().into();
            let hr = unsafe { provider.query(riid, ppvobject) };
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

    /// 标准 COM 工厂导出入口（供 Windows Explorer / dllhost.exe 调用）
    #[no_mangle]
    pub unsafe extern "system" fn DllGetClassObject(
        rclsid: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_INVALIDARG;
        }
        unsafe {
            *ppv = std::ptr::null_mut();
        }
        let clsid = unsafe { *rclsid };
        if clsid == CLSID_FASTVIEW_THUMB {
            let factory: IClassFactory = FastViewThumbFactory::new().into();
            unsafe { factory.query(riid, ppv) }
        } else if clsid == CLSID_FASTVIEW_MENU_DIR {
            let factory: IClassFactory = FastViewMenuFactory::new(MenuKind::Directory).into();
            unsafe { factory.query(riid, ppv) }
        } else if clsid == CLSID_FASTVIEW_MENU_FILE {
            let factory: IClassFactory = FastViewMenuFactory::new(MenuKind::File).into();
            unsafe { factory.query(riid, ppv) }
        } else {
            CLASS_E_CLASSNOTAVAILABLE
        }
    }

    /// 标准 COM 卸载检测导出入口
    #[no_mangle]
    pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
        if DLL_LOCKS.load(Ordering::Relaxed) == 0 {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn read_istream_bounded(stream: &IStream, max_bytes: usize) -> std::result::Result<Vec<u8>, ()> {
        unsafe {
            let _ = stream.Seek(0, STREAM_SEEK_SET, None);
            let mut hint = 64 * 1024usize;
            let mut stat = STATSTG::default();
            if stream.Stat(&mut stat, STATFLAG_NONAME).is_ok() {
                if stat.cbSize as usize > max_bytes {
                    return Err(());
                }
                hint = (stat.cbSize as usize).min(max_bytes);
            }

            let mut out = Vec::with_capacity(hint);
            let mut buf = [0u8; 64 * 1024];
            loop {
                let mut read_len = 0u32;
                let hr = stream.Read(
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    Some(&mut read_len),
                );
                if hr.is_err() {
                    return Err(());
                }
                if read_len == 0 {
                    break;
                }
                if out.len().saturating_add(read_len as usize) > max_bytes {
                    return Err(());
                }
                out.extend_from_slice(&buf[..read_len as usize]);
                if hr == S_FALSE {
                    break;
                }
            }
            if out.is_empty() {
                return Err(());
            }
            Ok(out)
        }
    }

    /// 将解码后的 Straight RGBA8 转为 Windows Explorer 标准的 32-bit Top-Down BGRA HBITMAP
    fn create_top_down_dib(thumb: &ThumbPixels) -> std::result::Result<(HBITMAP, WTS_ALPHATYPE), ()> {
        let w = thumb.width;
        let h = thumb.height;
        if w == 0 || h == 0 || thumb.rgba.len() != (w as usize) * (h as usize) * 4 {
            return Err(());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // 负高度 = Top-Down DIB，避免上下颠倒
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Default::default(); 1],
        };

        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let hbmp = unsafe {
            CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
                .map_err(|_| ())?
        };
        if bits_ptr.is_null() {
            return Err(());
        }

        let total_bytes = (w as usize) * (h as usize) * 4;
        let dst = unsafe { std::slice::from_raw_parts_mut(bits_ptr as *mut u8, total_bytes) };

        let alpha_type = if thumb.has_alpha {
            // WTSAT_ARGB 要求预乘 BGRA
            for (src_px, dst_px) in thumb.rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                let a = src_px[3] as u32;
                dst_px[0] = ((src_px[2] as u32 * a + 127) / 255) as u8; // B
                dst_px[1] = ((src_px[1] as u32 * a + 127) / 255) as u8; // G
                dst_px[2] = ((src_px[0] as u32 * a + 127) / 255) as u8; // R
                dst_px[3] = src_px[3];                                  // A
            }
            WTSAT_ARGB
        } else {
            for (src_px, dst_px) in thumb.rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                dst_px[0] = src_px[2]; // B
                dst_px[1] = src_px[1]; // G
                dst_px[2] = src_px[0]; // R
                dst_px[3] = 255;       // A
            }
            WTSAT_RGB
        };

        Ok((hbmp, alpha_type))
    }

    #[cfg(test)]
    pub static COM_TEST_GUARD: Mutex<()> = Mutex::new(());

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::Graphics::Gdi::DeleteObject;
        use windows::Win32::UI::Shell::SHCreateMemStream;

        #[test]
        fn com_thumbnail_provider_heic_svg_dxf_roundtrip() {
            let _guard = COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
            // 1. 通过 DllGetClassObject 获取 COM 工厂并创建 IThumbnailProvider 实例
            let mut factory_ptr: *mut c_void = std::ptr::null_mut();
            let hr = unsafe {
                DllGetClassObject(&CLSID_FASTVIEW_THUMB, &IClassFactory::IID, &mut factory_ptr)
            };
            assert!(hr.is_ok(), "DllGetClassObject failed: {:?}", hr);
            assert!(!factory_ptr.is_null());
            let factory: IClassFactory = unsafe { Interface::from_raw(factory_ptr) };

            let init_stream: IInitializeWithStream =
                unsafe { factory.CreateInstance(None) }.expect("CreateInstance failed");
            let provider: IThumbnailProvider =
                init_stream.cast().expect("QI IThumbnailProvider failed");

            // 2. 用 heic-rs 生成真实 HEIC 字节流并经由 COM IStream 喂给插件
            let w = 64u32;
            let h = 48u32;
            let rgb = vec![120u8; (w * h * 3) as usize];
            let src = heic_rs::Image {
                data: rgb,
                width: w,
                height: h,
                layout: heic_rs::PixelLayout::Rgb8,
            };
            let heic_bytes =
                heic_rs::encode(&src, &heic_rs::EncodeOptions::lossy(85)).expect("encode heic");

            let mem_stream = unsafe { SHCreateMemStream(Some(&heic_bytes)) }.expect("mem stream");
            unsafe { init_stream.Initialize(&mem_stream, 0) }.expect("Initialize HEIC failed");

            let mut hbmp = HBITMAP::default();
            let mut alpha = WTSAT_RGB;
            unsafe { provider.GetThumbnail(128, &mut hbmp, &mut alpha) }
                .expect("GetThumbnail HEIC failed");
            assert!(!hbmp.is_invalid(), "HBITMAP should be valid");
            assert_eq!(alpha, WTSAT_RGB);
            let _ = unsafe { DeleteObject(hbmp.into()) };

            // 3. 验证 SVG 透明缩略图（应返回 WTSAT_ARGB）
            let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><circle cx="50" cy="50" r="40" fill="#0a84ff"/></svg>"##;
            let svg_stream = unsafe { SHCreateMemStream(Some(svg)) }.expect("svg stream");
            unsafe { init_stream.Initialize(&svg_stream, 0) }.expect("Initialize SVG failed");
            let mut hbmp_svg = HBITMAP::default();
            let mut alpha_svg = WTSAT_RGB;
            unsafe { provider.GetThumbnail(128, &mut hbmp_svg, &mut alpha_svg) }
                .expect("GetThumbnail SVG failed");
            assert!(!hbmp_svg.is_invalid());
            assert_eq!(alpha_svg, WTSAT_ARGB);
            let _ = unsafe { DeleteObject(hbmp_svg.into()) };

            // 4. 验证 DXF 蓝图缩略图
            let dxf = b"0\nSECTION\n2\nENTITIES\n0\nLINE\n8\n0\n10\n0.0\n20\n0.0\n11\n100.0\n21\n80.0\n0\nCIRCLE\n8\n0\n10\n50.0\n20\n40.0\n40\n30.0\n0\nENDSEC\n0\nEOF\n";
            let dxf_stream = unsafe { SHCreateMemStream(Some(dxf)) }.expect("dxf stream");
            unsafe { init_stream.Initialize(&dxf_stream, 0) }.expect("Initialize DXF failed");
            let mut hbmp_dxf = HBITMAP::default();
            let mut alpha_dxf = WTSAT_RGB;
            unsafe { provider.GetThumbnail(160, &mut hbmp_dxf, &mut alpha_dxf) }
                .expect("GetThumbnail DXF failed");
            assert!(!hbmp_dxf.is_invalid());
            let _ = unsafe { DeleteObject(hbmp_dxf.into()) };

            // 5. 释放 COM 对象后，DllCanUnloadNow 必须返回 S_OK（零引用计数泄漏）
            drop(provider);
            drop(init_stream);
            drop(factory);
            assert_eq!(unsafe { DllCanUnloadNow() }, S_OK);
        }
    }
}
