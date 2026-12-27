//! 未下载完 / 残缺视频的自动识别、容错诊断与零拷贝虚拟流抢救引擎
//!
//! 设计目标：
//! 1. 识别主流下载器的未完成临时后缀（.!qb / .!ut / .part / .crdownload / .xltd / .td / .bc! 等）
//!    与常见视频容器魔数（MP4/MKV/AVI/FLV/TS/MPEG/ASF/Ogg/RMVB）。
//! 2. 零修改原文件、零磁盘大副本：通过 libmpv 的 `mpv_stream_cb_add_ro` 自定义协议 `fvrescue://`，
//!    直接向 libmpv 提供虚拟可读流：
//!    - 跳过 BT/P2P 乱序下载导致的文件头部全零空洞（OffsetFileStream）
//!    - 针对缺尾部 moov 的 MP4/MOV：
//!      a) 免参考文件盲扫 mdat 内联 SPS/PPS，实时拼装 H.264/H.265 Annex-B 裸流
//!      b) 借用同目录或用户指定的同源完整 MP4，内存合成 FastStart 虚拟 moov + 零拷贝直读原 mdat

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::video::VIDEO_EXTENSIONS;

/// 常见下载器（浏览器 / BT / 迅雷 / aria2 / yt-dlp / FDM）产生的未完成临时后缀（小写）
pub const DOWNLOAD_TEMP_EXTENSIONS: &[&str] = &[
    "!qb",
    "!ut",
    "part",
    "crdownload",
    "xltd",
    "td",
    "bc!",
    "bc",
    "fdmdownload",
    "download",
    "downloading",
    "partial",
    "opdownload",
    "tmp",
    "temp",
    "incomplete",
    "dl",
];

/// 文件头探测出的容器类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerKind {
    Mp4,
    Matroska,
    Avi,
    Flv,
    MpegTs,
    MpegPs,
    Asf,
    Ogg,
    RealMedia,
    RawAnnexB,
}

impl ContainerKind {
    pub fn label(self) -> &'static str {
        match self {
            ContainerKind::Mp4 => "MP4/MOV",
            ContainerKind::Matroska => "MKV/WebM",
            ContainerKind::Avi => "AVI",
            ContainerKind::Flv => "FLV",
            ContainerKind::MpegTs => "MPEG-TS",
            ContainerKind::MpegPs => "MPEG-PS",
            ContainerKind::Asf => "WMV/ASF",
            ContainerKind::Ogg => "OGV/Ogg",
            ContainerKind::RealMedia => "RM/RMVB",
            ContainerKind::RawAnnexB => "H.264/HEVC 裸流",
        }
    }
}

/// MP4 顶层结构快速诊断结果
#[derive(Debug, Clone, Default)]
pub struct Mp4Structure {
    pub major_brand: [u8; 4],
    pub ftyp_box: Vec<u8>,
    pub has_ftyp: bool,
    pub has_moov: bool,
    pub moov_complete: bool,
    pub has_moof: bool,
    /// 所有可用的 mdat 载荷范围 `(payload_offset, available_payload_len)`
    pub mdat_ranges: Vec<(u64, u64)>,
}

/// 打开视频前的快速预检报告（正常文件仅需 <1ms）
#[derive(Debug, Clone, Default)]
pub struct VideoProbeReport {
    pub file_size: u64,
    pub has_download_suffix: bool,
    pub container: Option<ContainerKind>,
    /// 文件头部是否存在连续全零空洞（BT 乱序下载典型特征）
    pub leading_zero_bytes: u64,
    /// 若存在头部空洞，扫描到的第一个可用流同步偏移
    pub first_sync_offset: Option<u64>,
    pub mp4: Option<Mp4Structure>,
}

impl VideoProbeReport {
    /// 是否明显为未完成/残缺视频，应优先走容错或抢救路径
    pub fn looks_incomplete(&self) -> bool {
        if self.has_download_suffix || self.leading_zero_bytes >= 4096 {
            return true;
        }
        if let Some(mp4) = &self.mp4 {
            if !mp4.has_moov || !mp4.moov_complete {
                return true;
            }
        }
        false
    }

    /// 是否属于“MP4 缺少或截断了 moov 索引”的典型场景
    pub fn is_mp4_missing_moov(&self) -> bool {
        if let Some(mp4) = &self.mp4 {
            (!mp4.has_moov || !mp4.moov_complete) && !mp4.has_moof && !mp4.mdat_ranges.is_empty()
        } else {
            false
        }
    }

    /// 扩展名或结构上是否属于 MP4/MOV 家族（即使文件头被 BT 乱序空洞抹成全零也可用参考文件抢救）
    pub fn is_mp4_family(&self, path: &Path) -> bool {
        if self.container == Some(ContainerKind::Mp4) || self.mp4.is_some() {
            return true;
        }
        let (inner, _) = strip_download_suffixes(path);
        matches!(inner.as_deref(), Some("mp4" | "mov" | "m4v" | "3gp" | "3g2"))
    }
}

/// 当前视频播放模式（用于 UI 徽标与详情面板展示）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPlayMode {
    Normal,
    Tolerance { reason: String },
    ZeroSkipRescue { skipped_bytes: u64 },
    InlineAnnexBRescue { codec: &'static str, frames: usize },
    RefMp4Rescue { ref_name: String, codec: &'static str, frames: usize },
}

impl VideoPlayMode {
    pub fn is_rescued_or_tolerant(&self) -> bool {
        !matches!(self, VideoPlayMode::Normal)
    }

    pub fn badge(&self) -> (&'static str, bool) {
        match self {
            VideoPlayMode::Normal => ("VIDEO", false),
            VideoPlayMode::Tolerance { .. } => ("未完成预览", true),
            VideoPlayMode::ZeroSkipRescue { .. } => ("空洞抢救", true),
            VideoPlayMode::InlineAnnexBRescue { .. } => ("裸流抢救", true),
            VideoPlayMode::RefMp4Rescue { .. } => ("索引重建", true),
        }
    }

    pub fn summary(&self) -> String {
        match self {
            VideoPlayMode::Normal => "标准硬解直通".to_string(),
            VideoPlayMode::Tolerance { reason } => format!("容错模式（{}）", reason),
            VideoPlayMode::ZeroSkipRescue { skipped_bytes } => {
                format!("已跳过头部 {:.2} MB 空洞零拷贝播放", *skipped_bytes as f64 / 1048576.0)
            }
            VideoPlayMode::InlineAnnexBRescue { codec, frames } => {
                format!("无 moov 盲扫抢救（{}，恢复 {} 帧）", codec, frames)
            }
            VideoPlayMode::RefMp4Rescue {
                ref_name,
                codec,
                frames,
            } => format!("参考 {} 虚拟重建索引（{}，{} 帧）", ref_name, codec, frames),
        }
    }
}

// ============================================================================
// 1. 文件名剥离与容器魔数嗅探
// ============================================================================

/// 剥离末尾 1~2 层下载器临时后缀，返回 `(内层扩展名小写, 是否含下载临时后缀)`
pub fn strip_download_suffixes(path: &Path) -> (Option<String>, bool) {
    let Some(mut name) = path.file_name().and_then(|s| s.to_str()).map(|s| s.to_string()) else {
        return (None, false);
    };

    let mut had_temp = false;
    for _ in 0..3 {
        let Some((stem, ext)) = name.rsplit_once('.') else {
            break;
        };
        let lower = ext.to_ascii_lowercase();
        if DOWNLOAD_TEMP_EXTENSIONS.contains(&lower.as_str())
            || (lower.starts_with("part") && lower[4..].chars().all(|c| c.is_ascii_digit()))
        {
            had_temp = true;
            name = stem.to_string();
        } else {
            return (Some(lower), had_temp);
        }
    }
    (None, had_temp)
}

/// 快速判断是否为“标准视频”或“带下载临时后缀的视频”（纯字符串判断，0 磁盘 I/O，用于目录扫描）
pub fn is_video_by_name(path: &Path) -> bool {
    let (inner_ext, _had_temp) = strip_download_suffixes(path);
    inner_ext
        .as_deref()
        .map(|ext| VIDEO_EXTENSIONS.contains(&ext))
        .unwrap_or(false)
}

/// 完整判断（用于用户显式打开或拖入文件）：
/// 1) 命中标准视频扩展名或剥离下载后缀后的视频扩展名；
/// 2) 对未知后缀的下载临时文件（如 `12345.crdownload` / `foo.part` / 无后缀文件）读取文件头做魔数嗅探。
pub fn is_video_or_partial(path: &Path) -> bool {
    if is_video_by_name(path) {
        return true;
    }
    let (inner_ext, had_temp) = strip_download_suffixes(path);
    // 明确已知的非视频文档/图片直接放过，不浪费 I/O
    if !had_temp {
        if let Some(ext) = inner_ext.as_deref() {
            if matches!(
                ext,
                "jpg"
                    | "jpeg"
                    | "jfif"
                    | "png"
                    | "webp"
                    | "gif"
                    | "bmp"
                    | "tif"
                    | "tiff"
                    | "ico"
                    | "tga"
                    | "qoi"
                    | "hdr"
                    | "svg"
                    | "heic"
                    | "heif"
                    | "hif"
                    | "avif"
                    | "pdf"
                    | "dwg"
                    | "dxf"
                    | "txt"
                    | "md"
                    | "json"
                    | "xml"
                    | "zip"
                    | "rar"
                    | "7z"
                    | "exe"
                    | "dll"
            ) {
                return false;
            }
        }
    }
    // 含下载临时后缀、或无扩展名文件：嗅探前部字节确认是否为视频容器
    if had_temp || inner_ext.is_none() {
        return sniff_video_container(path).is_some();
    }
    false
}

/// 读取文件头探测常见视频容器魔数（在 Windows 上 File::open 默认共享读，不会阻塞正在下载的程序）
pub fn sniff_video_container(path: &Path) -> Option<ContainerKind> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    let n = f.read(&mut buf).ok()?;
    if n < 12 {
        return None;
    }
    let slice = &buf[..n];
    if let Some(kind) = sniff_bytes(slice) {
        return Some(kind);
    }
    // 若头部全是 0（BT 乱序下载缺失第 0 块），往后探测首个非零块是否含流同步码
    if slice.iter().all(|&b| b == 0) {
        if let Some((_off, kind)) = find_sync_after_leading_zeros(&mut f) {
            return Some(kind);
        }
    }
    None
}

