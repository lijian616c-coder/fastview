use crossbeam_channel::{unbounded, Receiver, Sender};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// 默认首屏清晰渲染边长（约 180–200 DPI，兼顾首屏秒开与 HiDPI 清晰度）
pub const PDF_BASE_RENDER_DIM: u32 = 2048;
/// 放大时矢量高清重渲的最大边长上限（单页 4800px，避免超大显存/内存占用）
pub const PDF_MAX_RENDER_DIM: u32 = 4800;
/// 底部页面缩略图最大边长
pub const PDF_THUMB_MAX_DIM: u32 = 160;

/// 页面全尺寸缓存上限（256 MB 或最多 16 页）
const MAX_PDF_CACHE_BYTES: usize = 256 * 1024 * 1024;
const MAX_PDF_CACHE_PAGES: usize = 16;
/// 页面缩略图缓存上限
const MAX_PDF_THUMB_PAGES: usize = 200;

/// 判断路径是否为 PDF 文档
pub fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("pdf"))
        .unwrap_or(false)
}

/// 将目标像素尺寸归档到离散清晰度档位，避免平滑缩放时重复反复重渲
pub fn quantize_render_dim(desired_max_dim: u32) -> u32 {
    if desired_max_dim <= PDF_BASE_RENDER_DIM {
        PDF_BASE_RENDER_DIM
    } else if desired_max_dim <= 3072 {
        3072
    } else if desired_max_dim <= 4096 {
        4096
    } else {
        PDF_MAX_RENDER_DIM
    }
}

