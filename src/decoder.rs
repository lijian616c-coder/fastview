use crate::exif_meta::ImageMeta;
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, ImageReader};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

/// GPU 纹理最大安全边长（兼顾超清细节与显存效率）
const MAX_TEXTURE_DIM: u32 = 8192;
/// 动图单张最大解码帧数保护（避免超长动图撑爆内存）
const MAX_ANIM_FRAMES: usize = 300;
/// 底部缩略图最大边长
pub const THUMB_MAX_DIM: u32 = 160;

#[derive(Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub delay: Duration,
}

#[derive(Clone)]
pub struct DecodedImage {
    pub frames: Vec<DecodedFrame>,
    pub meta: ImageMeta,
    pub byte_size: usize,
}

impl DecodedImage {
    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }
}

pub fn decode_full(path: &Path) -> Result<DecodedImage, String> {
    let mut meta = ImageMeta::read_exif(path);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // 1. SVG 矢量高清渲染
    if ext == "svg" {
        return decode_svg(path, meta);
    }

    // 2. GIF 动图（完整逐帧解码）
    if ext == "gif" {
        if let Ok(img) = decode_gif(path, meta.clone()) {
            return Ok(img);
        }
    }

    // 3. WebP（自动检测是否为动态 WebP）
    if ext == "webp" {
        if let Ok(Some(img)) = decode_animated_webp(path, meta.clone()) {
            return Ok(img);
        }
    }

    // 3.5 HEIC / HEIF / HIF / AVIF（Windows 原生 WIC 优先 + 纯 Rust heic-rs 免插件自动兜底）
    if crate::heic::is_heic_family_ext(&ext) {
        return decode_heic_image(path, meta, &ext);
    }

    // 4. 通用静态光栅图（JPEG 自动走 SIMD zune-jpeg，PNG/WebP/BMP/TIFF/ICO/TGA/QOI 等）
    let reader = match ImageReader::open(path)
        .map_err(|e| format!("无法打开文件: {}", e))?
        .with_guessed_format()
    {
        Ok(r) => r,
        Err(e) => {
            if let Some(heif_fmt) = crate::heic::detect_heif_ftyp_magic(path) {
                return decode_heic_image(path, meta, &heif_fmt.to_ascii_lowercase());
            }
            return Err(format!("无法识别图像格式: {}", e));
        }
    };

    if let Some(fmt) = reader.format() {
        meta.format_name = format!("{:?}", fmt).to_ascii_uppercase();
    }

    let mut dyn_img = match reader.decode() {
        Ok(img) => img,
        Err(e) => {
            // 兼容实际内容为 HEIC/HEIF/AVIF 但扩展名被改为 .jpg 等情况
            if let Some(heif_fmt) = crate::heic::detect_heif_ftyp_magic(path) {
                return decode_heic_image(path, meta, &heif_fmt.to_ascii_lowercase());
            }
            return Err(format!("图像解码失败: {}", e));
        }
    };

    // 自动应用 EXIF 拍摄方向纠偏
    dyn_img = apply_exif_orientation(dyn_img, meta.orientation);
    meta.orig_width = dyn_img.width();
    meta.orig_height = dyn_img.height();
    meta.frame_count = 1;

    // 超大尺寸（>8192px）自动高质量等比缩放供 GPU 纹理安全渲染
    if dyn_img.width() > MAX_TEXTURE_DIM || dyn_img.height() > MAX_TEXTURE_DIM {
        dyn_img = dyn_img.resize(MAX_TEXTURE_DIM, MAX_TEXTURE_DIM, FilterType::Triangle);
    }

    let rgba_img = dyn_img.to_rgba8();
    let (w, h) = rgba_img.dimensions();
    let rgba = rgba_img.into_raw();
    let byte_size = rgba.len();

    Ok(DecodedImage {
        frames: vec![DecodedFrame {
            width: w,
            height: h,
            rgba,
            delay: Duration::from_millis(100),
        }],
        meta,
        byte_size,
    })
}

/// 快速解码缩略图（供底部缩略图栏使用，低内存消耗、毫秒级极速出图）
pub fn decode_thumbnail(path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
    decode_thumbnail_sized(path, THUMB_MAX_DIM)
}