fn sniff_bytes(b: &[u8]) -> Option<ContainerKind> {
    if b.len() < 12 {
        return None;
    }
    // EBML (MKV / WebM)
    if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(ContainerKind::Matroska);
    }
    // RIFF AVI
    if &b[0..4] == b"RIFF" && &b[8..12] == b"AVI " {
        return Some(ContainerKind::Avi);
    }
    // FLV
    if &b[0..3] == b"FLV" && b[3] <= 0x05 {
        return Some(ContainerKind::Flv);
    }
    // ASF / WMV
    const ASF_GUID: [u8; 16] = [
        0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE,
        0x6C,
    ];
    if b.len() >= 16 && b[0..16] == ASF_GUID {
        return Some(ContainerKind::Asf);
    }
    // Ogg / OGV
    if &b[0..4] == b"OggS" {
        return Some(ContainerKind::Ogg);
    }
    // RealMedia
    if &b[0..4] == b".RMF" {
        return Some(ContainerKind::RealMedia);
    }
    // ISO BMFF (MP4 / MOV / M4V / 3GP) —— 排除 HEIC/HEIF/AVIF 静态图！
    if is_mp4_box_header(b) {
        if &b[4..8] == b"ftyp" && b.len() >= 12 {
            let brand = &b[8..12];
            if matches!(
                brand,
                b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis"
            ) {
                // 仅当后续兼容 brand 不含视频时视为图片；avis 为动图但 FastView 走图片解码
                return None;
            }
        }
        return Some(ContainerKind::Mp4);
    }
    // MPEG-PS / VOB
    if b.starts_with(&[0x00, 0x00, 0x01, 0xBA]) || b.starts_with(&[0x00, 0x00, 0x01, 0xB3]) {
        return Some(ContainerKind::MpegPs);
    }
    // MPEG-TS (188 字节包同步码 0x47，或 M2TS 192 字节包偏移 4 处 0x47)
    if check_ts_sync(b, 0, 188) || check_ts_sync(b, 4, 192) {
        return Some(ContainerKind::MpegTs);
    }
    // Raw H.264 / H.265 Annex-B
    if looks_like_annex_b(b) {
        return Some(ContainerKind::RawAnnexB);
    }
    None
}

fn is_mp4_box_header(b: &[u8]) -> bool {
    if b.len() < 8 {
        return false;
    }
    let sz = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    if sz != 0 && sz != 1 && sz < 8 {
        return false;
    }
    matches!(
        &b[4..8],
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"moof" | b"styp" | b"pdin"
    )
}

fn check_ts_sync(b: &[u8], start: usize, stride: usize) -> bool {
    if b.len() < start + stride * 3 + 1 {
        return false;
    }
    b[start] == 0x47
        && b[start + stride] == 0x47
        && b[start + stride * 2] == 0x47
        && b[start + stride * 3] == 0x47
}

fn looks_like_annex_b(b: &[u8]) -> bool {
    let hdr = if b.starts_with(&[0x00, 0x00, 0x00, 0x01]) && b.len() > 5 {
        Some(b[4])
    } else if b.starts_with(&[0x00, 0x00, 0x01]) && b.len() > 4 {
        Some(b[3])
    } else {
        None
    };
    let Some(h) = hdr else {
        return false;
    };
    if (h & 0x80) != 0 {
        return false;
    }
    let h264_type = h & 0x1F;
    let h265_type = (h >> 1) & 0x3F;
    matches!(h264_type, 1 | 5 | 6 | 7 | 8 | 9) || matches!(h265_type, 19 | 20 | 21 | 32 | 33 | 34 | 35)
}

// ============================================================================
// 2. 视频结构预检与前导全零空洞扫描
// ============================================================================

/// 快速预检视频文件状态（是否下载临时文件、头部是否全零空洞、MP4 是否缺少 moov）
pub fn probe_video_file(path: &Path) -> VideoProbeReport {
    let (_inner, has_download_suffix) = strip_download_suffixes(path);
    let mut report = VideoProbeReport {
        has_download_suffix,
        ..VideoProbeReport::default()
    };

    let Ok(mut f) = File::open(path) else {
        return report;
    };
    let Ok(meta) = f.metadata() else {
        return report;
    };
    report.file_size = meta.len();
    if report.file_size < 16 {
        return report;
    }

    let mut head = vec![0u8; (64 * 1024).min(report.file_size as usize)];
    let Ok(n) = f.read(&mut head) else {
        return report;
    };
    head.truncate(n);

    // 统计开头连续 0x00 字节数（注意：MP4/MPEG-PS/Annex-B 合法头以 2~3 个 0x00 字节开头，只有 >= 4096 才视为 BT 头部空洞）
    if let Some(first_nz) = head.iter().position(|&b| b != 0) {
        if first_nz < 4096 {
            report.leading_zero_bytes = 0;
            report.container = sniff_bytes(&head);
        } else {
            report.leading_zero_bytes = first_nz as u64;
            let probe_start = first_nz.saturating_sub(4);
            report.first_sync_offset = find_sync_in_slice(&head[probe_start..])
                .map(|(rel, kind)| {
                    report.container = Some(kind);
                    (probe_start + rel) as u64
                })
                .or(Some(first_nz as u64));
        }
    } else {
        // 前 64KB 全是 0：向后扫描（最多 128MB）寻找首个非零位置和流同步点
        if let Some((nz_off, sync_off, kind)) = scan_past_leading_zeros(&mut f, report.file_size) {
            report.leading_zero_bytes = nz_off;
            report.first_sync_offset = Some(sync_off);
            report.container = kind;
        } else {
            report.leading_zero_bytes = report.file_size.min(128 * 1024 * 1024);
        }
    }

    // 若为 MP4/MOV 容器，快速遍历顶层 Box 检查 moov / moof / mdat 状态
    if report.container == Some(ContainerKind::Mp4) {
        if let Ok(mp4) = inspect_mp4_structure(&mut f, report.file_size) {
            report.mp4 = Some(mp4);
        }
    }

    report
}

fn find_sync_after_leading_zeros(f: &mut File) -> Option<(u64, ContainerKind)> {
    let file_size = f.metadata().ok()?.len();
    let (_, sync_off, kind) = scan_past_leading_zeros(f, file_size)?;
    kind.map(|k| (sync_off, k))
}

/// 快速跳过头部全零区（最大扫描 128 MiB），返回 `(首个非零偏移, 推荐同步偏移, 识别到的容器)`
fn scan_past_leading_zeros(
    f: &mut File,
    file_size: u64,
) -> Option<(u64, u64, Option<ContainerKind>)> {
    const CHUNK: usize = 256 * 1024;
    const MAX_SCAN: u64 = 128 * 1024 * 1024;
    let limit = file_size.min(MAX_SCAN);
    let mut buf = vec![0u8; CHUNK];
    let mut offset: u64 = 0;

    if f.seek(SeekFrom::Start(0)).is_err() {
        return None;
    }

    while offset < limit {
        let to_read = ((limit - offset) as usize).min(CHUNK);
        let Ok(n) = f.read(&mut buf[..to_read]) else {
            return None;
        };
        if n == 0 {
            break;
        }
        if let Some(rel) = find_first_nonzero(&buf[..n]) {
            let nz_off = offset + rel as u64;
            // 向前保留 4 字节前导零，避免切掉 00 00 00 01 (Annex-B) / 00 00 01 BA (MPEG-PS) / 00 00 00 18 ftyp (MP4)
            let probe_start = nz_off.saturating_sub(4);
            let probe_len = ((file_size - probe_start) as usize).min(2 * 1024 * 1024);
            let mut probe = vec![0u8; probe_len];
            if f.seek(SeekFrom::Start(probe_start)).is_ok() {
                if let Ok(pn) = read_up_to(f, &mut probe) {
                    probe.truncate(pn);
                    if let Some((sync_rel, kind)) = find_sync_in_slice(&probe) {
                        return Some((nz_off, probe_start + sync_rel as u64, Some(kind)));
                    }
                }
            }
            return Some((nz_off, nz_off, None));
        }
        offset += n as u64;
    }
    None
}

fn find_first_nonzero(buf: &[u8]) -> Option<usize> {
    // 按 8 字节步进快速跳过全零区间
    let chunks = buf.chunks_exact(8);
    let rem_start = chunks.len() * 8;
    for (i, c) in chunks.enumerate() {
        if u64::from_ne_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) != 0 {
            let base = i * 8;
            for j in 0..8 {
                if buf[base + j] != 0 {
                    return Some(base + j);
                }
            }
        }
    }
    for (j, &b) in buf[rem_start..].iter().enumerate() {
        if b != 0 {
            return Some(rem_start + j);
        }
    }
    None
}

fn find_sync_in_slice(buf: &[u8]) -> Option<(usize, ContainerKind)> {
    if buf.len() < 16 {
        return None;
    }
    if let Some(kind) = sniff_bytes(buf) {
        return Some((0, kind));
    }
    // 1. 优先搜索 MPEG-TS 188 字节包同步序列（至少连续 4 个 0x47）
    let ts_limit = buf.len().saturating_sub(188 * 4);
    for i in 0..ts_limit.min(65536) {
        if buf[i] == 0x47 && check_ts_sync(buf, i, 188) {
            return Some((i, ContainerKind::MpegTs));
        }
    }
    // 2. 搜索 M2TS 192 字节包同步序列
    let m2ts_limit = buf.len().saturating_sub(192 * 4);
    for i in 0..m2ts_limit.min(65536) {
        if buf[i] == 0x47 && check_ts_sync(buf, i, 192) {
            let start = i.saturating_sub(4);
            return Some((start, ContainerKind::MpegTs));
        }
    }
    // 3. 搜索 MPEG-PS Pack Start Code (00 00 01 BA)
    let ps_limit = buf.len().saturating_sub(16);
    for i in 0..ps_limit.min(262144) {
        if buf[i] == 0x00 && buf[i + 1] == 0x00 && buf[i + 2] == 0x01 && buf[i + 3] == 0xBA {
            return Some((i, ContainerKind::MpegPs));
        }
    }
    // 4. 搜索 Annex-B H.264/H.265 参数集或关键帧起始码
    for i in 0..ps_limit.min(262144) {
        if buf[i] == 0x00
            && buf[i + 1] == 0x00
            && buf[i + 2] == 0x00
            && buf[i + 3] == 0x01
            && i + 5 < buf.len()
        {
            let h = buf[i + 4];
            if (h & 0x80) == 0 {
                let t264 = h & 0x1F;
                let t265 = (h >> 1) & 0x3F;
                if matches!(t264, 7 | 8 | 5) || matches!(t265, 32 | 33 | 34 | 19 | 20) {
                    return Some((i, ContainerKind::RawAnnexB));
                }
            }
        }
    }
    None
}

// ============================================================================
// 3. MP4 顶层 Box 检查与参考 moov 解析（纯 Rust，零依赖）
// ============================================================================

