use crate::cache::{CacheEntry, ImageCache};
use crate::cad::{self, CadEngine, CadOpenOutcome};
use crate::cad_view::{self, CadCanvasEvent, CadSession};
use crate::decoder::DecodedImage;
use crate::exif_meta::format_bytes;
use crate::gallery::{GalleryEngine, GalleryEvent, GalleryState};
use crate::pdf::{
    self, detect_paper_label, quantize_render_dim, PdfDocInfo, PdfEngine, PdfOpenOutcome,
    PdfPageEntry, PdfRenderedPage, PDF_BASE_RENDER_DIM,
};
use crate::scanner::{strip_unc_prefix, ImageList};
use crate::video::{self, format_duration, VideoEngine};
use crate::video_view::{self, VideoOverlayEvent};
use egui::{
    Align, Align2, Color32, ColorImage, CornerRadius, FontId, Key, Layout, Mesh, PointerButton,
    Pos2, Rect, RichText, Sense, Stroke, TextureFilter, TextureHandle, TextureOptions, Vec2,
    ViewportCommand,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum BgMode {
    Dark,
    Checkerboard,
    Light,
}

impl BgMode {
    fn next(self) -> Self {
        match self {
            BgMode::Dark => BgMode::Checkerboard,
            BgMode::Checkerboard => BgMode::Light,
            BgMode::Light => BgMode::Dark,
        }
    }
    fn label(self) -> &'static str {
        match self {
            BgMode::Dark => "深色",
            BgMode::Checkerboard => "棋盘格",
            BgMode::Light => "浅色",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WheelMode {
    /// 经典 2345 看图王模式：滚轮缩放，方向键/侧键切图或翻页
    Zoom,
    /// 滚轮切图/翻页，Ctrl+滚轮缩放
    Navigate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitMode {
    /// 自由缩放/拖拽
    Free,
    /// 适应完整窗口
    FitWindow,
    /// 适合窗口宽度（阅读 PDF / 长图神器）
    FitWidth,
}

struct ActiveTexture {
    path: PathBuf,
    image: Arc<DecodedImage>,
    textures: Vec<TextureHandle>,
    frame_idx: usize,
    last_frame_switch: Instant,
    paused: bool,
}

struct ActivePdfPage {
    page_index: u32,
    page: Arc<PdfRenderedPage>,
    texture: TextureHandle,
}

struct PdfSession {
    doc_id: u64,
    path: PathBuf,
    info: Option<PdfDocInfo>,
    page_index: u32,
    /// 用于 F5 刷新后尽量恢复原页码
    restore_page: Option<u32>,
    /// 记录已解锁的密码（仅驻留内存，供 F5 刷新重用，关闭文档立即清除）
    password: Option<String>,
    nav_gen: u64,
    active_page: Option<ActivePdfPage>,
    thumb_textures: HashMap<u32, TextureHandle>,
    last_zoom_change: Instant,
    pending_align_top: bool,
}

struct PdfPasswordPrompt {
    path: PathBuf,
    input: String,
    wrong_password: bool,
    just_opened: bool,
}

pub struct FastViewApp {
    // 图像模式状态
    list: ImageList,
    cache: ImageCache,
    active: Option<ActiveTexture>,
    current_gen: u64,
    thumb_textures: HashMap<PathBuf, TextureHandle>,

    // PDF 多页浏览状态
    pdf_engine: PdfEngine,
    pdf: Option<PdfSession>,
    pdf_password: Option<PdfPasswordPrompt>,
    page_jump_open: bool,
    page_jump_input: String,
    page_jump_focus: bool,

    // CAD 2D 矢量浏览状态 (DWG / DXF)
    cad_engine: CadEngine,
    cad: Option<CadSession>,

    // 多核并发网格图库状态 (Gallery Grid Mode)
    gallery_engine: GalleryEngine,
    gallery: Option<GalleryState>,

    // 视频播放状态 (libmpv 全格式硬解)
    video: Option<VideoEngine>,
    pending_video: Option<(PathBuf, Vec<PathBuf>, usize)>,
    pending_video_copy: bool,
    pending_video_close: bool,
    pending_video_delete: Option<(PathBuf, Vec<PathBuf>, usize)>,

    // PDF / CAD / 视频整份文件移入回收站前的二次确认弹窗
    confirm_delete_doc: bool,

    // 共享错误与视图变换（全部在 GPU 端实时生效，零 CPU 拷贝）
    last_error: Option<String>,
    fit_mode: FitMode,
    zoom: f32,
    pan: Vec2,
    /// 0, 1, 2, 3 -> 0°, 90°, 180°, 270° 顺时针
    rotation_steps: u8,
    flip_h: bool,
    flip_v: bool,

    // UI 状态
    is_fullscreen: bool,
    show_info: bool,
    show_thumbs: bool,
    bg_mode: BgMode,
    wheel_mode: WheelMode,
    last_mouse_move: Instant,
    toast: Option<(String, Instant)>,

    // 透明棋盘格复用纹理
    checker_tex: Option<TextureHandle>,
}

impl FastViewApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_path: Option<PathBuf>) -> Self {
        setup_style_and_fonts(&cc.egui_ctx);
        let cache = ImageCache::new();
        cache.bind_context(&cc.egui_ctx);
        let pdf_engine = PdfEngine::new();
        pdf_engine.bind_context(&cc.egui_ctx);
        let cad_engine = CadEngine::new();
        cad_engine.bind_context(&cc.egui_ctx);
        let gallery_engine = GalleryEngine::new();
        gallery_engine.bind_context(&cc.egui_ctx);

        let mut app = Self {
            list: ImageList::default(),
            cache,
            active: None,
            current_gen: 1,
            thumb_textures: HashMap::new(),
            pdf_engine,
            pdf: None,
            pdf_password: None,
            page_jump_open: false,
            page_jump_input: String::new(),
            page_jump_focus: false,
            cad_engine,
            cad: None,
            gallery_engine,
            gallery: None,
            video: None,
            pending_video: None,
            pending_video_copy: false,
            pending_video_close: false,
            pending_video_delete: None,
            confirm_delete_doc: false,
            last_error: None,
            fit_mode: FitMode::FitWindow,
            zoom: 1.0,
            pan: Vec2::ZERO,
            rotation_steps: 0,
            flip_h: false,
            flip_v: false,
            is_fullscreen: false,
            show_info: false,
            show_thumbs: false,
            bg_mode: BgMode::Dark,
            wheel_mode: WheelMode::Zoom,
            last_mouse_move: Instant::now(),
            toast: None,
            checker_tex: None,
        };

        if let Some(p) = initial_path {
            app.open_path(&cc.egui_ctx, &p);
        }
        app
    }

    fn is_pdf_mode(&self) -> bool {
        self.pdf.is_some()
    }

    fn is_cad_mode(&self) -> bool {
        self.cad.is_some()
    }

    fn is_video_mode(&self) -> bool {
        self.video.is_some() || self.pending_video.is_some()
    }

    fn has_active_content(&self) -> bool {
        self.active.is_some()
            || self
                .pdf
                .as_ref()
                .and_then(|s| s.active_page.as_ref())
                .is_some()
            || self.cad.as_ref().and_then(|s| s.view.as_ref()).is_some()
            || self.video.as_ref().map(|v| v.has_frame).unwrap_or(false)
    }

    fn current_file_path(&self) -> Option<&PathBuf> {
        if let Some(v) = &self.video {
            Some(&v.path)
        } else if let Some((p, _, _)) = &self.pending_video {
            Some(p)
        } else if let Some(session) = &self.cad {
            Some(&session.path)
        } else if let Some(session) = &self.pdf {
            Some(&session.path)
        } else {
            self.list.current()
        }
    }

    fn item_count(&self) -> usize {
        if let Some(v) = &self.video {
            v.siblings.len()
        } else if let Some((_, sibs, _)) = &self.pending_video {
            sibs.len()
        } else if let Some(session) = &self.cad {
            session.siblings.len()
        } else if let Some(session) = &self.pdf {
            session.info.as_ref().map(|i| i.page_count as usize).unwrap_or(0)
        } else {
            self.list.len()
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn close_pdf(&mut self) {
        if self.pdf.is_some() {
            self.pdf_engine.close();
            self.pdf = None;
        }
        self.pdf_password = None;
        self.page_jump_open = false;
        self.confirm_delete_doc = false;
    }

    fn close_cad(&mut self) {
        if self.cad.is_some() {
            self.cad_engine.close();
            self.cad = None;
        }
        self.confirm_delete_doc = false;
    }

    fn schedule_close_video(&mut self) {
        self.pending_video = None;
        self.pending_video_copy = false;
        if self.video.is_some() {
            self.pending_video_close = true;
        }
        self.confirm_delete_doc = false;
    }

    fn close_video_now(&mut self, gl: Option<&eframe::glow::Context>) {
        self.pending_video = None;
        self.pending_video_copy = false;
        self.pending_video_close = false;
        if let Some(mut v) = self.video.take() {
            v.shutdown(gl);
        }
        self.confirm_delete_doc = false;
    }

    fn open_path(&mut self, ctx: &egui::Context, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let clean = strip_unc_prefix(canonical);

        // 打开文件夹直接进入多核并发 GPU 网格图库模式！
        if clean.is_dir() {
            self.schedule_close_video();
            self.close_pdf();
            self.close_cad();
            self.list = ImageList::default();
            self.active = None;
            self.thumb_textures.clear();
            self.cache.clear_all();
            self.open_gallery(ctx, &clean, None, false);
            return;
        }

        // 打开具体文件时收起图库视图
        self.gallery = None;

        if clean.is_file() && video::is_video(&clean) {
            // 切换到视频播放模式，释放图片、PDF 与 CAD 缓存
            self.close_pdf();
            self.close_cad();
            self.list = ImageList::default();
            self.active = None;
            self.thumb_textures.clear();
            self.cache.clear_all();
            self.show_thumbs = false;
            self.fit_mode = FitMode::FitWindow;
            self.pan = Vec2::ZERO;
            self.rotation_steps = 0;
            self.flip_h = false;
            self.flip_v = false;
            self.last_error = None;
            self.pending_video_close = false;
            let (siblings, idx) = video::scan_video_siblings(&clean);
            self.pending_video = Some((clean.clone(), siblings, idx));
            let name = clean
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Video");
            ctx.send_viewport_cmd(ViewportCommand::Title(format!(
                "{} [加载视频中...] - FastView",
                name
            )));
            ctx.request_repaint();
        } else if clean.is_file() && cad::is_cad(&clean) {
            // 切换到 CAD 2D 矢量模式，释放图片、PDF 与视频资源
            self.schedule_close_video();
            self.close_pdf();
            self.list = ImageList::default();
            self.active = None;
            self.thumb_textures.clear();
            self.cache.clear_all();
            self.open_cad(ctx, &clean, None);
        } else if clean.is_file() && pdf::is_pdf(&clean) {
            // 切换到 PDF 多页模式，释放图片、CAD 与视频资源
            self.schedule_close_video();
            self.close_cad();
            self.list = ImageList::default();
            self.active = None;
            self.thumb_textures.clear();
            self.cache.clear_all();
            self.open_pdf(ctx, &clean, None, None);
        } else {
            // 切换到普通图片模式，释放 PDF、CAD 与视频资源
            self.schedule_close_video();
            self.close_pdf();
            self.close_cad();
            self.list = ImageList::open(&clean);
            self.thumb_textures.clear();
            self.on_selection_changed(ctx, true);
        }
    }

    fn open_cad(
        &mut self,
        ctx: &egui::Context,
        path: &Path,
        siblings_override: Option<(Vec<PathBuf>, usize)>,
    ) {
        self.last_error = None;
        self.confirm_delete_doc = false;
        self.show_thumbs = false;
        if self.bg_mode == BgMode::Checkerboard {
            self.bg_mode = BgMode::Dark;
        }

        let (siblings, sibling_index) =
            siblings_override.unwrap_or_else(|| cad::scan_cad_siblings(path));
        let doc_id = self.cad_engine.open(path);
        self.cad = Some(CadSession::new(
            doc_id,
            path.to_path_buf(),
            siblings,
            sibling_index,
        ));

        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("CAD");
        ctx.send_viewport_cmd(ViewportCommand::Title(format!(
            "{} [解析 CAD 中...] - FastView",
            name
        )));
    }

    fn open_pdf(
        &mut self,
        ctx: &egui::Context,
        path: &Path,
        password: Option<String>,
        restore_page: Option<u32>,
    ) {
        self.last_error = None;
        self.pdf_password = None;
        self.page_jump_open = false;
        self.confirm_delete_doc = false;

        if restore_page.is_none() {
            self.fit_mode = FitMode::FitWindow;
            self.pan = Vec2::ZERO;
            self.rotation_steps = 0;
            self.flip_h = false;
            self.flip_v = false;
        }

        let doc_id = self.pdf_engine.open(path, password.clone());
        let nav_gen = self.pdf_engine.bump_nav_gen();
        self.pdf = Some(PdfSession {
            doc_id,
            path: path.to_path_buf(),
            info: None,
            page_index: restore_page.unwrap_or(0),
            restore_page,
            password,
            nav_gen,
            active_page: None,
            thumb_textures: HashMap::new(),
            last_zoom_change: Instant::now(),
            pending_align_top: false,
        });

        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("PDF");
        ctx.send_viewport_cmd(ViewportCommand::Title(format!("{} [加载中...] - FastView", name)));
    }

    fn open_file_dialog(&mut self, ctx: &egui::Context) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter(
                "全部支持格式 (图片 / 视频 / PDF / CAD)",
                &[
                    "jpg", "jpeg", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "ico",
                    "svg", "heic", "heif", "hif", "avif", "tga", "qoi", "hdr", "pdf", "dwg",
                    "dxf", "mp4", "m4v", "mpg", "mpeg", "mkv", "mov", "avi", "wmv", "flv", "webm",
                    "ts", "mts", "m2ts", "rmvb", "3gp",
                ],
            )
            .add_filter(
                "图片文件",
                &[
                    "jpg", "jpeg", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "ico",
                    "svg", "heic", "heif", "hif", "avif", "tga", "qoi", "hdr",
                ],
            )
            .add_filter(
                "视频文件 (MP4 / MPEG / MKV / MOV / AVI 等)",
                video::VIDEO_EXTENSIONS,
            )
            .add_filter(
                "未下载完的视频 (.!qb / .part / .crdownload / .xltd 等)",
                crate::video_rescue::DOWNLOAD_TEMP_EXTENSIONS,
            )
            .add_filter("PDF 文档", &["pdf"])
            .add_filter("CAD 2D 图纸 (DWG / DXF)", &["dwg", "dxf"])
            .add_filter("所有文件 (*.*)", &["*"]);

        if let Some(dir) = self
            .current_file_path()
            .and_then(|p| p.parent())
            .or(self.list.dir.as_deref())
        {
            dialog = dialog.set_directory(dir);
        }
        if let Some(file) = dialog.pick_file() {
            self.open_path(ctx, &file);
        }
    }

    fn open_folder_dialog(&mut self, ctx: &egui::Context) {
        let mut dialog = rfd::FileDialog::new();
        if let Some(dir) = self
            .gallery
            .as_ref()
            .map(|g| g.dir.as_path())
            .or_else(|| self.current_file_path().and_then(|p| p.parent()))
            .or(self.list.dir.as_deref())
        {
            dialog = dialog.set_directory(dir);
        }
        if let Some(folder) = dialog.pick_folder() {
            self.open_path(ctx, &folder);
        }
    }

    fn open_gallery(
        &mut self,
        ctx: &egui::Context,
        dir: &Path,
        selected: Option<PathBuf>,
        can_return_viewer: bool,
    ) {
        let state = GalleryState::open(dir, selected, can_return_viewer, &self.gallery_engine);
        let dir_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| dir.to_string_lossy().to_string());
        ctx.send_viewport_cmd(ViewportCommand::Title(format!(
            "{} [图库 {} 项] - FastView",
            dir_name,
            state.all_items.len()
        )));
        self.gallery = Some(state);
        self.last_error = None;
    }

    fn toggle_gallery(&mut self, ctx: &egui::Context) {
        if let Some(gal) = &self.gallery {
            if gal.can_return_viewer {
                self.gallery = None;
                self.refresh_viewer_title(ctx);
            }
            return;
        }
        let cur = self.current_file_path().map(|p| p.to_path_buf());
        if let Some(dir) = cur
            .as_deref()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .or_else(|| self.list.dir.clone())
        {
            let can_ret = self.has_active_content();
            self.open_gallery(ctx, &dir, cur, can_ret);
        } else {
            self.open_folder_dialog(ctx);
        }
    }

    fn refresh_viewer_title(&self, ctx: &egui::Context) {
        if let Some(p) = self.current_file_path() {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("FastView");
            ctx.send_viewport_cmd(ViewportCommand::Title(format!("{} - FastView", name)));
        } else {
            ctx.send_viewport_cmd(ViewportCommand::Title("FastView 极速浏览".to_string()));
        }
    }

    fn pick_reference_mp4_for_rescue(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .set_title("选择同设备 / 同来源的完整参考 MP4 / MOV 文件（只读参考，不修改原文件）")
            .add_filter("MP4 / MOV 参考视频", &["mp4", "mov", "m4v", "3gp"]);
        if let Some(dir) = self.current_file_path().and_then(|p| p.parent()) {
            dialog = dialog.set_directory(dir);
        }
        let Some(ref_file) = dialog.pick_file() else {
            return;
        };
        if let Some(v) = &mut self.video {
            match v.rescue_with_reference_mp4(&ref_file) {
                Ok(summary) => {
                    self.last_error = None;
                    self.set_toast(summary);
                }
                Err(e) => {
                    self.last_error = Some(e.clone());
                    self.set_toast(e);
                }
            }
        }
    }

    fn on_selection_changed(&mut self, ctx: &egui::Context, reset_transform: bool) {
        self.last_error = None;
        if reset_transform {
            self.fit_mode = FitMode::FitWindow;
            self.pan = Vec2::ZERO;
            self.rotation_steps = 0;
            self.flip_h = false;
            self.flip_v = false;
        }
        self.current_gen = self.cache.bump_generation();

        let Some(cur_path) = self.list.current().cloned() else {
            self.active = None;
            ctx.send_viewport_cmd(ViewportCommand::Title("FastView 极速浏览".to_string()));
            return;
        };

        let title = format!(
            "{} [{}/{}] - FastView",
            cur_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("FastView"),
            self.list.index + 1,
            self.list.len()
        );
        ctx.send_viewport_cmd(ViewportCommand::Title(title));

        // 命中缓存则 0 毫秒瞬间切换；未命中则高优异步解码
        if let Some(entry) = self.cache.get(&cur_path) {
            self.apply_cache_entry(ctx, &cur_path, entry);
        } else {
            self.cache.request_current(&cur_path, self.current_gen);
        }

        // 后台异步预加载前后各 4 张图
        let neighbors = self.list.preload_neighbors(4);
        self.cache.request_preload(&neighbors, self.current_gen);
    }

    fn on_pdf_page_changed(&mut self, ctx: &egui::Context) {
        self.last_error = None;
        let Some(session) = &mut self.pdf else {
            return;
        };
        let Some(info) = session.info.clone() else {
            return;
        };
        let page_count = info.page_count.max(1);
        if session.page_index >= page_count {
            session.page_index = page_count - 1;
        }
        let doc_id = session.doc_id;
        let page_index = session.page_index;
        let nav_gen = self.pdf_engine.bump_nav_gen();
        session.nav_gen = nav_gen;
        session.last_zoom_change = Instant::now();
        session.pending_align_top = true;

        let title = format!(
            "{} [第 {}/{} 页] - FastView",
            session
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("PDF"),
            page_index + 1,
            page_count
        );
        ctx.send_viewport_cmd(ViewportCommand::Title(title));

        // 命中缓存瞬间切换；未命中则最高优先级异步渲染
        if let Some(entry) = self.pdf_engine.get_page(doc_id, page_index) {
            self.apply_pdf_page_entry(ctx, page_index, entry);
        } else {
            self.pdf_engine
                .request_page(doc_id, page_index, PDF_BASE_RENDER_DIM, nav_gen, true);
        }

        // 后台预加载相邻页（优先预读后面 3 页 + 前面 2 页，连续翻页 0 延迟）
        let offsets: &[i64] = &[1, -1, 2, 3, -2];
        for &off in offsets {
            let next = page_index as i64 + off;
            if next >= 0 && (next as u32) < page_count {
                self.pdf_engine.request_page(
                    doc_id,
                    next as u32,
                    PDF_BASE_RENDER_DIM,
                    nav_gen,
                    false,
                );
            }
        }
    }

    fn apply_cache_entry(&mut self, ctx: &egui::Context, path: &Path, entry: CacheEntry) {
        match entry {
            CacheEntry::Ready(img) => {
                self.last_error = None;
                let textures = upload_frames_to_gpu(ctx, path, &img);
                self.active = Some(ActiveTexture {
                    path: path.to_path_buf(),
                    image: img,
                    textures,
                    frame_idx: 0,
                    last_frame_switch: Instant::now(),
                    paused: false,
                });
            }
            CacheEntry::Error(err) => {
                self.active = None;
                self.last_error = Some(err);
            }
        }
    }

    fn apply_pdf_page_entry(
        &mut self,
        ctx: &egui::Context,
        page_index: u32,
        entry: PdfPageEntry,
    ) {
        let Some(session) = &mut self.pdf else {
            return;
        };
        match entry {
            PdfPageEntry::Ready(page) => {
                self.last_error = None;
                let opts = TextureOptions {
                    magnification: TextureFilter::Linear,
                    minification: TextureFilter::Linear,
                    wrap_mode: egui::TextureWrapMode::ClampToEdge,
                    mipmap_mode: Some(TextureFilter::Linear),
                };
                let color_img = ColorImage::from_rgba_unmultiplied(
                    [page.width as usize, page.height as usize],
                    &page.rgba,
                );
                let tex = ctx.load_texture(
                    format!("pdf_{}_{}_{}", page.doc_id, page_index, page.quality_dim),
                    color_img,
                    opts,
                );
                session.active_page = Some(ActivePdfPage {
                    page_index,
                    page,
                    texture: tex,
                });
            }
            PdfPageEntry::Error(err) => {
                session.active_page = None;
                self.last_error = Some(err);
            }
        }
    }

    fn step_item(&mut self, ctx: &egui::Context, delta: isize) {
        if let Some(v) = &self.video {
            let n = v.siblings.len();
            if n <= 1 {
                self.set_toast("当前目录仅此 1 个视频");
                return;
            }
            let next_idx = (v.sibling_index as isize + delta).rem_euclid(n as isize) as usize;
            let next_path = v.siblings[next_idx].clone();
            let siblings = v.siblings.clone();
            self.fit_mode = FitMode::FitWindow;
            self.pan = Vec2::ZERO;
            self.rotation_steps = 0;
            self.flip_h = false;
            self.flip_v = false;
            self.pending_video = Some((next_path, siblings, next_idx));
            ctx.request_repaint();
            return;
        }

        if let Some(session) = &self.cad {
            let n = session.siblings.len();
            if n <= 1 {
                self.set_toast("当前目录仅此 1 份 CAD 图纸");
                return;
            }
            let next_idx = (session.sibling_index as isize + delta).rem_euclid(n as isize) as usize;
            let next_path = session.siblings[next_idx].clone();
            let siblings = session.siblings.clone();
            self.open_cad(ctx, &next_path, Some((siblings, next_idx)));
            return;
        }

        if let Some(session) = &mut self.pdf {
            let Some(info) = &session.info else {
                return;
            };
            let count = info.page_count as isize;
            if count <= 1 {
                self.set_toast("当前 PDF 共 1 页");
                return;
            }
            let cur = session.page_index as isize;
            let next = (cur + delta).clamp(0, count - 1);
            if next != cur {
                session.page_index = next as u32;
                self.on_pdf_page_changed(ctx);
            } else if delta < 0 {
                self.set_toast("已是第 1 页");
            } else {
                self.set_toast(format!("已是最后 1 页 (共 {} 页)", count));
            }
            return;
        }

        if self.list.step(delta) {
            self.on_selection_changed(ctx, true);
        } else if self.list.len() == 1 {
            self.set_toast("当前目录仅此 1 张图片");
        }
    }

    fn jump_pdf_page(&mut self, ctx: &egui::Context, target_1based: u32) {
        let Some(session) = &mut self.pdf else {
            return;
        };
        let Some(info) = &session.info else {
            return;
        };
        let clamped = target_1based.clamp(1, info.page_count.max(1)) - 1;
        if clamped != session.page_index {
            session.page_index = clamped;
            self.on_pdf_page_changed(ctx);
        }
    }

    fn active_texture_and_logical_size(&self) -> Option<(egui::TextureId, Vec2)> {
        if let Some(v) = &self.video {
            let (tex_id, sz) = v.texture_and_size()?;
            let raw = Vec2::new(sz[0], sz[1]);
            let eff = if self.rotation_steps % 2 == 1 {
                Vec2::new(raw.y, raw.x)
            } else {
                raw
            };
            return Some((tex_id, eff));
        }

        if let Some(session) = &self.pdf {
            let act = session.active_page.as_ref()?;
            let raw = Vec2::new(act.page.logical_w, act.page.logical_h);
            let eff = if self.rotation_steps % 2 == 1 {
                Vec2::new(raw.y, raw.x)
            } else {
                raw
            };
            return Some((act.texture.id(), eff));
        }

        let act = self.active.as_ref()?;
        let tex = act.textures.get(act.frame_idx)?;
        let sz = tex.size_vec2();
        let eff = if self.rotation_steps % 2 == 1 {
            Vec2::new(sz.y, sz.x)
        } else {
            sz
        };
        Some((tex.id(), eff))
    }

    fn effective_image_size(&self) -> Option<Vec2> {
        self.active_texture_and_logical_size().map(|(_, sz)| sz)
    }

    fn compute_fit_zoom(&self, canvas_size: Vec2) -> f32 {
        let Some(img_sz) = self.effective_image_size() else {
            return 1.0;
        };
        if img_sz.x <= 0.0 || img_sz.y <= 0.0 {
            return 1.0;
        }
        let margin = if self.is_pdf_mode() { 24.0 } else { 12.0 };
        let avail_w = (canvas_size.x - margin).max(32.0);
        let avail_h = (canvas_size.y - margin).max(32.0);
        let fit = (avail_w / img_sz.x).min(avail_h / img_sz.y);
        if self.is_pdf_mode() || self.is_video_mode() {
            // PDF 矢量文档与视频画面允许等比放大铺满窗口
            fit.clamp(0.05, 8.0)
        } else {
            // 经典看图王体验：小图默认按 1:1 清晰显示，大图自动缩小适应窗口
            fit.min(1.0).max(0.01)
        }
    }

    fn compute_fit_width_zoom(&self, canvas_size: Vec2) -> f32 {
        let Some(img_sz) = self.effective_image_size() else {
            return 1.0;
        };
        if img_sz.x <= 0.0 {
            return 1.0;
        }
        let avail_w = (canvas_size.x - 32.0).max(64.0);
        (avail_w / img_sz.x).clamp(0.05, 8.0)
    }

    fn align_pan_to_top(&mut self, canvas_rect: Rect) {
        let Some(eff_sz) = self.effective_image_size() else {
            self.pan = Vec2::ZERO;
            return;
        };
        let draw_h = eff_sz.y * self.zoom;
        self.pan.x = 0.0;
        if draw_h > canvas_rect.height() {
            // 将页面顶部对齐到顶部信息栏下方一点的位置
            self.pan.y = (draw_h - canvas_rect.height()) * 0.5 + 38.0;
        } else {
            self.pan.y = 0.0;
        }
    }

    fn set_fit_width(&mut self, canvas_rect: Rect) {
        if !self.has_active_content() {
            return;
        }
        self.fit_mode = FitMode::FitWidth;
        self.zoom = self.compute_fit_width_zoom(canvas_rect.size());
        self.align_pan_to_top(canvas_rect);
        if let Some(session) = &mut self.pdf {
            session.last_zoom_change = Instant::now();
        }
        self.set_toast("适合宽度");
    }

    fn set_fit_window(&mut self) {
        self.fit_mode = FitMode::FitWindow;
        self.pan = Vec2::ZERO;
        if let Some(session) = &mut self.pdf {
            session.last_zoom_change = Instant::now();
        }
        self.set_toast("适应窗口");
    }

    fn zoom_at(&mut self, new_zoom: f32, anchor: Pos2, canvas_rect: Rect) {
        let max_zoom = if self.is_pdf_mode() { 12.0 } else { 32.0 };
        let clamped = new_zoom.clamp(0.02, max_zoom);
        let old_zoom = self.zoom.max(0.001);
        let ratio = clamped / old_zoom;
        let offset = anchor - canvas_rect.center();
        self.pan = offset - (offset - self.pan) * ratio;
        self.zoom = clamped;
        self.fit_mode = FitMode::Free;
        if let Some(session) = &mut self.pdf {
            session.last_zoom_change = Instant::now();
        }
    }

    fn toggle_100_or_fit(&mut self, anchor: Pos2, canvas_rect: Rect) {
        if self.fit_mode != FitMode::Free || (self.zoom - 1.0).abs() > 0.03 {
            self.zoom_at(1.0, anchor, canvas_rect);
            self.set_toast("100% 原始尺寸");
        } else {
            self.set_fit_window();
        }
    }

    fn scroll_vertical(&mut self, ctx: &egui::Context, canvas_rect: Rect, delta_y: f32) {
        let Some(eff_sz) = self.effective_image_size() else {
            return;
        };
        let draw_h = eff_sz.y * self.zoom;
        if draw_h <= canvas_rect.height() + 4.0 {
            if self.is_pdf_mode() {
                if delta_y < 0.0 {
                    self.step_item(ctx, 1);
                } else if delta_y > 0.0 {
                    self.step_item(ctx, -1);
                }
            }
            return;
        }

        let max_pan_y = (draw_h - canvas_rect.height()) * 0.5 + 38.0;
        let min_pan_y = -((draw_h - canvas_rect.height()) * 0.5 + 24.0);
        let prev = self.pan.y;
        let next = (prev + delta_y).clamp(min_pan_y, max_pan_y);

        if self.is_pdf_mode() && (next - prev).abs() < 0.5 {
            // 已到达页顶/页底，再次按方向键自动翻页
            if delta_y < 0.0 {
                self.step_item(ctx, 1);
            } else if delta_y > 0.0 {
                self.step_item(ctx, -1);
            }
        } else {
            self.pan.y = next;
        }
    }

    fn copy_to_clipboard(&mut self) {
        let (width, height, rgba, label): (usize, usize, &[u8], String) =
            if let Some(session) = &self.pdf {
                let Some(act) = &session.active_page else {
                    return;
                };
                (
                    act.page.width as usize,
                    act.page.height as usize,
                    &act.page.rgba,
                    format!(
                        "已复制第 {} 页图像 ({}×{})",
                        act.page_index + 1,
                        act.page.width,
                        act.page.height
                    ),
                )
            } else if let Some(act) = &self.active {
                let Some(frame) = act.image.frames.get(act.frame_idx) else {
                    return;
                };
                (
                    frame.width as usize,
                    frame.height as usize,
                    &frame.rgba,
                    "已复制图片到剪贴板".to_string(),
                )
            } else {
                return;
            };

        match arboard::Clipboard::new() {
            Ok(mut cb) => {
                let data = arboard::ImageData {
                    width,
                    height,
                    bytes: Cow::Borrowed(rgba),
                };
                match cb.set_image(data) {
                    Ok(()) => self.set_toast(label),
                    Err(e) => self.set_toast(format!("复制失败: {}", e)),
                }
            }
            Err(e) => self.set_toast(format!("剪贴板不可用: {}", e)),
        }
    }

    fn delete_current_to_trash(&mut self, ctx: &egui::Context) {
        if self.pdf.is_some() || self.cad.is_some() || self.video.is_some() {
            // PDF / CAD / 视频删除前二次确认，防误触
            self.confirm_delete_doc = true;
            return;
        }

        let Some(cur) = self.list.current().cloned() else {
            return;
        };
        match trash::delete(&cur) {
            Ok(()) => {
                self.cache.invalidate(&cur);
                self.thumb_textures.remove(&cur);
                self.list.remove_current();
                self.set_toast(format!(
                    "已移入回收站: {}",
                    cur.file_name().and_then(|s| s.to_str()).unwrap_or("")
                ));
                self.on_selection_changed(ctx, true);
            }
            Err(e) => self.set_toast(format!("删除失败: {}", e)),
        }
    }

    fn execute_delete_doc(&mut self, ctx: &egui::Context) {
        if let Some(v) = &self.video {
            // 先调度关闭 libmpv 释放视频文件句柄，再移入回收站
            self.pending_video_delete = Some((v.path.clone(), v.siblings.clone(), v.sibling_index));
            self.confirm_delete_doc = false;
            ctx.request_repaint();
            return;
        }

        if let Some(session) = &self.cad {
            let path = session.path.clone();
            let mut siblings = session.siblings.clone();
            let cur_idx = session.sibling_index;
            self.close_cad();
            match trash::delete(&path) {
                Ok(()) => {
                    self.set_toast(format!(
                        "已将 CAD 图纸移入回收站: {}",
                        path.file_name().and_then(|s| s.to_str()).unwrap_or("")
                    ));
                    if cur_idx < siblings.len() {
                        siblings.remove(cur_idx);
                    }
                    if !siblings.is_empty() {
                        let next_idx = cur_idx.min(siblings.len() - 1);
                        let next_path = siblings[next_idx].clone();
                        self.open_cad(ctx, &next_path, Some((siblings, next_idx)));
                    } else {
                        ctx.send_viewport_cmd(ViewportCommand::Title("FastView 极速浏览".to_string()));
                    }
                }
                Err(e) => {
                    self.set_toast(format!("删除失败: {}", e));
                    self.open_cad(ctx, &path, None);
                }
            }
            return;
        }

        let Some(path) = self.pdf.as_ref().map(|s| s.path.clone()) else {
            self.confirm_delete_doc = false;
            return;
        };
        self.close_pdf();
        match trash::delete(&path) {
            Ok(()) => {
                ctx.send_viewport_cmd(ViewportCommand::Title("FastView 极速浏览".to_string()));
                self.set_toast(format!(
                    "已将 PDF 移入回收站: {}",
                    path.file_name().and_then(|s| s.to_str()).unwrap_or("")
                ));
            }
            Err(e) => {
                self.set_toast(format!("删除失败: {}", e));
                self.open_pdf(ctx, &path, None, None);
            }
        }
    }

    fn reveal_in_explorer(&mut self) {
        let Some(cur) = self.current_file_path().cloned() else {
            return;
        };
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", cur.display()))
            .spawn();
        self.set_toast("已在资源管理器中定位");
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.is_fullscreen = !self.is_fullscreen;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.is_fullscreen));
    }

    fn maybe_upgrade_pdf_dpi(&mut self, ctx: &egui::Context) {
        let Some(session) = &self.pdf else {
            return;
        };
        let Some(act) = &session.active_page else {
            return;
        };
        if act.page_index != session.page_index {
            return;
        }
        let ppp = ctx.pixels_per_point().max(1.0);
        let on_screen_max = (act.page.logical_w.max(act.page.logical_h) * self.zoom * ppp).ceil() as u32;
        let desired = quantize_render_dim(on_screen_max);

        if desired > act.page.quality_dim {
            let elapsed = session.last_zoom_change.elapsed();
            if elapsed >= Duration::from_millis(120) {
                self.pdf_engine.request_page(
                    session.doc_id,
                    session.page_index,
                    desired,
                    session.nav_gen,
                    true,
                );
            } else {
                ctx.request_repaint_after(Duration::from_millis(130).saturating_sub(elapsed));
            }
        }
    }

    fn handle_shortcuts_and_drops(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        // 1. 拖放文件/文件夹进窗口直接打开（支持图片、文件夹与 PDF）
        let dropped: Option<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .first()
                .and_then(|f| f.path.clone())
        });
        if let Some(p) = dropped {
            self.open_path(ctx, &p);
        }

        // 记录鼠标移动时间以控制悬浮 HUD 自动淡出
        if ctx.input(|i| i.pointer.delta().length_sq() > 0.5 || i.pointer.any_down()) {
            self.last_mouse_move = Instant::now();
        }

        // 图库模式下由 GalleryState::draw 负责网格按键导航，此处仅处理拖放、全屏与 Ctrl+O
        if self.gallery.is_some() {
            if !ctx.wants_keyboard_input() {
                let (do_fs, do_open) = ctx.input(|i| {
                    (
                        i.key_pressed(Key::F) || i.key_pressed(Key::F11),
                        i.modifiers.ctrl && i.key_pressed(Key::O),
                    )
                });
                if do_fs {
                    self.toggle_fullscreen(ctx);
                } else if do_open {
                    self.open_file_dialog(ctx);
                }
            }
            return;
        }

        // 存在弹窗或文本输入焦点时暂停全局单键快捷键
        if self.pdf_password.is_some()
            || self.page_jump_open
            || self.confirm_delete_doc
            || ctx.wants_keyboard_input()
        {
            return;
        }

        // 2. 鼠标侧键翻页（后退=上一张/页，前进=下一张/页）
        let (side_back, side_fwd) = ctx.input(|i| {
            (
                i.pointer.button_clicked(PointerButton::Extra1),
                i.pointer.button_clicked(PointerButton::Extra2),
            )
        });
        if side_back {
            self.step_item(ctx, -1);
        } else if side_fwd {
            self.step_item(ctx, 1);
        }

        // 3. 键盘快捷键（图片 / PDF / CAD / 视频全模式自适应）
        let is_video = self.is_video_mode();
        let mut actions: Vec<&'static str> = Vec::new();
        ctx.input(|i| {
            let ctrl = i.modifiers.ctrl;
            let shift = i.modifiers.shift;
            if i.key_pressed(Key::Escape) {
                actions.push("esc");
            }
            if is_video {
                if i.key_pressed(Key::ArrowRight) {
                    if ctrl {
                        actions.push("rot_cw");
                    } else if shift {
                        actions.push("vid_seek_fwd_big");
                    } else {
                        actions.push("vid_seek_fwd");
                    }
                }
                if i.key_pressed(Key::ArrowLeft) {
                    if ctrl {
                        actions.push("rot_ccw");
                    } else if shift {
                        actions.push("vid_seek_back_big");
                    } else {
                        actions.push("vid_seek_back");
                    }
                }
                if i.key_pressed(Key::PageDown) {
                    actions.push("next");
                }
                if i.key_pressed(Key::PageUp) {
                    actions.push("prev");
                }
                if i.key_pressed(Key::ArrowUp) {
                    actions.push("vid_vol_up");
                }
                if i.key_pressed(Key::ArrowDown) {
                    actions.push("vid_vol_down");
                }
                if i.key_pressed(Key::M) {
                    actions.push("vid_mute");
                }
                if i.key_pressed(Key::Period) {
                    actions.push("vid_frame_fwd");
                }
                if i.key_pressed(Key::Comma) {
                    actions.push("vid_frame_back");
                }
                if i.key_pressed(Key::OpenBracket) {
                    actions.push("vid_speed_down");
                }
                if i.key_pressed(Key::CloseBracket) {
                    actions.push("vid_speed_up");
                }
                if i.key_pressed(Key::Backslash) {
                    actions.push("vid_speed_reset");
                }
                if i.key_pressed(Key::S) {
                    actions.push("vid_sub");
                }
                if i.key_pressed(Key::A) {
                    actions.push("vid_audio");
                }
                if i.key_pressed(Key::D) {
                    actions.push("vid_deband");
                }
            } else {
                if i.key_pressed(Key::ArrowRight)
                    || i.key_pressed(Key::D)
                    || i.key_pressed(Key::PageDown)
                {
                    if ctrl && i.key_pressed(Key::ArrowRight) {
                        actions.push("rot_cw");
                    } else {
                        actions.push("next");
                    }
                }
                if i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::A) || i.key_pressed(Key::PageUp)
                {
                    if ctrl && i.key_pressed(Key::ArrowLeft) {
                        actions.push("rot_ccw");
                    } else {
                        actions.push("prev");
                    }
                }
                if i.key_pressed(Key::ArrowDown) {
                    actions.push("scroll_down");
                }
                if i.key_pressed(Key::ArrowUp) {
                    actions.push("scroll_up");
                }
                if i.key_pressed(Key::M) {
                    actions.push("cad_measure");
                }
            }
            if i.key_pressed(Key::Home) {
                actions.push("first");
            }
            if i.key_pressed(Key::End) {
                actions.push("last");
            }
            if i.key_pressed(Key::G) {
                actions.push("goto_page");
            }
            if i.key_pressed(Key::W) {
                actions.push("fit_width");
            }
            if i.key_pressed(Key::R) {
                actions.push("rot_cw");
            }
            if i.key_pressed(Key::L) {
                actions.push("rot_ccw");
            }
            if i.key_pressed(Key::H) {
                actions.push("flip_h");
            }
            if i.key_pressed(Key::V) {
                actions.push("flip_v");
            }
            if i.key_pressed(Key::F) || i.key_pressed(Key::F11) {
                actions.push("fullscreen");
            }
            if i.key_pressed(Key::I) {
                actions.push("info");
            }
            if i.key_pressed(Key::T) {
                actions.push("thumbs");
            }
            if i.key_pressed(Key::B) {
                actions.push("bg");
            }
            if i.key_pressed(Key::Space) {
                actions.push("space");
            }
            if i.key_pressed(Key::Num1) {
                actions.push("zoom_100");
            }
            if i.key_pressed(Key::Num0) {
                actions.push("zoom_fit");
            }
            if i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals) {
                actions.push("zoom_in");
            }
            if i.key_pressed(Key::Minus) {
                actions.push("zoom_out");
            }
            if i.key_pressed(Key::Delete) {
                actions.push("delete");
            }
            if i.key_pressed(Key::E) {
                actions.push("explorer");
            }
            if i.key_pressed(Key::F5) {
                actions.push("reload");
            }
            if ctrl && i.key_pressed(Key::C) {
                actions.push("copy");
            }
            if ctrl && i.key_pressed(Key::O) {
                actions.push("open");
            }
        });

        for act in actions {
            match act {
                "esc" => {
                    if let Some(cad_s) = &mut self.cad {
                        if cad_s.measure_mode {
                            if cad_s.measure_start.is_some() {
                                cad_s.clear_measure();
                            } else {
                                cad_s.measure_mode = false;
                                self.set_toast("已退出测距模式");
                            }
                            continue;
                        }
                        if cad_s.show_layers {
                            cad_s.show_layers = false;
                            continue;
                        }
                    }
                    if self.is_fullscreen {
                        self.toggle_fullscreen(ctx);
                    } else {
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
                "next" => self.step_item(ctx, 1),
                "prev" => self.step_item(ctx, -1),
                "scroll_down" => {
                    if !self.is_cad_mode() {
                        self.scroll_vertical(ctx, canvas_rect, -140.0);
                    }
                }
                "scroll_up" => {
                    if !self.is_cad_mode() {
                        self.scroll_vertical(ctx, canvas_rect, 140.0);
                    }
                }
                "first" => {
                    if let Some(session) = &self.cad {
                        if session.siblings.len() > 1 && session.sibling_index != 0 {
                            let first_p = session.siblings[0].clone();
                            let sibs = session.siblings.clone();
                            self.open_cad(ctx, &first_p, Some((sibs, 0)));
                        }
                    } else if self.is_pdf_mode() {
                        self.jump_pdf_page(ctx, 1);
                    } else if self.list.jump_to(0) {
                        self.on_selection_changed(ctx, true);
                    }
                }
                "last" => {
                    if let Some(session) = &self.cad {
                        let last = session.siblings.len().saturating_sub(1);
                        if session.siblings.len() > 1 && session.sibling_index != last {
                            let last_p = session.siblings[last].clone();
                            let sibs = session.siblings.clone();
                            self.open_cad(ctx, &last_p, Some((sibs, last)));
                        }
                    } else if let Some(count) = self
                        .pdf
                        .as_ref()
                        .and_then(|s| s.info.as_ref())
                        .map(|i| i.page_count)
                    {
                        self.jump_pdf_page(ctx, count);
                    } else {
                        let last = self.list.len().saturating_sub(1);
                        if self.list.jump_to(last) {
                            self.on_selection_changed(ctx, true);
                        }
                    }
                }
                "goto_page" => {
                    if let Some(session) = &self.pdf {
                        if session.info.is_some() {
                            self.page_jump_open = true;
                            self.page_jump_input = (session.page_index + 1).to_string();
                            self.page_jump_focus = true;
                        }
                    } else {
                        // 图片 / 视频 / CAD 模式下按 G 一键瞬切多核并发网格图库！
                        self.toggle_gallery(ctx);
                    }
                }
                "fit_width" => {
                    if !self.is_cad_mode() {
                        self.set_fit_width(canvas_rect);
                    }
                }
                "cad_measure" => {
                    if let Some(cad_s) = &mut self.cad {
                        cad_s.measure_mode = !cad_s.measure_mode;
                        cad_s.clear_measure();
                        let on = cad_s.measure_mode;
                        self.set_toast(if on {
                            "两点测距已开启（自动端点捕捉，右键清空/退出）"
                        } else {
                            "已退出测距模式"
                        });
                    }
                }
                "rot_cw" => {
                    if !self.is_cad_mode() {
                        self.rotation_steps = (self.rotation_steps + 1) % 4;
                        self.set_toast(format!("顺时针旋转 {}°", self.rotation_steps as u16 * 90));
                    }
                }
                "rot_ccw" => {
                    if let Some(cad_s) = &mut self.cad {
                        cad_s.show_layers = !cad_s.show_layers;
                    } else {
                        self.rotation_steps = (self.rotation_steps + 3) % 4;
                        self.set_toast(format!("逆时针旋转 {}°", self.rotation_steps as u16 * 90));
                    }
                }
                "flip_h" => {
                    if !self.is_cad_mode() {
                        self.flip_h = !self.flip_h;
                        self.set_toast("水平翻转");
                    }
                }
                "flip_v" => {
                    if !self.is_cad_mode() {
                        self.flip_v = !self.flip_v;
                        self.set_toast("垂直翻转");
                    }
                }
                "fullscreen" => self.toggle_fullscreen(ctx),
                "info" => self.show_info = !self.show_info,
                "thumbs" => {
                    if !self.is_cad_mode() {
                        self.show_thumbs = !self.show_thumbs;
                    }
                }
                "bg" => {
                    if self.is_cad_mode() {
                        self.bg_mode = if self.bg_mode == BgMode::Light {
                            BgMode::Dark
                        } else {
                            BgMode::Light
                        };
                        self.set_toast(if self.bg_mode == BgMode::Light {
                            "CAD 背景: 白纸模式（自动反色）"
                        } else {
                            "CAD 背景: 经典黑底"
                        });
                    } else {
                        self.bg_mode = self.bg_mode.next();
                        self.set_toast(format!("背景切换: {}", self.bg_mode.label()));
                    }
                }
                "vid_seek_fwd" => {
                    if let Some(v) = &mut self.video {
                        v.seek_relative(5.0);
                        self.set_toast("快进 +5 秒");
                    }
                }
                "vid_seek_back" => {
                    if let Some(v) = &mut self.video {
                        v.seek_relative(-5.0);
                        self.set_toast("快退 -5 秒");
                    }
                }
                "vid_seek_fwd_big" => {
                    if let Some(v) = &mut self.video {
                        v.seek_relative(30.0);
                        self.set_toast("快进 +30 秒");
                    }
                }
                "vid_seek_back_big" => {
                    if let Some(v) = &mut self.video {
                        v.seek_relative(-30.0);
                        self.set_toast("快退 -30 秒");
                    }
                }
                "vid_vol_up" => {
                    if let Some(v) = &mut self.video {
                        let nv = (v.volume + 5.0).min(150.0);
                        v.set_volume(nv);
                        self.set_toast(format!("音量: {:.0}%", nv));
                    }
                }
                "vid_vol_down" => {
                    if let Some(v) = &mut self.video {
                        let nv = (v.volume - 5.0).max(0.0);
                        v.set_volume(nv);
                        self.set_toast(format!("音量: {:.0}%", nv));
                    }
                }
                "vid_mute" => {
                    if let Some(v) = &mut self.video {
                        let nm = !v.muted;
                        v.set_muted(nm);
                        self.set_toast(if nm { "已静音" } else { "取消静音" });
                    }
                }
                "vid_frame_fwd" => {
                    if let Some(v) = &mut self.video {
                        v.frame_step(true);
                        self.set_toast("下一帧");
                    }
                }
                "vid_frame_back" => {
                    if let Some(v) = &mut self.video {
                        v.frame_step(false);
                        self.set_toast("上一帧");
                    }
                }
                "vid_speed_up" => {
                    if let Some(v) = &mut self.video {
                        let ns = (v.speed + 0.25).min(4.0);
                        v.set_speed(ns);
                        self.set_toast(format!("倍速: {:.2}x", ns));
                    }
                }
                "vid_speed_down" => {
                    if let Some(v) = &mut self.video {
                        let ns = (v.speed - 0.25).max(0.25);
                        v.set_speed(ns);
                        self.set_toast(format!("倍速: {:.2}x", ns));
                    }
                }
                "vid_speed_reset" => {
                    if let Some(v) = &mut self.video {
                        v.set_speed(1.0);
                        self.set_toast("倍速: 1.0x");
                    }
                }
                "vid_sub" => {
                    if let Some(v) = &mut self.video {
                        let msg = v.cycle_sub_track();
                        self.set_toast(msg);
                    }
                }
                "vid_audio" => {
                    if let Some(v) = &mut self.video {
                        let msg = v.cycle_audio_track();
                        self.set_toast(msg);
                    }
                }
                "vid_deband" => {
                    if let Some(v) = &mut self.video {
                        let msg = v.cycle_deband_mode();
                        self.set_toast(msg);
                    }
                }
                "space" => {
                    if let Some(v) = &mut self.video {
                        v.toggle_pause();
                        let paused = v.paused;
                        self.set_toast(if paused { "已暂停" } else { "继续播放" });
                    } else if self.is_cad_mode() {
                        if let Some(cad_s) = &mut self.cad {
                            cad_s.fit_to_rect(canvas_rect);
                            self.set_toast("适应全图 (Zoom Extents)");
                        }
                    } else if self.is_pdf_mode() {
                        self.step_item(ctx, 1);
                    } else if let Some(a) = &mut self.active {
                        if a.image.is_animated() {
                            a.paused = !a.paused;
                            let paused = a.paused;
                            self.set_toast(if paused { "动图已暂停" } else { "动图继续播放" });
                        } else {
                            self.step_item(ctx, 1);
                        }
                    }
                }
                "zoom_100" => {
                    if let Some(cad_s) = &mut self.cad {
                        cad_s.fit_to_rect(canvas_rect);
                        self.set_toast("适应全图 (Zoom Extents)");
                    } else {
                        self.zoom_at(1.0, canvas_rect.center(), canvas_rect);
                        self.set_toast("100% 原始尺寸");
                    }
                }
                "zoom_fit" => {
                    if let Some(cad_s) = &mut self.cad {
                        cad_s.fit_to_rect(canvas_rect);
                        self.set_toast("适应全图 (Zoom Extents)");
                    } else {
                        self.set_fit_window();
                    }
                }
                "zoom_in" => {
                    if let Some(cad_s) = &mut self.cad {
                        cad_s.zoom_at(1.25, canvas_rect.center(), canvas_rect);
                    } else {
                        self.zoom_at(self.zoom * 1.25, canvas_rect.center(), canvas_rect);
                    }
                }
                "zoom_out" => {
                    if let Some(cad_s) = &mut self.cad {
                        cad_s.zoom_at(0.8, canvas_rect.center(), canvas_rect);
                    } else {
                        self.zoom_at(self.zoom / 1.25, canvas_rect.center(), canvas_rect);
                    }
                }
                "delete" => self.delete_current_to_trash(ctx),
                "explorer" => self.reveal_in_explorer(),
                "reload" => {
                    if let Some(v) = &mut self.video {
                        v.reload_growing_file();
                        self.last_error = None;
                        self.set_toast("已重新加载视频并保持当前播放进度");
                    } else if let Some(session) = &self.cad {
                        let path = session.path.clone();
                        self.open_cad(ctx, &path, None);
                        self.set_toast("已重新加载 CAD 图纸");
                    } else if let Some(session) = &self.pdf {
                        let path = session.path.clone();
                        let page = session.page_index;
                        let pwd = session.password.clone();
                        self.open_pdf(ctx, &path, pwd, Some(page));
                        self.set_toast("已重新加载 PDF 文档");
                    } else {
                        self.cache.clear_all();
                        self.thumb_textures.clear();
                        self.list.rescan();
                        self.on_selection_changed(ctx, false);
                        self.set_toast("已刷新目录与缓存");
                    }
                }
                "copy" => {
                    if self.is_video_mode() {
                        self.pending_video_copy = true;
                        ctx.request_repaint();
                    } else if !self.is_cad_mode() {
                        self.copy_to_clipboard();
                    }
                }
                "open" => self.open_file_dialog(ctx),
                _ => {}
            }
        }
    }

    fn tick_animation(&mut self, ctx: &egui::Context) {
        let Some(act) = &mut self.active else {
            return;
        };
        if !act.image.is_animated() || act.paused {
            return;
        }
        let delay = act
            .image
            .frames
            .get(act.frame_idx)
            .map(|f| f.delay)
            .unwrap_or(Duration::from_millis(100));
        let elapsed = act.last_frame_switch.elapsed();
        if elapsed >= delay {
            act.frame_idx = (act.frame_idx + 1) % act.textures.len();
            act.last_frame_switch = Instant::now();
            ctx.request_repaint_after(
                act.image
                    .frames
                    .get(act.frame_idx)
                    .map(|f| f.delay)
                    .unwrap_or(Duration::from_millis(100)),
            );
        } else {
            ctx.request_repaint_after(delay - elapsed);
        }
    }

    fn ensure_checker_texture(&mut self, ctx: &egui::Context) -> TextureHandle {
        if let Some(tex) = &self.checker_tex {
            return tex.clone();
        }
        let mut pixels = vec![0u8; 32 * 32 * 4];
        for y in 0..32 {
            for x in 0..32 {
                let dark = ((x / 16) + (y / 16)) % 2 == 0;
                let c = if dark { 46u8 } else { 68u8 };
                let idx = (y * 32 + x) * 4;
                pixels[idx] = c;
                pixels[idx + 1] = c;
                pixels[idx + 2] = c;
                pixels[idx + 3] = 255;
            }
        }
        let img = ColorImage::from_rgba_unmultiplied([32, 32], &pixels);
        let opts = TextureOptions {
            magnification: TextureFilter::Nearest,
            minification: TextureFilter::Nearest,
            wrap_mode: egui::TextureWrapMode::Repeat,
            mipmap_mode: None,
        };
        let handle = ctx.load_texture("fv_checker", img, opts);
        self.checker_tex = Some(handle.clone());
        handle
    }

    fn draw_background(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: Rect) {
        let painter = ui.painter();
        match self.bg_mode {
            BgMode::Dark => {
                painter.rect_filled(rect, 0.0, Color32::from_rgb(18, 19, 22));
            }
            BgMode::Light => {
                painter.rect_filled(rect, 0.0, Color32::from_rgb(236, 238, 242));
            }
            BgMode::Checkerboard => {
                let tex = self.ensure_checker_texture(ctx);
                let uv = Rect::from_min_max(
                    Pos2::ZERO,
                    Pos2::new(rect.width() / 24.0, rect.height() / 24.0),
                );
                painter.image(tex.id(), rect, uv, Color32::WHITE);
            }
        }
    }

    fn draw_image_canvas(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> Rect {
        let canvas_rect = ui.max_rect();
        self.draw_background(ui, ctx, canvas_rect);

        let resp = ui.allocate_rect(canvas_rect, Sense::click_and_drag());
        let has_content = self.has_active_content();

        let is_video = self.is_video_mode();

        // 处理拖拽平移
        if resp.dragged_by(PointerButton::Primary) && has_content {
            self.pan += resp.drag_delta();
            if self.fit_mode == FitMode::FitWindow {
                self.fit_mode = FitMode::Free;
            }
        }

        // 视频模式：单击播放/暂停，双击切换全屏；图片/PDF：双击切换 1:1 / 适应窗口
        if is_video {
            if resp.double_clicked_by(PointerButton::Primary) {
                self.toggle_fullscreen(ctx);
            } else if resp.clicked_by(PointerButton::Primary) {
                if let Some(v) = &mut self.video {
                    v.toggle_pause();
                }
            }
        } else if resp.double_clicked_by(PointerButton::Primary) && has_content {
            let anchor = resp.interact_pointer_pos().unwrap_or(canvas_rect.center());
            self.toggle_100_or_fit(anchor, canvas_rect);
        }

        // 滚轮：视频模式默认调节音量 (Ctrl+滚轮缩放画面)；图片/PDF 保持缩放或翻页
        if resp.hovered() {
            let (scroll_y, ctrl, shift, pointer_pos) = ctx.input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.modifiers.ctrl,
                    i.modifiers.shift,
                    i.pointer.hover_pos(),
                )
            });
            if scroll_y.abs() > 0.1 {
                if is_video {
                    if ctrl && has_content {
                        let factor = (1.0022_f32).powf(scroll_y).clamp(0.7, 1.45);
                        let anchor = pointer_pos.unwrap_or(canvas_rect.center());
                        self.zoom_at(self.zoom * factor, anchor, canvas_rect);
                    } else if let Some(v) = &mut self.video {
                        let step = if scroll_y > 0.0 { 5.0 } else { -5.0 };
                        let nv = (v.volume + step).clamp(0.0, 150.0);
                        v.set_volume(nv);
                        self.set_toast(format!("音量: {:.0}%", nv));
                    }
                } else if shift && has_content {
                    self.scroll_vertical(ctx, canvas_rect, scroll_y * 1.4);
                } else {
                    let do_zoom = match self.wheel_mode {
                        WheelMode::Zoom => !ctrl,
                        WheelMode::Navigate => ctrl,
                    };
                    if do_zoom && has_content {
                        let factor = (1.0022_f32).powf(scroll_y).clamp(0.7, 1.45);
                        let anchor = pointer_pos.unwrap_or(canvas_rect.center());
                        self.zoom_at(self.zoom * factor, anchor, canvas_rect);
                    } else if !do_zoom && self.item_count() > 0 {
                        if scroll_y < -4.0 {
                            self.step_item(ctx, 1);
                        } else if scroll_y > 4.0 {
                            self.step_item(ctx, -1);
                        }
                    }
                }
            }
        }

        // 右键上下文菜单
        let is_pdf = self.is_pdf_mode();
        resp.context_menu(|ui| {
            if ui.button("打开图片 / 视频 / PDF / CAD... (Ctrl+O)").clicked() {
                self.open_file_dialog(ctx);
                ui.close_menu();
            }
            if is_video {
                let mut video_toast: Option<String> = None;
                if let Some(v) = &mut self.video {
                    ui.separator();
                    let pp = if v.paused { "▶ 继续播放 (Space)" } else { "⏸ 暂停播放 (Space)" };
                    if ui.button(pp).clicked() {
                        v.toggle_pause();
                        ui.close_menu();
                    }
                    if ui.button("快退 5 秒 (←)").clicked() {
                        v.seek_relative(-5.0);
                        ui.close_menu();
                    }
                    if ui.button("快进 5 秒 (→)").clicked() {
                        v.seek_relative(5.0);
                        ui.close_menu();
                    }
                    if ui.button("单视频循环切换").clicked() {
                        v.toggle_loop();
                        ui.close_menu();
                    }
                    if ui.button("切换字幕轨 (S)").clicked() {
                        video_toast = Some(v.cycle_sub_track());
                        ui.close_menu();
                    }
                    if ui.button("切换音轨 (A)").clicked() {
                        video_toast = Some(v.cycle_audio_track());
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("⟳ 续载下载中的视频 (F5)").clicked() {
                        v.reload_growing_file();
                        video_toast = Some("已续载视频并保持播放进度".to_string());
                        ui.close_menu();
                    }
                    if ui.button("🛡 软解容错模式重试").clicked() {
                        v.force_tolerance_reload();
                        video_toast = Some("已切换至软解容错与索引重建模式".to_string());
                        ui.close_menu();
                    }
                }
                if ui.button("🛠 选择同源完整 MP4 参考修复预览...").clicked() {
                    self.pick_reference_mp4_for_rescue();
                    ui.close_menu();
                }
                if let Some(msg) = video_toast {
                    self.set_toast(msg);
                }
                ui.separator();
                if ui.button("↻ 顺时针旋转 90° (R)").clicked() {
                    self.rotation_steps = (self.rotation_steps + 1) % 4;
                    ui.close_menu();
                }
                if ui.button("适应窗口 (0)").clicked() {
                    self.set_fit_window();
                    ui.close_menu();
                }
                if ui.button("复制当前帧到剪贴板 (Ctrl+C)").clicked() {
                    self.pending_video_copy = true;
                    ui.close_menu();
                }
                if ui.button("视频与解码信息 (I)").clicked() {
                    self.show_info = !self.show_info;
                    ui.close_menu();
                }
                if ui.button("在资源管理器中定位 (E)").clicked() {
                    self.reveal_in_explorer();
                    ui.close_menu();
                }
                ui.separator();
                if ui
                    .button(
                        RichText::new("移入回收站 (Del)").color(Color32::from_rgb(245, 110, 110)),
                    )
                    .clicked()
                {
                    self.delete_current_to_trash(ctx);
                    ui.close_menu();
                }
            } else if has_content {
                ui.separator();
                if is_pdf {
                    if ui.button("跳转到指定页... (G)").clicked() {
                        if let Some(s) = &self.pdf {
                            self.page_jump_open = true;
                            self.page_jump_input = (s.page_index + 1).to_string();
                            self.page_jump_focus = true;
                        }
                        ui.close_menu();
                    }
                    if ui.button("适合宽度 (W)").clicked() {
                        self.set_fit_width(canvas_rect);
                        ui.close_menu();
                    }
                }
                if ui.button("1:1 原始尺寸 (1)").clicked() {
                    self.zoom_at(1.0, canvas_rect.center(), canvas_rect);
                    ui.close_menu();
                }
                if ui.button("适应窗口 (0)").clicked() {
                    self.set_fit_window();
                    ui.close_menu();
                }
                if ui.button("↻ 顺时针旋转 90° (R)").clicked() {
                    self.rotation_steps = (self.rotation_steps + 1) % 4;
                    ui.close_menu();
                }
                if ui.button("⇄ 水平翻转 (H)").clicked() {
                    self.flip_h = !self.flip_h;
                    ui.close_menu();
                }
                ui.separator();
                let copy_lbl = if is_pdf {
                    "复制当前页图像 (Ctrl+C)"
                } else {
                    "复制图片到剪贴板 (Ctrl+C)"
                };
                if ui.button(copy_lbl).clicked() {
                    self.copy_to_clipboard();
                    ui.close_menu();
                }
                if ui.button("在资源管理器中定位 (E)").clicked() {
                    self.reveal_in_explorer();
                    ui.close_menu();
                }
                let info_lbl = if is_pdf {
                    "PDF 文档信息 (I)"
                } else {
                    "图片与 EXIF 信息 (I)"
                };
                if ui.button(info_lbl).clicked() {
                    self.show_info = !self.show_info;
                    ui.close_menu();
                }
                let thumb_lbl = if is_pdf {
                    "页面缩略图栏 (T)"
                } else {
                    "底部缩略图栏 (T)"
                };
                if ui.button(thumb_lbl).clicked() {
                    self.show_thumbs = !self.show_thumbs;
                    ui.close_menu();
                }
                ui.separator();
                if ui
                    .button(
                        RichText::new("移入回收站 (Del)").color(Color32::from_rgb(245, 110, 110)),
                    )
                    .clicked()
                {
                    self.delete_current_to_trash(ctx);
                    ui.close_menu();
                }
            }
        });

        // 计算适应窗口 / 适合宽度缩放
        match self.fit_mode {
            FitMode::FitWindow => {
                self.zoom = self.compute_fit_zoom(canvas_rect.size());
                self.pan = Vec2::ZERO;
            }
            FitMode::FitWidth => {
                self.zoom = self.compute_fit_width_zoom(canvas_rect.size());
                self.pan.x = 0.0;
            }
            FitMode::Free => {}
        }

        // PDF 翻页后若处于放大/适宽状态，自动对齐到新页面顶部
        if let Some(session) = &mut self.pdf {
            if session.pending_align_top && session.active_page.is_some() {
                session.pending_align_top = false;
                if self.fit_mode != FitMode::FitWindow {
                    self.align_pan_to_top(canvas_rect);
                }
            }
        }

        // 渲染主图 / PDF 页或空态/加载态
        if let Some((tex_id, eff_sz)) = self.active_texture_and_logical_size() {
            let draw_sz = eff_sz * self.zoom;
            let img_rect = Rect::from_center_size(canvas_rect.center() + self.pan, draw_sz);

            // PDF 模式添加柔和纸张投影边框，视觉层次更清晰
            if self.is_pdf_mode() {
                ui.painter().rect_filled(
                    img_rect.expand(1.5).translate(Vec2::new(0.0, 4.0)),
                    3.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 85),
                );
            }

            // GPU Mesh 直接旋转/翻转渲染（零 CPU 拷贝！）
            draw_transformed_texture(
                ui.painter(),
                tex_id,
                img_rect,
                self.rotation_steps,
                self.flip_h,
                self.flip_v,
            );

            // 鸟瞰小地图（放大超过画布时自动显示在右下角）
            if img_rect.width() > canvas_rect.width() + 20.0
                || img_rect.height() > canvas_rect.height() + 20.0
            {
                draw_minimap(
                    ui,
                    tex_id,
                    eff_sz,
                    img_rect,
                    canvas_rect,
                    self.rotation_steps,
                    self.flip_h,
                    self.flip_v,
                    &mut self.pan,
                    self.show_thumbs,
                );
            }
        } else if let Some(err) = self.last_error.clone() {
            if self.is_video_mode() {
                let needs_ref = self
                    .video
                    .as_ref()
                    .map(|v| v.needs_reference_mp4 || v.is_partial_file)
                    .unwrap_or(false);
                let mut do_pick_ref = false;
                let mut do_retry_tol = false;
                ui.allocate_new_ui(
                    egui::UiBuilder::new().max_rect(Rect::from_center_size(
                        canvas_rect.center(),
                        Vec2::new(560.0, 220.0),
                    )),
                    |ui| {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("无法直接播放该视频")
                                    .size(18.0)
                                    .strong()
                                    .color(Color32::from_rgb(248, 130, 130)),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(&err)
                                    .size(13.5)
                                    .color(Color32::from_rgb(215, 220, 232)),
                            );
                            ui.add_space(16.0);
                            ui.horizontal(|ui| {
                                let total_w = if needs_ref { 404.0 } else { 140.0 };
                                let pad = ((ui.available_width() - total_w) * 0.5).max(0.0);
                                ui.add_space(pad);
                                if needs_ref {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("🛠 选择同源完整 MP4 参考修复预览...")
                                                    .size(13.5)
                                                    .color(Color32::WHITE),
                                            )
                                            .fill(Color32::from_rgb(48, 120, 240))
                                            .corner_radius(CornerRadius::same(7))
                                            .min_size(Vec2::new(260.0, 34.0)),
                                        )
                                        .clicked()
                                    {
                                        do_pick_ref = true;
                                    }
                                    ui.add_space(8.0);
                                }
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("⟳ 容错重试 (F5)")
                                                .size(13.0)
                                                .color(Color32::from_rgb(230, 235, 245)),
                                        )
                                        .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 24))
                                        .corner_radius(CornerRadius::same(7))
                                        .min_size(Vec2::new(136.0, 34.0)),
                                    )
                                    .clicked()
                                {
                                    do_retry_tol = true;
                                }
                            });
                        });
                    },
                );
                if do_pick_ref {
                    self.pick_reference_mp4_for_rescue();
                } else if do_retry_tol {
                    if let Some(v) = &mut self.video {
                        v.force_tolerance_reload();
                        self.last_error = None;
                        self.set_toast("已使用软解容错模式重试");
                    }
                }
            } else {
                let heading = if self.is_pdf_mode() {
                    "无法打开 PDF 文档"
                } else {
                    "无法显示图片"
                };
                ui.painter().text(
                    canvas_rect.center(),
                    Align2::CENTER_CENTER,
                    format!("{}\n{}", heading, err),
                    FontId::proportional(16.0),
                    Color32::from_rgb(240, 120, 120),
                );
            }
        } else if self.is_video_mode() {
            ui.painter().text(
                canvas_rect.center(),
                Align2::CENTER_CENTER,
                "正在初始化 libmpv 视频解码器...",
                FontId::proportional(16.0),
                Color32::from_rgb(170, 175, 185),
            );
        } else if self.pdf_password.is_some() {
            // 密码弹窗正在显示时保持干净背景
        } else if self.pdf.is_some() {
            ui.painter().text(
                canvas_rect.center(),
                Align2::CENTER_CENTER,
                "正在渲染 PDF 页面...",
                FontId::proportional(16.0),
                Color32::from_rgb(170, 175, 185),
            );
        } else if !self.list.is_empty() {
            ui.painter().text(
                canvas_rect.center(),
                Align2::CENTER_CENTER,
                "高速解码中...",
                FontId::proportional(16.0),
                Color32::from_rgb(170, 175, 185),
            );
        } else {
            self.draw_welcome(ui, ctx, canvas_rect);
        }

        canvas_rect
    }

    fn draw_welcome(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: Rect) {
        let mut open_clicked = false;
        let mut folder_clicked = false;
        ui.allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(Rect::from_center_size(rect.center(), Vec2::new(540.0, 246.0))),
            |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(16.0);
                    ui.label(
                        RichText::new("FastView 极速浏览")
                            .size(28.0)
                            .strong()
                            .color(Color32::from_rgb(235, 240, 250)),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("把图片、视频、PDF、CAD (DWG/DXF) 或文件夹拖到这里")
                            .size(14.0)
                            .color(Color32::from_rgb(155, 162, 176)),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "支持全格式图片 (含 HEIC/AVIF) · MP4/MPEG/MKV/MOV/AVI 视频 · PDF · CAD 2D · 多核并发图库",
                        )
                        .size(12.0)
                        .color(Color32::from_rgb(115, 122, 136)),
                    );
                    ui.add_space(22.0);
                    ui.horizontal(|ui| {
                        let pad = ((ui.available_width() - 442.0) * 0.5).max(0.0);
                        ui.add_space(pad);
                        let btn = egui::Button::new(
                            RichText::new("打开文件 (Ctrl+O)")
                                .size(14.0)
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(48, 120, 240))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(206.0, 40.0));
                        if ui.add(btn).clicked() {
                            open_clicked = true;
                        }
                        ui.add_space(12.0);
                        let fbtn = egui::Button::new(
                            RichText::new("📂 打开文件夹图库 (G)")
                                .size(14.0)
                                .color(Color32::from_rgb(232, 238, 250)),
                        )
                        .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 22))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                        ))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(224.0, 40.0));
                        if ui.add(fbtn).clicked() {
                            folder_clicked = true;
                        }
                    });
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new(
                            "G 多核图库 · 滚轮缩放 · ←/→ 切图翻页 · L 图层 · M 测距 · W 适宽 · Esc 退出",
                        )
                        .size(11.5)
                        .color(Color32::from_rgb(105, 112, 126)),
                    );
                });
            },
        );
        if open_clicked {
            self.open_file_dialog(ctx);
        } else if folder_clicked {
            self.open_folder_dialog(ctx);
        }
    }

    fn draw_overlays(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        // 图库模式下仅渲染 Toast 浮层，避免单图悬浮 HUD 遮挡图库工具栏
        if self.gallery.is_some() {
            if let Some((msg, at)) = &self.toast {
                let age = at.elapsed().as_secs_f32();
                if age < 2.2 {
                    let alpha = if age > 1.7 {
                        ((2.2 - age) / 0.5).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    egui::Area::new(egui::Id::new("fv_toast"))
                        .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -32.0))
                        .order(egui::Order::Tooltip)
                        .show(ctx, |ui| {
                            egui::Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(
                                    18,
                                    22,
                                    30,
                                    (230.0 * alpha) as u8,
                                ))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(egui::Margin::symmetric(14, 8))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(msg)
                                            .size(13.0)
                                            .color(Color32::from_rgba_unmultiplied(
                                                240,
                                                244,
                                                252,
                                                (255.0 * alpha) as u8,
                                            )),
                                    );
                                });
                        });
                    ctx.request_repaint_after(Duration::from_millis(50));
                } else {
                    self.toast = None;
                }
            }
            return;
        }

        let has_content = self.has_active_content();
        let cad_keep_hud = self
            .cad
            .as_ref()
            .map(|c| c.show_layers || c.measure_mode)
            .unwrap_or(false);
        let vid_keep_hud = self
            .video
            .as_ref()
            .map(|v| v.paused || v.eof_reached)
            .unwrap_or(false);
        let hud_visible = !has_content
            || self.show_info
            || self.show_thumbs
            || self.page_jump_open
            || cad_keep_hud
            || vid_keep_hud
            || self.last_mouse_move.elapsed() < Duration::from_millis(2400);

        if hud_visible && has_content {
            let rem = Duration::from_millis(2500).saturating_sub(self.last_mouse_move.elapsed());
            if !rem.is_zero()
                && !self.show_info
                && !self.show_thumbs
                && !self.page_jump_open
                && !cad_keep_hud
                && !vid_keep_hud
            {
                ctx.request_repaint_after(rem);
            }
        }

        // 1. 顶部极细半透明信息栏
        let has_top_target =
            self.video.is_some() || self.cad.is_some() || self.pdf.is_some() || !self.list.is_empty();
        if hud_visible && has_top_target {
            let (badge, badge_col, counter_text, cur_name, meta_text) =
                if let Some(v) = &self.video {
                    let name = v
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Video")
                        .to_string();
                    let counter = if v.siblings.len() > 1 {
                        format!("{}/{}", v.sibling_index + 1, v.siblings.len())
                    } else {
                        String::new()
                    };
                    let m = &v.meta;
                    let mut parts = Vec::new();
                    if m.width > 0 && m.height > 0 {
                        parts.push(format!("{}×{}", m.width, m.height));
                    }
                    if !m.video_format.is_empty() {
                        parts.push(m.video_format.clone());
                    } else if !m.video_codec.is_empty() {
                        parts.push(m.video_codec.clone());
                    }
                    if m.fps > 0.1 {
                        parts.push(format!("{:.1} fps", m.fps));
                    }
                    if !m.hwdec_current.is_empty() && m.hwdec_current != "软件解码" {
                        parts.push(format!("硬解:{}", m.hwdec_current));
                    }
                    parts.push(format_bytes(m.file_size));
                    if v.duration > 0.0 {
                        parts.push(format!(
                            "{}/{}",
                            format_duration(v.time_pos),
                            format_duration(v.duration)
                        ));
                    }
                    let (badge_txt, is_warn_badge) = v.play_mode.badge();
                    let badge_color = if is_warn_badge {
                        Color32::from_rgb(217, 130, 24)
                    } else {
                        Color32::from_rgb(124, 77, 255)
                    };
                    (
                        Some(badge_txt),
                        badge_color,
                        counter,
                        name,
                        parts.join(" · "),
                    )
                } else if let Some(session) = &self.cad {
                    let name = session
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("CAD")
                        .to_string();
                    let counter = if session.siblings.len() > 1 {
                        format!("{}/{}", session.sibling_index + 1, session.siblings.len())
                    } else {
                        String::new()
                    };
                    let meta = if let Some(v) = &session.view {
                        let sp_name = session
                            .current_space()
                            .map(|s| s.name.as_str())
                            .unwrap_or("Model");
                        let vis_l = v.layers.iter().filter(|l| l.visible).count();
                        format!(
                            "{} · {} · {} 图元 · {}/{} 图层 · {} · {} ms",
                            v.format_label,
                            sp_name,
                            v.total_entities,
                            vis_l,
                            v.layers.len(),
                            format_bytes(v.file_size),
                            v.load_ms
                        )
                    } else {
                        "解析 CAD 中...".to_string()
                    };
                    (
                        Some("CAD"),
                        Color32::from_rgb(16, 152, 173),
                        counter,
                        name,
                        meta,
                    )
                } else if let Some(session) = &self.pdf {
                    let name = session
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("PDF")
                        .to_string();
                    let counter = if let Some(info) = &session.info {
                        format!("第 {}/{} 页", session.page_index + 1, info.page_count)
                    } else {
                        "加载中".to_string()
                    };
                    let meta = match (&session.info, &session.active_page) {
                        (Some(info), Some(act)) => {
                            let mm_w = act.page.logical_w * 25.4 / 96.0;
                            let mm_h = act.page.logical_h * 25.4 / 96.0;
                            let paper = detect_paper_label(mm_w, mm_h)
                                .map(|n| format!("{} · ", n))
                                .unwrap_or_default();
                            format!(
                                "{}{:.0}×{:.0} mm · {:.0} DPI · {} · {:.0}%",
                                paper,
                                mm_w,
                                mm_h,
                                act.page.dpi,
                                format_bytes(info.file_size),
                                self.zoom * 100.0
                            )
                        }
                        (Some(info), None) => format!("渲染中... · {}", format_bytes(info.file_size)),
                        _ => "解析 PDF 中...".to_string(),
                    };
                    (
                        Some("PDF"),
                        Color32::from_rgb(218, 68, 83),
                        counter,
                        name,
                        meta,
                    )
                } else {
                    let cur_name = self
                        .list
                        .current()
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let counter = format!("{}/{}", self.list.index + 1, self.list.len());
                    let meta = if let Some(act) = &self.active {
                        let m = &act.image.meta;
                        let anim = if act.image.is_animated() {
                            format!(" · 帧 {}/{}", act.frame_idx + 1, act.image.frames.len())
                        } else {
                            String::new()
                        };
                        format!(
                            "{}×{} · {} · {}{} · {:.0}%",
                            m.orig_width,
                            m.orig_height,
                            m.format_name,
                            m.human_size(),
                            anim,
                            self.zoom * 100.0
                        )
                    } else {
                        "加载中...".to_string()
                    };
                    (None, Color32::TRANSPARENT, counter, cur_name, meta)
                };

            egui::Area::new(egui::Id::new("fv_top_bar"))
                .fixed_pos(Pos2::new(canvas_rect.left(), canvas_rect.top()))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    let bar_rect =
                        Rect::from_min_size(canvas_rect.min, Vec2::new(canvas_rect.width(), 34.0));
                    ui.painter().rect_filled(
                        bar_rect,
                        0.0,
                        Color32::from_rgba_unmultiplied(14, 16, 20, 195),
                    );
                    ui.allocate_new_ui(
                        egui::UiBuilder::new().max_rect(bar_rect.shrink2(Vec2::new(14.0, 0.0))),
                        |ui| {
                            ui.horizontal_centered(|ui| {
                                if let Some(b) = badge {
                                    egui::Frame::new()
                                        .fill(badge_col)
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(5, 1))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(b)
                                                    .size(10.5)
                                                    .strong()
                                                    .color(Color32::WHITE),
                                            );
                                        });
                                    ui.add_space(4.0);
                                }
                                if !counter_text.is_empty() {
                                    ui.label(
                                        RichText::new(&counter_text)
                                            .size(12.5)
                                            .strong()
                                            .color(Color32::from_rgb(100, 175, 255)),
                                    );
                                    ui.add_space(6.0);
                                }
                                ui.label(
                                    RichText::new(&cur_name)
                                        .size(13.0)
                                        .color(Color32::from_rgb(235, 238, 245)),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(&meta_text)
                                            .size(12.0)
                                            .color(Color32::from_rgb(175, 182, 196)),
                                    );
                                });
                            });
                        },
                    );
                });
        }

        // 2. 左右悬浮翻页箭头（鼠标靠近屏幕左右边缘时出现）
        let total_items = self.item_count();
        if total_items > 1 {
            let hover_pos = ctx.input(|i| i.pointer.hover_pos());
            let near_left = hover_pos
                .map(|p| p.x < canvas_rect.left() + 110.0)
                .unwrap_or(false);
            let near_right = hover_pos
                .map(|p| p.x > canvas_rect.right() - 110.0)
                .unwrap_or(false);
            let is_pdf = self.is_pdf_mode();

            if near_left {
                let mut go_prev = false;
                egui::Area::new(egui::Id::new("fv_nav_left"))
                    .fixed_pos(Pos2::new(
                        canvas_rect.left() + 16.0,
                        canvas_rect.center().y - 26.0,
                    ))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        let btn =
                            egui::Button::new(RichText::new("◀").size(22.0).color(Color32::WHITE))
                                .fill(Color32::from_rgba_unmultiplied(20, 22, 28, 175))
                                .corner_radius(CornerRadius::same(26))
                                .min_size(Vec2::new(46.0, 52.0));
                        let tip = if is_pdf { "上一页 (← / PgUp)" } else { "上一张 (←)" };
                        if ui.add(btn).on_hover_text(tip).clicked() {
                            go_prev = true;
                        }
                    });
                if go_prev {
                    self.step_item(ctx, -1);
                }
            }

            if near_right {
                let mut go_next = false;
                egui::Area::new(egui::Id::new("fv_nav_right"))
                    .fixed_pos(Pos2::new(
                        canvas_rect.right() - 62.0,
                        canvas_rect.center().y - 26.0,
                    ))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        let btn =
                            egui::Button::new(RichText::new("▶").size(22.0).color(Color32::WHITE))
                                .fill(Color32::from_rgba_unmultiplied(20, 22, 28, 175))
                                .corner_radius(CornerRadius::same(26))
                                .min_size(Vec2::new(46.0, 52.0));
                        let tip = if is_pdf { "下一页 (→ / PgDn)" } else { "下一张 (→)" };
                        if ui.add(btn).on_hover_text(tip).clicked() {
                            go_next = true;
                        }
                    });
                if go_next {
                    self.step_item(ctx, 1);
                }
            }
        }

        // 3. 底部悬浮工具胶囊（视频 / CAD 均提供专属专业控制栏）
        if hud_visible && self.video.is_some() {
            let show_info = self.show_info;
            let zoom = self.zoom;
            let ev = if let Some(v) = &mut self.video {
                video_view::draw_video_toolbar(v, ctx, canvas_rect, show_info, zoom)
            } else {
                VideoOverlayEvent::None
            };
            match ev {
                VideoOverlayEvent::None => {}
                VideoOverlayEvent::StepVideo(d) => self.step_item(ctx, d),
                VideoOverlayEvent::ToggleFullscreen => self.toggle_fullscreen(ctx),
                VideoOverlayEvent::ToggleInfo => self.show_info = !self.show_info,
                VideoOverlayEvent::CopyFrame => {
                    self.pending_video_copy = true;
                    ctx.request_repaint();
                }
                VideoOverlayEvent::OpenDialog => self.open_file_dialog(ctx),
                VideoOverlayEvent::RevealExplorer => self.reveal_in_explorer(),
                VideoOverlayEvent::RequestDelete => self.delete_current_to_trash(ctx),
                VideoOverlayEvent::RotateCw => {
                    self.rotation_steps = (self.rotation_steps + 1) % 4;
                    self.set_toast(format!("顺时针旋转 {}°", self.rotation_steps as u16 * 90));
                }
                VideoOverlayEvent::RotateCcw => {
                    self.rotation_steps = (self.rotation_steps + 3) % 4;
                    self.set_toast(format!("逆时针旋转 {}°", self.rotation_steps as u16 * 90));
                }
                VideoOverlayEvent::ResetView => self.set_fit_window(),
                VideoOverlayEvent::ReloadGrowing => {
                    if let Some(v) = &mut self.video {
                        v.reload_growing_file();
                        self.last_error = None;
                        self.set_toast("已重新加载增长中的视频并保持进度");
                    }
                }
                VideoOverlayEvent::PickReferenceMp4 => self.pick_reference_mp4_for_rescue(),
                VideoOverlayEvent::Toast(m) => self.set_toast(m),
            }
        } else if hud_visible && has_content && self.is_cad_mode() {
            let mut cmd_prev = false;
            let mut cmd_next = false;
            let mut cmd_open = false;
            let mut cmd_trash = false;
            let mut cmd_explorer = false;
            let mut cmd_fullscreen = false;
            let mut toast_msg: Option<&'static str> = None;

            if let Some(cad_s) = &mut self.cad {
                let multi_cad = cad_s.siblings.len() > 1;
                egui::Area::new(egui::Id::new("fv_cad_toolbar"))
                    .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -18.0))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(22, 24, 30, 228))
                            .stroke(Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                            ))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    if multi_cad {
                                        if tb_btn(ui, "◀", "上一份 CAD 图纸 (←)").clicked() {
                                            cmd_prev = true;
                                        }
                                        if tb_btn(ui, "▶", "下一份 CAD 图纸 (→)").clicked() {
                                            cmd_next = true;
                                        }
                                        ui.separator();
                                    }
                                    if tb_btn(ui, "－", "缩小 (-)").clicked() {
                                        cad_s.zoom_at(0.8, canvas_rect.center(), canvas_rect);
                                    }
                                    if tb_btn(ui, "适应全图", "适应全图 Zoom Extents (0 / 双击)")
                                        .clicked()
                                    {
                                        cad_s.fit_to_rect(canvas_rect);
                                        toast_msg = Some("适应全图 (Zoom Extents)");
                                    }
                                    if tb_btn(ui, "＋", "放大 (+)").clicked() {
                                        cad_s.zoom_at(1.25, canvas_rect.center(), canvas_rect);
                                    }
                                    ui.separator();
                                    if tb_toggle(ui, "图层", cad_s.show_layers, "图层管理面板 (L)")
                                        .clicked()
                                    {
                                        cad_s.show_layers = !cad_s.show_layers;
                                    }
                                    if tb_toggle(
                                        ui,
                                        "测距",
                                        cad_s.measure_mode,
                                        "两点测距，支持自动端点捕捉 (M)",
                                    )
                                    .clicked()
                                    {
                                        cad_s.measure_mode = !cad_s.measure_mode;
                                        cad_s.clear_measure();
                                        toast_msg = Some(if cad_s.measure_mode {
                                            "两点测距已开启（点击两点测量，右键清空/退出）"
                                        } else {
                                            "已退出测距模式"
                                        });
                                    }
                                    if tb_toggle(ui, "网格", cad_s.show_grid, "开关工程辅助网格")
                                        .clicked()
                                    {
                                        cad_s.show_grid = !cad_s.show_grid;
                                    }
                                    if tb_toggle(ui, "粗线", cad_s.thick_lines, "高分屏线条加粗显示")
                                        .clicked()
                                    {
                                        cad_s.thick_lines = !cad_s.thick_lines;
                                    }
                                    let bg_lbl = if self.bg_mode == BgMode::Light {
                                        "白纸"
                                    } else {
                                        "黑底"
                                    };
                                    if tb_btn(ui, bg_lbl, "切换黑底 / 白纸背景，自动反色 (B)")
                                        .clicked()
                                    {
                                        self.bg_mode = if self.bg_mode == BgMode::Light {
                                            BgMode::Dark
                                        } else {
                                            BgMode::Light
                                        };
                                    }
                                    if tb_toggle(ui, "信息", self.show_info, "CAD 图纸详情 (I)")
                                        .clicked()
                                    {
                                        self.show_info = !self.show_info;
                                    }
                                    ui.separator();
                                    if tb_btn(ui, "定位", "在资源管理器中定位 (E)").clicked() {
                                        cmd_explorer = true;
                                    }
                                    if tb_btn(ui, "打开", "打开图片 / PDF / CAD (Ctrl+O)").clicked()
                                    {
                                        cmd_open = true;
                                    }
                                    if tb_btn(ui, "全屏", "全屏切换 (F / F11)").clicked() {
                                        cmd_fullscreen = true;
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("删除")
                                                    .size(12.5)
                                                    .color(Color32::from_rgb(248, 120, 120)),
                                            )
                                            .fill(Color32::TRANSPARENT)
                                            .corner_radius(CornerRadius::same(6)),
                                        )
                                        .on_hover_text("安全移入回收站 (Del)")
                                        .clicked()
                                    {
                                        cmd_trash = true;
                                    }
                                });
                            });
                    });
            }

            if let Some(m) = toast_msg {
                self.set_toast(m);
            }
            if cmd_prev {
                self.step_item(ctx, -1);
            }
            if cmd_next {
                self.step_item(ctx, 1);
            }
            if cmd_open {
                self.open_file_dialog(ctx);
            }
            if cmd_trash {
                self.delete_current_to_trash(ctx);
            }
            if cmd_explorer {
                self.reveal_in_explorer();
            }
            if cmd_fullscreen {
                self.toggle_fullscreen(ctx);
            }
        } else if hud_visible && has_content {
            let bottom_offset = if self.show_thumbs { 112.0 } else { 18.0 };
            let is_pdf = self.is_pdf_mode();
            let pdf_page_label = self.pdf.as_ref().and_then(|s| {
                s.info
                    .as_ref()
                    .map(|i| format!("{}/{}", s.page_index + 1, i.page_count))
            });

            let mut cmd_prev = false;
            let mut cmd_next = false;
            let mut cmd_open = false;
            let mut cmd_copy = false;
            let mut cmd_trash = false;
            let mut cmd_explorer = false;
            let mut cmd_fullscreen = false;
            let mut cmd_fit_width = false;
            let mut cmd_toggle_jump = false;
            let mut cmd_gallery = false;

            egui::Area::new(egui::Id::new("fv_bottom_toolbar"))
                .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -bottom_offset))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(22, 24, 30, 225))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                        ))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let prev_tip = if is_pdf { "上一页 (←)" } else { "上一张 (←)" };
                                let next_tip = if is_pdf { "下一页 (→)" } else { "下一张 (→)" };
                                if tb_btn(ui, "◀", prev_tip).clicked() {
                                    cmd_prev = true;
                                }
                                if let Some(ref pg_lbl) = pdf_page_label {
                                    if tb_toggle(
                                        ui,
                                        pg_lbl,
                                        self.page_jump_open,
                                        "点击输入页码快速跳转 (G)",
                                    )
                                    .clicked()
                                    {
                                        cmd_toggle_jump = true;
                                    }
                                }
                                if tb_btn(ui, "▶", next_tip).clicked() {
                                    cmd_next = true;
                                }
                                ui.separator();
                                if tb_btn(ui, "－", "缩小 (-)").clicked() {
                                    self.zoom_at(self.zoom / 1.25, canvas_rect.center(), canvas_rect);
                                }
                                let zoom_lbl = format!("{:.0}%", self.zoom * 100.0);
                                if tb_btn(ui, &zoom_lbl, "切换 1:1 / 适应窗口 (双击/1/0)").clicked()
                                {
                                    self.toggle_100_or_fit(canvas_rect.center(), canvas_rect);
                                }
                                if tb_btn(ui, "＋", "放大 (+)").clicked() {
                                    self.zoom_at(self.zoom * 1.25, canvas_rect.center(), canvas_rect);
                                }
                                if is_pdf
                                    && tb_toggle(
                                        ui,
                                        "适宽",
                                        self.fit_mode == FitMode::FitWidth,
                                        "适合窗口宽度 (W)",
                                    )
                                    .clicked()
                                {
                                    cmd_fit_width = true;
                                }
                                ui.separator();
                                if tb_btn(ui, "↺", "逆时针旋转 (L)").clicked() {
                                    self.rotation_steps = (self.rotation_steps + 3) % 4;
                                }
                                if tb_btn(ui, "↻", "顺时针旋转 (R)").clicked() {
                                    self.rotation_steps = (self.rotation_steps + 1) % 4;
                                }
                                if tb_btn(ui, "⇄", "水平翻转 (H)").clicked() {
                                    self.flip_h = !self.flip_h;
                                }
                                ui.separator();
                                let thumb_tip = if is_pdf {
                                    "页面缩略图栏 (T)"
                                } else {
                                    "底部缩略图栏 (T)"
                                };
                                if tb_toggle(ui, "缩略图", self.show_thumbs, thumb_tip).clicked() {
                                    self.show_thumbs = !self.show_thumbs;
                                }
                                if !is_pdf && tb_btn(ui, "图库", "多核并发网格图库墙 (G)").clicked() {
                                    cmd_gallery = true;
                                }
                                let info_tip = if is_pdf {
                                    "PDF 文档与页面信息 (I)"
                                } else {
                                    "图片与 EXIF 详情 (I)"
                                };
                                if tb_toggle(ui, "信息", self.show_info, info_tip).clicked() {
                                    self.show_info = !self.show_info;
                                }
                                if tb_btn(ui, self.bg_mode.label(), "切换背景色/棋盘格 (B)").clicked()
                                {
                                    self.bg_mode = self.bg_mode.next();
                                }
                                let wheel_lbl = match (self.wheel_mode, is_pdf) {
                                    (WheelMode::Zoom, _) => "滚轮:缩放",
                                    (WheelMode::Navigate, true) => "滚轮:翻页",
                                    (WheelMode::Navigate, false) => "滚轮:切图",
                                };
                                if tb_btn(ui, wheel_lbl, "切换鼠标滚轮行为 (Shift+滚轮可上下滚动)")
                                    .clicked()
                                {
                                    self.wheel_mode = match self.wheel_mode {
                                        WheelMode::Zoom => WheelMode::Navigate,
                                        WheelMode::Navigate => WheelMode::Zoom,
                                    };
                                    self.set_toast(match (self.wheel_mode, is_pdf) {
                                        (WheelMode::Zoom, _) => "滚轮模式: 缩放视图",
                                        (WheelMode::Navigate, true) => {
                                            "滚轮模式: PDF 翻页 (Ctrl+滚轮缩放)"
                                        }
                                        (WheelMode::Navigate, false) => {
                                            "滚轮模式: 切换图片 (Ctrl+滚轮缩放)"
                                        }
                                    });
                                }
                                ui.separator();
                                let copy_tip = if is_pdf {
                                    "复制当前页高清图像 (Ctrl+C)"
                                } else {
                                    "复制图像到剪贴板 (Ctrl+C)"
                                };
                                if tb_btn(ui, "复制", copy_tip).clicked() {
                                    cmd_copy = true;
                                }
                                if tb_btn(ui, "定位", "在资源管理器中定位 (E)").clicked() {
                                    cmd_explorer = true;
                                }
                                if tb_btn(ui, "打开", "打开图片或 PDF (Ctrl+O)").clicked() {
                                    cmd_open = true;
                                }
                                if tb_btn(ui, "全屏", "全屏切换 (F / F11)").clicked() {
                                    cmd_fullscreen = true;
                                }
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("删除")
                                                .size(12.5)
                                                .color(Color32::from_rgb(248, 120, 120)),
                                        )
                                        .fill(Color32::TRANSPARENT)
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .on_hover_text("安全移入回收站 (Del)")
                                    .clicked()
                                {
                                    cmd_trash = true;
                                }
                            });
                        });
                });

            if cmd_prev {
                self.step_item(ctx, -1);
            }
            if cmd_next {
                self.step_item(ctx, 1);
            }
            if cmd_toggle_jump {
                if self.page_jump_open {
                    self.page_jump_open = false;
                } else if let Some(s) = &self.pdf {
                    self.page_jump_open = true;
                    self.page_jump_input = (s.page_index + 1).to_string();
                    self.page_jump_focus = true;
                }
            }
            if cmd_fit_width {
                if self.fit_mode == FitMode::FitWidth {
                    self.set_fit_window();
                } else {
                    self.set_fit_width(canvas_rect);
                }
            }
            if cmd_gallery {
                self.toggle_gallery(ctx);
            }
            if cmd_open {
                self.open_file_dialog(ctx);
            }
            if cmd_copy {
                self.copy_to_clipboard();
            }
            if cmd_trash {
                self.delete_current_to_trash(ctx);
            }
            if cmd_explorer {
                self.reveal_in_explorer();
            }
            if cmd_fullscreen {
                self.toggle_fullscreen(ctx);
            }
        }

        // 4. 底部缩略图预览栏 / CAD 图层与坐标浮层
        if let Some(cad_s) = &mut self.cad {
            let light = self.bg_mode == BgMode::Light;
            cad_view::draw_cad_hud_extras(cad_s, ctx, canvas_rect);
            cad_view::draw_cad_layer_panel(cad_s, ctx, canvas_rect, light);
        } else if self.show_thumbs {
            if self.pdf.is_some() {
                self.draw_pdf_thumbnail_strip(ctx, canvas_rect);
            } else if !self.list.is_empty() {
                self.draw_thumbnail_strip(ctx, canvas_rect);
            }
        }

        // 5. 右侧半透明 EXIF / PDF / CAD / 视频详情面板（I 键开关）
        if self.show_info {
            if let Some(v) = &self.video {
                video_view::draw_video_info_panel(v, ctx, canvas_rect);
            } else if let Some(cad_s) = &self.cad {
                cad_view::draw_cad_info_panel(cad_s, ctx, canvas_rect);
            } else if self.pdf.is_some() {
                self.draw_pdf_info_panel(ctx, canvas_rect);
            } else {
                self.draw_info_panel(ctx, canvas_rect);
            }
        }

        // 6. PDF 页码快速跳转气泡（G 键或点击页码胶囊）
        if self.page_jump_open {
            self.draw_page_jump_popup(ctx);
        }

        // 7. 加密 PDF 密码输入模态框
        if self.pdf_password.is_some() {
            self.draw_pdf_password_modal(ctx);
        }

        // 8. PDF / CAD 删除二次确认模态框
        if self.confirm_delete_doc {
            self.draw_delete_doc_confirm_modal(ctx);
        }

        // 9. 中央上方极简 Toast 提示（1.4 秒自动消失）
        if let Some((msg, at)) = &self.toast {
            let elapsed = at.elapsed();
            if elapsed < Duration::from_millis(1400) {
                let alpha = if elapsed > Duration::from_millis(1000) {
                    let t = (elapsed.as_millis() - 1000) as f32 / 400.0;
                    ((1.0 - t).clamp(0.0, 1.0) * 230.0) as u8
                } else {
                    230
                };
                egui::Area::new(egui::Id::new("fv_toast"))
                    .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 48.0))
                    .order(egui::Order::Tooltip)
                    .interactable(false)
                    .show(ctx, |ui| {
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(18, 20, 26, alpha))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(14, 7))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(msg).size(13.0).color(
                                        Color32::from_rgba_unmultiplied(240, 244, 252, alpha),
                                    ),
                                );
                            });
                    });
                ctx.request_repaint_after(Duration::from_millis(40));
            } else {
                self.toast = None;
            }
        }
    }

    fn draw_page_jump_popup(&mut self, ctx: &egui::Context) {
        let Some(page_count) = self
            .pdf
            .as_ref()
            .and_then(|s| s.info.as_ref())
            .map(|i| i.page_count)
        else {
            self.page_jump_open = false;
            return;
        };

        let bottom_offset = if self.show_thumbs { 160.0 } else { 66.0 };
        let mut submit = false;
        let mut cancel = false;

        egui::Area::new(egui::Id::new("fv_page_jump"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -bottom_offset))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(22, 25, 33, 245))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(72, 130, 235)))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("跳转至第")
                                    .size(13.0)
                                    .color(Color32::from_rgb(215, 222, 235)),
                            );
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.page_jump_input)
                                    .desired_width(58.0)
                                    .horizontal_align(Align::Center),
                            );
                            if self.page_jump_focus {
                                resp.request_focus();
                                self.page_jump_focus = false;
                            }
                            ui.label(
                                RichText::new(format!("/ {} 页", page_count))
                                    .size(13.0)
                                    .color(Color32::from_rgb(165, 175, 192)),
                            );
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("跳转").size(12.5).color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(48, 120, 240))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .clicked()
                            {
                                submit = true;
                            }
                            if ui.button("取消").clicked() {
                                cancel = true;
                            }

                            if ui.input(|i| i.key_pressed(Key::Enter)) {
                                submit = true;
                            } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                                cancel = true;
                            }
                        });
                    });
            });

        if cancel {
            self.page_jump_open = false;
        } else if submit {
            if let Ok(p) = self.page_jump_input.trim().parse::<u32>() {
                if p >= 1 && p <= page_count {
                    self.jump_pdf_page(ctx, p);
                    self.page_jump_open = false;
                } else {
                    self.set_toast(format!("页码范围应为 1 – {}", page_count));
                }
            } else {
                self.set_toast("请输入有效页码数字");
            }
        }
    }

    fn draw_pdf_password_modal(&mut self, ctx: &egui::Context) {
        let mut submit_pwd: Option<(PathBuf, String)> = None;
        let mut cancel = false;

        egui::Area::new(egui::Id::new("fv_pdf_password_modal"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let Some(prompt) = &mut self.pdf_password else {
                    return;
                };
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(24, 27, 34, 248))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(110, 165, 255, 110),
                    ))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_width(340.0);
                        ui.label(
                            RichText::new("此 PDF 文档已加密")
                                .size(16.5)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                prompt
                                    .path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("PDF"),
                            )
                            .size(12.5)
                            .color(Color32::from_rgb(155, 165, 182)),
                        );
                        ui.add_space(12.0);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut prompt.input)
                                .password(true)
                                .hint_text("请输入文档打开密码")
                                .desired_width(f32::INFINITY),
                        );
                        if prompt.just_opened {
                            resp.request_focus();
                            prompt.just_opened = false;
                        }
                        if prompt.wrong_password {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("密码错误，请重新输入")
                                    .size(12.5)
                                    .color(Color32::from_rgb(248, 115, 115)),
                            );
                        }
                        ui.add_space(14.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("解锁打开")
                                                .size(13.0)
                                                .color(Color32::WHITE),
                                        )
                                        .fill(Color32::from_rgb(48, 120, 240))
                                        .corner_radius(CornerRadius::same(6))
                                        .min_size(Vec2::new(86.0, 30.0)),
                                    )
                                    .clicked()
                                {
                                    submit_pwd = Some((prompt.path.clone(), prompt.input.clone()));
                                }
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new("取消").size(13.0))
                                            .corner_radius(CornerRadius::same(6))
                                            .min_size(Vec2::new(66.0, 30.0)),
                                    )
                                    .clicked()
                                {
                                    cancel = true;
                                }
                            });
                        });

                        if ui.input(|i| i.key_pressed(Key::Enter)) {
                            submit_pwd = Some((prompt.path.clone(), prompt.input.clone()));
                        } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                            cancel = true;
                        }
                    });
            });

        if cancel {
            self.close_pdf();
            ctx.send_viewport_cmd(ViewportCommand::Title("FastView 极速浏览".to_string()));
        } else if let Some((path, pwd)) = submit_pwd {
            self.open_pdf(ctx, &path, Some(pwd), None);
        }
    }

    fn draw_delete_doc_confirm_modal(&mut self, ctx: &egui::Context) {
        let (kind_label, path_opt) = if let Some(v) = &self.video {
            ("视频文件", Some(v.path.clone()))
        } else if let Some(s) = &self.cad {
            ("CAD 图纸", Some(s.path.clone()))
        } else if let Some(s) = &self.pdf {
            ("PDF 文档", Some(s.path.clone()))
        } else {
            ("", None)
        };
        let Some(name) = path_opt
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
        else {
            self.confirm_delete_doc = false;
            return;
        };

        let mut do_delete = false;
        let mut cancel = false;

        egui::Area::new(egui::Id::new("fv_delete_doc_modal"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(24, 27, 34, 248))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(245, 110, 110, 140),
                    ))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_width(340.0);
                        ui.label(
                            RichText::new("移入回收站确认")
                                .size(16.0)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!(
                                "确定将整份 {} 移入回收站吗？\n{}",
                                kind_label, name
                            ))
                            .size(13.0)
                            .color(Color32::from_rgb(200, 208, 220)),
                        );
                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("移入回收站")
                                                .size(13.0)
                                                .color(Color32::WHITE),
                                        )
                                        .fill(Color32::from_rgb(215, 68, 76))
                                        .corner_radius(CornerRadius::same(6))
                                        .min_size(Vec2::new(92.0, 30.0)),
                                    )
                                    .clicked()
                                {
                                    do_delete = true;
                                }
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new("取消").size(13.0))
                                            .corner_radius(CornerRadius::same(6))
                                            .min_size(Vec2::new(66.0, 30.0)),
                                    )
                                    .clicked()
                                {
                                    cancel = true;
                                }
                            });
                        });

                        if ui.input(|i| i.key_pressed(Key::Escape)) {
                            cancel = true;
                        }
                    });
            });

        if cancel {
            self.confirm_delete_doc = false;
        } else if do_delete {
            self.execute_delete_doc(ctx);
        }
    }

    fn draw_thumbnail_strip(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        let strip_h = 94.0;
        let mut clicked_idx: Option<usize> = None;

        egui::Area::new(egui::Id::new("fv_thumb_strip"))
            .fixed_pos(Pos2::new(canvas_rect.left(), canvas_rect.bottom() - strip_h))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let strip_rect = Rect::from_min_size(
                    Pos2::new(canvas_rect.left(), canvas_rect.bottom() - strip_h),
                    Vec2::new(canvas_rect.width(), strip_h),
                );
                ui.painter().rect_filled(
                    strip_rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(15, 17, 22, 232),
                );
                ui.allocate_new_ui(
                    egui::UiBuilder::new().max_rect(strip_rect.shrink2(Vec2::new(10.0, 6.0))),
                    |ui| {
                        let total = self.list.len();
                        let start = self.list.index.saturating_sub(25);
                        let end = (self.list.index + 26).min(total);

                        egui::ScrollArea::horizontal()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.horizontal_centered(|ui| {
                                    for idx in start..end {
                                        let path = self.list.files[idx].clone();
                                        let selected = idx == self.list.index;
                                        let (rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(76.0, 76.0),
                                            Sense::click(),
                                        );
                                        if resp.clicked() {
                                            clicked_idx = Some(idx);
                                        }
                                        let bg = if selected {
                                            Color32::from_rgb(45, 95, 195)
                                        } else {
                                            Color32::from_rgb(30, 33, 42)
                                        };
                                        ui.painter().rect_filled(rect, 6.0, bg);

                                        if !self.thumb_textures.contains_key(&path) {
                                            if let Some((w, h, rgba)) =
                                                self.cache.get_or_request_thumb(&path)
                                            {
                                                let ci = ColorImage::from_rgba_unmultiplied(
                                                    [*w as usize, *h as usize],
                                                    rgba,
                                                );
                                                let th = ctx.load_texture(
                                                    format!("th_{}", path.display()),
                                                    ci,
                                                    TextureOptions::LINEAR,
                                                );
                                                self.thumb_textures.insert(path.clone(), th);
                                            }
                                        }

                                        if let Some(tex) = self.thumb_textures.get(&path) {
                                            let inner = rect.shrink(3.0);
                                            let sz = tex.size_vec2();
                                            let s = (inner.width() / sz.x)
                                                .min(inner.height() / sz.y);
                                            let draw_r =
                                                Rect::from_center_size(inner.center(), sz * s);
                                            ui.painter().image(
                                                tex.id(),
                                                draw_r,
                                                Rect::from_min_max(
                                                    Pos2::ZERO,
                                                    Pos2::new(1.0, 1.0),
                                                ),
                                                Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().text(
                                                rect.center(),
                                                Align2::CENTER_CENTER,
                                                "...",
                                                FontId::proportional(11.0),
                                                Color32::from_rgb(130, 136, 150),
                                            );
                                        }

                                        if selected {
                                            ui.painter().rect_stroke(
                                                rect,
                                                6.0,
                                                Stroke::new(
                                                    2.0_f32,
                                                    Color32::from_rgb(95, 170, 255),
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                    }
                                });
                            });
                    },
                );
            });

        if let Some(idx) = clicked_idx {
            if self.list.jump_to(idx) {
                self.on_selection_changed(ctx, true);
            }
        }
    }

    fn draw_pdf_thumbnail_strip(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        let Some((doc_id, cur_page, total_pages)) = self
            .pdf
            .as_ref()
            .and_then(|s| s.info.as_ref().map(|i| (s.doc_id, s.page_index, i.page_count)))
        else {
            return;
        };

        let strip_h = 94.0;
        let mut clicked_page: Option<u32> = None;

        egui::Area::new(egui::Id::new("fv_pdf_thumb_strip"))
            .fixed_pos(Pos2::new(canvas_rect.left(), canvas_rect.bottom() - strip_h))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let strip_rect = Rect::from_min_size(
                    Pos2::new(canvas_rect.left(), canvas_rect.bottom() - strip_h),
                    Vec2::new(canvas_rect.width(), strip_h),
                );
                ui.painter().rect_filled(
                    strip_rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(15, 17, 22, 232),
                );
                ui.allocate_new_ui(
                    egui::UiBuilder::new().max_rect(strip_rect.shrink2(Vec2::new(10.0, 6.0))),
                    |ui| {
                        // 仅懒加载当前页附近 ±25 页缩略图，千页 PDF 照样流畅丝滑
                        let start = cur_page.saturating_sub(25);
                        let end = (cur_page + 26).min(total_pages);

                        egui::ScrollArea::horizontal()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.horizontal_centered(|ui| {
                                    for pg in start..end {
                                        let selected = pg == cur_page;
                                        let (rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(72.0, 78.0),
                                            Sense::click(),
                                        );
                                        if resp.clicked() {
                                            clicked_page = Some(pg);
                                        }
                                        let bg = if selected {
                                            Color32::from_rgb(45, 95, 195)
                                        } else {
                                            Color32::from_rgb(30, 33, 42)
                                        };
                                        ui.painter().rect_filled(rect, 6.0, bg);

                                        if let Some(session) = &mut self.pdf {
                                            if !session.thumb_textures.contains_key(&pg) {
                                                if let Some((w, h, rgba)) =
                                                    self.pdf_engine.get_or_request_thumb(doc_id, pg)
                                                {
                                                    let ci = ColorImage::from_rgba_unmultiplied(
                                                        [*w as usize, *h as usize],
                                                        rgba,
                                                    );
                                                    let th = ctx.load_texture(
                                                        format!("pdf_th_{}_{}", doc_id, pg),
                                                        ci,
                                                        TextureOptions::LINEAR,
                                                    );
                                                    session.thumb_textures.insert(pg, th);
                                                }
                                            }
                                            if let Some(tex) = session.thumb_textures.get(&pg) {
                                                let inner = Rect::from_min_max(
                                                    rect.min + Vec2::new(4.0, 4.0),
                                                    rect.max - Vec2::new(4.0, 16.0),
                                                );
                                                let sz = tex.size_vec2();
                                                let s = (inner.width() / sz.x)
                                                    .min(inner.height() / sz.y);
                                                let draw_r =
                                                    Rect::from_center_size(inner.center(), sz * s);
                                                ui.painter().image(
                                                    tex.id(),
                                                    draw_r,
                                                    Rect::from_min_max(
                                                        Pos2::ZERO,
                                                        Pos2::new(1.0, 1.0),
                                                    ),
                                                    Color32::WHITE,
                                                );
                                            } else {
                                                ui.painter().text(
                                                    rect.center() - Vec2::new(0.0, 6.0),
                                                    Align2::CENTER_CENTER,
                                                    "...",
                                                    FontId::proportional(11.0),
                                                    Color32::from_rgb(130, 136, 150),
                                                );
                                            }
                                        }

                                        // 底部页码角标
                                        ui.painter().text(
                                            Pos2::new(rect.center().x, rect.bottom() - 8.5),
                                            Align2::CENTER_CENTER,
                                            format!("{}", pg + 1),
                                            FontId::proportional(10.5),
                                            if selected {
                                                Color32::WHITE
                                            } else {
                                                Color32::from_rgb(185, 192, 206)
                                            },
                                        );

                                        if selected {
                                            ui.painter().rect_stroke(
                                                rect,
                                                6.0,
                                                Stroke::new(
                                                    2.0_f32,
                                                    Color32::from_rgb(95, 170, 255),
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                    }
                                });
                            });
                    },
                );
            });

        if let Some(pg) = clicked_page {
            self.jump_pdf_page(ctx, pg + 1);
        }
    }

    fn draw_info_panel(&self, ctx: &egui::Context, canvas_rect: Rect) {
        let Some(act) = &self.active else {
            return;
        };
        let m = &act.image.meta;
        let panel_w = 276.0;

        egui::Area::new(egui::Id::new("fv_info_panel"))
            .fixed_pos(Pos2::new(
                canvas_rect.right() - panel_w - 14.0,
                canvas_rect.top() + 46.0,
            ))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(18, 20, 26, 232))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 30),
                    ))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 28.0);
                        ui.label(
                            RichText::new("图片与 EXIF 信息")
                                .size(14.5)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.separator();

                        info_row(
                            ui,
                            "文件名",
                            act.path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("-"),
                        );
                        info_row(ui, "格式", &m.format_name);
                        info_row(
                            ui,
                            "分辨率",
                            &format!("{} × {} ({})", m.orig_width, m.orig_height, m.megapixels()),
                        );
                        info_row(ui, "文件大小", &m.human_size());
                        if m.frame_count > 1 {
                            info_row(ui, "动图帧数", &format!("{} 帧", m.frame_count));
                        }
                        if m.orientation != 1 {
                            info_row(ui, "EXIF 方向", &format!("{} (已自动纠偏)", m.orientation));
                        }

                        if m.camera_make.is_some()
                            || m.camera_model.is_some()
                            || m.date_taken.is_some()
                            || m.exposure.is_some()
                            || m.f_number.is_some()
                            || m.iso.is_some()
                        {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("相机拍摄参数")
                                    .size(12.5)
                                    .strong()
                                    .color(Color32::from_rgb(120, 180, 255)),
                            );
                            if let Some(v) = &m.camera_make {
                                info_row(ui, "品牌", v);
                            }
                            if let Some(v) = &m.camera_model {
                                info_row(ui, "机型", v);
                            }
                            if let Some(v) = &m.lens_model {
                                info_row(ui, "镜头", v);
                            }
                            if let Some(v) = &m.date_taken {
                                info_row(ui, "拍摄时间", v);
                            }
                            if let Some(v) = &m.focal_length {
                                info_row(ui, "焦距", v);
                            }
                            if let Some(v) = &m.f_number {
                                info_row(ui, "光圈", v);
                            }
                            if let Some(v) = &m.exposure {
                                info_row(ui, "快门", v);
                            }
                            if let Some(v) = &m.iso {
                                info_row(ui, "ISO", v);
                            }
                            if let Some(v) = &m.color_space {
                                info_row(ui, "色彩空间", v);
                            }
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        info_row(
                            ui,
                            "预加载缓存",
                            &format!(
                                "{} 张 ({:.1} MB)",
                                self.cache.cached_count(),
                                self.cache.cached_mb()
                            ),
                        );
                    });
            });
    }

    fn draw_pdf_info_panel(&self, ctx: &egui::Context, canvas_rect: Rect) {
        let Some(session) = &self.pdf else {
            return;
        };
        let Some(info) = &session.info else {
            return;
        };
        let panel_w = 276.0;

        egui::Area::new(egui::Id::new("fv_pdf_info_panel"))
            .fixed_pos(Pos2::new(
                canvas_rect.right() - panel_w - 14.0,
                canvas_rect.top() + 46.0,
            ))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(18, 20, 26, 232))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 30),
                    ))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 28.0);
                        ui.label(
                            RichText::new("PDF 文档信息")
                                .size(14.5)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.separator();

                        info_row(
                            ui,
                            "文件名",
                            info.path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("-"),
                        );
                        info_row(ui, "渲染引擎", "Windows 原生 Direct2D PDF");
                        info_row(
                            ui,
                            "当前页码",
                            &format!("第 {} / {} 页", session.page_index + 1, info.page_count),
                        );
                        info_row(ui, "文件大小", &format_bytes(info.file_size));
                        info_row(
                            ui,
                            "加密状态",
                            if info.is_password_protected {
                                "受密码保护 (已解锁)"
                            } else {
                                "未加密"
                            },
                        );

                        if let Some(act) = &session.active_page {
                            let pt_w = act.page.logical_w * 72.0 / 96.0;
                            let pt_h = act.page.logical_h * 72.0 / 96.0;
                            let mm_w = pt_w * 25.4 / 72.0;
                            let mm_h = pt_h * 25.4 / 72.0;
                            let paper = detect_paper_label(mm_w, mm_h)
                                .map(|n| format!(" ({})", n))
                                .unwrap_or_default();

                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("当前页面渲染")
                                    .size(12.5)
                                    .strong()
                                    .color(Color32::from_rgb(120, 180, 255)),
                            );
                            info_row(
                                ui,
                                "页面尺寸",
                                &format!("{:.0} × {:.0} mm{}", mm_w, mm_h, paper),
                            );
                            info_row(ui, "PDF 点数", &format!("{:.0} × {:.0} pt", pt_w, pt_h));
                            info_row(
                                ui,
                                "渲染纹理",
                                &format!(
                                    "{} × {} px ({:.0} DPI)",
                                    act.page.width, act.page.height, act.page.dpi
                                ),
                            );
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        info_row(
                            ui,
                            "页面缓存",
                            &format!(
                                "{} 页 ({:.1} MB)",
                                self.pdf_engine.cached_count(),
                                self.pdf_engine.cached_mb()
                            ),
                        );
                    });
            });
    }
}