/// 按指定最大边长极速解码图像缩略图（供底部缩略图栏与多核并发网格图库共享）
pub fn decode_thumbnail_sized(path: &Path, max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let target = max_dim.max(32);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "svg" {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        return rasterize_svg(&bytes, target);
    }

    if crate::heic::is_heic_family_ext(&ext) {
        return crate::heic::decode_heic_thumbnail(path, target);
    }

    let meta = ImageMeta::read_exif(path);

    // JPEG 优先尝试 <0.5ms 秒抽 EXIF APP1 内嵌缩略图（跳过 24MP+ 全图解码与缩放）
    if matches!(ext.as_str(), "jpg" | "jpeg" | "jfif") {
        if let Some(fast) = try_extract_jpeg_exif_thumb(path, meta.orientation, target) {
            return Ok(fast);
        }
    }

    let reader = match ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
    {
        Ok(r) => r,
        Err(e) => {
            if crate::heic::detect_heif_ftyp_magic(path).is_some() {
                return crate::heic::decode_heic_thumbnail(path, target);
            }
            return Err(e.to_string());
        }
    };

    let dyn_img = match reader.decode() {
        Ok(img) => img,
        Err(e) => {
            if crate::heic::detect_heif_ftyp_magic(path).is_some() {
                return crate::heic::decode_heic_thumbnail(path, target);
            }
            return Err(e.to_string());
        }
    };

    // 先极速缩至目标尺寸，再做 EXIF 方向纠偏（比先转大图再 Lanczos3 缩小快 10–30 倍）
    let (orig_w, orig_h) = (dyn_img.width(), dyn_img.height());
    let (dst_w, dst_h) = crate::heic::fit_dimensions(orig_w, orig_h, target);
    let small = if orig_w > dst_w * 2 || orig_h > dst_h * 2 {
        let rgba = dyn_img.to_rgba8();
        let down =
            crate::heic::fast_box_downsample_rgba(rgba.as_raw(), orig_w, orig_h, dst_w, dst_h);
        image::RgbaImage::from_raw(dst_w, dst_h, down)
            .map(DynamicImage::ImageRgba8)
            .unwrap_or_else(|| dyn_img.resize_exact(dst_w, dst_h, FilterType::Triangle))
    } else if dst_w != orig_w || dst_h != orig_h {
        dyn_img.resize_exact(dst_w, dst_h, FilterType::Triangle)
    } else {
        dyn_img
    };

    let oriented = apply_exif_orientation(small, meta.orientation).to_rgba8();
    let (w, h) = oriented.dimensions();
    Ok((w, h, oriented.into_raw()))
}

/// 直接从内存已缓存的全尺寸 DecodedImage 极速生成缩略图（< 1ms，零磁盘读取）
pub fn make_thumb_from_decoded(img: &DecodedImage) -> Option<(u32, u32, Vec<u8>)> {
    let f = img.frames.first()?;
    if f.width == 0 || f.height == 0 {
        return None;
    }
    let (dst_w, dst_h) = crate::heic::fit_dimensions(f.width, f.height, THUMB_MAX_DIM);
    if dst_w == f.width && dst_h == f.height {
        return Some((f.width, f.height, f.rgba.clone()));
    }
    let rgba = crate::heic::fast_box_downsample_rgba(&f.rgba, f.width, f.height, dst_w, dst_h);
    Some((dst_w, dst_h, rgba))
}

/// 扫描 JPEG 前 64KB 内的 EXIF APP1 段，秒抽内嵌小缩略图（失败自动回退完整解码）
fn try_extract_jpeg_exif_thumb(
    path: &Path,
    orientation: u32,
    max_dim: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    use std::io::Read;
    let mut file = File::open(path).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    let n = file.read(&mut buf).ok()?;
    let data = &buf[..n];
    if data.len() < 16 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    // 遍历 JPEG 顶层段查找 APP1 (0xFFE1) 中的 "Exif\0\0"
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            break;
        }
        let marker = data[pos + 1];
        if marker == 0xDA || marker == 0xD9 {
            break; // 到达图像扫描数据
        }
        let seg_len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        if seg_len < 2 || pos + 2 + seg_len > data.len() {
            break;
        }
        if marker == 0xE1 && seg_len > 16 {
            let payload = &data[pos + 4..pos + 2 + seg_len];
            if payload.starts_with(b"Exif\0\0") {
                // 在 Exif APP1 负载中定位内嵌缩略图 SOI (FF D8 FF) .. EOI (FF D9)
                let body = &payload[6..];
                if let Some(soi) = body.windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) {
                    let sub = &body[soi..];
                    if let Some(eoi_rel) = sub.windows(2).rposition(|w| w == [0xFF, 0xD9]) {
                        let thumb_jpeg = &sub[..eoi_rel + 2];
                        if thumb_jpeg.len() >= 256 {
                            if let Ok(t_img) = image::load_from_memory_with_format(
                                thumb_jpeg,
                                image::ImageFormat::Jpeg,
                            ) {
                                // 仅采用分辨率足够清晰的缩略图（长边 >= 100px）
                                if t_img.width().max(t_img.height()) >= 100 {
                                    let (dw, dh) = crate::heic::fit_dimensions(
                                        t_img.width(),
                                        t_img.height(),
                                        max_dim,
                                    );
                                    let scaled = if dw != t_img.width() || dh != t_img.height() {
                                        t_img.resize_exact(dw, dh, FilterType::Triangle)
                                    } else {
                                        t_img
                                    };
                                    let oriented =
                                        apply_exif_orientation(scaled, orientation).to_rgba8();
                                    let (w, h) = oriented.dimensions();
                                    return Some((w, h, oriented.into_raw()));
                                }
                            }
                        }
                    }
                }
            }
        }
        pos += 2 + seg_len;
    }
    None
}