pub fn inspect_mp4_structure(f: &mut File, file_size: u64) -> Result<Mp4Structure, String> {
    let mut info = Mp4Structure::default();
    let mut pos: u64 = 0;
    let mut box_count = 0usize;

    while pos + 8 <= file_size && box_count < 4096 {
        box_count += 1;
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        let mut hdr = [0u8; 16];
        let to_read = ((file_size - pos) as usize).min(16);
        let n = read_up_to(f, &mut hdr[..to_read]).map_err(|e| e.to_string())?;
        if n < 8 {
            break;
        }
        let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let btype: [u8; 4] = [hdr[4], hdr[5], hdr[6], hdr[7]];

        // 遇到全 0 填充直接停止遍历
        if sz32 == 0 && btype == [0, 0, 0, 0] {
            break;
        }

        let (box_size, hdr_len) = if sz32 == 1 {
            if n < 16 {
                break;
            }
            let sz64 = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (sz64, 16u64)
        } else if sz32 == 0 {
            (file_size - pos, 8u64)
        } else if sz32 < 8 {
            break;
        } else {
            (sz32, 8u64)
        };

        let box_end = pos.saturating_add(box_size);
        let complete = box_end <= file_size;
        let avail_end = box_end.min(file_size);

        match &btype {
            b"ftyp" => {
                info.has_ftyp = true;
                if avail_end > pos && (avail_end - pos) <= 4096 {
                    let mut raw = vec![0u8; (avail_end - pos) as usize];
                    f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
                    if read_up_to(f, &mut raw).is_ok() {
                        if raw.len() >= 12 {
                            info.major_brand.copy_from_slice(&raw[8..12]);
                        }
                        info.ftyp_box = raw;
                    }
                }
            }
            b"moov" => {
                info.has_moov = true;
                if complete && box_size >= 32 {
                    // 校验 moov 末尾并非全零（防止 BT 仅分配了空间但未下载末尾块）
                    let check_len = (box_size as usize).min(4096);
                    let check_start = box_end - check_len as u64;
                    let mut tail = vec![0u8; check_len];
                    if f.seek(SeekFrom::Start(check_start)).is_ok()
                        && read_up_to(f, &mut tail).is_ok()
                        && tail.iter().any(|&b| b != 0)
                    {
                        info.moov_complete = true;
                    }
                }
            }
            b"moof" => {
                info.has_moof = true;
            }
            b"mdat" => {
                let payload_start = pos + hdr_len;
                if avail_end > payload_start {
                    info.mdat_ranges.push((payload_start, avail_end - payload_start));
                }
            }
            _ => {}
        }

        if !complete || box_size == 0 {
            break;
        }
        pos = box_end;
    }

    Ok(info)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodecKind {
    H264,
    H265,
}

impl VideoCodecKind {
    pub fn label(self) -> &'static str {
        match self {
            VideoCodecKind::H264 => "H.264/AVC",
            VideoCodecKind::H265 => "H.265/HEVC",
        }
    }

    pub fn lavf_format(self) -> &'static str {
        match self {
            VideoCodecKind::H264 => "h264",
            VideoCodecKind::H265 => "hevc",
        }
    }
}

/// 从完整参考 MP4 的 moov 中提取出的视频轨核心模板
#[derive(Debug, Clone)]
pub struct RefVideoTrackTemplate {
    pub codec: VideoCodecKind,
    pub nal_len_size: usize,
    pub mvhd_timescale: u32,
    pub mdhd_timescale: u32,
    pub sample_delta: u32,
    pub width_fixed: u32,
    pub height_fixed: u32,
    /// 完整的 stsd Box 原始字节（包含精确的 avc1/hvc1 + avcC/hvcC + colr/pasp）
    pub stsd_box: Vec<u8>,
    pub ftyp_box: Vec<u8>,
    pub major_brand: [u8; 4],
}

/// 解析完整参考 MP4/MOV 文件，提取其视频轨编码模板（支持 H.264 与 H.265）
pub fn parse_reference_mp4(path: &Path) -> Result<RefVideoTrackTemplate, String> {
    let mut f = File::open(path).map_err(|e| format!("无法打开参考视频: {}", e))?;
    let file_size = f.metadata().map_err(|e| e.to_string())?.len();

    let mut ftyp_box = Vec::new();
    let mut major_brand = *b"isom";
    let mut moov_data: Option<Vec<u8>> = None;

    let mut pos: u64 = 0;
    let mut count = 0usize;
    while pos + 8 <= file_size && count < 4096 {
        count += 1;
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        let mut hdr = [0u8; 16];
        let to_read = ((file_size - pos) as usize).min(16);
        let n = read_up_to(&mut f, &mut hdr[..to_read]).map_err(|e| e.to_string())?;
        if n < 8 {
            break;
        }
        let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let btype: [u8; 4] = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, hdr_len) = if sz32 == 1 {
            if n < 16 {
                break;
            }
            (
                u64::from_be_bytes([
                    hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
                ]),
                16u64,
            )
        } else if sz32 == 0 {
            (file_size - pos, 8u64)
        } else if sz32 < 8 {
            break;
        } else {
            (sz32, 8u64)
        };
        if pos.saturating_add(box_size) > file_size {
            break;
        }
        if &btype == b"ftyp" && box_size <= 4096 {
            let mut raw = vec![0u8; box_size as usize];
            f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
            read_exact_or_err(&mut f, &mut raw)?;
            if raw.len() >= 12 {
                major_brand.copy_from_slice(&raw[8..12]);
            }
            ftyp_box = raw;
        } else if &btype == b"moov" {
            // 保护上限 128 MiB，避免异常损坏文件占用过多内存
            let payload_len = box_size.saturating_sub(hdr_len);
            if payload_len > 128 * 1024 * 1024 {
                return Err("参考视频 moov 体积异常过大".to_string());
            }
            let mut raw = vec![0u8; payload_len as usize];
            f.seek(SeekFrom::Start(pos + hdr_len))
                .map_err(|e| e.to_string())?;
            read_exact_or_err(&mut f, &mut raw)?;
            moov_data = Some(raw);
            break;
        }
        pos += box_size;
    }

    let moov = moov_data.ok_or_else(|| "参考视频不含有效的 moov 索引".to_string())?;
    if ftyp_box.is_empty() {
        ftyp_box = default_ftyp_box();
    }

    let mut mvhd_timescale = 1000u32;
    if let Some((_, mvhd_body)) = find_child_box(&moov, b"mvhd") {
        if mvhd_body.len() >= 20 {
            let ver = mvhd_body[0];
            let ts_off = if ver == 1 { 20 } else { 12 };
            if mvhd_body.len() >= ts_off + 4 {
                let ts = u32::from_be_bytes([
                    mvhd_body[ts_off],
                    mvhd_body[ts_off + 1],
                    mvhd_body[ts_off + 2],
                    mvhd_body[ts_off + 3],
                ]);
                if ts > 0 {
                    mvhd_timescale = ts;
                }
            }
        }
    }

    // 遍历所有 trak，寻找 H.264 / H.265 视频轨
    for (btype, _, trak_body) in iter_child_boxes(&moov) {
        if &btype != b"trak" {
            continue;
        }
        let Some((_, mdia_body)) = find_child_box(trak_body, b"mdia") else {
            continue;
        };
        let Some((_, hdlr_body)) = find_child_box(mdia_body, b"hdlr") else {
            continue;
        };
        if hdlr_body.len() < 12 || &hdlr_body[8..12] != b"vide" {
            continue;
        }

        // 读取 tkhd 宽高（16.16 定点数）
        let mut width_fixed = 1920u32 << 16;
        let mut height_fixed = 1080u32 << 16;
        if let Some((_, tkhd_body)) = find_child_box(trak_body, b"tkhd") {
            if tkhd_body.len() >= 84 {
                let ver = tkhd_body[0];
                let w_off = if ver == 1 { 88 } else { 76 };
                if tkhd_body.len() >= w_off + 8 {
                    let w = u32::from_be_bytes([
                        tkhd_body[w_off],
                        tkhd_body[w_off + 1],
                        tkhd_body[w_off + 2],
                        tkhd_body[w_off + 3],
                    ]);
                    let h = u32::from_be_bytes([
                        tkhd_body[w_off + 4],
                        tkhd_body[w_off + 5],
                        tkhd_body[w_off + 6],
                        tkhd_body[w_off + 7],
                    ]);
                    if w > 0 && h > 0 {
                        width_fixed = w;
                        height_fixed = h;
                    }
                }
            }
        }

        // 读取 mdhd timescale
        let mut mdhd_timescale = 30_000u32;
        if let Some((_, mdhd_body)) = find_child_box(mdia_body, b"mdhd") {
            if mdhd_body.len() >= 20 {
                let ver = mdhd_body[0];
                let ts_off = if ver == 1 { 20 } else { 12 };
                if mdhd_body.len() >= ts_off + 4 {
                    let ts = u32::from_be_bytes([
                        mdhd_body[ts_off],
                        mdhd_body[ts_off + 1],
                        mdhd_body[ts_off + 2],
                        mdhd_body[ts_off + 3],
                    ]);
                    if ts > 0 {
                        mdhd_timescale = ts;
                    }
                }
            }
        }

        let Some((_, minf_body)) = find_child_box(mdia_body, b"minf") else {
            continue;
        };
        let Some((_, stbl_body)) = find_child_box(minf_body, b"stbl") else {
            continue;
        };
        let Some((stsd_full, stsd_body)) = find_child_box(stbl_body, b"stsd") else {
            continue;
        };

        // 读取 stts 中最常见的单帧时长 delta
        let mut sample_delta = (mdhd_timescale / 30).max(1);
        if let Some((_, stts_body)) = find_child_box(stbl_body, b"stts") {
            if stts_body.len() >= 16 {
                let entry_count = u32::from_be_bytes([
                    stts_body[4],
                    stts_body[5],
                    stts_body[6],
                    stts_body[7],
                ]) as usize;
                let mut best_cnt = 0u32;
                let mut best_delta = sample_delta;
                for i in 0..entry_count.min(64) {
                    let off = 8 + i * 8;
                    if off + 8 > stts_body.len() {
                        break;
                    }
                    let cnt = u32::from_be_bytes([
                        stts_body[off],
                        stts_body[off + 1],
                        stts_body[off + 2],
                        stts_body[off + 3],
                    ]);
                    let delta = u32::from_be_bytes([
                        stts_body[off + 4],
                        stts_body[off + 5],
                        stts_body[off + 6],
                        stts_body[off + 7],
                    ]);
                    if delta > 0 && cnt >= best_cnt {
                        best_cnt = cnt;
                        best_delta = delta;
                    }
                }
                sample_delta = best_delta;
            }
        }

        // 检查 stsd 内第一个视觉采样描述，提取编码类型与 NAL 长度字节数
        if let Some((codec, nal_len_size, fallback_w, fallback_h)) = parse_video_stsd(stsd_body) {
            if width_fixed == 0 && fallback_w > 0 {
                width_fixed = (fallback_w as u32) << 16;
            }
            if height_fixed == 0 && fallback_h > 0 {
                height_fixed = (fallback_h as u32) << 16;
            }
            return Ok(RefVideoTrackTemplate {
                codec,
                nal_len_size,
                mvhd_timescale,
                mdhd_timescale,
                sample_delta,
                width_fixed,
                height_fixed,
                stsd_box: stsd_full.to_vec(),
                ftyp_box,
                major_brand,
            });
        }
    }

    Err("参考视频中未找到 H.264 / H.265 视频轨".to_string())
}