impl eframe::App for FastViewApp {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        self.close_video_now(gl);
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.cache.bind_context(ctx);
        self.pdf_engine.bind_context(ctx);
        self.cad_engine.bind_context(ctx);

        // 0A. 处理延迟关闭视频（保证在 OpenGL 上下文激活时释放 FBO 与 libmpv）
        if self.pending_video_close {
            let gl = frame.gl().cloned();
            self.close_video_now(gl.as_deref());
        }

        // 0B. 处理视频安全移入回收站（先彻底销毁 libmpv 释放文件锁再删除）
        if let Some((del_path, mut sibs, cur_idx)) = self.pending_video_delete.take() {
            let gl = frame.gl().cloned();
            self.close_video_now(gl.as_deref());
            match trash::delete(&del_path) {
                Ok(()) => {
                    self.set_toast(format!(
                        "已将视频移入回收站: {}",
                        del_path.file_name().and_then(|s| s.to_str()).unwrap_or("")
                    ));
                    if cur_idx < sibs.len() {
                        sibs.remove(cur_idx);
                    }
                    if !sibs.is_empty() {
                        let next_idx = cur_idx.min(sibs.len() - 1);
                        let next_path = sibs[next_idx].clone();
                        self.pending_video = Some((next_path, sibs, next_idx));
                    } else {
                        ctx.send_viewport_cmd(ViewportCommand::Title(
                            "FastView 极速浏览".to_string(),
                        ));
                    }
                }
                Err(e) => {
                    self.set_toast(format!("删除失败: {}", e));
                    self.pending_video = Some((del_path, sibs, cur_idx));
                }
            }
        }

