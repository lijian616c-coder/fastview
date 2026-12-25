use crate::cache::{CacheEntry, ImageCache};
use crate::decoder::DecodedImage;
use crate::scanner::ImageList;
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
    /// 经典 2345 看图王模式：滚轮缩放，方向键/侧键切图
    Zoom,
    /// 滚轮切图，Ctrl+滚轮缩放
    Navigate,
}

struct ActiveTexture {
    path: PathBuf,
    image: Arc<DecodedImage>,
    textures: Vec<TextureHandle>,
    frame_idx: usize,
    last_frame_switch: Instant,
    paused: bool,
}

pub struct FastViewApp {
    list: ImageList,
    cache: ImageCache,
    active: Option<ActiveTexture>,
    last_error: Option<String>,
    current_gen: u64,

    // 视图变换（全部在 GPU 端实时生效，零 CPU 拷贝）
    fit_mode: bool,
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

    // 底部缩略图 GPU 纹理缓存
    thumb_textures: HashMap<PathBuf, TextureHandle>,
    // 透明棋盘格复用纹理
    checker_tex: Option<TextureHandle>,
}

impl FastViewApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_path: Option<PathBuf>) -> Self {
        setup_style_and_fonts(&cc.egui_ctx);
        let cache = ImageCache::new();
        cache.bind_context(&cc.egui_ctx);

        let mut app = Self {
            list: ImageList::default(),
            cache,
            active: None,
            last_error: None,
            current_gen: 1,
            fit_mode: true,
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
            thumb_textures: HashMap::new(),
            checker_tex: None,
        };

        if let Some(p) = initial_path {
            app.open_path(&cc.egui_ctx, &p);
        }
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn open_path(&mut self, ctx: &egui::Context, path: &Path) {
        self.list = ImageList::open(path);
        self.thumb_textures.clear();
        self.on_selection_changed(ctx, true);
    }

    fn open_file_dialog(&mut self, ctx: &egui::Context) {
        let mut dialog = rfd::FileDialog::new().add_filter(
            "图片文件",
            &[
                "jpg", "jpeg", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "ico", "svg",
                "tga", "qoi", "hdr",
            ],
        );
        if let Some(dir) = &self.list.dir {
            dialog = dialog.set_directory(dir);
        }
        if let Some(file) = dialog.pick_file() {
            self.open_path(ctx, &file);
        }
    }