fn parse_video_stsd(stsd_body: &[u8]) -> Option<(VideoCodecKind, usize, u16, u16)> {
    // stsd FullBox: 4 bytes version+flags, 4 bytes entry_count
    if stsd_body.len() < 16 {
        return None;
    }
    let entries = &stsd_body[8..];
    for (entry_type, _, entry_body) in iter_child_boxes(entries) {
        // VisualSampleEntry 固定头为 78 字节（6 reserved + 2 data_ref_idx + 16 + 2 w + 2 h + 50）
        if entry_body.len() < 78 {
            continue;
        }
        let w = u16::from_be_bytes([entry_body[24], entry_body[25]]);
        let h = u16::from_be_bytes([entry_body[26], entry_body[27]]);
        let children = &entry_body[78..];
        match &entry_type {
            b"avc1" | b"avc3" => {
                let nal_len = find_child_box(children, b"avcC")
                    .and_then(|(_, b)| b.get(4).map(|v| ((v & 0x03) + 1) as usize))
                    .unwrap_or(4);
                return Some((VideoCodecKind::H264, nal_len, w, h));
            }
            b"hvc1" | b"hev1" => {
                let nal_len = find_child_box(children, b"hvcC")
                    .and_then(|(_, b)| b.get(21).map(|v| ((v & 0x03) + 1) as usize))
                    .unwrap_or(4);
                return Some((VideoCodecKind::H265, nal_len, w, h));
            }
            _ => {}
        }
    }
    None
}

fn iter_child_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let sz32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let btype = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (box_size, hdr_len) = if sz32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let sz64 = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]);
            if sz64 < 16 || sz64 > (data.len() - pos) as u64 {
                break;
            }
            (sz64 as usize, 16usize)
        } else if sz32 == 0 {
            (data.len() - pos, 8usize)
        } else if sz32 < 8 || pos + sz32 > data.len() {
            break;
        } else {
            (sz32, 8usize)
        };
        let full = &data[pos..pos + box_size];
        let body = &data[pos + hdr_len..pos + box_size];
        out.push((btype, full, body));
        pos += box_size;
    }
    out
}

fn find_child_box<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<(&'a [u8], &'a [u8])> {
    for (btype, full, body) in iter_child_boxes(data) {
        if &btype == target {
            return Some((full, body));
        }
    }
    None
}

fn default_ftyp_box() -> Vec<u8> {
    let mut v = Vec::with_capacity(24);
    v.extend_from_slice(&24u32.to_be_bytes());
    v.extend_from_slice(b"ftyp");
    v.extend_from_slice(b"isom");
    v.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    v.extend_from_slice(b"isom");
    v.extend_from_slice(b"avc1");
    v
}

// ============================================================================
// 4. mdat 扫描器：提取视频帧样本（供虚拟 MP4 重建）及内联 SPS/PPS 裸流
// ============================================================================

#[derive(Debug, Clone, Copy)]
pub struct ScannedSample {
    /// 样本在原文件中的绝对起始偏移（指向该帧首个长度前缀 NALU）
    pub file_offset: u64,
    /// 该帧在 mdat 中的总字节数
    pub size: u32,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ScannedNal {
    /// NALU 载荷在原文件中的偏移（不含长度前缀）
    pub payload_offset: u64,
    pub payload_len: u32,
}

/// 扫描 mdat 中的长度前缀 H.264 / H.265 视频帧（自动跳过音频包与全零空洞）
pub fn scan_mdat_video_samples(
    path: &Path,
    mdat_ranges: &[(u64, u64)],
    codec: VideoCodecKind,
    nal_len_size: usize,
) -> Result<Vec<ScannedSample>, String> {
    if !(1..=4).contains(&nal_len_size) {
        return Err(format!("不支持的 NAL 长度字段字节数: {}", nal_len_size));
    }
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut samples: Vec<ScannedSample> = Vec::new();
    const MAX_SAMPLES: usize = 600_000; // 约 2.7 小时 @ 60fps，防止极端异常文件耗尽内存

    let mut cur_start: Option<u64> = None;
    let mut cur_end: u64 = 0;
    let mut cur_has_vcl = false;
    let mut cur_is_key = false;

    let flush_current = |samples: &mut Vec<ScannedSample>,
                         cur_start: &mut Option<u64>,
                         cur_end: &mut u64,
                         cur_has_vcl: &mut bool,
                         cur_is_key: &mut bool| {
        if let Some(st) = *cur_start {
            if *cur_has_vcl && *cur_end > st {
                let sz = (*cur_end - st).min(u32::MAX as u64) as u32;
                samples.push(ScannedSample {
                    file_offset: st,
                    size: sz,
                    is_keyframe: *cur_is_key,
                });
            }
        }
        *cur_start = None;
        *cur_end = 0;
        *cur_has_vcl = false;
        *cur_is_key = false;
    };

    // 使用滑动窗口（1 MiB 缓冲）避免高频 syscall
    const BUF_CAP: usize = 1024 * 1024;
    let mut buf = vec![0u8; BUF_CAP];

    for &(range_start, range_len) in mdat_ranges {
        let range_end = range_start.saturating_add(range_len);
        let mut pos = range_start;
        let mut buf_file_off = u64::MAX;
        let mut buf_valid_len = 0usize;

        while pos + nal_len_size as u64 + 2 <= range_end && samples.len() < MAX_SAMPLES {
            // 确保窗口里至少有 64 字节可读（或到达 range_end）
            let need = ((range_end - pos) as usize).min(64);
            if pos < buf_file_off || (pos - buf_file_off) as usize + need > buf_valid_len {
                let to_read = ((range_end - pos) as usize).min(BUF_CAP);
                f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
                buf_valid_len = read_up_to(&mut f, &mut buf[..to_read]).map_err(|e| e.to_string())?;
                buf_file_off = pos;
                if buf_valid_len < nal_len_size + 2 {
                    break;
                }
            }
            let rel = (pos - buf_file_off) as usize;
            let win = &buf[rel..buf_valid_len];

            // 快速跳过成片的全零空洞（BT 尚未下载的区块），保留 nal_len_size-1 个前导零以免越过下一帧的 4 字节大端长度前缀
            if win.len() >= 16 && win[..16].iter().all(|&b| b == 0) {
                flush_current(
                    &mut samples,
                    &mut cur_start,
                    &mut cur_end,
                    &mut cur_has_vcl,
                    &mut cur_is_key,
                );
                let backup = nal_len_size.saturating_sub(1);
                if let Some(nz) = find_first_nonzero(win) {
                    let step = nz.saturating_sub(backup).max(1);
                    pos += step as u64;
                } else {
                    pos += win.len().saturating_sub(backup).max(1) as u64;
                }
                continue;
            }

            let nal_len = read_be_len(win, nal_len_size) as u64;
            let nal_total = nal_len_size as u64 + nal_len;
            let remaining = range_end - pos;

            if nal_len >= 2
                && nal_len <= 16 * 1024 * 1024
                && nal_total <= remaining
            {
                let payload_preview = &win[nal_len_size..win.len().min(nal_len_size + 32)];
                if let Some(cls) = classify_nal(codec, payload_preview, nal_len as usize) {
                    // 若当前样本与该 NALU 之间存在间隙（中间隔着音频包或空洞），先提交上一帧
                    if cur_start.is_some() && pos != cur_end {
                        flush_current(
                            &mut samples,
                            &mut cur_start,
                            &mut cur_end,
                            &mut cur_has_vcl,
                            &mut cur_is_key,
                        );
                    }

                    match cls {
                        NalClass::Prefix => {
                            // 遇到新的帧前缀且上一帧已有画面，切分新帧
                            if cur_has_vcl {
                                flush_current(
                                    &mut samples,
                                    &mut cur_start,
                                    &mut cur_end,
                                    &mut cur_has_vcl,
                                    &mut cur_is_key,
                                );
                            }
                            if cur_start.is_none() {
                                cur_start = Some(pos);
                            }
                            cur_end = pos + nal_total;
                        }
                        NalClass::Vcl {
                            starts_new_pic,
                            is_keyframe,
                        } => {
                            if cur_has_vcl && starts_new_pic {
                                flush_current(
                                    &mut samples,
                                    &mut cur_start,
                                    &mut cur_end,
                                    &mut cur_has_vcl,
                                    &mut cur_is_key,
                                );
                            }
                            if cur_start.is_none() {
                                cur_start = Some(pos);
                            }
                            cur_end = pos + nal_total;
                            cur_has_vcl = true;
                            if is_keyframe {
                                cur_is_key = true;
                            }
                        }
                        NalClass::Suffix => {
                            if cur_start.is_some() {
                                cur_end = pos + nal_total;
                            }
                        }
                    }

                    // 命中有效 NALU，直接按长度跨越整帧数据（极快！）
                    pos += nal_total;
                    continue;
                }
            }

            // 未命中有效 NALU：提交任何未完样本，向后步进 1 字节重同步
            if cur_has_vcl {
                flush_current(
                    &mut samples,
                    &mut cur_start,
                    &mut cur_end,
                    &mut cur_has_vcl,
                    &mut cur_is_key,
                );
            } else {
                cur_start = None;
                cur_end = 0;
            }
            pos += 1;
        }

        flush_current(
            &mut samples,
            &mut cur_start,
            &mut cur_end,
            &mut cur_has_vcl,
            &mut cur_is_key,
        );
    }

    Ok(samples)
}

/// 免参考文件盲扫 mdat：若 mdat 内部已内联 SPS+PPS（或 H.265 VPS+SPS+PPS），直接抽取裸流 NALU 索引
pub fn scan_mdat_inline_annex_b(
    path: &Path,
    mdat_ranges: &[(u64, u64)],
) -> Option<(VideoCodecKind, Vec<ScannedNal>, usize)> {
    // 依次尝试 H.264 与 H.265（默认 4 字节长度前缀）
    for codec in [VideoCodecKind::H264, VideoCodecKind::H265] {
        if let Ok((nals, has_sps, has_pps, vcl_count)) =
            scan_mdat_nals_for_codec(path, mdat_ranges, codec, 4)
        {
            if has_sps && has_pps && vcl_count >= 1 {
                return Some((codec, nals, vcl_count));
            }
        }
    }
    None
}

fn scan_mdat_nals_for_codec(
    path: &Path,
    mdat_ranges: &[(u64, u64)],
    codec: VideoCodecKind,
    nal_len_size: usize,
) -> Result<(Vec<ScannedNal>, bool, bool, usize), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut nals = Vec::new();
    let mut has_sps = false;
    let mut has_pps = false;
    let mut vcl_count = 0usize;
    const MAX_NALS: usize = 800_000;
    const BUF_CAP: usize = 1024 * 1024;
    let mut buf = vec![0u8; BUF_CAP];