        // 0C. 打开或复用 libmpv 实例播放目标视频
        if let Some((vpath, sibs, idx)) = self.pending_video.take() {
            let name = vpath
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Video")
                .to_string();
            let title = if sibs.len() > 1 {
                format!("{} [{}/{}] - FastView", name, idx + 1, sibs.len())
            } else {
                format!("{} - FastView", name)
            };

            if let Some(v) = &mut self.video {
                v.siblings = sibs;
                v.sibling_index = idx;
                v.load_file(&vpath);
                self.last_error = None;
                ctx.send_viewport_cmd(ViewportCommand::Title(title));
            } else {
                match VideoEngine::open(&vpath, sibs, idx, ctx, frame) {
                    Ok(eng) => {
                        self.video = Some(eng);
                        self.last_error = None;
                        ctx.send_viewport_cmd(ViewportCommand::Title(title));
                    }
                    Err(err) => {
                        self.last_error = Some(err);
                        ctx.send_viewport_cmd(ViewportCommand::Title(format!(
                            "{} [无法播放] - FastView",
                            name
                        )));
                    }
                }
            }
        }

        // 0D. 驱动 libmpv 渲染当前视频帧到 GPU FBO 纹理并同步状态
        let mut video_notice: Option<String> = None;
        if let Some(v) = &mut self.video {
            v.poll_and_render(ctx, frame);
            if let Some(err) = v.last_error.clone() {
                self.last_error = Some(err);
            } else if v.has_frame {
                self.last_error = None;
            }
            video_notice = v.take_status_notice();
        }
        if let Some(notice) = video_notice {
            self.set_toast(notice);
        }

