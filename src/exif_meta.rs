use std::fs::File;
use std::io::BufReader;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct ImageMeta {
    pub file_size: u64,
    pub format_name: String,
    pub orig_width: u32,
    pub orig_height: u32,
    pub frame_count: usize,
    pub orientation: u32,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub date_taken: Option<String>,
    pub exposure: Option<String>,
    pub f_number: Option<String>,
    pub iso: Option<String>,
    pub focal_length: Option<String>,
    pub color_space: Option<String>,
}

impl ImageMeta {
    pub fn read_exif(path: &Path) -> Self {
        let mut meta = Self::default();
        if let Ok(md) = std::fs::metadata(path) {
            meta.file_size = md.len();
        }
        meta.format_name = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_else(|| "IMG".to_string());
        meta.orientation = 1;

        let parsed_exif = File::open(path)
            .ok()
            .and_then(|file| {
                let mut reader = BufReader::new(file);
                exif::Reader::new().read_from_container(&mut reader).ok()
            })
            .or_else(|| {
                // 对 kamadak-exif 未直接覆盖的 HEIC/HEIF 变体，借助 heic-rs 提取 EXIF TIFF 块
                if crate::heic::is_heic_family_path(path)
                    || crate::heic::detect_heif_ftyp_magic(path).is_some()
                {
                    let tiff = crate::heic::extract_exif_tiff(path)?;
                    exif::Reader::new().read_raw(tiff).ok()
                } else {
                    None
                }
            });

        let Some(exif) = parsed_exif else {
            return meta;
        };

        if let Some(f) = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
            if let Some(v) = f.value.get_uint(0) {
                meta.orientation = v;
            }
        }
        meta.camera_make = field_str(&exif, exif::Tag::Make);
        meta.camera_model = field_str(&exif, exif::Tag::Model);
        meta.lens_model = field_str(&exif, exif::Tag::LensModel);
        meta.date_taken = field_str(&exif, exif::Tag::DateTimeOriginal)
            .or_else(|| field_str(&exif, exif::Tag::DateTime));
        meta.exposure = field_str(&exif, exif::Tag::ExposureTime);
        meta.f_number = field_str(&exif, exif::Tag::FNumber);
        meta.iso = field_str(&exif, exif::Tag::PhotographicSensitivity);
        meta.focal_length = field_str(&exif, exif::Tag::FocalLength);
        meta.color_space = field_str(&exif, exif::Tag::ColorSpace);
        meta
    }

    pub fn human_size(&self) -> String {
        format_bytes(self.file_size)
    }

    pub fn megapixels(&self) -> String {
        let mp = (self.orig_width as f64 * self.orig_height as f64) / 1_000_000.0;
        if mp >= 0.1 {
            format!("{:.1} MP", mp)
        } else {
            format!("{} px", self.orig_width as u64 * self.orig_height as u64)
        }
    }
}

fn field_str(exif: &exif::Exif, tag: exif::Tag) -> Option<String> {
    exif.get_field(tag, exif::In::PRIMARY).map(|f| {
        f.display_value()
            .with_unit(exif)
            .to_string()
            .trim_matches('"')
            .trim()
            .to_string()
    })
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}