    for &(range_start, range_len) in mdat_ranges {
        let range_end = range_start.saturating_add(range_len);
        let mut pos = range_start;
        let mut buf_file_off = u64::MAX;
        let mut buf_valid_len = 0usize;

        // 为避免在没有内联 SPS/PPS 的巨型文件上浪费时间：若扫完前 32 MiB 仍无任何 SPS/PPS 则提前放弃
        let param_deadline = range_start.saturating_add(32 * 1024 * 1024);

        while pos + nal_len_size as u64 + 2 <= range_end && nals.len() < MAX_NALS {
            if pos > param_deadline && (!has_sps || !has_pps) {
                return Ok((Vec::new(), false, false, 0));
            }
            let need = ((range_end - pos) as usize).min(64);
            if pos < buf_file_off || (pos - buf_file_off) as usize + need > buf_valid_len {
                let to_read = ((range_end - pos) as usize).min(BUF_CAP);
                f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
                buf_valid_len = read_up_to(&mut f, &mut buf[..to_read]).map_err(|e| e.to_string())?;
                buf_file_off = pos;
                if buf_valid_len < nal_len_size + 2 {
                    break;
                }
            }
            let rel = (pos - buf_file_off) as usize;
            let win = &buf[rel..buf_valid_len];

            if win.len() >= 16 && win[..16].iter().all(|&b| b == 0) {
                let backup = nal_len_size.saturating_sub(1);
                if let Some(nz) = find_first_nonzero(win) {
                    let step = nz.saturating_sub(backup).max(1);
                    pos += step as u64;
                } else {
                    pos += win.len().saturating_sub(backup).max(1) as u64;
                }
                continue;
            }

            let nal_len = read_be_len(win, nal_len_size) as u64;
            let nal_total = nal_len_size as u64 + nal_len;
            if nal_len >= 2 && nal_len <= 16 * 1024 * 1024 && nal_total <= (range_end - pos) {
                let preview = &win[nal_len_size..win.len().min(nal_len_size + 32)];
                if let Some(cls) = classify_nal(codec, preview, nal_len as usize) {
                    match codec {
                        VideoCodecKind::H264 => {
                            let t = preview[0] & 0x1F;
                            if t == 7 {
                                has_sps = true;
                            } else if t == 8 {
                                has_pps = true;
                            }
                        }
                        VideoCodecKind::H265 => {
                            let t = (preview[0] >> 1) & 0x3F;
                            if t == 33 {
                                has_sps = true;
                            } else if t == 34 {
                                has_pps = true;
                            }
                        }
                    }
                    if matches!(cls, NalClass::Vcl { .. }) {
                        vcl_count += 1;
                    }
                    nals.push(ScannedNal {
                        payload_offset: pos + nal_len_size as u64,
                        payload_len: nal_len as u32,
                    });
                    pos += nal_total;
                    continue;
                }
            }
            pos += 1;
        }
    }

    Ok((nals, has_sps, has_pps, vcl_count))
}

#[derive(Debug, Clone, Copy)]
enum NalClass {
    Prefix,
    Vcl {
        starts_new_pic: bool,
        is_keyframe: bool,
    },
    Suffix,
}

fn classify_nal(codec: VideoCodecKind, data: &[u8], full_len: usize) -> Option<NalClass> {
    if data.len() < 2 {
        return None;
    }
    match codec {
        VideoCodecKind::H264 => {
            let b0 = data[0];
            if (b0 & 0x80) != 0 {
                return None; // forbidden_zero_bit 必须为 0
            }
            let nri = (b0 >> 5) & 0x03;
            let ntype = b0 & 0x1F;
            match ntype {
                9 => {
                    // AUD 固定 2 字节
                    if nri == 0 && full_len == 2 {
                        Some(NalClass::Prefix)
                    } else {
                        None
                    }
                }
                7 => {
                    // SPS: 校验标准 profile_idc，防止误匹配音频随机字节
                    if nri != 0
                        && (4..=512).contains(&full_len)
                        && matches!(
                            data[1],
                            44 | 66 | 77 | 83 | 86 | 88 | 100 | 110 | 118 | 122 | 128 | 244
                        )
                    {
                        Some(NalClass::Prefix)
                    } else {
                        None
                    }
                }
                8 => {
                    // PPS
                    if nri != 0 && (2..=512).contains(&full_len) {
                        let mut br = BitReader::new(&data[1..]);
                        let pps_id = br.read_ue()?;
                        let sps_id = br.read_ue()?;
                        if pps_id < 256 && sps_id < 32 {
                            Some(NalClass::Prefix)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                6 => {
                    // SEI（常见 payloadType 如 0..=10、137、144 或 0xFF 扩展，避免误匹配随机音频字节）
                    if nri == 0
                        && (3..=16384).contains(&full_len)
                        && (data[1] <= 10 || matches!(data[1], 137 | 144 | 147 | 0xFF))
                    {
                        Some(NalClass::Prefix)
                    } else {
                        None
                    }
                }
                1 | 5 => {
                    // VCL 画面切片：通过 Exp-Golomb 校验 first_mb / slice_type / pps_id
                    if full_len < 4 {
                        return None;
                    }
                    if ntype == 5 && nri == 0 {
                        return None;
                    }
                    let mut br = BitReader::new(&data[1..]);
                    let first_mb = br.read_ue()?;
                    let slice_type = br.read_ue()?;
                    let pps_id = br.read_ue()?;
                    if first_mb > 131_072 || slice_type > 9 || pps_id >= 256 {
                        return None;
                    }
                    if ntype == 5 && !matches!(slice_type, 2 | 4 | 7 | 9) {
                        return None;
                    }
                    Some(NalClass::Vcl {
                        starts_new_pic: first_mb == 0,
                        is_keyframe: ntype == 5,
                    })
                }
                _ => None,
            }
        }
        VideoCodecKind::H265 => {
            if data.len() < 3 {
                return None;
            }
            let b0 = data[0];
            let b1 = data[1];
            if (b0 & 0x80) != 0 {
                return None;
            }
            let ntype = (b0 >> 1) & 0x3F;
            let layer_id = ((b0 & 0x01) << 5) | ((b1 >> 3) & 0x1F);
            let tid_plus1 = b1 & 0x07;
            if layer_id > 0 || tid_plus1 == 0 {
                return None;
            }
            match ntype {
                35 => {
                    // AUD 固定 3 字节
                    if full_len == 3 {
                        Some(NalClass::Prefix)
                    } else {
                        None
                    }
                }
                32..=34 => {
                    // VPS / SPS / PPS
                    if (4..=1024).contains(&full_len) {
                        Some(NalClass::Prefix)
                    } else {
                        None
                    }
                }
                39 => {
                    // PREFIX_SEI
                    if (3..=65536).contains(&full_len) {
                        Some(NalClass::Prefix)
                    } else {
                        None
                    }
                }
                40 => {
                    // SUFFIX_SEI
                    if (3..=65536).contains(&full_len) {
                        Some(NalClass::Suffix)
                    } else {
                        None
                    }
                }
                0..=9 | 16..=21 => {
                    if full_len < 4 {
                        return None;
                    }
                    let first_slice = (data[2] & 0x80) != 0;
                    Some(NalClass::Vcl {
                        starts_new_pic: first_slice,
                        is_keyframe: (16..=21).contains(&ntype),
                    })
                }
                _ => None,
            }
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let bit_idx = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.data[byte_idx] >> bit_idx) & 1) as u32)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 24 {
                return None;
            }
        }
        let mut val = 0u32;
        for _ in 0..zeros {
            val = (val << 1) | self.read_bit()?;
        }
        Some(((1u32 << zeros) - 1).saturating_add(val))
    }
}

fn read_be_len(buf: &[u8], n: usize) -> usize {
    let mut v = 0usize;
    for &b in &buf[..n] {
        v = (v << 8) | (b as usize);
    }
    v
}

// ============================================================================
// 5. 虚拟 FastStart MP4 内存合成器（[ftyp][合成 moov][mdat 64-bit 头] + 原文件 mdat 零拷贝）
// ============================================================================

/// 组装 `[ftyp][moov][mdat_hdr]` 头部字节块，使 `co64` 偏移精确指向拼接后的虚拟 mdat 区间
pub fn build_virtual_mp4_header(
    tpl: &RefVideoTrackTemplate,
    samples: &[ScannedSample],
    mdat_slice_start: u64,
    mdat_slice_len: u64,
) -> Result<Vec<u8>, String> {
    if samples.is_empty() {
        return Err("未在残缺 MP4 中扫描到有效视频帧".to_string());
    }

    let sample_count = samples.len() as u32;
    let mdhd_duration = (samples.len() as u64).saturating_mul(tpl.sample_delta as u64);
    let mvhd_duration = if tpl.mdhd_timescale > 0 {
        ((mdhd_duration as u128) * (tpl.mvhd_timescale as u128) / (tpl.mdhd_timescale as u128))
            as u64
    } else {
        mdhd_duration
    };

    let keyframes: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter_map(|(i, s)| if s.is_keyframe { Some((i + 1) as u32) } else { None })
        .collect();

    // 构建一个占位 co64 来精算整个头部字节总长度（ftyp + moov + 16 字节 mdat 64位头）
    let build_with_base = |mdat_payload_virtual_base: u64| -> Vec<u8> {
        let mvhd = make_mvhd_v1(tpl.mvhd_timescale, mvhd_duration);
        let tkhd = make_tkhd_v1(mvhd_duration, tpl.width_fixed, tpl.height_fixed);
        let mdhd = make_mdhd_v1(tpl.mdhd_timescale, mdhd_duration);
        let hdlr = make_hdlr_vide();
        let vmhd = make_vmhd();
        let dinf = make_dinf();

        let stts = make_stts(sample_count, tpl.sample_delta);
        let stsc = make_stsc_one_per_chunk();
        let stsz = make_stsz(samples);
        let co64 = make_co64(samples, mdat_slice_start, mdat_payload_virtual_base);
        let stss = if !keyframes.is_empty() {
            make_stss(&keyframes)
        } else {
            Vec::new()
        };

        let mut stbl_children = Vec::new();
        stbl_children.extend_from_slice(&tpl.stsd_box);
        stbl_children.extend_from_slice(&stts);
        if !stss.is_empty() {
            stbl_children.extend_from_slice(&stss);
        }
        stbl_children.extend_from_slice(&stsc);
        stbl_children.extend_from_slice(&stsz);
        stbl_children.extend_from_slice(&co64);
        let stbl = wrap_box(b"stbl", &stbl_children);

        let mut minf_children = Vec::new();
        minf_children.extend_from_slice(&vmhd);
        minf_children.extend_from_slice(&dinf);
        minf_children.extend_from_slice(&stbl);
        let minf = wrap_box(b"minf", &minf_children);

        let mut mdia_children = Vec::new();
        mdia_children.extend_from_slice(&mdhd);
        mdia_children.extend_from_slice(&hdlr);
        mdia_children.extend_from_slice(&minf);
        let mdia = wrap_box(b"mdia", &mdia_children);

        let mut trak_children = Vec::new();
        trak_children.extend_from_slice(&tkhd);
        trak_children.extend_from_slice(&mdia);
        let trak = wrap_box(b"trak", &trak_children);

        let mut moov_children = Vec::new();
        moov_children.extend_from_slice(&mvhd);
        moov_children.extend_from_slice(&trak);
        let moov = wrap_box(b"moov", &moov_children);

        let mut out = Vec::with_capacity(tpl.ftyp_box.len() + moov.len() + 16);
        out.extend_from_slice(&tpl.ftyp_box);
        out.extend_from_slice(&moov);
        // 64-bit mdat header: size=1, type="mdat", largesize=16+mdat_slice_len
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&(16u64.saturating_add(mdat_slice_len)).to_be_bytes());
        out
    };

    // 第一次生成确定准确头部长度，第二次写入精确 co64 偏移
    let probe_len = build_with_base(0).len() as u64;
    let final_header = build_with_base(probe_len);
    debug_assert_eq!(final_header.len() as u64, probe_len);
    Ok(final_header)
}