        // 0E. 处理视频高清截帧到剪贴板 (Ctrl+C)
        if self.pending_video_copy {
            self.pending_video_copy = false;
            if let Some(v) = &self.video {
                match v.capture_current_frame_rgba(frame) {
                    Ok((w, h, rgba)) => match arboard::Clipboard::new() {
                        Ok(mut cb) => {
                            let data = arboard::ImageData {
                                width: w as usize,
                                height: h as usize,
                                bytes: Cow::Borrowed(&rgba),
                            };
                            match cb.set_image(data) {
                                Ok(()) => self.set_toast(format!("已复制当前视频帧 ({}×{})", w, h)),
                                Err(e) => self.set_toast(format!("复制失败: {}", e)),
                            }
                        }
                        Err(e) => self.set_toast(format!("剪贴板不可用: {}", e)),
                    },
                    Err(e) => self.set_toast(e),
                }
            }
        }

        // 1A. 拉取后台异步解码完成的图片
        let completed = self.cache.poll();
        if !completed.is_empty() && !self.is_pdf_mode() && !self.is_cad_mode() && !self.is_video_mode() {
            if let Some(cur) = self.list.current().cloned() {
                let need_apply = self.active.as_ref().map(|a| a.path != cur).unwrap_or(true);
                if need_apply {
                    if let Some(entry) = self.cache.get(&cur) {
                        self.apply_cache_entry(ctx, &cur, entry);
                    }
                }
            }
        }

