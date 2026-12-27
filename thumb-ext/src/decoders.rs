//! 统一内容魔数分发缩略图解码引擎：
//! - HEIC / HEIF / HIF：纯 Rust 多线程 `heic-rs` 优先（~40ms 秒解 32MP）+ Windows WIC 内存流兜底
//! - AVIF：Windows 原生 WIC 内存流解码
//! - SVG：resvg 矢量高清光栅化（保留透明通道）
//! - PDF：Windows.Data.Pdf 原生 Direct2D 首页渲染
//! - DWG / DXF：纯 Rust acadrust 2D 矢量蓝图渲染
//! - WebP / QOI / TGA / PNG / JPEG / BMP / TIFF / GIF / ICO：极速内存解码 + 2×2 区域降采样

use crate::cad_thumb;
use crate::pdf_thumb;
use image::imageops::FilterType;
use image::{DynamicImage, RgbaImage};
use std::io::Cursor;

pub struct ThumbPixels {
    pub width: u32,
    pub height: u32,
    /// Straight RGBA8（每像素 4 字节）
    pub rgba: Vec<u8>,
    /// 是否包含需要保留的半透明通道（如 SVG / 透明 WebP / PNG）
    pub has_alpha: bool,
}

/// 根据字节流魔数自动识别并极速解码为缩略图（最大边不超过 `max_dim`）
pub fn decode_stream_thumbnail(bytes: &[u8], max_dim: u32) -> Result<ThumbPixels, String> {
    let target = max_dim.clamp(16, 1024);
    if bytes.len() < 8 {
        return Err("数据过短".to_string());
    }

    // 1. ISO BMFF: HEIC / HEIF / HIF / AVIF
    if let Some(brand) = detect_heif_ftyp_bytes(bytes) {
        if brand == "AVIF" {
            let (w, h, rgba) = decode_wic_mem(bytes, target)?;
            return Ok(ThumbPixels {
                width: w,
                height: h,
                rgba,
                has_alpha: false,
            });
        }
        // HEIC / HEIF / HIF 优先走纯 Rust 多线程 heic-rs（比系统 WIC 快 ~15 倍）
        let (w, h, rgba) = match decode_heic_rs_mem(bytes, target) {
            Ok(ok) => ok,
            Err(rust_err) => decode_wic_mem(bytes, target)
                .map_err(|wic_err| format!("HEIC 失败 ({}; WIC: {})", rust_err, wic_err))?,
        };
        return Ok(ThumbPixels {
            width: w,
            height: h,
            rgba,
            has_alpha: false,
        });
    }

    // 2. PDF (%PDF- 魔数可能带少量前导字节)
    if is_pdf_magic(bytes) {
        let (w, h, rgba) = pdf_thumb::render_pdf_thumbnail(bytes, target)?;
        return Ok(ThumbPixels {
            width: w,
            height: h,
            rgba,
            has_alpha: false,
        });
    }

    // 3. CAD 2D 图纸 (DWG / DXF)
    if cad_thumb::is_dwg_magic(bytes) || cad_thumb::is_dxf_magic(bytes) {
        let (w, h, rgba) = cad_thumb::render_cad_thumbnail(bytes, target)?;
        return Ok(ThumbPixels {
            width: w,
            height: h,
            rgba,
            has_alpha: false,
        });
    }

    // 4. SVG 矢量图
    if is_svg_magic(bytes) {
        let (w, h, rgba) = rasterize_svg(bytes, target)?;
        return Ok(ThumbPixels {
            width: w,
            height: h,
            rgba,
            has_alpha: true,
        });
    }

    // 5. 常规光栅图像（WebP / QOI / TGA / PNG / JPEG / BMP / TIFF / GIF / ICO）
    decode_raster_mem(bytes, target)
}

pub fn detect_heif_ftyp_bytes(buf: &[u8]) -> Option<&'static str> {
    if buf.len() < 12 || &buf[4..8] != b"ftyp" {
        return None;
    }
    let box_size = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let end = if box_size >= 12 {
        box_size.min(buf.len()).min(128)
    } else {
        buf.len().min(64)
    };

    let mut fallback_heif = false;
    let mut offsets = [0usize; 16];
    let mut n = 0usize;
    offsets[n] = 8;
    n += 1;
    let mut off = 16usize;
    while off + 4 <= end && n < offsets.len() {
        offsets[n] = off;
        n += 1;
        off += 4;
    }

    for &pos in &offsets[..n] {
        match &buf[pos..pos + 4] {
            b"avif" | b"avis" => return Some("AVIF"),
            b"heic" | b"heix" | b"hevc" | b"hevx" => return Some("HEIC"),
            b"mif1" | b"msf1" | b"heif" | b"heim" | b"heis" => fallback_heif = true,
            _ => {}
        }
    }
    if fallback_heif {
        Some("HEIF")
    } else {
        None
    }
}

