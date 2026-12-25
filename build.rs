use std::path::{Path, PathBuf};

/// 跨工具链（MSVC & GNU/LLD）零外部依赖构建脚本：
/// 1. 在 Windows MSVC / GNU / GNULLVM 下均自动将 assets/fastview.ico 编码为标准 32-bit .res 并嵌入 PE 图标资源
/// 2. 仅在自包含 GNU/GNULLVM 目标下自动补齐系统 Win32 导入库搜索路径
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/fastview.ico");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    // 1. 仅在 GNU / GNULLVM（非 MSVC）工具链下自动提供 winapi 预构建 Win32 导入库
    if target_env == "gnu" {
        attach_gnu_import_libs(&out_dir);
    }

    // 2. 将 assets/fastview.ico 转为标准 Windows .res 文件并嵌入 fastview.exe PE 资源
    //    MSVC link.exe 与 LLVM ld.lld 均原生支持直接链接 .res 文件，无需 rc.exe 或 windres
    let ico_path = Path::new("assets/fastview.ico");
    if ico_path.is_file() {
        let ico_bytes = std::fs::read(ico_path).expect("读取 assets/fastview.ico 失败");
        let res_bytes = build_icon_res(&ico_bytes).expect("解析 fastview.ico 生成 .res 失败");
        let res_path = out_dir.join("fastview_icon.res");
        std::fs::write(&res_path, &res_bytes).expect("写入 fastview_icon.res 失败");
        println!("cargo:rustc-link-arg-bin=fastview={}", res_path.display());
    }
}

fn attach_gnu_import_libs(out_dir: &Path) {
    let cargo_home = std::env::var("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".cargo")
        });

    let src_root = cargo_home.join("registry").join("src");
    let mut winapi_lib_dir: Option<PathBuf> = None;

    if let Ok(indices) = std::fs::read_dir(&src_root) {
        'outer: for idx in indices.flatten() {
            if let Ok(crates) = std::fs::read_dir(idx.path()) {
                for c in crates.flatten() {
                    let name = c.file_name();
                    if name
                        .to_string_lossy()
                        .starts_with("winapi-x86_64-pc-windows-gnu-")
                    {
                        let lib_dir = c.path().join("lib");
                        if lib_dir.is_dir() {
                            winapi_lib_dir = Some(lib_dir);
                            break 'outer;
                        }
                    }
                }
            }
        }
    }

    if let Some(lib_dir) = winapi_lib_dir {
        let libs = [
            "opengl32",
            "shell32",
            "gdi32",
            "advapi32",
            "msimg32",
            "winspool",
        ];
        for lib in libs {
            let src = lib_dir.join(format!("libwinapi_{}.a", lib));
            let dst = out_dir.join(format!("lib{}.a", lib));
            if src.is_file() && !dst.is_file() {
                let _ = std::fs::copy(&src, &dst);
            }
        }
        println!("cargo:rustc-link-search=native={}", out_dir.display());
    }
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    // 32-byte Win32 RESOURCEHEADER (numeric TYPE and NAME ordinals)
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes()); // TYPE
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes()); // NAME
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030u16.to_le_bytes()); // MemoryFlags: MOVEABLE|PURE|DISCARDABLE
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // LanguageId: en-US
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn build_icon_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if ico.len() < 6 {
        return Err("ICO 文件过短".to_string());
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if count == 0 || ico.len() < 6 + count * 16 {
        return Err("ICO 目录头无效".to_string());
    }

    let mut res = Vec::with_capacity(ico.len() + 512);
    // 1. 强制 32 字节空头（标识 32-bit .res 格式）
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    // 2. 写入每个 RT_ICON (type = 3, id = 1..=count) 并构造 RT_GROUP_ICON (type = 14, id = 1)
    let mut grp = Vec::with_capacity(6 + count * 14);
    grp.extend_from_slice(&ico[0..6]); // ICONDIR (0, 1, count)

    for i in 0..count {
        let off = 6 + i * 16;
        let entry = &ico[off..off + 16];
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        if img_offset + bytes_in_res > ico.len() {
            return Err(format!("ICO 第 {} 项偏移越界", i));
        }
        let icon_id = (i + 1) as u16;
        push_res_entry(
            &mut res,
            3, /* RT_ICON */
            icon_id,
            &ico[img_offset..img_offset + bytes_in_res],
        );

        // GRPICONDIRENTRY = 前 12 字节 + 2 字节 nId
        grp.extend_from_slice(&entry[0..12]);
        grp.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_entry(&mut res, 14 /* RT_GROUP_ICON */, 1, &grp);
    Ok(res)
}