        // 1D. 拉取后台异步解析编译完成的 CAD 图纸
        for outcome in self.cad_engine.poll() {
            match outcome {
                CadOpenOutcome::Opened(view) => {
                    if let Some(session) = &mut self.cad {
                        if session.doc_id == view.doc_id {
                            let name = view
                                .path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("CAD");
                            let title = if session.siblings.len() > 1 {
                                format!(
                                    "{} [{}/{}] [{}] - FastView",
                                    name,
                                    session.sibling_index + 1,
                                    session.siblings.len(),
                                    view.format_label
                                )
                            } else {
                                format!("{} [{}] - FastView", name, view.format_label)
                            };
                            ctx.send_viewport_cmd(ViewportCommand::Title(title));
                            session.view = Some(*view);
                            session.active_space = 0;
                            session.needs_fit = true;
                            self.last_error = None;
                        }
                    }
                }
                CadOpenOutcome::Error { doc_id, message } => {
                    if let Some(session) = &self.cad {
                        if session.doc_id == doc_id {
                            let name = session
                                .path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("CAD");
                            ctx.send_viewport_cmd(ViewportCommand::Title(format!(
                                "{} [打开失败] - FastView",
                                name
                            )));
                            self.last_error = Some(message);
                        }
                    }
                }
            }
        }