fn is_pdf_magic(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    head.windows(5).any(|w| w == b"%PDF-")
}

fn is_svg_magic(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    let Ok(s) = std::str::from_utf8(head) else {
        return false;
    };
    let trimmed = s.trim_start_matches('\u{feff}').trim_start();
    trimmed.starts_with("<svg")
        || trimmed.starts_with("<SVG")
        || ((trimmed.starts_with("<?xml") || trimmed.starts_with("<!DOCTYPE svg"))
            && (s.contains("<svg") || s.contains("<SVG")))
}

fn decode_heic_rs_mem(bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let opts = heic_rs::DecodeOptions::default()
        .with_layout(heic_rs::PixelLayout::Rgba8)
        .with_transforms(true);
    let img = heic_rs::decode(bytes, &opts).map_err(|e| e.to_string())?;
    if img.width == 0 || img.height == 0 {
        return Err("HEIC 尺寸为空".to_string());
    }
    let (dst_w, dst_h) = fit_dimensions(img.width, img.height, max_dim);
    if dst_w == img.width && dst_h == img.height {
        return Ok((img.width, img.height, img.data));
    }
    if img.width > dst_w * 2 || img.height > dst_h * 2 {
        let thumb = fast_box_downsample_rgba(&img.data, img.width, img.height, dst_w, dst_h);
        Ok((dst_w, dst_h, thumb))
    } else {
        let rgba_img = RgbaImage::from_raw(img.width, img.height, img.data)
            .ok_or_else(|| "HEIC 像素缓冲异常".to_string())?;
        let resized = DynamicImage::ImageRgba8(rgba_img)
            .resize_exact(dst_w, dst_h, FilterType::Triangle)
            .to_rgba8();
        Ok((dst_w, dst_h, resized.into_raw()))
    }
}

fn decode_raster_mem(bytes: &[u8], max_dim: u32) -> Result<ThumbPixels, String> {
    let orientation = read_exif_orientation(bytes);

    let img = image::load_from_memory(bytes)
        .or_else(|_| image::load_from_memory_with_format(bytes, image::ImageFormat::Tga))
        .map_err(|e| format!("光栅图解码失败: {}", e))?;

    let orig_w = img.width();
    let orig_h = img.height();
    if orig_w == 0 || orig_h == 0 {
        return Err("图像尺寸为空".to_string());
    }

    let (dst_w, dst_h) = fit_dimensions(orig_w, orig_h, max_dim);
    let mut small = if orig_w > dst_w * 2 || orig_h > dst_h * 2 {
        let rgba = img.to_rgba8();
        let down = fast_box_downsample_rgba(rgba.as_raw(), orig_w, orig_h, dst_w, dst_h);
        DynamicImage::ImageRgba8(
            RgbaImage::from_raw(dst_w, dst_h, down)
                .ok_or_else(|| "缩略图缓冲异常".to_string())?,
        )
    } else if dst_w != orig_w || dst_h != orig_h {
        img.resize_exact(dst_w, dst_h, FilterType::Triangle)
    } else {
        img
    };

    // 先缩小再旋转，速度快 20–50 倍且结果一致
    small = apply_exif_orientation(small, orientation);
    let rgba_img = small.to_rgba8();
    let (w, h) = rgba_img.dimensions();
    let rgba = rgba_img.into_raw();
    let has_alpha = rgba.chunks_exact(4).any(|px| px[3] < 255);
    Ok(ThumbPixels {
        width: w,
        height: h,
        rgba,
        has_alpha,
    })
}

fn rasterize_svg(bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(bytes, &opt).map_err(|e| e.to_string())?;
    let sz = tree.size();
    let sw = sz.width().max(1.0);
    let sh = sz.height().max(1.0);
    let scale = (max_dim as f32 / sw.max(sh)).clamp(0.05, 16.0);
    let w = (sw * scale).round().clamp(1.0, max_dim as f32) as u32;
    let h = (sh * scale).round().clamp(1.0, max_dim as f32) as u32;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| "无法分配 SVG 缩略图缓冲".to_string())?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // 反预乘回标准 RGBA（后续由 HBITMAP 转换器统一做 BGRA 预乘）
    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255) / a).min(255) as u8;
        }
    }
    Ok((w, h, rgba))
}

fn read_exif_orientation(bytes: &[u8]) -> u32 {
    let mut cur = Cursor::new(bytes);
    let Ok(exif) = exif::Reader::new().read_from_container(&mut cur) else {
        return 1;
    };
    exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(1)
}

fn apply_exif_orientation(img: DynamicImage, orientation: u32) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