    fn on_selection_changed(&mut self, ctx: &egui::Context, reset_transform: bool) {
        self.last_error = None;
        if reset_transform {
            self.fit_mode = true;
            self.pan = Vec2::ZERO;
            self.rotation_steps = 0;
            self.flip_h = false;
            self.flip_v = false;
        }
        self.current_gen = self.cache.bump_generation();

        let Some(cur_path) = self.list.current().cloned() else {
            self.active = None;
            ctx.send_viewport_cmd(ViewportCommand::Title("FastView 极速看图".to_string()));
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

    fn step_image(&mut self, ctx: &egui::Context, delta: isize) {
        if self.list.step(delta) {
            self.on_selection_changed(ctx, true);
        } else if self.list.len() == 1 {
            self.set_toast("当前目录仅此 1 张图片");
        }
    }

    fn effective_image_size(&self) -> Option<Vec2> {
        let act = self.active.as_ref()?;
        let tex = act.textures.get(act.frame_idx)?;
        let sz = tex.size_vec2();
        if self.rotation_steps % 2 == 1 {
            Some(Vec2::new(sz.y, sz.x))
        } else {
            Some(sz)
        }
    }

    fn compute_fit_zoom(&self, canvas_size: Vec2) -> f32 {
        let Some(img_sz) = self.effective_image_size() else {
            return 1.0;
        };
        if img_sz.x <= 0.0 || img_sz.y <= 0.0 {
            return 1.0;
        }
        let margin = 12.0;
        let avail_w = (canvas_size.x - margin).max(32.0);
        let avail_h = (canvas_size.y - margin).max(32.0);
        let fit = (avail_w / img_sz.x).min(avail_h / img_sz.y);
        // 经典看图王体验：小图默认按 1:1 清晰显示，大图自动缩小适应窗口
        fit.min(1.0).max(0.01)
    }

    fn zoom_at(&mut self, new_zoom: f32, anchor: Pos2, canvas_rect: Rect) {
        let clamped = new_zoom.clamp(0.02, 32.0);
        let old_zoom = self.zoom.max(0.001);
        let ratio = clamped / old_zoom;
        let offset = anchor - canvas_rect.center();
        self.pan = offset - (offset - self.pan) * ratio;
        self.zoom = clamped;
        self.fit_mode = false;
    }

    fn toggle_100_or_fit(&mut self, anchor: Pos2, canvas_rect: Rect) {
        if self.fit_mode || (self.zoom - 1.0).abs() > 0.03 {
            self.zoom_at(1.0, anchor, canvas_rect);
            self.set_toast("100% 原始尺寸");
        } else {
            self.fit_mode = true;
            self.pan = Vec2::ZERO;
            self.set_toast("适应窗口");
        }
    }

    fn copy_to_clipboard(&mut self) {
        let Some(act) = &self.active else {
            return;
        };
        let Some(frame) = act.image.frames.get(act.frame_idx) else {
            return;
        };
        match arboard::Clipboard::new() {
            Ok(mut cb) => {
                let data = arboard::ImageData {
                    width: frame.width as usize,
                    height: frame.height as usize,
                    bytes: Cow::Borrowed(&frame.rgba),
                };
                match cb.set_image(data) {
                    Ok(()) => self.set_toast("已复制图片到剪贴板"),
                    Err(e) => self.set_toast(format!("复制失败: {}", e)),
                }
            }
            Err(e) => self.set_toast(format!("剪贴板不可用: {}", e)),
        }
    }

    fn delete_current_to_trash(&mut self, ctx: &egui::Context) {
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

    fn reveal_in_explorer(&mut self) {
        let Some(cur) = self.list.current() else {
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

    fn handle_shortcuts_and_drops(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        // 1. 拖放文件/文件夹进窗口直接打开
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

        // 2. 鼠标侧键翻页（后退=上一张，前进=下一张）
        let (side_back, side_fwd) = ctx.input(|i| {
            (
                i.pointer.button_clicked(PointerButton::Extra1),
                i.pointer.button_clicked(PointerButton::Extra2),
            )
        });
        if side_back {
            self.step_image(ctx, -1);
        } else if side_fwd {
            self.step_image(ctx, 1);
        }

        // 3. 键盘快捷键（2345 看图王经典手感）
        let mut actions: Vec<&'static str> = Vec::new();
        ctx.input(|i| {
            let ctrl = i.modifiers.ctrl;
            if i.key_pressed(Key::Escape) {
                actions.push("esc");
            }
            if i.key_pressed(Key::ArrowRight) || i.key_pressed(Key::D) || i.key_pressed(Key::PageDown)
            {
                if ctrl && i.key_pressed(Key::ArrowRight) {
                    actions.push("rot_cw");
                } else {
                    actions.push("next");
                }
            }
            if i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::A) || i.key_pressed(Key::PageUp) {
                if ctrl && i.key_pressed(Key::ArrowLeft) {
                    actions.push("rot_ccw");
                } else {
                    actions.push("prev");
                }
            }
            if i.key_pressed(Key::Home) {
                actions.push("first");
            }
            if i.key_pressed(Key::End) {
                actions.push("last");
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
                    if self.is_fullscreen {
                        self.toggle_fullscreen(ctx);
                    } else {
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
                "next" => self.step_image(ctx, 1),
                "prev" => self.step_image(ctx, -1),
                "first" => {
                    if self.list.jump_to(0) {
                        self.on_selection_changed(ctx, true);
                    }
                }
                "last" => {
                    let last = self.list.len().saturating_sub(1);
                    if self.list.jump_to(last) {
                        self.on_selection_changed(ctx, true);
                    }
                }
                "rot_cw" => {
                    self.rotation_steps = (self.rotation_steps + 1) % 4;
                    self.set_toast(format!("顺时针旋转 {}°", self.rotation_steps as u16 * 90));
                }
                "rot_ccw" => {
                    self.rotation_steps = (self.rotation_steps + 3) % 4;
                    self.set_toast(format!("逆时针旋转 {}°", self.rotation_steps as u16 * 90));
                }
                "flip_h" => {
                    self.flip_h = !self.flip_h;
                    self.set_toast("水平翻转");
                }
                "flip_v" => {
                    self.flip_v = !self.flip_v;
                    self.set_toast("垂直翻转");
                }
                "fullscreen" => self.toggle_fullscreen(ctx),
                "info" => self.show_info = !self.show_info,
                "thumbs" => self.show_thumbs = !self.show_thumbs,
                "bg" => {
                    self.bg_mode = self.bg_mode.next();
                    self.set_toast(format!("背景切换: {}", self.bg_mode.label()));
                }
                "space" => {
                    if let Some(a) = &mut self.active {
                        if a.image.is_animated() {
                            a.paused = !a.paused;
                            let paused = a.paused;
                            self.set_toast(if paused { "动图已暂停" } else { "动图继续播放" });
                        } else {
                            self.step_image(ctx, 1);
                        }
                    }
                }
                "zoom_100" => {
                    self.zoom_at(1.0, canvas_rect.center(), canvas_rect);
                    self.set_toast("100% 原图");
                }
                "zoom_fit" => {
                    self.fit_mode = true;
                    self.pan = Vec2::ZERO;
                    self.set_toast("适应窗口");
                }
                "zoom_in" => {
                    self.zoom_at(self.zoom * 1.25, canvas_rect.center(), canvas_rect);
                }
                "zoom_out" => {
                    self.zoom_at(self.zoom / 1.25, canvas_rect.center(), canvas_rect);
                }
                "delete" => self.delete_current_to_trash(ctx),
                "explorer" => self.reveal_in_explorer(),
                "reload" => {
                    self.cache.clear_all();
                    self.thumb_textures.clear();
                    self.list.rescan();
                    self.on_selection_changed(ctx, false);
                    self.set_toast("已刷新目录与缓存");
                }
                "copy" => self.copy_to_clipboard(),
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
        // 32x32 高清透明背景棋盘格纹理（GPU Repeat 平铺）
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

        // 处理拖拽平移
        if resp.dragged_by(PointerButton::Primary) && self.active.is_some() {
            self.pan += resp.drag_delta();
            self.fit_mode = false;
        }

        // 双击画布：切换 1:1 原图 / 适应窗口
        if resp.double_clicked_by(PointerButton::Primary) && self.active.is_some() {
            let anchor = resp.interact_pointer_pos().unwrap_or(canvas_rect.center());
            self.toggle_100_or_fit(anchor, canvas_rect);
        }

        // 滚轮缩放或切图（仅当鼠标在画布上时生效）
        if resp.hovered() {
            let (scroll_y, ctrl, pointer_pos) = ctx.input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.modifiers.ctrl,
                    i.pointer.hover_pos(),
                )
            });
            if scroll_y.abs() > 0.1 {
                let do_zoom = match self.wheel_mode {
                    WheelMode::Zoom => !ctrl,
                    WheelMode::Navigate => ctrl,
                };
                if do_zoom && self.active.is_some() {
                    let factor = (1.0022_f32).powf(scroll_y).clamp(0.7, 1.45);
                    let anchor = pointer_pos.unwrap_or(canvas_rect.center());
                    self.zoom_at(self.zoom * factor, anchor, canvas_rect);
                } else if !do_zoom && !self.list.is_empty() {
                    if scroll_y < -4.0 {
                        self.step_image(ctx, 1);
                    } else if scroll_y > 4.0 {
                        self.step_image(ctx, -1);
                    }
                }
            }
        }

        // 右键上下文菜单
        resp.context_menu(|ui| {
            if ui.button("打开图片... (Ctrl+O)").clicked() {
                self.open_file_dialog(ctx);
                ui.close_menu();
            }
            if self.active.is_some() {
                ui.separator();
                if ui.button("1:1 原始尺寸 (1)").clicked() {
                    self.zoom_at(1.0, canvas_rect.center(), canvas_rect);
                    ui.close_menu();
                }
                if ui.button("适应窗口 (0)").clicked() {
                    self.fit_mode = true;
                    self.pan = Vec2::ZERO;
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
                if ui.button("复制图片到剪贴板 (Ctrl+C)").clicked() {
                    self.copy_to_clipboard();
                    ui.close_menu();
                }
                if ui.button("在资源管理器中定位 (E)").clicked() {
                    self.reveal_in_explorer();
                    ui.close_menu();
                }
                if ui.button("图片与 EXIF 信息 (I)").clicked() {
                    self.show_info = !self.show_info;
                    ui.close_menu();
                }
                if ui.button("底部缩略图栏 (T)").clicked() {
                    self.show_thumbs = !self.show_thumbs;
                    ui.close_menu();
                }
                ui.separator();
                if ui
                    .button(RichText::new("移入回收站 (Del)").color(Color32::from_rgb(245, 110, 110)))
                    .clicked()
                {
                    self.delete_current_to_trash(ctx);
                    ui.close_menu();
                }
            }
        });

        // 计算适应窗口缩放
        if self.fit_mode {
            self.zoom = self.compute_fit_zoom(canvas_rect.size());
            self.pan = Vec2::ZERO;
        }

        // 渲染主图或空态/加载态
        if let Some(act) = &self.active {
            if let Some(tex) = act.textures.get(act.frame_idx) {
                let eff_sz = self.effective_image_size().unwrap_or(tex.size_vec2());
                let draw_sz = eff_sz * self.zoom;
                let img_rect = Rect::from_center_size(canvas_rect.center() + self.pan, draw_sz);

                // GPU Mesh 直接旋转/翻转渲染（零 CPU 拷贝！）
                draw_transformed_texture(
                    ui.painter(),
                    tex.id(),
                    img_rect,
                    self.rotation_steps,
                    self.flip_h,
                    self.flip_v,
                );

                // 鸟瞰小地图（放大超过画布时自动显示在右下角，经典 2345 体验！）
                if img_rect.width() > canvas_rect.width() + 20.0
                    || img_rect.height() > canvas_rect.height() + 20.0
                {
                    draw_minimap(
                        ui,
                        tex.id(),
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
            }
        } else if let Some(err) = &self.last_error {
            ui.painter().text(
                canvas_rect.center(),
                Align2::CENTER_CENTER,
                format!("无法显示图片\n{}", err),
                FontId::proportional(16.0),
                Color32::from_rgb(240, 120, 120),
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
        ui.allocate_new_ui(
            egui::UiBuilder::new().max_rect(Rect::from_center_size(rect.center(), Vec2::new(420.0, 220.0))),
            |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(16.0);
                    ui.label(
                        RichText::new("FastView 极速看图")
                            .size(28.0)
                            .strong()
                            .color(Color32::from_rgb(235, 240, 250)),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("把任意图片或文件夹拖到这里，或点击打开")
                            .size(14.0)
                            .color(Color32::from_rgb(155, 162, 176)),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("支持 JPG / PNG / WebP(动图) / GIF / BMP / TIFF / SVG / ICO / QOI")
                            .size(12.0)
                            .color(Color32::from_rgb(115, 122, 136)),
                    );
                    ui.add_space(22.0);
                    let btn = egui::Button::new(
                        RichText::new("打开图片 (Ctrl+O)")
                            .size(15.0)
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(48, 120, 240))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(190.0, 40.0));
                    if ui.add(btn).clicked() {
                        open_clicked = true;
                    }
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new("滚轮缩放 · ←/→ 切图 · R 旋转 · F 全屏 · Del 回收站 · Esc 退出")
                            .size(11.5)
                            .color(Color32::from_rgb(105, 112, 126)),
                    );
                });
            },
        );
        if open_clicked {
            self.open_file_dialog(ctx);
        }
    }

    fn draw_overlays(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        let hud_visible = self.active.is_none()
            || self.show_info
            || self.show_thumbs
            || self.last_mouse_move.elapsed() < Duration::from_millis(2400);

        if hud_visible && self.active.is_some() {
            // 约 2.5s 后触发一次淡出重绘
            let rem = Duration::from_millis(2500)
                .saturating_sub(self.last_mouse_move.elapsed());
            if !rem.is_zero() && !self.show_info && !self.show_thumbs {
                ctx.request_repaint_after(rem);
            }
        }

        // 1. 顶部极细半透明信息栏
        if hud_visible && !self.list.is_empty() {
            let cur_name = self
                .list
                .current()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let meta_text = if let Some(act) = &self.active {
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

            egui::Area::new(egui::Id::new("fv_top_bar"))
                .fixed_pos(Pos2::new(canvas_rect.left(), canvas_rect.top()))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    let bar_rect = Rect::from_min_size(
                        canvas_rect.min,
                        Vec2::new(canvas_rect.width(), 34.0),
                    );
                    ui.painter().rect_filled(
                        bar_rect,
                        0.0,
                        Color32::from_rgba_unmultiplied(14, 16, 20, 195),
                    );
                    ui.allocate_new_ui(
                        egui::UiBuilder::new().max_rect(bar_rect.shrink2(Vec2::new(14.0, 0.0))),
                        |ui| {
                            ui.horizontal_centered(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{}/{}",
                                        self.list.index + 1,
                                        self.list.len()
                                    ))
                                    .size(12.5)
                                    .strong()
                                    .color(Color32::from_rgb(100, 175, 255)),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(&cur_name)
                                        .size(13.0)
                                        .color(Color32::from_rgb(235, 238, 245)),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(meta_text)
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
        if self.list.len() > 1 {
            let hover_pos = ctx.input(|i| i.pointer.hover_pos());
            let near_left = hover_pos
                .map(|p| p.x < canvas_rect.left() + 110.0)
                .unwrap_or(false);
            let near_right = hover_pos
                .map(|p| p.x > canvas_rect.right() - 110.0)
                .unwrap_or(false);

            if near_left {
                let mut go_prev = false;
                egui::Area::new(egui::Id::new("fv_nav_left"))
                    .fixed_pos(Pos2::new(canvas_rect.left() + 16.0, canvas_rect.center().y - 26.0))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        let btn = egui::Button::new(RichText::new("◀").size(22.0).color(Color32::WHITE))
                            .fill(Color32::from_rgba_unmultiplied(20, 22, 28, 175))
                            .corner_radius(CornerRadius::same(26))
                            .min_size(Vec2::new(46.0, 52.0));
                        if ui.add(btn).on_hover_text("上一张 (←)").clicked() {
                            go_prev = true;
                        }
                    });
                if go_prev {
                    self.step_image(ctx, -1);
                }
            }

            if near_right {
                let mut go_next = false;
                egui::Area::new(egui::Id::new("fv_nav_right"))
                    .fixed_pos(Pos2::new(canvas_rect.right() - 62.0, canvas_rect.center().y - 26.0))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        let btn = egui::Button::new(RichText::new("▶").size(22.0).color(Color32::WHITE))
                            .fill(Color32::from_rgba_unmultiplied(20, 22, 28, 175))
                            .corner_radius(CornerRadius::same(26))
                            .min_size(Vec2::new(46.0, 52.0));
                        if ui.add(btn).on_hover_text("下一张 (→)").clicked() {
                            go_next = true;
                        }
                    });
                if go_next {
                    self.step_image(ctx, 1);
                }
            }
        }

        // 3. 底部悬浮工具胶囊（自动淡出）
        if hud_visible && self.active.is_some() {
            let bottom_offset = if self.show_thumbs { 112.0 } else { 18.0 };
            let mut cmd_prev = false;
            let mut cmd_next = false;
            let mut cmd_open = false;
            let mut cmd_copy = false;
            let mut cmd_trash = false;
            let mut cmd_explorer = false;
            let mut cmd_fullscreen = false;

            egui::Area::new(egui::Id::new("fv_bottom_toolbar"))
                .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -bottom_offset))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(22, 24, 30, 225))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 28)))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if tb_btn(ui, "◀", "上一张 (←)").clicked() {
                                    cmd_prev = true;
                                }
                                if tb_btn(ui, "▶", "下一张 (→)").clicked() {
                                    cmd_next = true;
                                }
                                ui.separator();
                                if tb_btn(ui, "－", "缩小 (-)").clicked() {
                                    self.zoom_at(self.zoom / 1.25, canvas_rect.center(), canvas_rect);
                                }
                                let zoom_lbl = format!("{:.0}%", self.zoom * 100.0);
                                if tb_btn(ui, &zoom_lbl, "切换 1:1 / 适应窗口 (双击/1/0)").clicked() {
                                    self.toggle_100_or_fit(canvas_rect.center(), canvas_rect);
                                }
                                if tb_btn(ui, "＋", "放大 (+)").clicked() {
                                    self.zoom_at(self.zoom * 1.25, canvas_rect.center(), canvas_rect);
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
                                if tb_toggle(ui, "缩略图", self.show_thumbs, "底部缩略图栏 (T)").clicked() {
                                    self.show_thumbs = !self.show_thumbs;
                                }
                                if tb_toggle(ui, "信息", self.show_info, "图片与 EXIF 详情 (I)").clicked() {
                                    self.show_info = !self.show_info;
                                }
                                if tb_btn(ui, self.bg_mode.label(), "切换背景色/棋盘格 (B)").clicked() {
                                    self.bg_mode = self.bg_mode.next();
                                }
                                let wheel_lbl = match self.wheel_mode {
                                    WheelMode::Zoom => "滚轮:缩放",
                                    WheelMode::Navigate => "滚轮:切图",
                                };
                                if tb_btn(ui, wheel_lbl, "切换鼠标滚轮行为").clicked() {
                                    self.wheel_mode = match self.wheel_mode {
                                        WheelMode::Zoom => WheelMode::Navigate,
                                        WheelMode::Navigate => WheelMode::Zoom,
                                    };
                                    self.set_toast(match self.wheel_mode {
                                        WheelMode::Zoom => "滚轮模式: 缩放图片",
                                        WheelMode::Navigate => "滚轮模式: 切换图片 (Ctrl+滚轮缩放)",
                                    });
                                }
                                ui.separator();
                                if tb_btn(ui, "复制", "复制图像到剪贴板 (Ctrl+C)").clicked() {
                                    cmd_copy = true;
                                }
                                if tb_btn(ui, "定位", "在资源管理器中定位 (E)").clicked() {
                                    cmd_explorer = true;
                                }
                                if tb_btn(ui, "打开", "打开新图片 (Ctrl+O)").clicked() {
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
                self.step_image(ctx, -1);
            }
            if cmd_next {
                self.step_image(ctx, 1);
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

        // 4. 底部缩略图预览栏（T 键开关，懒加载不拖慢主图）
        if self.show_thumbs && !self.list.is_empty() {
            self.draw_thumbnail_strip(ctx, canvas_rect);
        }

        // 5. 右侧半透明 EXIF 与文件信息面板（I 键开关）
        if self.show_info {
            self.draw_info_panel(ctx, canvas_rect);
        }

        // 6. 中央上方极简 Toast 提示（1.4 秒自动消失）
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
                                    RichText::new(msg)
                                        .size(13.0)
                                        .color(Color32::from_rgba_unmultiplied(240, 244, 252, alpha)),
                                );
                            });
                    });
                ctx.request_repaint_after(Duration::from_millis(40));
            } else {
                self.toast = None;
            }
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
                        // 仅渲染当前图片附近 ±25 张（大目录数千张图也能保持 240fps 零卡顿！）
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

                                        // 懒上传缩略图纹理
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
                                            let draw_r = Rect::from_center_size(
                                                inner.center(),
                                                sz * s,
                                            );
                                            ui.painter().image(
                                                tex.id(),
                                                draw_r,
                                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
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
                                                Stroke::new(2.0_f32, Color32::from_rgb(95, 170, 255)),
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

    fn draw_info_panel(&self, ctx: &egui::Context, canvas_rect: Rect) {
        let Some(act) = &self.active else {
            return;
        };
        let m = &act.image.meta;
        let panel_w = 276.0;

        egui::Area::new(egui::Id::new("fv_info_panel"))
            .fixed_pos(Pos2::new(canvas_rect.right() - panel_w - 14.0, canvas_rect.top() + 46.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(18, 20, 26, 232))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 30)))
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
}