        // 1B. 拉取后台异步打开与渲染完成的 PDF 事件
        let pdf_ev = self.pdf_engine.poll();
        for outcome in pdf_ev.open_outcomes {
            match outcome {
                PdfOpenOutcome::Opened(info) => {
                    if let Some(session) = &mut self.pdf {
                        if session.doc_id == info.doc_id {
                            let target_page = session
                                .restore_page
                                .take()
                                .unwrap_or(0)
                                .min(info.page_count.saturating_sub(1));
                            session.info = Some(info);
                            session.page_index = target_page;
                            self.on_pdf_page_changed(ctx);
                        }
                    }
                }
                PdfOpenOutcome::PasswordRequired {
                    doc_id,
                    path,
                    wrong_password,
                } => {
                    if self.pdf.as_ref().map(|s| s.doc_id) == Some(doc_id) {
                        self.last_error = None;
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("PDF");
                        ctx.send_viewport_cmd(ViewportCommand::Title(format!(
                            "{} [需要密码] - FastView",
                            name
                        )));
                        self.pdf_password = Some(PdfPasswordPrompt {
                            path,
                            input: String::new(),
                            wrong_password,
                            just_opened: true,
                        });
                    }
                }
                PdfOpenOutcome::Error { doc_id, message } => {
                    if let Some(session) = &self.pdf {
                        if session.doc_id == doc_id {
                            let name = session
                                .path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("PDF");
                            ctx.send_viewport_cmd(ViewportCommand::Title(format!(
                                "{} [打开失败] - FastView",
                                name
                            )));
                            self.last_error = Some(message);
                        }
                    }
                }
            }
        }