fn decode_gif(path: &Path, mut meta: ImageMeta) -> Result<DecodedImage, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let decoder = GifDecoder::new(BufReader::new(file)).map_err(|e| e.to_string())?;
    let raw_frames = decoder
        .into_frames()
        .take(MAX_ANIM_FRAMES)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    if raw_frames.is_empty() {
        return Err("GIF 无有效帧".to_string());
    }

    let mut frames = Vec::with_capacity(raw_frames.len());
    let mut byte_size = 0usize;
    let first_buf = raw_frames[0].buffer();
    meta.orig_width = first_buf.width();
    meta.orig_height = first_buf.height();
    meta.format_name = "GIF".to_string();

    for f in raw_frames {
        let (num, den) = f.delay().numer_denom_ms();
        let ms = if den == 0 { 100 } else { (num / den).max(16) };
        let buf = f.into_buffer();
        let (w, h) = buf.dimensions();
        let rgba = buf.into_raw();
        byte_size += rgba.len();
        frames.push(DecodedFrame {
            width: w,
            height: h,
            rgba,
            delay: Duration::from_millis(ms as u64),
        });
    }
    meta.frame_count = frames.len();

    Ok(DecodedImage {
        frames,
        meta,
        byte_size,
    })
}

fn decode_animated_webp(path: &Path, mut meta: ImageMeta) -> Result<Option<DecodedImage>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let decoder = WebPDecoder::new(BufReader::new(file)).map_err(|e| e.to_string())?;
    if !decoder.has_animation() {
        return Ok(None);
    }

    let raw_frames = decoder
        .into_frames()
        .take(MAX_ANIM_FRAMES)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    if raw_frames.len() <= 1 {
        return Ok(None);
    }

    let mut frames = Vec::with_capacity(raw_frames.len());
    let mut byte_size = 0usize;
    let first_buf = raw_frames[0].buffer();
    meta.orig_width = first_buf.width();
    meta.orig_height = first_buf.height();
    meta.format_name = "WEBP (动图)".to_string();

    for f in raw_frames {
        let (num, den) = f.delay().numer_denom_ms();
        let ms = if den == 0 { 100 } else { (num / den).max(16) };
        let buf = f.into_buffer();
        let (w, h) = buf.dimensions();
        let rgba = buf.into_raw();
        byte_size += rgba.len();
        frames.push(DecodedFrame {
            width: w,
            height: h,
            rgba,
            delay: Duration::from_millis(ms as u64),
        });
    }
    meta.frame_count = frames.len();

    Ok(Some(DecodedImage {
        frames,
        meta,
        byte_size,
    }))
}

fn decode_heic_image(path: &Path, mut meta: ImageMeta, ext_hint: &str) -> Result<DecodedImage, String> {
    let decoded = crate::heic::decode_heic_full(path, MAX_TEXTURE_DIM)?;
    meta.format_name = crate::heic::detect_heif_ftyp_magic(path)
        .map(|s| s.to_string())
        .unwrap_or_else(|| ext_hint.to_ascii_uppercase());
    meta.orig_width = decoded.orig_width;
    meta.orig_height = decoded.orig_height;
    meta.frame_count = 1;
    // HEIF/AVIF 方向已由 WIC 或 heic-rs 按 ISOBMFF irot/imir 完成纠偏，禁止二次叠加 EXIF 旋转
    let byte_size = decoded.rgba.len();

    Ok(DecodedImage {
        frames: vec![DecodedFrame {
            width: decoded.width,
            height: decoded.height,
            rgba: decoded.rgba,
            delay: Duration::from_millis(100),
        }],
        meta,
        byte_size,
    })
}

fn decode_svg(path: &Path, mut meta: ImageMeta) -> Result<DecodedImage, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取 SVG 失败: {}", e))?;
    let (w, h, rgba) = rasterize_svg(&bytes, 2048)?;
    meta.format_name = "SVG".to_string();
    meta.orig_width = w;
    meta.orig_height = h;
    meta.frame_count = 1;
    let byte_size = rgba.len();

    Ok(DecodedImage {
        frames: vec![DecodedFrame {
            width: w,
            height: h,
            rgba,
            delay: Duration::from_millis(100),
        }],
        meta,
        byte_size,
    })
}

fn rasterize_svg(bytes: &[u8], target_max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let opt = resvg::usvg::Options::default();
    let tree =
        resvg::usvg::Tree::from_data(bytes, &opt).map_err(|e| format!("SVG 解析失败: {}", e))?;
    let sz = tree.size();
    let sw = sz.width().max(1.0);
    let sh = sz.height().max(1.0);
    let scale = (target_max_dim as f32 / sw.max(sh)).clamp(0.1, 16.0);
    let w = (sw * scale).round().max(1.0) as u32;
    let h = (sh * scale).round().max(1.0) as u32;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| "无法分配 SVG 渲染缓冲".to_string())?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny_skia 输出为预乘 alpha 的 RGBA，反预乘回标准 RGBA 供 egui 正确渲染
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