fn wrap_box(btype: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total = (8 + body.len()) as u32;
    let mut v = Vec::with_capacity(total as usize);
    v.extend_from_slice(&total.to_be_bytes());
    v.extend_from_slice(btype);
    v.extend_from_slice(body);
    v
}

fn make_mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(112);
    b.extend_from_slice(&[1, 0, 0, 0]); // version=1, flags=0
    b.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    b.extend_from_slice(&[0u8; 10]); // reserved
    // unity matrix (36 bytes)
    for &v in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&v.to_be_bytes());
    }
    b.extend_from_slice(&[0u8; 24]); // pre_defined
    b.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
    wrap_box(b"mvhd", &b)
}

fn make_tkhd_v1(duration: u64, width_fixed: u32, height_fixed: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(96);
    b.extend_from_slice(&[1, 0, 0, 3]); // version=1, flags=enabled|in_movie
    b.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    b.extend_from_slice(&1u32.to_be_bytes()); // track_ID = 1
    b.extend_from_slice(&0u32.to_be_bytes()); // reserved
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&[0u8; 8]); // reserved
    b.extend_from_slice(&0u16.to_be_bytes()); // layer
    b.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    b.extend_from_slice(&0u16.to_be_bytes()); // volume (video=0)
    b.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for &v in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&v.to_be_bytes());
    }
    b.extend_from_slice(&width_fixed.to_be_bytes());
    b.extend_from_slice(&height_fixed.to_be_bytes());
    wrap_box(b"tkhd", &b)
}

fn make_mdhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(36);
    b.extend_from_slice(&[1, 0, 0, 0]);
    b.extend_from_slice(&0u64.to_be_bytes());
    b.extend_from_slice(&0u64.to_be_bytes());
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
    b.extend_from_slice(&0u16.to_be_bytes());
    wrap_box(b"mdhd", &b)
}

fn make_hdlr_vide() -> Vec<u8> {
    let mut b = Vec::with_capacity(32);
    b.extend_from_slice(&[0, 0, 0, 0]); // version/flags
    b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    b.extend_from_slice(b"vide");
    b.extend_from_slice(&[0u8; 12]); // reserved
    b.extend_from_slice(b"VideoHandler\0");
    wrap_box(b"hdlr", &b)
}

fn make_vmhd() -> Vec<u8> {
    let mut b = [0u8; 12];
    b[3] = 1; // flags = 1
    wrap_box(b"vmhd", &b)
}

fn make_dinf() -> Vec<u8> {
    let url = wrap_box(b"url ", &[0, 0, 0, 1]); // self-contained flag
    let mut dref_body = Vec::with_capacity(8 + url.len());
    dref_body.extend_from_slice(&[0, 0, 0, 0]);
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    let dref = wrap_box(b"dref", &dref_body);
    wrap_box(b"dinf", &dref)
}

fn make_stts(count: u32, delta: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(16);
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&1u32.to_be_bytes());
    b.extend_from_slice(&count.to_be_bytes());
    b.extend_from_slice(&delta.to_be_bytes());
    wrap_box(b"stts", &b)
}

fn make_stsc_one_per_chunk() -> Vec<u8> {
    let mut b = Vec::with_capacity(20);
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&1u32.to_be_bytes());
    b.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
    b.extend_from_slice(&1u32.to_be_bytes()); // samples_per_chunk
    b.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    wrap_box(b"stsc", &b)
}

fn make_stsz(samples: &[ScannedSample]) -> Vec<u8> {
    let mut b = Vec::with_capacity(12 + samples.len() * 4);
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
    b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        b.extend_from_slice(&s.size.to_be_bytes());
    }
    wrap_box(b"stsz", &b)
}

fn make_co64(samples: &[ScannedSample], mdat_slice_start: u64, virtual_base: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + samples.len() * 8);
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        let rel = s.file_offset.saturating_sub(mdat_slice_start);
        b.extend_from_slice(&(virtual_base + rel).to_be_bytes());
    }
    wrap_box(b"co64", &b)
}

fn make_stss(keyframes: &[u32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + keyframes.len() * 4);
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&(keyframes.len() as u32).to_be_bytes());
    for &idx in keyframes {
        b.extend_from_slice(&idx.to_be_bytes());
    }
    wrap_box(b"stss", &b)
}

// ============================================================================
// 6. 高阶抢救协调器（自动匹配同目录参考视频 / 盲扫 / 跳过空洞）
// ============================================================================

/// 虚拟流描述（由 `StreamRegistry` 持有，libmpv 通过 `fvrescue://<id>` 零拷贝拉取）
#[derive(Clone)]
pub enum VirtualStreamSpec {
    /// 跳过原文件头部全零空洞，从 `start_offset` 起零拷贝映射至 EOF
    OffsetFile {
        path: PathBuf,
        start_offset: u64,
        total_len: u64,
    },
    /// 内存合成的 FastStart MP4 头 + 原文件 mdat 区间零拷贝直读
    CompositeMp4 {
        header: Arc<Vec<u8>>,
        path: PathBuf,
        mdat_start: u64,
        mdat_len: u64,
    },
    /// 从 mdat 抽取的 Annex-B 裸流（实时注入 00 00 00 01 起始码，零磁盘副本）
    InlineAnnexB {
        path: PathBuf,
        nals: Arc<Vec<ScannedNal>>,
        /// 前缀和表（每项为该 NALU 在虚拟流中的起始偏移，最后一项为总长度）
        offsets: Arc<Vec<u64>>,
    },
}

impl VirtualStreamSpec {
    pub fn total_size(&self) -> u64 {
        match self {
            VirtualStreamSpec::OffsetFile { total_len, .. } => *total_len,
            VirtualStreamSpec::CompositeMp4 { header, mdat_len, .. } => {
                (header.len() as u64).saturating_add(*mdat_len)
            }
            VirtualStreamSpec::InlineAnnexB { offsets, .. } => {
                offsets.last().copied().unwrap_or(0)
            }
        }
    }
}

pub struct RescuePlan {
    pub spec: VirtualStreamSpec,
    pub mode: VideoPlayMode,
    /// 可选强制指定 FFmpeg 解封装格式（如 `h264` / `hevc`）
    pub lavf_format: Option<&'static str>,
}

/// 尝试针对残缺视频自动生成最佳零拷贝抢救方案
pub fn build_auto_rescue_plan(
    path: &Path,
    report: &VideoProbeReport,
    explicit_ref: Option<&Path>,
) -> Result<RescuePlan, String> {
    // 1. 优先处理“用户指定了参考视频”的 MP4 虚拟重建
    if let Some(ref_path) = explicit_ref {
        return build_ref_mp4_rescue(path, report, ref_path);
    }

    // 2. 文件头部存在明显全零空洞 -> 若后方识别为流式容器（TS/PS/Annex-B/MKV 等），零拷贝偏移跳过前导空洞；
    //    若文件名是 MP4 且后方无流式同步头，落入下方 MP4 参考/盲扫分支
    if report.leading_zero_bytes >= 4096 {
        if let Some(sync_off) = report.first_sync_offset {
            let prefer_mp4_scan = report.container.is_none() && report.is_mp4_family(path);
            if !prefer_mp4_scan && sync_off < report.file_size {
                let len = report.file_size - sync_off;
                if len >= 1024 {
                    let lavf_format = match report.container {
                        Some(ContainerKind::MpegTs) => Some("mpegts"),
                        Some(ContainerKind::MpegPs) => Some("mpeg"),
                        _ => None,
                    };
                    return Ok(RescuePlan {
                        spec: VirtualStreamSpec::OffsetFile {
                            path: path.to_path_buf(),
                            start_offset: sync_off,
                            total_len: len,
                        },
                        mode: VideoPlayMode::ZeroSkipRescue {
                            skipped_bytes: sync_off,
                        },
                        lavf_format,
                    });
                }
            }
        }
    }

    // 3. 缺 moov（或头部空洞）的 MP4/MOV：先自动检索同目录完整参考 MP4，再回退至免参考盲扫内联 SPS/PPS
    if report.is_mp4_missing_moov() || (report.leading_zero_bytes >= 4096 && report.is_mp4_family(path)) {
        let default_mp4 = Mp4Structure {
            mdat_ranges: vec![(
                report.leading_zero_bytes.min(report.file_size),
                report.file_size.saturating_sub(report.leading_zero_bytes),
            )],
            ..Mp4Structure::default()
        };
        let mp4 = report.mp4.as_ref().unwrap_or(&default_mp4);
        if let Some(plan) = try_auto_sibling_ref_mp4(path, report, mp4) {
            return Ok(plan);
        }
        if let Some((codec, nals, vcl_count)) = scan_mdat_inline_annex_b(path, &mp4.mdat_ranges) {
            let mut offsets = Vec::with_capacity(nals.len() + 1);
            let mut acc = 0u64;
            for n in &nals {
                offsets.push(acc);
                acc = acc.saturating_add(4 + n.payload_len as u64);
            }
            offsets.push(acc);
            return Ok(RescuePlan {
                spec: VirtualStreamSpec::InlineAnnexB {
                    path: path.to_path_buf(),
                    nals: Arc::new(nals),
                    offsets: Arc::new(offsets),
                },
                mode: VideoPlayMode::InlineAnnexBRescue {
                    codec: codec.label(),
                    frames: vcl_count,
                },
                lavf_format: Some(codec.lavf_format()),
            });
        }
        return Err(
            "该 MP4 缺少末尾索引 (moov) 或文件头尚未下载完成，且同目录未找到同参数完整参考视频。\n可点击下方按钮指定一个同设备/同系列完整 MP4 作为参考以重建预览。"
                .to_string(),
        );
    }

    Err("未找到可应用的自动抢救方案".to_string())
}