        if !pdf_ev.rendered_pages.is_empty() {
            if let Some((doc_id, cur_page, cur_quality)) = self.pdf.as_ref().map(|s| {
                let q = s
                    .active_page
                    .as_ref()
                    .filter(|a| a.page_index == s.page_index)
                    .map(|a| a.page.quality_dim)
                    .unwrap_or(0);
                (s.doc_id, s.page_index, q)
            }) {
                if pdf_ev.rendered_pages.contains(&(doc_id, cur_page)) {
                    if let Some(entry) = self.pdf_engine.get_page(doc_id, cur_page) {
                        let should_apply = match &entry {
                            PdfPageEntry::Ready(p) => p.quality_dim > cur_quality || cur_quality == 0,
                            PdfPageEntry::Error(_) => cur_quality == 0,
                        };
                        if should_apply {
                            self.apply_pdf_page_entry(ctx, cur_page, entry);
                        }
                    }
                }
            }
        }

        // 1C. PDF 高倍放大防抖重渲，始终保持文字矢量锐利
        self.maybe_upgrade_pdf_dpi(ctx);

        // 1E. 拉取后台多核并发图库解码完成的缩略图并批量上传 GPU
        if let Some(gal) = &mut self.gallery {
            gal.poll_uploads(ctx, &self.gallery_engine);
        }