/// 根据毫米尺寸识别常见标准纸张规格
pub fn detect_paper_label(mm_w: f32, mm_h: f32) -> Option<&'static str> {
    let (short, long) = if mm_w <= mm_h {
        (mm_w, mm_h)
    } else {
        (mm_h, mm_w)
    };
    let standards: &[(&str, f32, f32)] = &[
        ("A3", 297.0, 420.0),
        ("A4", 210.0, 297.0),
        ("A5", 148.0, 210.0),
        ("B5", 176.0, 250.0),
        ("Letter", 215.9, 279.4),
        ("Legal", 215.9, 355.6),
        ("16:9 演示", 190.5, 338.7),
    ];
    for &(name, sw, lh) in standards {
        if (short - sw).abs() <= 4.0 && (long - lh).abs() <= 4.0 {
            return Some(name);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct PdfDocInfo {
    pub doc_id: u64,
    pub path: PathBuf,
    pub file_size: u64,
    pub page_count: u32,
    pub is_password_protected: bool,
}

#[derive(Debug, Clone)]
pub enum PdfOpenOutcome {
    Opened(PdfDocInfo),
    PasswordRequired {
        doc_id: u64,
        path: PathBuf,
        wrong_password: bool,
    },
    Error {
        doc_id: u64,
        message: String,
    },
}

#[derive(Clone)]
pub struct PdfRenderedPage {
    pub doc_id: u64,
    /// 页面逻辑尺寸（96 DPI DIPs，换算 PDF points = dip * 72 / 96）
    pub logical_w: f32,
    pub logical_h: f32,
    /// 实际渲染的像素尺寸
    pub width: u32,
    pub height: u32,
    /// 本次请求的清晰度档位（用于判断是否需要放大重渲）
    pub quality_dim: u32,
    /// 等效渲染 DPI
    pub dpi: f32,
    pub rgba: Vec<u8>,
    pub byte_size: usize,
}

#[derive(Clone)]
pub enum PdfPageEntry {
    Ready(Arc<PdfRenderedPage>),
    Error(String),
}

#[derive(Default)]
pub struct PdfPollEvents {
    pub open_outcomes: Vec<PdfOpenOutcome>,
    pub rendered_pages: Vec<(u64, u32)>,
    pub rendered_thumbs: Vec<(u64, u32)>,
}

enum WorkerCmd {
    Open {
        doc_id: u64,
        path: PathBuf,
        password: Option<String>,
    },
    Close,
}

struct PageRenderJob {
    doc_id: u64,
    page_index: u32,
    quality_dim: u32,
    nav_gen: u64,
    high_priority: bool,
}

struct ThumbRenderJob {
    doc_id: u64,
    page_index: u32,
}

enum WorkerReply {
    Open(PdfOpenOutcome),
    Page {
        doc_id: u64,
        page_index: u32,
        quality_dim: u32,
        entry: PdfPageEntry,
    },
    PageSkipped {
        doc_id: u64,
        page_index: u32,
        quality_dim: u32,
    },
    Thumb {
        doc_id: u64,
        page_index: u32,
        rgba: Option<(u32, u32, Vec<u8>)>,
    },
}

/// 基于 Windows 原生 WinRT `Windows.Data.Pdf` 的单所有权异步 PDF 渲染缓存引擎。
/// 内部由单一专属 MTA 线程持有 `PdfDocument` 实例，彻底规避 WinRT 跨线程并发隐患，
/// 同时提供 4 级优先级队列（开关文档 > 当前页/放大高清重渲 > 相邻页预加载 > 页缩略图）。
pub struct PdfEngine {
    active_doc_id: Arc<AtomicU64>,
    nav_gen: Arc<AtomicU64>,

    pages: HashMap<(u64, u32), PdfPageEntry>,
    lru: VecDeque<(u64, u32)>,
    total_bytes: usize,
    /// 正在渲染中的页面及其请求的清晰度档位
    in_flight: HashMap<(u64, u32), u32>,

    thumbs: HashMap<(u64, u32), Option<(u32, u32, Vec<u8>)>>,
    thumb_lru: VecDeque<(u64, u32)>,
    thumb_in_flight: HashSet<(u64, u32)>,

    cmd_tx: Sender<WorkerCmd>,
    high_tx: Sender<PageRenderJob>,
    low_tx: Sender<PageRenderJob>,
    thumb_tx: Sender<ThumbRenderJob>,
    reply_rx: Receiver<WorkerReply>,

    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl PdfEngine {
    pub fn new() -> Self {
        let (cmd_tx, cmd_rx) = unbounded::<WorkerCmd>();
        let (high_tx, high_rx) = unbounded::<PageRenderJob>();
        let (low_tx, low_rx) = unbounded::<PageRenderJob>();
        let (thumb_tx, thumb_rx) = unbounded::<ThumbRenderJob>();
        let (reply_tx, reply_rx) = unbounded::<WorkerReply>();

        let active_doc_id = Arc::new(AtomicU64::new(0));
        let nav_gen = Arc::new(AtomicU64::new(1));
        let repaint_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

        let doc_id_clone = active_doc_id.clone();
        let nav_gen_clone = nav_gen.clone();
        let ctx_clone = repaint_ctx.clone();

        thread::Builder::new()
            .name("fv-pdf-worker".to_string())
            .spawn(move || {
                run_pdf_worker(
                    cmd_rx,
                    high_rx,
                    low_rx,
                    thumb_rx,
                    reply_tx,
                    doc_id_clone,
                    nav_gen_clone,
                    ctx_clone,
                );
            })
            .ok();

        Self {
            active_doc_id,
            nav_gen,
            pages: HashMap::new(),
            lru: VecDeque::new(),
            total_bytes: 0,
            in_flight: HashMap::new(),
            thumbs: HashMap::new(),
            thumb_lru: VecDeque::new(),
            thumb_in_flight: HashSet::new(),
            cmd_tx,
            high_tx,
            low_tx,
            thumb_tx,
            reply_rx,
            repaint_ctx,
        }
    }

    pub fn bind_context(&self, ctx: &egui::Context) {
        if let Ok(mut guard) = self.repaint_ctx.lock() {
            if guard.is_none() {
                *guard = Some(ctx.clone());
            }
        }
    }

    pub fn open(&mut self, path: &Path, password: Option<String>) -> u64 {
        let doc_id = self.active_doc_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.clear_caches();
        let _ = self.cmd_tx.send(WorkerCmd::Open {
            doc_id,
            path: path.to_path_buf(),
            password,
        });
        doc_id
    }

    pub fn close(&mut self) {
        self.active_doc_id.fetch_add(1, Ordering::SeqCst);
        self.clear_caches();
        let _ = self.cmd_tx.send(WorkerCmd::Close);
    }

    pub fn bump_nav_gen(&self) -> u64 {
        self.nav_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn poll(&mut self) -> PdfPollEvents {
        let mut ev = PdfPollEvents::default();
        let current_doc = self.active_doc_id.load(Ordering::SeqCst);

        while let Ok(reply) = self.reply_rx.try_recv() {
            match reply {
                WorkerReply::Open(outcome) => {
                    let outcome_doc_id = match &outcome {
                        PdfOpenOutcome::Opened(info) => info.doc_id,
                        PdfOpenOutcome::PasswordRequired { doc_id, .. } => *doc_id,
                        PdfOpenOutcome::Error { doc_id, .. } => *doc_id,
                    };
                    if outcome_doc_id == current_doc {
                        ev.open_outcomes.push(outcome);
                    }
                }
                WorkerReply::Page {
                    doc_id,
                    page_index,
                    quality_dim,
                    entry,
                } => {
                    let key = (doc_id, page_index);
                    if self.in_flight.get(&key).copied() == Some(quality_dim) {
                        self.in_flight.remove(&key);
                    }
                    if doc_id != current_doc {
                        continue;
                    }
                    // 若缓存已有更高分辨率的同一页，不要被旧的低分辨率结果覆盖
                    if let (
                        Some(PdfPageEntry::Ready(existing)),
                        PdfPageEntry::Ready(incoming),
                    ) = (self.pages.get(&key), &entry)
                    {
                        if existing.quality_dim > incoming.quality_dim {
                            continue;
                        }
                    }

                    let added = match &entry {
                        PdfPageEntry::Ready(p) => p.byte_size,
                        PdfPageEntry::Error(_) => 0,
                    };
                    if let Some(PdfPageEntry::Ready(old)) = self.pages.insert(key, entry) {
                        self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
                    }
                    self.total_bytes += added;
                    self.touch_lru(key);
                    ev.rendered_pages.push(key);
                }
                WorkerReply::PageSkipped {
                    doc_id,
                    page_index,
                    quality_dim,
                } => {
                    let key = (doc_id, page_index);
                    if self.in_flight.get(&key).copied() == Some(quality_dim) {
                        self.in_flight.remove(&key);
                    }
                }
                WorkerReply::Thumb {
                    doc_id,
                    page_index,
                    rgba,
                } => {
                    let key = (doc_id, page_index);
                    self.thumb_in_flight.remove(&key);
                    if doc_id != current_doc {
                        continue;
                    }
                    self.thumbs.insert(key, rgba);
                    self.thumb_lru.retain(|k| k != &key);
                    self.thumb_lru.push_back(key);
                    while self.thumb_lru.len() > MAX_PDF_THUMB_PAGES {
                        if let Some(old) = self.thumb_lru.pop_front() {
                            self.thumbs.remove(&old);
                        }
                    }
                    ev.rendered_thumbs.push(key);
                }
            }
        }

        self.evict_if_needed();
        ev
    }

    pub fn get_page(&mut self, doc_id: u64, page_index: u32) -> Option<PdfPageEntry> {
        let key = (doc_id, page_index);
        if let Some(entry) = self.pages.get(&key).cloned() {
            self.touch_lru(key);
            return Some(entry);
        }
        None
    }

    pub fn request_page(
        &mut self,
        doc_id: u64,
        page_index: u32,
        quality_dim: u32,
        nav_gen: u64,
        high_priority: bool,
    ) {
        let key = (doc_id, page_index);
        if let Some(PdfPageEntry::Ready(existing)) = self.pages.get(&key) {
            if existing.quality_dim >= quality_dim {
                return;
            }
        }
        if let Some(&pending_dim) = self.in_flight.get(&key) {
            if pending_dim >= quality_dim {
                return;
            }
        }
        self.in_flight.insert(key, quality_dim);
        let job = PageRenderJob {
            doc_id,
            page_index,
            quality_dim,
            nav_gen,
            high_priority,
        };
        if high_priority {
            let _ = self.high_tx.send(job);
        } else {
            let _ = self.low_tx.send(job);
        }
    }

    pub fn get_or_request_thumb(
        &mut self,
        doc_id: u64,
        page_index: u32,
    ) -> Option<&(u32, u32, Vec<u8>)> {
        let key = (doc_id, page_index);
        if !self.thumbs.contains_key(&key) && !self.thumb_in_flight.contains(&key) {
            self.thumb_in_flight.insert(key);
            let _ = self.thumb_tx.send(ThumbRenderJob { doc_id, page_index });
        }
        self.thumbs.get(&key).and_then(|o| o.as_ref())
    }

    pub fn cached_count(&self) -> usize {
        self.pages.len()
    }

    pub fn cached_mb(&self) -> f32 {
        self.total_bytes as f32 / (1024.0 * 1024.0)
    }

    fn clear_caches(&mut self) {
        self.pages.clear();
        self.lru.clear();
        self.total_bytes = 0;
        self.in_flight.clear();
        self.thumbs.clear();
        self.thumb_lru.clear();
        self.thumb_in_flight.clear();
    }

    fn touch_lru(&mut self, key: (u64, u32)) {
        self.lru.retain(|k| k != &key);
        self.lru.push_back(key);
    }

    fn evict_if_needed(&mut self) {
        while (self.total_bytes > MAX_PDF_CACHE_BYTES || self.lru.len() > MAX_PDF_CACHE_PAGES)
            && self.lru.len() > 2
        {
            if let Some(oldest) = self.lru.pop_front() {
                if let Some(PdfPageEntry::Ready(old)) = self.pages.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
                }
            }
        }
    }
}

fn notify_ui(ctx_holder: &Arc<Mutex<Option<egui::Context>>>) {
    if let Ok(guard) = ctx_holder.lock() {
        if let Some(ctx) = guard.as_ref() {
            ctx.request_repaint();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pdf_worker(
    cmd_rx: Receiver<WorkerCmd>,
    high_rx: Receiver<PageRenderJob>,
    low_rx: Receiver<PageRenderJob>,
    thumb_rx: Receiver<ThumbRenderJob>,
    reply_tx: Sender<WorkerReply>,
    active_doc_id: Arc<AtomicU64>,
    nav_gen: Arc<AtomicU64>,
    ctx_holder: Arc<Mutex<Option<egui::Context>>>,
) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let mut state = WorkerDocState::default();

    enum WorkItem {
        Cmd(WorkerCmd),
        High(PageRenderJob),
        Low(PageRenderJob),
        Thumb(ThumbRenderJob),
    }

    loop {
        // 严格按 4 级优先级抢占消费：文档开关 > 当前页/高倍重渲 > 预加载相邻页 > 页面缩略图
        let item = if let Ok(c) = cmd_rx.try_recv() {
            WorkItem::Cmd(c)
        } else if let Ok(j) = high_rx.try_recv() {
            WorkItem::High(j)
        } else if let Ok(j) = low_rx.try_recv() {
            WorkItem::Low(j)
        } else if let Ok(t) = thumb_rx.try_recv() {
            WorkItem::Thumb(t)
        } else {
            crossbeam_channel::select! {
                recv(cmd_rx) -> msg => match msg { Ok(c) => WorkItem::Cmd(c), Err(_) => break },
                recv(high_rx) -> msg => match msg { Ok(j) => WorkItem::High(j), Err(_) => break },
                recv(low_rx) -> msg => match msg { Ok(j) => WorkItem::Low(j), Err(_) => break },
                recv(thumb_rx) -> msg => match msg { Ok(t) => WorkItem::Thumb(t), Err(_) => break },
            }
        };

        match item {
            WorkItem::Cmd(WorkerCmd::Close) => {
                state.close();
            }
            WorkItem::Cmd(WorkerCmd::Open {
                doc_id,
                path,
                password,
            }) => {
                if doc_id != active_doc_id.load(Ordering::SeqCst) {
                    continue;
                }
                state.close();
                let outcome = state.open(doc_id, &path, password.as_deref());
                let _ = reply_tx.send(WorkerReply::Open(outcome));
                notify_ui(&ctx_holder);
            }
            WorkItem::High(mut job) => {
                // 如果连续快速翻页或缩放，合并丢弃队列中过时的同高优任务，只渲染最新一条
                while let Ok(newer) = high_rx.try_recv() {
                    let _ = reply_tx.send(WorkerReply::PageSkipped {
                        doc_id: job.doc_id,
                        page_index: job.page_index,
                        quality_dim: job.quality_dim,
                    });
                    job = newer;
                }
                if job.doc_id != active_doc_id.load(Ordering::SeqCst) {
                    continue;
                }
                if job.nav_gen < nav_gen.load(Ordering::Relaxed) {
                    let _ = reply_tx.send(WorkerReply::PageSkipped {
                        doc_id: job.doc_id,
                        page_index: job.page_index,
                        quality_dim: job.quality_dim,
                    });
                    continue;
                }
                let entry = state.render_page(job.doc_id, job.page_index, job.quality_dim);
                let _ = reply_tx.send(WorkerReply::Page {
                    doc_id: job.doc_id,
                    page_index: job.page_index,
                    quality_dim: job.quality_dim,
                    entry,
                });
                notify_ui(&ctx_holder);
            }
            WorkItem::Low(job) => {
                if job.doc_id != active_doc_id.load(Ordering::SeqCst) {
                    continue;
                }
                let cur_gen = nav_gen.load(Ordering::Relaxed);
                if !job.high_priority && job.nav_gen + 1 < cur_gen {
                    let _ = reply_tx.send(WorkerReply::PageSkipped {
                        doc_id: job.doc_id,
                        page_index: job.page_index,
                        quality_dim: job.quality_dim,
                    });
                    continue;
                }
                let entry = state.render_page(job.doc_id, job.page_index, job.quality_dim);
                let _ = reply_tx.send(WorkerReply::Page {
                    doc_id: job.doc_id,
                    page_index: job.page_index,
                    quality_dim: job.quality_dim,
                    entry,
                });
                notify_ui(&ctx_holder);
            }
            WorkItem::Thumb(job) => {
                if job.doc_id != active_doc_id.load(Ordering::SeqCst) {
                    continue;
                }
                let rgba = state.render_thumbnail(job.doc_id, job.page_index).ok();
                let _ = reply_tx.send(WorkerReply::Thumb {
                    doc_id: job.doc_id,
                    page_index: job.page_index,
                    rgba,
                });
                notify_ui(&ctx_holder);
            }
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct WorkerDocState {
    doc_id: u64,
    doc: Option<windows::Data::Pdf::PdfDocument>,
}

#[cfg(windows)]
impl WorkerDocState {
    fn close(&mut self) {
        self.doc = None;
        self.doc_id = 0;
    }

    fn open(&mut self, doc_id: u64, path: &Path, password: Option<&str>) -> PdfOpenOutcome {
        use windows::core::HSTRING;
        use windows::Data::Pdf::PdfDocument;
        use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                return PdfOpenOutcome::Error {
                    doc_id,
                    message: format!("无法读取 PDF 文件: {}", e),
                };
            }
        };
        let file_size = bytes.len() as u64;

        let load_res = (|| -> windows::core::Result<PdfDocument> {
            let stream = InMemoryRandomAccessStream::new()?;
            let out_stream = stream.GetOutputStreamAt(0)?;
            let writer = DataWriter::CreateDataWriter(&out_stream)?;
            // 分块写入，避免超大 PDF 单次 WinRT 缓冲拷贝异常
            for chunk in bytes.chunks(1024 * 1024) {
                writer.WriteBytes(chunk)?;
            }
            writer.StoreAsync()?.join()?;
            writer.FlushAsync()?.join()?;
            let _ = writer.DetachStream();
            stream.Seek(0)?;

            match password {
                Some(pwd) => {
                    let h = HSTRING::from(pwd);
                    PdfDocument::LoadFromStreamWithPasswordAsync(&stream, &h)?.join()
                }
                None => PdfDocument::LoadFromStreamAsync(&stream)?.join(),
            }
        })();

        match load_res {
            Ok(doc) => {
                let page_count = doc.PageCount().unwrap_or(0);
                if page_count == 0 {
                    return PdfOpenOutcome::Error {
                        doc_id,
                        message: "该 PDF 不包含任何有效页面".to_string(),
                    };
                }
                let is_password_protected = doc.IsPasswordProtected().unwrap_or(false);
                self.doc_id = doc_id;
                self.doc = Some(doc);
                PdfOpenOutcome::Opened(PdfDocInfo {
                    doc_id,
                    path: path.to_path_buf(),
                    file_size,
                    page_count,
                    is_password_protected,
                })
            }
            Err(err) => {
                let hr = err.code().0 as u32;
                // 0x80070056 = HRESULT_FROM_WIN32(ERROR_WRONG_PASSWORD)
                // 0x80070005 = E_ACCESSDENIED (部分加密 PDF 在某些 Windows 版本下返回此码)
                if hr == 0x8007_0056 || hr == 0x8007_0005 {
                    PdfOpenOutcome::PasswordRequired {
                        doc_id,
                        path: path.to_path_buf(),
                        wrong_password: password.is_some(),
                    }
                } else {
                    PdfOpenOutcome::Error {
                        doc_id,
                        message: format!("PDF 解析失败 (0x{:08X}): {}", hr, err.message()),
                    }
                }
            }
        }
    }

    fn render_page(&self, doc_id: u64, page_index: u32, quality_dim: u32) -> PdfPageEntry {
        if self.doc_id != doc_id {
            return PdfPageEntry::Error("文档已切换".to_string());
        }
        let Some(doc) = &self.doc else {
            return PdfPageEntry::Error("PDF 尚未打开".to_string());
        };
        match render_pdf_page_rgba(doc, doc_id, page_index, quality_dim) {
            Ok(page) => PdfPageEntry::Ready(Arc::new(page)),
            Err(e) => PdfPageEntry::Error(e),
        }
    }

    fn render_thumbnail(&self, doc_id: u64, page_index: u32) -> Result<(u32, u32, Vec<u8>), String> {
        if self.doc_id != doc_id {
            return Err("文档已切换".to_string());
        }
        let Some(doc) = &self.doc else {
            return Err("PDF 尚未打开".to_string());
        };
        let page = render_pdf_page_rgba(doc, doc_id, page_index, PDF_THUMB_MAX_DIM)?;
        Ok((page.width, page.height, page.rgba))
    }
}

#[cfg(windows)]
fn render_pdf_page_rgba(
    doc: &windows::Data::Pdf::PdfDocument,
    doc_id: u64,
    page_index: u32,
    target_max_dim: u32,
) -> Result<PdfRenderedPage, String> {
    use windows::Data::Pdf::PdfPageRenderOptions;
    use windows::Graphics::Imaging::BitmapEncoder;
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    use windows::UI::Color;

    let page = doc
        .GetPage(page_index)
        .map_err(|e| format!("无法获取第 {} 页: {}", page_index + 1, e))?;

    let sz = page
        .Size()
        .map_err(|e| format!("无法读取页面尺寸: {}", e))?;
    let logical_w = sz.Width.max(1.0);
    let logical_h = sz.Height.max(1.0);
    let max_side = logical_w.max(logical_h);

    let clamped_target = target_max_dim.clamp(32, PDF_MAX_RENDER_DIM);
    let scale = (clamped_target as f32 / max_side).clamp(0.05, 8.0);
    let dst_w = (logical_w * scale)
        .round()
        .clamp(16.0, PDF_MAX_RENDER_DIM as f32) as u32;
    let dst_h = (logical_h * scale)
        .round()
        .clamp(16.0, PDF_MAX_RENDER_DIM as f32) as u32;

    let options = PdfPageRenderOptions::new().map_err(|e| e.to_string())?;
    options
        .SetDestinationWidth(dst_w)
        .map_err(|e| e.to_string())?;
    options
        .SetDestinationHeight(dst_h)
        .map_err(|e| e.to_string())?;
    options
        .SetBackgroundColor(Color {
            A: 255,
            R: 255,
            G: 255,
            B: 255,
        })
        .map_err(|e| e.to_string())?;
    options
        .SetIsIgnoringHighContrast(true)
        .map_err(|e| e.to_string())?;

    // 使用无压缩 BMP 编码器，免去 PNG 压缩/解压 CPU 开销，单页渲染速度提升 3–5 倍
    let use_bmp = BitmapEncoder::BmpEncoderId()
        .and_then(|guid| options.SetBitmapEncoderId(guid))
        .is_ok();

    let out_stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
    page.RenderWithOptionsToStreamAsync(&out_stream, &options)
        .map_err(|e| format!("渲染第 {} 页失败: {}", page_index + 1, e))?
        .join()
        .map_err(|e| format!("渲染第 {} 页失败: {}", page_index + 1, e))?;

    // 主动释放 PdfPage 底层 WinRT/Direct2D 资源
    let _ = page.Close();

    let size_u64 = out_stream.Size().map_err(|e| e.to_string())?;
    let size_u32 = u32::try_from(size_u64).map_err(|_| "渲染输出超出缓冲范围".to_string())?;
    if size_u32 == 0 {
        return Err("渲染输出为空".to_string());
    }

    let in_stream = out_stream
        .GetInputStreamAt(0)
        .map_err(|e| e.to_string())?;
    let reader = DataReader::CreateDataReader(&in_stream).map_err(|e| e.to_string())?;
    reader
        .LoadAsync(size_u32)
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|e| e.to_string())?;

    let mut raw_bytes = vec![0u8; size_u32 as usize];
    reader
        .ReadBytes(&mut raw_bytes)
        .map_err(|e| e.to_string())?;
    let _ = reader.DetachStream();

    let fmt = if use_bmp {
        image::ImageFormat::Bmp
    } else {
        image::ImageFormat::Png
    };

    let decoded = image::load_from_memory_with_format(&raw_bytes, fmt)
        .or_else(|_| image::load_from_memory(&raw_bytes))
        .map_err(|e| format!("解码渲染结果失败: {}", e))?;

    let rgba_img = decoded.to_rgba8();
    let (w, h) = rgba_img.dimensions();
    let mut rgba = rgba_img.into_raw();

    // WIC 32-bit BMP 可能保留 X 通道为 0，这里统一设为不透明白底（255）确保零透明异常
    if use_bmp {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    let byte_size = rgba.len();
    let dpi = 96.0 * (w as f32 / logical_w);

    Ok(PdfRenderedPage {
        doc_id,
        logical_w,
        logical_h,
        width: w,
        height: h,
        quality_dim: target_max_dim,
        dpi,
        rgba,
        byte_size,
    })
}

#[cfg(not(windows))]
#[derive(Default)]
struct WorkerDocState;

#[cfg(not(windows))]
impl WorkerDocState {
    fn close(&mut self) {}
    fn open(&mut self, doc_id: u64, _path: &Path, _password: Option<&str>) -> PdfOpenOutcome {
        PdfOpenOutcome::Error {
            doc_id,
            message: "当前构建平台不支持 Windows.Data.Pdf 原生渲染".to_string(),
        }
    }
    fn render_page(&self, _doc_id: u64, _page_index: u32, _quality_dim: u32) -> PdfPageEntry {
        PdfPageEntry::Error("不支持当前平台".to_string())
    }
    fn render_thumbnail(&self, _doc_id: u64, _page_index: u32) -> Result<(u32, u32, Vec<u8>), String> {
        Err("不支持当前平台".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一份标准 2 页 PDF 1.4 字节流（第 1 页含红色矩形，第 2 页含蓝色矩形）
    fn build_two_page_sample_pdf() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets: Vec<usize> = vec![0];

        let mut push_obj = |body: &str| {
            offsets.push(pdf.len());
            pdf.extend_from_slice(body.as_bytes());
        };

        push_obj("1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        push_obj("2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n");
        push_obj(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 5 0 R >>\nendobj\n",
        );
        push_obj(
            "4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 6 0 R >>\nendobj\n",
        );

        let stream1 = "1 0 0 rg 100 300 395 240 re f\n";
        push_obj(&format!(
            "5 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
            stream1.len(),
            stream1
        ));

        let stream2 = "0 0 1 rg 100 300 395 240 re f\n";
        push_obj(&format!(
            "6 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
            stream2.len(),
            stream2
        ));

        let xref_pos = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", offsets.len()).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for off in &offsets[1..] {
            pdf.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                offsets.len(),
                xref_pos
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn test_helpers() {
        assert!(is_pdf(Path::new("report.PDF")));
        assert!(!is_pdf(Path::new("photo.jpg")));
        assert_eq!(detect_paper_label(210.0, 297.0), Some("A4"));
        assert_eq!(detect_paper_label(297.0, 210.0), Some("A4"));
        assert_eq!(quantize_render_dim(1200), PDF_BASE_RENDER_DIM);
        assert_eq!(quantize_render_dim(2500), 3072);
        assert_eq!(quantize_render_dim(5000), PDF_MAX_RENDER_DIM);
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_pdf_render_two_pages_and_hidpi_upgrade() {
        let tmp = std::env::temp_dir().join("fastview_unit_test_sample.pdf");
        std::fs::write(&tmp, build_two_page_sample_pdf()).expect("write sample pdf");

        let mut engine = PdfEngine::new();
        let doc_id = engine.open(&tmp, None);

        // 等待异步打开
        let mut opened: Option<PdfDocInfo> = None;
        for _ in 0..200 {
            let ev = engine.poll();
            for o in ev.open_outcomes {
                if let PdfOpenOutcome::Opened(info) = o {
                    opened = Some(info);
                }
            }
            if opened.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let info = opened.expect("PDF should open via Windows.Data.Pdf");
        assert_eq!(info.page_count, 2);
        assert!(!info.is_password_protected);

        // 渲染第 1 页（红色矩形）
        let gen = engine.bump_nav_gen();
        engine.request_page(doc_id, 0, PDF_BASE_RENDER_DIM, gen, true);
        let mut page0 = None;
        for _ in 0..300 {
            engine.poll();
            if let Some(PdfPageEntry::Ready(p)) = engine.get_page(doc_id, 0) {
                page0 = Some(p);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let p0 = page0.expect("Page 0 should render");
        assert!(p0.width >= 1000 && p0.height >= 1800, "unexpected size {}x{}", p0.width, p0.height);
        assert!(p0.rgba.chunks_exact(4).all(|px| px[3] == 255), "all pixels must be opaque");
        let has_red = p0
            .rgba
            .chunks_exact(4)
            .any(|px| px[0] > 200 && px[1] < 40 && px[2] < 40);
        assert!(has_red, "Page 0 should contain rendered red rectangle");

        // 渲染第 2 页高 DPI 升级（蓝色矩形）
        engine.request_page(doc_id, 1, 3072, gen, true);
        let mut page1 = None;
        for _ in 0..300 {
            engine.poll();
            if let Some(PdfPageEntry::Ready(p)) = engine.get_page(doc_id, 1) {
                if p.quality_dim >= 3072 {
                    page1 = Some(p);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let p1 = page1.expect("Page 1 HiDPI should render");
        assert!(p1.height >= 2800, "expected HiDPI height >= 2800, got {}", p1.height);
        let has_blue = p1
            .rgba
            .chunks_exact(4)
            .any(|px| px[2] > 200 && px[0] < 40 && px[1] < 40);
        assert!(has_blue, "Page 1 should contain rendered blue rectangle");

        // 验证关闭后文件未被占用可干净删除
        engine.close();
        std::fs::remove_file(&tmp).expect("PDF file must not be locked after load");
    }
}
