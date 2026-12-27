use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 支持的全部主流图像扩展名（小写）
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "ico", "tga", "qoi",
    "hdr", "pbm", "pgm", "ppm", "pam", "svg", "heic", "heif", "hif", "avif",
];

pub fn is_supported_image(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    SUPPORTED_EXTENSIONS.contains(&lower.as_str())
}

#[derive(Debug, Default)]
pub struct ImageList {
    pub dir: Option<PathBuf>,
    pub files: Vec<PathBuf>,
    pub index: usize,
}

impl ImageList {
    /// 打开单个文件或目录，按自然排序构建同目录图片列表
    pub fn open(target: &Path) -> Self {
        let canonical = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        // 去掉 Windows canonicalize 加上的 \\?\ 前缀，便于 UI 显示与资源管理器定位
        let clean = strip_unc_prefix(canonical);

        if clean.is_dir() {
            let files = scan_directory(&clean);
            return Self {
                dir: Some(clean),
                files,
                index: 0,
            };
        }

        if let Some(parent) = clean.parent().map(|p| p.to_path_buf()) {
            let mut files = scan_directory(&parent);
            // 确保就算用户显式打开了罕见大小写/隐藏属性文件也在列表中
            if !files.iter().any(|f| same_path(f, &clean)) && clean.is_file() {
                files.push(clean.clone());
                sort_naturally(&mut files);
            }
            let index = files
                .iter()
                .position(|f| same_path(f, &clean))
                .unwrap_or(0);
            Self {
                dir: Some(parent),
                files,
                index,
            }
        } else {
            Self {
                dir: None,
                files: vec![clean],
                index: 0,
            }
        }
    }

    pub fn current(&self) -> Option<&PathBuf> {
        self.files.get(self.index)
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn step(&mut self, delta: isize) -> bool {
        if self.files.len() <= 1 {
            return false;
        }
        let n = self.files.len() as isize;
        let next = (self.index as isize + delta).rem_euclid(n) as usize;
        if next != self.index {
            self.index = next;
            true
        } else {
            false
        }
    }

    pub fn jump_to(&mut self, idx: usize) -> bool {
        if idx < self.files.len() && idx != self.index {
            self.index = idx;
            true
        } else {
            false
        }
    }

    /// 移除当前索引图片（例如删入回收站后），自动停留在下一张
    pub fn remove_current(&mut self) -> Option<PathBuf> {
        if self.files.is_empty() {
            return None;
        }
        let removed = self.files.remove(self.index);
        if self.index >= self.files.len() && !self.files.is_empty() {
            self.index = self.files.len() - 1;
        }
        Some(removed)
    }

    /// 重新扫描当前目录并尽量保持定位在原文件
    pub fn rescan(&mut self) {
        let Some(dir) = self.dir.clone() else {
            return;
        };
        let prev = self.current().cloned();
        self.files = scan_directory(&dir);
        if let Some(prev_path) = prev {
            if let Some(pos) = self.files.iter().position(|f| same_path(f, &prev_path)) {
                self.index = pos;
                return;
            }
        }
        if self.index >= self.files.len() {
            self.index = self.files.len().saturating_sub(1);
        }
    }

    /// 获取需要预加载的相邻路径列表（按优先级从近到远排序）
    pub fn preload_neighbors(&self, radius: usize) -> Vec<PathBuf> {
        let len = self.files.len();
        if len <= 1 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(radius * 2);
        let mut seen = HashSet::new();
        seen.insert(self.index);

        for dist in 1..=radius {
            let forward = (self.index + dist) % len;
            if seen.insert(forward) {
                out.push(self.files[forward].clone());
            }
            let backward = (self.index + len - (dist % len)) % len;
            if seen.insert(backward) {
                out.push(self.files[backward].clone());
            }
        }
        out
    }
}

fn scan_directory(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_supported_image(p))
        .collect();
    sort_naturally(&mut files);
    files
}

fn sort_naturally(files: &mut [PathBuf]) {
    files.sort_by(|a, b| {
        let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natord::compare_ignore_case(an, bn)
    });
}

pub fn strip_unc_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        // 保留网络路径 \\?\UNC\server\share -> \\server\share
        if let Some(unc) = stripped.strip_prefix("UNC\\") {
            return PathBuf::from(format!(r"\\{}", unc));
        }
        return PathBuf::from(stripped);
    }
    path
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}