        // 2. 推进动图帧
        self.tick_animation(ctx);

        // 3. 渲染主画布（全窗口无多余边框）
        let mut canvas_rect = Rect::NOTHING;
        let mut cad_event = CadCanvasEvent::None;
        let mut gal_event = GalleryEvent::None;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                if let Some(gal) = &mut self.gallery {
                    canvas_rect = ui.max_rect();
                    gal_event = gal.draw(ui, ctx, &self.gallery_engine);
                } else if let Some(cad_s) = &mut self.cad {
                    let light = self.bg_mode == BgMode::Light;
                    let (r, ev) = cad_view::draw_cad_canvas(
                        cad_s,
                        ui,
                        ctx,
                        light,
                        self.last_error.as_deref(),
                    );
                    canvas_rect = r;
                    cad_event = ev;
                } else {
                    canvas_rect = self.draw_image_canvas(ui, ctx);
                }
            });

        match gal_event {
            GalleryEvent::None => {}
            GalleryEvent::OpenItem(p) => self.open_path(ctx, &p),
            GalleryEvent::ReturnToViewer => {
                self.gallery = None;
                self.refresh_viewer_title(ctx);
            }
            GalleryEvent::PickFolder => self.open_folder_dialog(ctx),
            GalleryEvent::RevealInExplorer(p) => {
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(format!("/select,{}", p.display()))
                        .spawn();
                }
            }
            GalleryEvent::CopyPath(p) => {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    if cb.set_text(p.to_string_lossy().to_string()).is_ok() {
                        self.set_toast("已复制文件路径");
                    }
                }
            }
            GalleryEvent::DeleteToTrash(p) => match trash::delete(&p) {
                Ok(()) => {
                    if let Some(gal) = &mut self.gallery {
                        gal.remove_item(&p);
                    }
                    self.cache.invalidate(&p);
                    self.set_toast("已移入回收站");
                }
                Err(e) => self.set_toast(format!("删除失败: {}", e)),
            },
            GalleryEvent::Toast(msg) => self.set_toast(msg),
        }

        match cad_event {
            CadCanvasEvent::None => {}
            CadCanvasEvent::Toast(msg) => self.set_toast(msg),
            CadCanvasEvent::StepDrawing(d) => self.step_item(ctx, d),
            CadCanvasEvent::OpenDialog => self.open_file_dialog(ctx),
            CadCanvasEvent::ToggleBg => {
                self.bg_mode = if self.bg_mode == BgMode::Light {
                    BgMode::Dark
                } else {
                    BgMode::Light
                };
            }
            CadCanvasEvent::ToggleInfo => self.show_info = !self.show_info,
            CadCanvasEvent::RevealExplorer => self.reveal_in_explorer(),
            CadCanvasEvent::RequestDelete => self.delete_current_to_trash(ctx),
        }

        // 4. 快捷键 / 鼠标侧键 / 拖放打开
        self.handle_shortcuts_and_drops(ctx, canvas_rect);

        // 5. 悬浮 HUD、缩略图栏、信息面板、模态框与 Toast
        self.draw_overlays(ctx, canvas_rect);
    }
}

fn upload_frames_to_gpu(
    ctx: &egui::Context,
    path: &Path,
    img: &DecodedImage,
) -> Vec<TextureHandle> {
    let opts = TextureOptions {
        magnification: TextureFilter::Linear,
        minification: TextureFilter::Linear,
        wrap_mode: egui::TextureWrapMode::ClampToEdge,
        mipmap_mode: Some(TextureFilter::Linear),
    };
    img.frames
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let color_img =
                ColorImage::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.rgba);
            ctx.load_texture(format!("img_{}_{}", path.display(), i), color_img, opts)
        })
        .collect()
}

/// 通过 GPU Mesh 自定义 UV 顶点坐标实现 0 毫秒旋转与翻转渲染
fn draw_transformed_texture(
    painter: &egui::Painter,
    tex_id: egui::TextureId,
    rect: Rect,
    rotation_steps: u8,
    flip_h: bool,
    flip_v: bool,
) {
    let mut uvs = [
        Pos2::new(0.0, 0.0),
        Pos2::new(1.0, 0.0),
        Pos2::new(1.0, 1.0),
        Pos2::new(0.0, 1.0),
    ];

    if flip_h {
        for uv in &mut uvs {
            uv.x = 1.0 - uv.x;
        }
    }
    if flip_v {
        for uv in &mut uvs {
            uv.y = 1.0 - uv.y;
        }
    }
    let rot = (rotation_steps % 4) as usize;
    let rotated_uvs = [
        uvs[(4 - rot) % 4],
        uvs[(5 - rot) % 4],
        uvs[(6 - rot) % 4],
        uvs[(7 - rot) % 4],
    ];

    let mut mesh = Mesh::with_texture(tex_id);
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    for idx in 0..4 {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: corners[idx],
            uv: rotated_uvs[idx],
            color: Color32::WHITE,
        });
    }
    mesh.indices = vec![0, 1, 2, 0, 2, 3];
    painter.add(egui::Shape::mesh(mesh));
}

/// 放大时右下角鸟瞰导航小地图（支持直接拖拽/点击快速跳转大图或 PDF 任意位置）
#[allow(clippy::too_many_arguments)]
fn draw_minimap(
    ui: &mut egui::Ui,
    tex_id: egui::TextureId,
    eff_sz: Vec2,
    img_rect: Rect,
    canvas_rect: Rect,
    rotation_steps: u8,
    flip_h: bool,
    flip_v: bool,
    pan: &mut Vec2,
    thumbs_open: bool,
) {
    let max_side = 148.0_f32;
    let scale = (max_side / eff_sz.x).min(max_side / eff_sz.y);
    let mini_sz = eff_sz * scale;
    let bottom_pad = if thumbs_open { 110.0 } else { 68.0 };
    let mini_rect = Rect::from_min_size(
        Pos2::new(
            canvas_rect.right() - mini_sz.x - 16.0,
            canvas_rect.bottom() - mini_sz.y - bottom_pad,
        ),
        mini_sz,
    );

    let bg_rect = mini_rect.expand(4.0);
    ui.painter().rect_filled(
        bg_rect,
        6.0,
        Color32::from_rgba_unmultiplied(14, 16, 20, 210),
    );
    draw_transformed_texture(
        ui.painter(),
        tex_id,
        mini_rect,
        rotation_steps,
        flip_h,
        flip_v,
    );

    let norm_l = ((canvas_rect.left() - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
    let norm_r = ((canvas_rect.right() - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
    let norm_t = ((canvas_rect.top() - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
    let norm_b = ((canvas_rect.bottom() - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);

    let vp_rect = Rect::from_min_max(
        Pos2::new(
            mini_rect.left() + norm_l * mini_rect.width(),
            mini_rect.top() + norm_t * mini_rect.height(),
        ),
        Pos2::new(
            mini_rect.left() + norm_r * mini_rect.width(),
            mini_rect.top() + norm_b * mini_rect.height(),
        ),
    );
    ui.painter().rect_stroke(
        vp_rect,
        2.0,
        Stroke::new(1.8_f32, Color32::from_rgb(80, 175, 255)),
        egui::StrokeKind::Inside,
    );

    let resp = ui.interact(
        mini_rect,
        egui::Id::new("fv_minimap"),
        Sense::click_and_drag(),
    );
    if (resp.clicked() || resp.dragged()) && resp.interact_pointer_pos().is_some() {
        let p = resp.interact_pointer_pos().unwrap();
        let nx = ((p.x - mini_rect.left()) / mini_rect.width()).clamp(0.0, 1.0);
        let ny = ((p.y - mini_rect.top()) / mini_rect.height()).clamp(0.0, 1.0);
        pan.x = (0.5 - nx) * img_rect.width();
        pan.y = (0.5 - ny) * img_rect.height();
    }
}

fn tb_btn(ui: &mut egui::Ui, label: &str, tip: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .size(12.5)
                .color(Color32::from_rgb(232, 236, 244)),
        )
        .fill(Color32::TRANSPARENT)
        .corner_radius(CornerRadius::same(6)),
    )
    .on_hover_text(tip)
}

fn tb_toggle(ui: &mut egui::Ui, label: &str, active: bool, tip: &str) -> egui::Response {
    let fill = if active {
        Color32::from_rgb(48, 118, 235)
    } else {
        Color32::TRANSPARENT
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.5).color(Color32::WHITE))
            .fill(fill)
            .corner_radius(CornerRadius::same(6)),
    )
    .on_hover_text(tip)
}

fn info_row(ui: &mut egui::Ui, key: &str, val: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!("{}: ", key))
                .size(12.0)
                .color(Color32::from_rgb(142, 150, 166)),
        );
        ui.label(
            RichText::new(val)
                .size(12.0)
                .color(Color32::from_rgb(232, 236, 245)),
        );
    });
}

fn setup_style_and_fonts(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.panel_fill = Color32::from_rgb(18, 19, 22);
    ctx.set_visuals(visuals);

    // 加载 Windows 原生中文字体（微软雅黑 / 黑体），确保中文文件名与界面清晰锐利
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(
                "win_cjk".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "win_cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("win_cjk".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}
