use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

fn rasterize_svg(svg_bytes: &[u8], size: u32) -> Vec<u8> {
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(svg_bytes, &opt).expect("SVG parse failed");
    let sz = tree.size();
    let sx = size as f32 / sz.width();
    let sy = size as f32 / sz.height();
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).expect("Pixmap alloc failed");
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );
    // 反预乘 alpha -> 标准 RGBA
    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255) / a).min(255) as u8;
        }
    }
    rgba
}

fn encode_png(rgba: &[u8], size: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_raw(size, size, rgba.to_vec()).expect("RgbaImage failed");
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("PNG encode failed");
    out
}

/// 编码为标准 32-bit BGRA BMP DIB + 1-bit AND mask（Windows Shell 全版本最高兼容性）
fn encode_ico_dib(rgba: &[u8], size: u32) -> Vec<u8> {
    let w = size as usize;
    let h = size as usize;
    let and_row_bytes = ((w + 31) / 32) * 4;
    let xor_size = w * h * 4;
    let and_size = and_row_bytes * h;

    let mut buf = Vec::with_capacity(40 + xor_size + and_size);
    // BITMAPINFOHEADER (40 bytes)
    buf.extend_from_slice(&40u32.to_le_bytes()); // biSize
    buf.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    buf.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    buf.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    buf.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    buf.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    buf.extend_from_slice(&((xor_size + and_size) as u32).to_le_bytes()); // biSizeImage
    buf.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    buf.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // XOR mask: bottom-up BGRA
    for y in (0..h).rev() {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            buf.push(rgba[idx + 2]); // B
            buf.push(rgba[idx + 1]); // G
            buf.push(rgba[idx]); // R
            buf.push(rgba[idx + 3]); // A
        }
    }

    // AND mask: bottom-up 1bpp (1 = transparent when alpha == 0)
    for y in (0..h).rev() {
        let mut row = vec![0u8; and_row_bytes];
        for x in 0..w {
            let a = rgba[(y * w + x) * 4 + 3];
            if a == 0 {
                row[x / 8] |= 1 << (7 - (x % 8));
            }
        }
        buf.extend_from_slice(&row);
    }

    buf
}

fn write_ico(path: &Path, entries: &[(u32, Vec<u8>)]) {
    let count = entries.len() as u16;
    let mut data = Vec::new();
    // ICONDIR (6 bytes)
    data.extend_from_slice(&0u16.to_le_bytes()); // reserved
    data.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    data.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + (entries.len() as u32) * 16;
    for (sz, blob) in entries {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        data.push(dim); // bWidth
        data.push(dim); // bHeight
        data.push(0); // bColorCount
        data.push(0); // bReserved
        data.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        data.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        data.extend_from_slice(&(blob.len() as u32).to_le_bytes()); // dwBytesInRes
        data.extend_from_slice(&offset.to_le_bytes()); // dwImageOffset
        offset += blob.len() as u32;
    }

    for (_, blob) in entries {
        data.extend_from_slice(blob);
    }

    let mut f = File::create(path).expect("create ico failed");
    f.write_all(&data).expect("write ico failed");
}

fn main() {
    let svg_bytes = fs::read("assets/logo.svg").expect("read assets/logo.svg failed");

    // 1. 输出 512px 高清预览图（同时便于视觉验收）和 64px 窗口运行图标
    let rgba_512 = rasterize_svg(&svg_bytes, 512);
    fs::write("assets/logo_512.png", encode_png(&rgba_512, 512)).expect("write logo_512.png");

    let rgba_64 = rasterize_svg(&svg_bytes, 64);
    fs::write("assets/logo_64.png", encode_png(&rgba_64, 64)).expect("write logo_64.png");

    // 2. 分别原生矢量光栅化全部 7 个 Windows 标准图标尺寸（16..128 用 32-bit DIB，256 用 PNG）
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut entries = Vec::with_capacity(sizes.len());
    for &sz in &sizes {
        let rgba = rasterize_svg(&svg_bytes, sz);
        let blob = if sz >= 256 {
            encode_png(&rgba, sz)
        } else {
            encode_ico_dib(&rgba, sz)
        };
        entries.push((sz, blob));
    }

    write_ico(Path::new("assets/fastview.ico"), &entries);
    println!(
        "Generated assets/logo_512.png, assets/logo_64.png, and assets/fastview.ico ({} sizes)",
        entries.len()
    );
}