/// 借助指定参考视频为缺 moov 的 MP4 生成虚拟 FastStart MP4 流
pub fn build_ref_mp4_rescue(
    broken_path: &Path,
    report: &VideoProbeReport,
    ref_path: &Path,
) -> Result<RescuePlan, String> {
    let mut f = File::open(broken_path).map_err(|e| format!("无法打开目标文件: {}", e))?;
    let file_size = f.metadata().map_err(|e| e.to_string())?.len();
    let mp4 = if let Some(m) = &report.mp4 {
        m.clone()
    } else {
        inspect_mp4_structure(&mut f, file_size)?
    };
    let mdat_ranges = if mp4.mdat_ranges.is_empty() {
        // 极端情况连 ftyp/mdat 头都损坏，按整文件扫描
        vec![(0u64, file_size)]
    } else {
        mp4.mdat_ranges.clone()
    };

    let mut tpl = parse_reference_mp4(ref_path)?;
    if !mp4.ftyp_box.is_empty() {
        tpl.ftyp_box = mp4.ftyp_box.clone();
    }

    let samples = scan_mdat_video_samples(broken_path, &mdat_ranges, tpl.codec, tpl.nal_len_size)?;
    if samples.is_empty() {
        return Err(format!(
            "使用参考视频 {}（{}）扫描残缺数据未找到有效视频帧，请换一个同编码/同来源的完整视频重试。",
            ref_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("参考文件"),
            tpl.codec.label()
        ));
    }

    // 计算覆盖全部扫描帧的最小 mdat 切片，做到零拷贝直读原文件
    let mdat_start = samples.first().unwrap().file_offset;
    let last = samples.last().unwrap();
    let mdat_end = last.file_offset.saturating_add(last.size as u64).min(file_size);
    let mdat_len = mdat_end.saturating_sub(mdat_start);

    let header = build_virtual_mp4_header(&tpl, &samples, mdat_start, mdat_len)?;
    let ref_name = ref_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("参考视频")
        .to_string();

    Ok(RescuePlan {
        spec: VirtualStreamSpec::CompositeMp4 {
            header: Arc::new(header),
            path: broken_path.to_path_buf(),
            mdat_start,
            mdat_len,
        },
        mode: VideoPlayMode::RefMp4Rescue {
            ref_name,
            codec: tpl.codec.label(),
            frames: samples.len(),
        },
        lavf_format: Some("mov,mp4,m4a,3gp,3g2,mj2"),
    })
}

fn try_auto_sibling_ref_mp4(
    broken_path: &Path,
    report: &VideoProbeReport,
    mp4: &Mp4Structure,
) -> Option<RescuePlan> {
    let parent = broken_path.parent()?;
    let broken_canon = std::fs::canonicalize(broken_path).unwrap_or_else(|_| broken_path.to_path_buf());
    let broken_stem = broken_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut candidates: Vec<(i32, PathBuf)> = std::fs::read_dir(parent)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            if !p.is_file() {
                return false;
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());
            if !matches!(ext.as_deref(), Some("mp4" | "mov" | "m4v" | "3gp")) {
                return false;
            }
            let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            canon != broken_canon
        })
        .map(|p| {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // 优先测试前缀相似（同系列/同设备命名）的参考视频
            let common_prefix = broken_stem
                .bytes()
                .zip(stem.bytes())
                .take_while(|(a, b)| a == b)
                .count() as i32;
            (common_prefix, p)
        })
        .collect();

    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    // 最多探测前 8 个同目录完整 MP4，防止大目录卡顿
    let mut best: Option<(usize, RescuePlan)> = None;
    for (_, cand) in candidates.into_iter().take(8) {
        let Ok(tpl) = parse_reference_mp4(&cand) else {
            continue;
        };
        let brand_bonus: usize = if mp4.has_ftyp && tpl.major_brand == mp4.major_brand {
            1000
        } else {
            0
        };
        if let Ok(plan) = build_ref_mp4_rescue(broken_path, report, &cand) {
            let frames = match &plan.mode {
                VideoPlayMode::RefMp4Rescue { frames, .. } => *frames,
                _ => 0,
            };
            let score = frames + brand_bonus;
            if frames >= 3 && best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                best = Some((score, plan));
                // 若品牌匹配且已找到较多帧，直接采纳
                if brand_bonus > 0 && frames >= 15 {
                    break;
                }
            }
        }
    }

    best.map(|(_, plan)| plan)
}

// ============================================================================
// 7. libmpv 自定义流回调（mpv_stream_cb_add_ro）安全桥接层
// ============================================================================

pub struct StreamRegistry {
    next_id: AtomicU64,
    entries: Mutex<HashMap<String, VirtualStreamSpec>>,
}

impl StreamRegistry {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// 注册新的虚拟流，返回 `fvrescue://<id>` URI（同时清理旧条目防止常驻内存增长）
    pub fn register(&self, spec: VirtualStreamSpec) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let key = id.to_string();
        if let Ok(mut map) = self.entries.lock() {
            // 仅保留最近 2 个条目，避免长时间切换视频时旧头部索引堆积
            if map.len() >= 2 {
                map.clear();
            }
            map.insert(key.clone(), spec);
        }
        format!("fvrescue://{}", key)
    }

    pub fn lookup(&self, uri: &str) -> Option<VirtualStreamSpec> {
        let key = uri.strip_prefix("fvrescue://").unwrap_or(uri);
        self.entries.lock().ok()?.get(key).cloned()
    }
}

pub struct ActiveVirtualStream {
    spec: VirtualStreamSpec,
    file: File,
    pos: u64,
    cancelled: AtomicBool,
}

impl ActiveVirtualStream {
    pub fn open(spec: VirtualStreamSpec) -> Result<Self, String> {
        let path = match &spec {
            VirtualStreamSpec::OffsetFile { path, .. }
            | VirtualStreamSpec::CompositeMp4 { path, .. }
            | VirtualStreamSpec::InlineAnnexB { path, .. } => path,
        };
        let file = File::open(path).map_err(|e| e.to_string())?;
        Ok(Self {
            spec,
            file,
            pos: 0,
            cancelled: AtomicBool::new(false),
        })
    }