pub fn fit_dimensions(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    if w == 0 || h == 0 || (w <= max_dim && h <= max_dim) {
        return (w.max(1), h.max(1));
    }
    let scale = (max_dim as f64) / (w.max(h) as f64);
    let dst_w = ((w as f64) * scale).round().max(1.0) as u32;
    let dst_h = ((h as f64) * scale).round().max(1.0) as u32;
    (dst_w.min(max_dim), dst_h.min(max_dim))
}

/// 极速 2×2 区域均值采样缩小（32MP -> 256px 仅需 ~1-2ms）
pub fn fast_box_downsample_rgba(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    for dy in 0..dh {
        let y0 = (dy * sh) / dh;
        let y1 = (((dy + 1) * sh) / dh).max(y0 + 1).min(sh);
        let ym = (y0 + y1) / 2;
        for dx in 0..dw {
            let x0 = (dx * sw) / dw;
            let x1 = (((dx + 1) * sw) / dw).max(x0 + 1).min(sw);
            let xm = (x0 + x1) / 2;

            let coords = [(x0, y0), (xm, y0), (x0, ym), (xm, ym)];
            let mut sum = [0u32; 4];
            for (cx, cy) in coords {
                let idx = (cy * sw + cx) * 4;
                if idx + 3 < src.len() {
                    sum[0] += src[idx] as u32;
                    sum[1] += src[idx + 1] as u32;
                    sum[2] += src[idx + 2] as u32;
                    sum[3] += src[idx + 3] as u32;
                }
            }
            let out_idx = (dy * dw + dx) * 4;
            out[out_idx] = (sum[0] / 4) as u8;
            out[out_idx + 1] = (sum[1] / 4) as u8;
            out[out_idx + 2] = (sum[2] / 4) as u8;
            out[out_idx + 3] = (sum[3] / 4) as u8;
        }
    }
    out
}

#[cfg(windows)]
fn decode_wic_mem(bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapSource,
        IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
        WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::SHCreateMemStream;
    use windows::core::Interface;

    unsafe {
        let stream = SHCreateMemStream(Some(bytes)).ok_or_else(|| "SHCreateMemStream 失败".to_string())?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC 工厂创建失败: {}", e))?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .map_err(|e| format!("WIC 无法解码该流: {}", e))?;
        let frame = decoder.GetFrame(0).map_err(|e| e.to_string())?;
        let mut orig_w = 0u32;
        let mut orig_h = 0u32;
        frame.GetSize(&mut orig_w, &mut orig_h).map_err(|e| e.to_string())?;
        if orig_w == 0 || orig_h == 0 {
            return Err("WIC 空尺寸".to_string());
        }

        let mut source: IWICBitmapSource = frame.cast().map_err(|e| e.to_string())?;
        let mut src_w = orig_w;
        let mut src_h = orig_h;
        if let Ok(thumb) = frame.GetThumbnail() {
            let mut tw = 0u32;
            let mut th = 0u32;
            if thumb.GetSize(&mut tw, &mut th).is_ok() && tw >= 32 && th >= 32 {
                let orig_ratio = orig_w as f64 / orig_h as f64;
                let thumb_ratio = tw as f64 / th as f64;
                let same_orient =
                    (tw >= th) == (orig_w >= orig_h) || orig_w == orig_h || tw == th;
                if same_orient && (orig_ratio - thumb_ratio).abs() / orig_ratio.max(0.01) < 0.12 {
                    source = thumb;
                    src_w = tw;
                    src_h = th;
                }
            }
        }

        if src_w > max_dim || src_h > max_dim {
            let (dst_w, dst_h) = fit_dimensions(src_w, src_h, max_dim);
            let scaler = factory.CreateBitmapScaler().map_err(|e| e.to_string())?;
            scaler
                .Initialize(&source, dst_w, dst_h, WICBitmapInterpolationModeFant)
                .map_err(|e| e.to_string())?;
            source = scaler.cast().map_err(|e| e.to_string())?;
        }

        let converter = factory.CreateFormatConverter().map_err(|e| e.to_string())?;
        converter
            .Initialize(
                &source,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| e.to_string())?;

        let mut out_w = 0u32;
        let mut out_h = 0u32;
        converter.GetSize(&mut out_w, &mut out_h).map_err(|e| e.to_string())?;
        let stride = out_w.checked_mul(4).ok_or_else(|| "步长溢出".to_string())?;
        let buf_len = (stride as usize)
            .checked_mul(out_h as usize)
            .ok_or_else(|| "缓冲溢出".to_string())?;
        let mut rgba = vec![0u8; buf_len];
        converter
            .CopyPixels(std::ptr::null(), stride, &mut rgba)
            .map_err(|e| e.to_string())?;
        Ok((out_w, out_h, rgba))
    }
}

#[cfg(not(windows))]
fn decode_wic_mem(_bytes: &[u8], _max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    Err("非 Windows 平台".to_string())
}