impl eframe::App for FastViewApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.cache.bind_context(ctx);

        // 1. 拉取后台异步解码完成的图片
        let completed = self.cache.poll();
        if !completed.is_empty() {
            if let Some(cur) = self.list.current().cloned() {
                let need_apply = self
                    .active
                    .as_ref()
                    .map(|a| a.path != cur)
                    .unwrap_or(true);
                if need_apply {
                    if let Some(entry) = self.cache.get(&cur) {
                        self.apply_cache_entry(ctx, &cur, entry);
                    }
                }
            }
        }

        // 2. 推进动图帧
        self.tick_animation(ctx);

        // 3. 渲染主画布（全窗口无多余边框）
        let mut canvas_rect = Rect::NOTHING;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                canvas_rect = self.draw_image_canvas(ui, ctx);
            });

        // 4. 快捷键 / 鼠标侧键 / 拖放打开
        self.handle_shortcuts_and_drops(ctx, canvas_rect);

        // 5. 悬浮 HUD、缩略图栏、EXIF 面板与 Toast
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
    // 四个角顺序：左上(TL), 右上(TR), 右下(BR), 左下(BL)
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
    // 顺时针旋转 k*90°：每个屏幕角取逆时针前一个 UV 角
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

/// 放大时右下角鸟瞰导航小地图（支持直接拖拽/点击快速跳转大图任意位置）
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

    // 计算当前视口在图片中的归一化矩形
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

    // 点击或拖动鸟瞰图直接瞬移到大图对应区域
    let resp = ui.interact(mini_rect, egui::Id::new("fv_minimap"), Sense::click_and_drag());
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
        egui::Button::new(RichText::new(label).size(12.5).color(Color32::from_rgb(232, 236, 244)))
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