    pub fn size(&self) -> u64 {
        self.spec.total_size()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn seek(&mut self, offset: i64) -> i64 {
        if offset < 0 {
            return -1;
        }
        let clamped = (offset as u64).min(self.size());
        self.pos = clamped;
        clamped as i64
    }

    pub fn read(&mut self, out: &mut [u8]) -> i64 {
        if self.cancelled.load(Ordering::Acquire) {
            return -1;
        }
        if out.is_empty() {
            return 0;
        }
        let total = self.size();
        if self.pos >= total {
            return 0; // EOF
        }
        let max_read = (total - self.pos).min(out.len() as u64) as usize;
        let dst = &mut out[..max_read];

        match &self.spec {
            VirtualStreamSpec::OffsetFile { start_offset, .. } => {
                let file_pos = start_offset.saturating_add(self.pos);
                if self.file.seek(SeekFrom::Start(file_pos)).is_err() {
                    return -1;
                }
                match self.file.read(dst) {
                    Ok(n) => {
                        self.pos += n as u64;
                        n as i64
                    }
                    Err(_) => -1,
                }
            }
            VirtualStreamSpec::CompositeMp4 {
                header, mdat_start, ..
            } => {
                let hdr_len = header.len() as u64;
                if self.pos < hdr_len {
                    let h_off = self.pos as usize;
                    let take = (header.len() - h_off).min(dst.len());
                    dst[..take].copy_from_slice(&header[h_off..h_off + take]);
                    self.pos += take as u64;
                    take as i64
                } else {
                    let rel = self.pos - hdr_len;
                    let file_pos = mdat_start.saturating_add(rel);
                    if self.file.seek(SeekFrom::Start(file_pos)).is_err() {
                        return -1;
                    }
                    match self.file.read(dst) {
                        Ok(n) => {
                            self.pos += n as u64;
                            n as i64
                        }
                        Err(_) => -1,
                    }
                }
            }
            VirtualStreamSpec::InlineAnnexB { nals, offsets, .. } => {
                if nals.is_empty() {
                    return 0;
                }
                let mut written = 0usize;
                const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

                while written < dst.len() && self.pos < total {
                    // 二分查找当前虚拟位置所属的 NALU
                    let idx = match offsets.binary_search(&self.pos) {
                        Ok(i) => i.min(nals.len() - 1),
                        Err(i) => i.saturating_sub(1).min(nals.len() - 1),
                    };
                    let nal_vstart = offsets[idx];
                    let nal = nals[idx];
                    let in_nal = (self.pos - nal_vstart) as usize;
                    let remain_dst = dst.len() - written;

                    if in_nal < 4 {
                        let take = (4 - in_nal).min(remain_dst);
                        dst[written..written + take]
                            .copy_from_slice(&START_CODE[in_nal..in_nal + take]);
                        written += take;
                        self.pos += take as u64;
                    } else {
                        let payload_off = (in_nal - 4) as u64;
                        let payload_rem = (nal.payload_len as u64).saturating_sub(payload_off);
                        if payload_rem == 0 {
                            break;
                        }
                        let take = (payload_rem as usize).min(remain_dst);
                        let fpos = nal.payload_offset.saturating_add(payload_off);
                        if self.file.seek(SeekFrom::Start(fpos)).is_err() {
                            return if written > 0 { written as i64 } else { -1 };
                        }
                        match self.file.read(&mut dst[written..written + take]) {
                            Ok(0) => break,
                            Ok(n) => {
                                written += n;
                                self.pos += n as u64;
                            }
                            Err(_) => return if written > 0 { written as i64 } else { -1 },
                        }
                    }
                }
                written as i64
            }
        }
    }
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        let n = f.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

fn read_exact_or_err(f: &mut File, buf: &mut [u8]) -> Result<(), String> {
    let n = read_up_to(f, buf).map_err(|e| e.to_string())?;
    if n < buf.len() {
        Err("文件数据意外提前结束".to_string())
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use super::*;

    /// 构造标准 H.264 Baseline 16×16 合法 SPS / PPS / IDR(I_PCM) NALU（FFmpeg 可真实解码为 16×16 画面）
    pub fn sample_h264_nals() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let sps = vec![0x67, 0x42, 0xC0, 0x0A, 0xDD, 0xC4];
        let pps = vec![0x68, 0xCE, 0x38, 0x80];
        let mut idr = vec![0x65, 0x88, 0x84, 0x86, 0x80];
        idr.resize(idr.len() + 384, 0x80); // 16x16 Y(256) + Cb(64) + Cr(64)
        idr.push(0x80); // rbsp_trailing_bits
        (sps, pps, idr)
    }

    /// 生成完整的合法 H.264 MP4（moov 置于末尾，模拟手机录像/默认导出的非 FastStart MP4）
    pub fn build_complete_tail_moov_mp4(frame_count: usize, inline_sps_pps: bool) -> Vec<u8> {
        let (sps, pps, idr) = sample_h264_nals();
        let ftyp = default_ftyp_box();

        // 构造 mdat（长度前缀 AVCC 格式）
        let mut mdat_payload = Vec::new();
        let mut samples = Vec::new();
        let mdat_payload_offset = (ftyp.len() + 8) as u64;

        for _ in 0..frame_count {
            let start = mdat_payload_offset + mdat_payload.len() as u64;
            if inline_sps_pps {
                mdat_payload.extend_from_slice(&(sps.len() as u32).to_be_bytes());
                mdat_payload.extend_from_slice(&sps);
                mdat_payload.extend_from_slice(&(pps.len() as u32).to_be_bytes());
                mdat_payload.extend_from_slice(&pps);
            }
            mdat_payload.extend_from_slice(&(idr.len() as u32).to_be_bytes());
            mdat_payload.extend_from_slice(&idr);
            let end = mdat_payload_offset + mdat_payload.len() as u64;
            samples.push(ScannedSample {
                file_offset: start,
                size: (end - start) as u32,
                is_keyframe: true,
            });
        }

        // 构造合法 avcC + avc1 + stsd
        let mut avcc_body = vec![
            1,      // configurationVersion
            sps[1], // AVCProfileIndication
            sps[2], // profile_compatibility
            sps[3], // AVCLevelIndication
            0xFF,   // 4-byte NAL length size
            0xE1,   // numOfSequenceParameterSets = 1
        ];
        avcc_body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc_body.extend_from_slice(&sps);
        avcc_body.push(1); // numOfPictureParameterSets = 1
        avcc_body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc_body.extend_from_slice(&pps);
        let avcc = wrap_box(b"avcC", &avcc_body);

        let mut avc1_body = vec![0u8; 78];
        avc1_body[7] = 1; // data_reference_index = 1
        avc1_body[24..26].copy_from_slice(&16u16.to_be_bytes()); // width = 16
        avc1_body[26..28].copy_from_slice(&16u16.to_be_bytes()); // height = 16
        avc1_body[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
        avc1_body[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
        avc1_body[40..42].copy_from_slice(&1u16.to_be_bytes()); // frame_count = 1
        avc1_body[74..76].copy_from_slice(&24u16.to_be_bytes()); // depth = 24
        avc1_body[76..78].copy_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
        avc1_body.extend_from_slice(&avcc);
        let avc1 = wrap_box(b"avc1", &avc1_body);

        let mut stsd_body = Vec::new();
        stsd_body.extend_from_slice(&[0, 0, 0, 0]);
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&avc1);
        let stsd = wrap_box(b"stsd", &stsd_body);

        let tpl = RefVideoTrackTemplate {
            codec: VideoCodecKind::H264,
            nal_len_size: 4,
            mvhd_timescale: 1000,
            mdhd_timescale: 30_000,
            sample_delta: 1000,
            width_fixed: 16 << 16,
            height_fixed: 16 << 16,
            stsd_box: stsd,
            ftyp_box: ftyp.clone(),
            major_brand: *b"isom",
        };

        // 拼装 [ftyp][mdat][moov]（尾置 moov！）
        let mdat = wrap_box(b"mdat", &mdat_payload);
        // 复用 build_virtual_mp4_header 内部的 moov 结构逻辑，直接生成指向 mdat_payload_offset 的尾置 moov
        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&mdat);

        let mdhd_dur = (frame_count as u64) * 1000;
        let mvhd_dur = mdhd_dur * 1000 / 30_000;
        let mut stbl_c = Vec::new();
        stbl_c.extend_from_slice(&tpl.stsd_box);
        stbl_c.extend_from_slice(&make_stts(frame_count as u32, 1000));
        stbl_c.extend_from_slice(&make_stsc_one_per_chunk());
        stbl_c.extend_from_slice(&make_stsz(&samples));
        stbl_c.extend_from_slice(&make_co64(&samples, 0, 0));
        let stbl = wrap_box(b"stbl", &stbl_c);

        let mut minf_c = Vec::new();
        minf_c.extend_from_slice(&make_vmhd());
        minf_c.extend_from_slice(&make_dinf());
        minf_c.extend_from_slice(&stbl);
        let minf = wrap_box(b"minf", &minf_c);

        let mut mdia_c = Vec::new();
        mdia_c.extend_from_slice(&make_mdhd_v1(30_000, mdhd_dur));
        mdia_c.extend_from_slice(&make_hdlr_vide());
        mdia_c.extend_from_slice(&minf);
        let mdia = wrap_box(b"mdia", &mdia_c);

        let mut trak_c = Vec::new();
        trak_c.extend_from_slice(&make_tkhd_v1(mvhd_dur, 16 << 16, 16 << 16));
        trak_c.extend_from_slice(&mdia);
        let trak = wrap_box(b"trak", &trak_c);

        let mut moov_c = Vec::new();
        moov_c.extend_from_slice(&make_mvhd_v1(1000, mvhd_dur));
        moov_c.extend_from_slice(&trak);
        let moov = wrap_box(b"moov", &moov_c);

        out.extend_from_slice(&moov);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::*;
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fastview_rescue_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_download_suffix_stripping_and_detection() {
        assert_eq!(
            strip_download_suffixes(Path::new("movie.mp4.!qb")),
            (Some("mp4".to_string()), true)
        );
        assert_eq!(
            strip_download_suffixes(Path::new("anime.mkv.part")),
            (Some("mkv".to_string()), true)
        );
        assert_eq!(
            strip_download_suffixes(Path::new("clip.avi.crdownload")),
            (Some("avi".to_string()), true)
        );
        assert_eq!(
            strip_download_suffixes(Path::new("film.ts.xltd")),
            (Some("ts".to_string()), true)
        );
        assert_eq!(
            strip_download_suffixes(Path::new("video.mov.part1")),
            (Some("mov".to_string()), true)
        );
        assert!(is_video_by_name(Path::new("movie.mp4.!qb")));
        assert!(is_video_by_name(Path::new("show.mkv.bc!")));
        assert!(!is_video_by_name(Path::new("archive.zip.part")));
        assert!(!is_video_or_partial(Path::new("photo.jpg")));
        assert!(!is_video_or_partial(Path::new("doc.pdf")));
    }

    #[test]
    fn test_magic_bytes_sniffing() {
        // MKV EBML
        assert_eq!(
            sniff_bytes(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(ContainerKind::Matroska)
        );
        // AVI
        assert_eq!(
            sniff_bytes(b"RIFF\x10\x00\x00\x00AVI LIST"),
            Some(ContainerKind::Avi)
        );
        // FLV
        assert_eq!(
            sniff_bytes(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00"),
            Some(ContainerKind::Flv)
        );
        // MP4 vs HEIC 隔离
        assert_eq!(
            sniff_bytes(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00"),
            Some(ContainerKind::Mp4)
        );
        assert_eq!(
            sniff_bytes(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"),
            None
        );
        // MPEG-TS (188 字节步进)
        let mut ts = vec![0u8; 188 * 5];
        for i in 0..5 {
            ts[i * 188] = 0x47;
        }
        assert_eq!(sniff_bytes(&ts), Some(ContainerKind::MpegTs));
    }

    #[test]
    fn test_truncated_mp4_ref_and_inline_rescue() {
        let dir = temp_test_dir("mp4");
        let full_bytes = build_complete_tail_moov_mp4(5, false);
        let ref_path = dir.join("episode_01.mp4");
        std::fs::write(&ref_path, &full_bytes).unwrap();

        // 截断末尾 moov，模拟下载到 99% 的非 FastStart MP4，并在 mdat 内部插入 4KB BT 空洞 + 后续已下载帧
        let moov_pos = full_bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let mut broken = full_bytes[..moov_pos].to_vec();
        let mdat_hdr_pos = 24usize;
        let mdat_first_frame_off = mdat_hdr_pos + 8;
        let one_frame = full_bytes[mdat_first_frame_off..mdat_first_frame_off + 4 + 390].to_vec();
        broken.extend_from_slice(&vec![0u8; 4096]);
        broken.extend_from_slice(&one_frame);
        // 更新 mdat 声明大小使其覆盖整段残缺 mdat（模拟原始完整文件 mdat 声明更大但末尾未下完）
        let declared_mdat_sz = (broken.len() - mdat_hdr_pos + 8192) as u32;
        broken[mdat_hdr_pos..mdat_hdr_pos + 4].copy_from_slice(&declared_mdat_sz.to_be_bytes());
        let broken_path = dir.join("episode_02.mp4.!qb");
        std::fs::write(&broken_path, &broken).unwrap();

        let report = probe_video_file(&broken_path);
        assert!(report.has_download_suffix);
        assert!(report.is_mp4_missing_moov());

        // 自动匹配同目录参考视频重建虚拟 MP4（应完整恢复 5 + 1 = 6 帧，跳过中间 4KB 空洞）
        let plan = build_auto_rescue_plan(&broken_path, &report, None).unwrap();
        match &plan.mode {
            VideoPlayMode::RefMp4Rescue { frames, .. } => assert_eq!(*frames, 6),
            other => panic!("期望 RefMp4Rescue，实际得到 {:?}", other),
        }

        // 验证合成的虚拟流本身可被再次解析为带完整 moov 的 FastStart MP4
        let mut stream = ActiveVirtualStream::open(plan.spec).unwrap();
        let mut vbytes = vec![0u8; stream.size() as usize];
        let mut got = 0usize;
        while got < vbytes.len() {
            let n = stream.read(&mut vbytes[got..]);
            assert!(n > 0);
            got += n as usize;
        }
        assert!(vbytes.windows(4).any(|w| w == b"moov"));
        assert!(vbytes.windows(4).any(|w| w == b"co64"));

        // 测试无参考文件时的内联 SPS/PPS 盲扫（放独立目录避免命中同目录参考）
        let iso_dir = temp_test_dir("inline");
        let inline_full = build_complete_tail_moov_mp4(4, true);
        let inline_moov = inline_full.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let inline_broken = iso_dir.join("rec_99pct.mp4.part");
        std::fs::write(&inline_broken, &inline_full[..inline_moov]).unwrap();

        let rep2 = probe_video_file(&inline_broken);
        assert!(rep2.is_mp4_missing_moov());
        let plan2 = build_auto_rescue_plan(&inline_broken, &rep2, None).unwrap();
        match &plan2.mode {
            VideoPlayMode::InlineAnnexBRescue { frames, .. } => assert_eq!(*frames, 4),
            other => panic!("期望 InlineAnnexBRescue，实际得到 {:?}", other),
        }

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&iso_dir);
    }

    #[test]
    fn test_leading_zero_hole_skip_detection() {
        let dir = temp_test_dir("zeroskip");
        let mut data = vec![0u8; 128 * 1024]; // 128 KB 头部全零空洞
        let mut ts = vec![0u8; 188 * 16];
        for i in 0..16 {
            ts[i * 188] = 0x47;
            ts[i * 188 + 1] = 0x40;
        }
        data.extend_from_slice(&ts);
        let path = dir.join("123456.crdownload");
        std::fs::write(&path, &data).unwrap();

        assert!(is_video_or_partial(&path));
        let rep = probe_video_file(&path);
        assert_eq!(rep.leading_zero_bytes, 128 * 1024);
        assert_eq!(rep.first_sync_offset, Some(128 * 1024));
        assert_eq!(rep.container, Some(ContainerKind::MpegTs));

        let plan = build_auto_rescue_plan(&path, &rep, None).unwrap();
        assert!(matches!(
            plan.mode,
            VideoPlayMode::ZeroSkipRescue {
                skipped_bytes: 131072
            }
        ));
        let mut stream = ActiveVirtualStream::open(plan.spec).unwrap();
        let mut first4 = [0u8; 4];
        assert_eq!(stream.read(&mut first4), 4);
        assert_eq!(first4[0], 0x47);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
