use crate::cad::{CadDocumentView, CadSpace};
use crate::exif_meta::format_bytes;
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, Mesh, PointerButton, Pos2, Rect,
    RichText, Sense, Shape, Stroke, Vec2,
};
use std::path::PathBuf;

/// 单帧渲染的最大文字数上限（防止缩到极小时绘制数万标签拖慢字体图集）
const MAX_VISIBLE_TEXTS_PER_FRAME: usize = 1500;

pub struct CadSession {
    pub doc_id: u64,
    pub path: PathBuf,
    pub siblings: Vec<PathBuf>,
    pub sibling_index: usize,
    pub view: Option<CadDocumentView>,
    pub active_space: usize,
    /// 世界坐标摄像机中心 [wx, wy]
    pub cam_center: [f64; 2],
    /// 每 1 个世界单位对应的屏幕像素数
    pub px_per_unit: f64,
    pub needs_fit: bool,
    pub show_layers: bool,
    pub layer_filter: String,
    pub measure_mode: bool,
    pub measure_start: Option<[f64; 2]>,
    pub measure_end: Option<[f64; 2]>,
    pub cursor_world: Option<[f64; 2]>,
    pub snap_point: Option<[f64; 2]>,
    pub thick_lines: bool,
    pub show_grid: bool,
}

impl CadSession {
    pub fn new(doc_id: u64, path: PathBuf, siblings: Vec<PathBuf>, sibling_index: usize) -> Self {
        Self {
            doc_id,
            path,
            siblings,
            sibling_index,
            view: None,
            active_space: 0,
            cam_center: [0.0, 0.0],
            px_per_unit: 1.0,
            needs_fit: true,
            show_layers: false,
            layer_filter: String::new(),
            measure_mode: false,
            measure_start: None,
            measure_end: None,
            cursor_world: None,
            snap_point: None,
            thick_lines: false,
            show_grid: true,
        }
    }

    pub fn current_space(&self) -> Option<&CadSpace> {
        let view = self.view.as_ref()?;
        view.spaces
            .get(self.active_space)
            .or_else(|| view.spaces.first())
    }

    pub fn clear_measure(&mut self) {
        self.measure_start = None;
        self.measure_end = None;
        self.snap_point = None;
    }

    pub fn fit_to_rect(&mut self, rect: Rect) {
        let Some(view) = &self.view else {
            return;
        };
        let Some(space) = view
            .spaces
            .get(self.active_space)
            .or_else(|| view.spaces.first())
        else {
            return;
        };
        let Some([min_x, min_y, max_x, max_y]) = space.visible_bounds(&view.layers) else {
            self.cam_center = [0.0, 0.0];
            self.px_per_unit = 1.0;
            self.needs_fit = false;
            return;
        };

        let w = (max_x - min_x).abs().max(1e-6);
        let h = (max_y - min_y).abs().max(1e-6);
        self.cam_center = [(min_x + max_x) * 0.5, (min_y + max_y) * 0.5];

        let avail_w = (rect.width() as f64 - 72.0).max(64.0);
        let avail_h = (rect.height() as f64 - 96.0).max(64.0);
        self.px_per_unit = (avail_w / w).min(avail_h / h).clamp(1e-9, 1e9);
        self.needs_fit = false;
    }

    pub fn zoom_at(&mut self, factor: f64, anchor: Pos2, rect: Rect) {
        let old_world = self.screen_to_world(anchor, rect);
        let new_scale = (self.px_per_unit * factor).clamp(1e-9, 1e9);
        self.px_per_unit = new_scale;
        let dx_px = (anchor.x - rect.center().x) as f64;
        let dy_px = (anchor.y - rect.center().y) as f64;
        self.cam_center[0] = old_world[0] - dx_px / new_scale;
        self.cam_center[1] = old_world[1] + dy_px / new_scale;
    }

    #[inline]
    pub fn world_to_screen(&self, wx: f64, wy: f64, rect: Rect) -> Pos2 {
        let cx = rect.center().x as f64;
        let cy = rect.center().y as f64;
        let sx = cx + (wx - self.cam_center[0]) * self.px_per_unit;
        let sy = cy - (wy - self.cam_center[1]) * self.px_per_unit;
        Pos2::new(sx as f32, sy as f32)
    }

    #[inline]
    pub fn screen_to_world(&self, p: Pos2, rect: Rect) -> [f64; 2] {
        let cx = rect.center().x as f64;
        let cy = rect.center().y as f64;
        let wx = self.cam_center[0] + (p.x as f64 - cx) / self.px_per_unit;
        let wy = self.cam_center[1] - (p.y as f64 - cy) / self.px_per_unit;
        [wx, wy]
    }
}

pub enum CadCanvasEvent {
    None,
    Toast(String),
    StepDrawing(isize),
    OpenDialog,
    ToggleBg,
    ToggleInfo,
    RevealExplorer,
    RequestDelete,
}

/// 渲染 2D 矢量 CAD 主画布（支持无限锐利缩放、视口裁剪、端点捕捉两点测距与中键/左键平移）
pub fn draw_cad_canvas(
    session: &mut CadSession,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    light_bg: bool,
    last_error: Option<&str>,
) -> (Rect, CadCanvasEvent) {
    let canvas_rect = ui.max_rect();
    let mut event = CadCanvasEvent::None;

    // 1. 绘制专业 CAD 背景（深黑 / 白纸打印预览）
    let bg_color = if light_bg {
        Color32::from_rgb(245, 247, 250)
    } else {
        Color32::from_rgb(16, 18, 22)
    };
    ui.painter().rect_filled(canvas_rect, 0.0, bg_color);

    let resp = ui.allocate_rect(canvas_rect, Sense::click_and_drag());

    if session.view.is_some() && session.needs_fit && canvas_rect.width() > 32.0 {
        session.fit_to_rect(canvas_rect);
    }

    // 2. 处理画布平移、缩放、双击全图与测距交互
    if session.view.is_some() {
        // 中键随时平移；非测距模式左键也可直接平移
        let pan_drag = resp.dragged_by(PointerButton::Middle)
            || (!session.measure_mode && resp.dragged_by(PointerButton::Primary));
        if pan_drag {
            let d = resp.drag_delta();
            session.cam_center[0] -= d.x as f64 / session.px_per_unit;
            session.cam_center[1] += d.y as f64 / session.px_per_unit;
        }

        // 双击左键 / 双击中键：快速适应全图 (Zoom Extents)
        if (!session.measure_mode && resp.double_clicked_by(PointerButton::Primary))
            || resp.double_clicked_by(PointerButton::Middle)
        {
            session.fit_to_rect(canvas_rect);
            event = CadCanvasEvent::Toast("适应全图 (Zoom Extents)".to_string());
        }

        // 鼠标滚轮以光标为中心无级矢量缩放
        if resp.hovered() {
            let (scroll_y, ctrl, pointer_pos) = ctx.input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.modifiers.ctrl,
                    i.pointer.hover_pos(),
                )
            });
            if scroll_y.abs() > 0.1 {
                if ctrl && session.siblings.len() > 1 {
                    if scroll_y < -4.0 {
                        event = CadCanvasEvent::StepDrawing(1);
                    } else if scroll_y > 4.0 {
                        event = CadCanvasEvent::StepDrawing(-1);
                    }
                } else {
                    let factor = (1.0026_f64).powf(scroll_y as f64).clamp(0.65, 1.55);
                    let anchor = pointer_pos.unwrap_or(canvas_rect.center());
                    session.zoom_at(factor, anchor, canvas_rect);
                }
            }
        }

        // 实时光标世界坐标 + 测距端点捕捉
        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
            if canvas_rect.contains(pos) {
                let w = session.screen_to_world(pos, canvas_rect);
                session.cursor_world = Some(w);
                if session.measure_mode {
                    let tol_world = 12.0 / session.px_per_unit;
                    session.snap_point = session.view.as_ref().and_then(|v| {
                        v.spaces
                            .get(session.active_space)
                            .or_else(|| v.spaces.first())
                            .and_then(|s| s.snap_nearest_vertex(&v.layers, w[0], w[1], tol_world))
                    });
                } else {
                    session.snap_point = None;
                }
            }
        }

        // 测距模式点击选点（自动优先吸附到捕捉顶点）
        if session.measure_mode {
            if resp.clicked_by(PointerButton::Primary) {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let pt = session
                        .snap_point
                        .unwrap_or_else(|| session.screen_to_world(pos, canvas_rect));
                    if session.measure_start.is_none() || session.measure_end.is_some() {
                        session.measure_start = Some(pt);
                        session.measure_end = None;
                    } else {
                        session.measure_end = Some(pt);
                        if let Some(p0) = session.measure_start {
                            let dx = pt[0] - p0[0];
                            let dy = pt[1] - p0[1];
                            let dist = (dx * dx + dy * dy).sqrt();
                            let unit = session
                                .view
                                .as_ref()
                                .map(|v| v.units_label)
                                .unwrap_or("");
                            let suffix = if unit.is_empty() {
                                String::new()
                            } else {
                                format!(" {}", unit)
                            };
                            event = CadCanvasEvent::Toast(format!(
                                "测量距离: {:.2}{} (ΔX {:.2}, ΔY {:.2})",
                                dist, suffix, dx, dy
                            ));
                        }
                    }
                }
            } else if resp.clicked_by(PointerButton::Secondary) {
                if session.measure_start.is_some() {
                    session.clear_measure();
                } else {
                    session.measure_mode = false;
                }
            }
        }
        // 右键菜单（非测距模式下显示 CAD 常用操作）
        if !session.measure_mode {
            resp.context_menu(|ui| {
                if ui.button("打开图片 / PDF / CAD... (Ctrl+O)").clicked() {
                    event = CadCanvasEvent::OpenDialog;
                    ui.close_menu();
                }
                if session.view.is_some() {
                    ui.separator();
                    if ui.button("适应全图 Zoom Extents (0 / 双击)").clicked() {
                        session.fit_to_rect(canvas_rect);
                        ui.close_menu();
                    }
                    if ui.button("图层管理 (L)").clicked() {
                        session.show_layers = !session.show_layers;
                        ui.close_menu();
                    }
                    if ui.button("两点测距 (M)").clicked() {
                        session.measure_mode = true;
                        session.clear_measure();
                        ui.close_menu();
                    }
                    if ui.button("切换黑底 / 白纸背景 (B)").clicked() {
                        event = CadCanvasEvent::ToggleBg;
                        ui.close_menu();
                    }
                    if ui.button("开关工程网格").clicked() {
                        session.show_grid = !session.show_grid;
                        ui.close_menu();
                    }
                    if ui.button("切换细线 / 粗线显示").clicked() {
                        session.thick_lines = !session.thick_lines;
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("CAD 图纸信息 (I)").clicked() {
                        event = CadCanvasEvent::ToggleInfo;
                        ui.close_menu();
                    }
                    if ui.button("在资源管理器中定位 (E)").clicked() {
                        event = CadCanvasEvent::RevealExplorer;
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui
                        .button(
                            RichText::new("移入回收站 (Del)")
                                .color(Color32::from_rgb(245, 110, 110)),
                        )
                        .clicked()
                    {
                        event = CadCanvasEvent::RequestDelete;
                        ui.close_menu();
                    }
                }
            });
        }
    }

    // 3. 渲染图纸矢量几何 / 加载态 / 错误态
    if let Some(view) = &session.view {
        if let Some(space) = view
            .spaces
            .get(session.active_space)
            .or_else(|| view.spaces.first())
        {
            let painter = ui.painter().with_clip_rect(canvas_rect);

            // 可选辅助工程网格与原点坐标系十字线
            if session.show_grid {
                draw_cad_grid(&painter, session, canvas_rect, light_bg);
            }

            // 计算当前可见世界坐标视口（用于 O(1) 视口裁剪）
            let tl = session.screen_to_world(canvas_rect.left_top(), canvas_rect);
            let br = session.screen_to_world(canvas_rect.right_bottom(), canvas_rect);
            let vis_min_x = tl[0].min(br[0]);
            let vis_max_x = tl[0].max(br[0]);
            let vis_min_y = tl[1].min(br[1]);
            let vis_max_y = tl[1].max(br[1]);

            let scale = session.px_per_unit;
            let stroke_w = if session.thick_lines { 1.75_f32 } else { 1.1_f32 };

            // 3A. 批量合批渲染实心三角面（SOLID 箭头 / 实心填充等，1 次 GPU Draw Call）
            if !space.triangles.is_empty() {
                let mut mesh = Mesh::default();
                for tri in &space.triangles {
                    if !view
                        .layers
                        .get(tri.layer_idx as usize)
                        .map(|l| l.visible)
                        .unwrap_or(true)
                    {
                        continue;
                    }
                    if tri.max_x < vis_min_x
                        || tri.min_x > vis_max_x
                        || tri.max_y < vis_min_y
                        || tri.min_y > vis_max_y
                    {
                        continue;
                    }
                    let col = tri.color.to_color32(light_bg);
                    let base = mesh.vertices.len() as u32;
                    for pt in &tri.pts {
                        let sp = session.world_to_screen(pt[0], pt[1], canvas_rect);
                        mesh.vertices.push(egui::epaint::Vertex {
                            pos: sp,
                            uv: Pos2::ZERO,
                            color: col,
                        });
                    }
                    mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
                }
                if !mesh.indices.is_empty() {
                    painter.add(Shape::mesh(mesh));
                }
            }

            // 3B. 渲染全部矢量线段/圆弧/多段线/样条/填充线（视口裁剪 + 亚像素 LOD 剔除）
            let mut screen_pts: Vec<Pos2> = Vec::with_capacity(64);
            for poly in &space.polylines {
                if !view
                    .layers
                    .get(poly.layer_idx as usize)
                    .map(|l| l.visible)
                    .unwrap_or(true)
                {
                    continue;
                }
                if poly.max_x < vis_min_x
                    || poly.min_x > vis_max_x
                    || poly.max_y < vis_min_y
                    || poly.min_y > vis_max_y
                {
                    continue;
                }
                let span_px = ((poly.max_x - poly.min_x).max(poly.max_y - poly.min_y)) * scale;
                if span_px < 0.45 {
                    continue;
                }

                let col = poly.color.to_color32(light_bg);
                let stroke = Stroke::new(stroke_w, col);

                if poly.points.len() == 2 && !poly.closed {
                    let p0 = session.world_to_screen(poly.points[0][0], poly.points[0][1], canvas_rect);
                    let p1 = session.world_to_screen(poly.points[1][0], poly.points[1][1], canvas_rect);
                    painter.line_segment([p0, p1], stroke);
                } else {
                    screen_pts.clear();
                    for pt in &poly.points {
                        screen_pts.push(session.world_to_screen(pt[0], pt[1], canvas_rect));
                    }
                    if poly.closed {
                        painter.add(Shape::closed_line(screen_pts.clone(), stroke));
                    } else {
                        painter.add(Shape::line(screen_pts.clone(), stroke));
                    }
                }
            }

            // 3C. 渲染点实体
            for pt in &space.points {
                if !view
                    .layers
                    .get(pt.layer_idx as usize)
                    .map(|l| l.visible)
                    .unwrap_or(true)
                {
                    continue;
                }
                if pt.pos[0] < vis_min_x
                    || pt.pos[0] > vis_max_x
                    || pt.pos[1] < vis_min_y
                    || pt.pos[1] > vis_max_y
                {
                    continue;
                }
                let sp = session.world_to_screen(pt.pos[0], pt.pos[1], canvas_rect);
                let col = pt.color.to_color32(light_bg);
                let s = Stroke::new(1.0_f32, col);
                painter.line_segment([sp - Vec2::new(3.0, 0.0), sp + Vec2::new(3.0, 0.0)], s);
                painter.line_segment([sp - Vec2::new(0.0, 3.0), sp + Vec2::new(0.0, 3.0)], s);
            }

            // 3D. 渲染矢量文字标注（支持精确旋转角 + 亚像素自动剔除）
            let mut drawn_texts = 0usize;
            for tx in &space.texts {
                if drawn_texts >= MAX_VISIBLE_TEXTS_PER_FRAME {
                    break;
                }
                if !view
                    .layers
                    .get(tx.layer_idx as usize)
                    .map(|l| l.visible)
                    .unwrap_or(true)
                {
                    continue;
                }
                let font_px = (tx.height * scale) as f32;
                if font_px < 4.0 || font_px > 360.0 {
                    continue;
                }
                // 放宽一点文字包围盒余量避免宽字符串在边缘提前裁掉
                let margin = tx.height * 20.0;
                if tx.pos[0] < vis_min_x - margin
                    || tx.pos[0] > vis_max_x + margin
                    || tx.pos[1] < vis_min_y - margin
                    || tx.pos[1] > vis_max_y + margin
                {
                    continue;
                }

                let sp = session.world_to_screen(tx.pos[0], tx.pos[1], canvas_rect);
                let col = tx.color.to_color32(light_bg);
                let galley = painter.layout_no_wrap(
                    tx.text.clone(),
                    FontId::proportional(font_px.clamp(6.0, 180.0)),
                    col,
                );
                let gsz = galley.size();
                let ox = match tx.h_align {
                    1 => -gsz.x * 0.5,
                    2 => -gsz.x,
                    _ => 0.0,
                };
                let oy = match tx.v_align {
                    0 => 0.0,
                    1 => -gsz.y * 0.5,
                    _ => -gsz.y,
                };
                let angle = -tx.rotation as f32;
                let (sa, ca) = angle.sin_cos();
                let rx = ox * ca - oy * sa;
                let ry = ox * sa + oy * ca;
                let mut shape = egui::epaint::TextShape::new(
                    Pos2::new(sp.x + rx, sp.y + ry),
                    galley,
                    col,
                );
                shape.angle = angle;
                painter.add(Shape::Text(shape));
                drawn_texts += 1;
            }

            // 3E. 渲染两点测距辅助线、端点捕捉框与实时读数标签
            if session.measure_mode {
                draw_measure_overlay(&painter, session, canvas_rect, view.units_label);
            }
        }
    } else if let Some(err) = last_error {
        ui.painter().text(
            canvas_rect.center(),
            Align2::CENTER_CENTER,
            format!("无法打开 CAD 图纸\n{}", err),
            FontId::proportional(16.0),
            Color32::from_rgb(240, 120, 120),
        );
    } else {
        ui.painter().text(
            canvas_rect.center(),
            Align2::CENTER_CENTER,
            "正在解析 CAD 图纸与矢量几何...",
            FontId::proportional(16.0),
            Color32::from_rgb(170, 175, 185),
        );
    }

    (canvas_rect, event)
}

fn draw_cad_grid(
    painter: &egui::Painter,
    session: &CadSession,
    rect: Rect,
    light_bg: bool,
) {
    let target_px = 80.0_f64;
    let raw_step = target_px / session.px_per_unit;
    if !raw_step.is_finite() || raw_step <= 0.0 {
        return;
    }
    let exp = raw_step.log10().floor();
    let pow10 = 10.0_f64.powf(exp);
    let frac = raw_step / pow10;
    let step = if frac < 1.5 {
        pow10
    } else if frac < 3.5 {
        2.0 * pow10
    } else if frac < 7.5 {
        5.0 * pow10
    } else {
        10.0 * pow10
    };

    let tl = session.screen_to_world(rect.left_top(), rect);
    let br = session.screen_to_world(rect.right_bottom(), rect);
    let min_x = tl[0].min(br[0]);
    let max_x = tl[0].max(br[0]);
    let min_y = tl[1].min(br[1]);
    let max_y = tl[1].max(br[1]);

    let grid_col = if light_bg {
        Color32::from_rgba_unmultiplied(150, 160, 178, 45)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 14)
    };
    let stroke = Stroke::new(1.0_f32, grid_col);

    let x0 = (min_x / step).floor() * step;
    let mut x = x0;
    let mut count = 0;
    while x <= max_x && count < 120 {
        let sx = session.world_to_screen(x, 0.0, rect).x;
        painter.line_segment([Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())], stroke);
        x += step;
        count += 1;
    }

    let y0 = (min_y / step).floor() * step;
    let mut y = y0;
    count = 0;
    while y <= max_y && count < 120 {
        let sy = session.world_to_screen(0.0, y, rect).y;
        painter.line_segment([Pos2::new(rect.left(), sy), Pos2::new(rect.right(), sy)], stroke);
        y += step;
        count += 1;
    }

    // 原点坐标轴参考线 (X 红 / Y 绿)
    let origin = session.world_to_screen(0.0, 0.0, rect);
    if origin.y >= rect.top() && origin.y <= rect.bottom() {
        painter.line_segment(
            [Pos2::new(rect.left(), origin.y), Pos2::new(rect.right(), origin.y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(220, 72, 72, 90)),
        );
    }
    if origin.x >= rect.left() && origin.x <= rect.right() {
        painter.line_segment(
            [Pos2::new(origin.x, rect.top()), Pos2::new(origin.x, rect.bottom())],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(64, 200, 110, 90)),
        );
    }
}

fn draw_measure_overlay(
    painter: &egui::Painter,
    session: &CadSession,
    rect: Rect,
    unit: &str,
) {
    // 绘制绿色顶点捕捉方框
    if let Some(snap) = session.snap_point {
        let sp = session.world_to_screen(snap[0], snap[1], rect);
        let box_r = Rect::from_center_size(sp, Vec2::splat(10.0));
        painter.rect_stroke(
            box_r,
            1.0,
            Stroke::new(2.0_f32, Color32::from_rgb(60, 235, 130)),
            egui::StrokeKind::Outside,
        );
    }

    let Some(p0) = session.measure_start else {
        return;
    };
    let p1_opt = session
        .measure_end
        .or(session.snap_point)
        .or(session.cursor_world);
    let Some(p1) = p1_opt else {
        return;
    };

    let s0 = session.world_to_screen(p0[0], p0[1], rect);
    let s1 = session.world_to_screen(p1[0], p1[1], rect);
    let corner = session.world_to_screen(p1[0], p0[1], rect);

    // 正交 ΔX / ΔY 辅助参考线
    let guide_stroke = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(80, 195, 255, 120));
    painter.line_segment([s0, corner], guide_stroke);
    painter.line_segment([corner, s1], guide_stroke);

    // 主测距线与端点圆点
    let main_col = Color32::from_rgb(56, 215, 255);
    painter.line_segment([s0, s1], Stroke::new(2.0_f32, main_col));
    painter.circle_filled(s0, 4.0, main_col);
    painter.circle_filled(s1, 4.0, main_col);

    // 实时距离、ΔX、ΔY 与倾角读数标签
    let dx = p1[0] - p0[0];
    let dy = p1[1] - p0[1];
    let dist = (dx * dx + dy * dy).sqrt();
    let angle_deg = dy.atan2(dx).to_degrees();
    let unit_suffix = if unit.is_empty() {
        String::new()
    } else {
        format!(" {}", unit)
    };
    let label = format!(
        "L = {:.2}{}   ΔX {:.2}   ΔY {:.2}   ∠ {:.1}°",
        dist, unit_suffix, dx, dy, angle_deg
    );

    let mid = Pos2::new((s0.x + s1.x) * 0.5, (s0.y + s1.y) * 0.5 - 18.0);
    let galley = painter.layout_no_wrap(label, FontId::proportional(12.5), Color32::WHITE);
    let pad = Vec2::new(8.0, 4.0);
    let pill = Rect::from_center_size(mid, galley.size() + pad * 2.0);
    painter.rect_filled(
        pill,
        6.0,
        Color32::from_rgba_unmultiplied(12, 22, 34, 232),
    );
    painter.rect_stroke(
        pill,
        6.0,
        Stroke::new(1.2_f32, main_col),
        egui::StrokeKind::Inside,
    );
    painter.galley(pill.min + pad, galley, Color32::WHITE);
}

/// 左侧悬浮 CAD 图层管理抽屉（支持搜索、全选/全隐/重置与实时零延迟开关）
pub fn draw_cad_layer_panel(
    session: &mut CadSession,
    ctx: &egui::Context,
    canvas_rect: Rect,
    light_bg: bool,
) {
    if !session.show_layers {
        return;
    }
    let Some(view) = &mut session.view else {
        return;
    };

    let panel_w = 274.0_f32;
    let panel_h = (canvas_rect.height() - 120.0).clamp(200.0, 560.0);

    egui::Area::new(egui::Id::new("fv_cad_layers"))
        .fixed_pos(Pos2::new(canvas_rect.left() + 14.0, canvas_rect.top() + 46.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(18, 20, 26, 236))
                .stroke(Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 32),
                ))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(panel_w - 24.0);
                    let vis_cnt = view.layers.iter().filter(|l| l.visible).count();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("图层管理 ({}/{})", vis_cnt, view.layers.len()))
                                .size(14.0)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("✕").clicked() {
                                session.show_layers = false;
                            }
                        });
                    });

                    ui.add_space(6.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut session.layer_filter)
                            .hint_text("搜索图层名称...")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.small_button("全显").clicked() {
                            for l in &mut view.layers {
                                l.visible = true;
                            }
                        }
                        if ui.small_button("全隐").clicked() {
                            for l in &mut view.layers {
                                l.visible = false;
                            }
                        }
                        if ui.small_button("恢复默认").clicked() {
                            for l in &mut view.layers {
                                l.visible = l.default_visible;
                            }
                        }
                    });
                    ui.separator();

                    let needle = session.layer_filter.trim().to_lowercase();
                    egui::ScrollArea::vertical()
                        .max_height((panel_h - 115.0).max(120.0))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for layer in &mut view.layers {
                                if !needle.is_empty()
                                    && !layer.name.to_lowercase().contains(&needle)
                                {
                                    continue;
                                }
                                ui.horizontal(|ui| {
                                    ui.checkbox(&mut layer.visible, "");
                                    let (dot_r, _) =
                                        ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                                    ui.painter().rect_filled(
                                        dot_r,
                                        2.5,
                                        layer.color.to_color32(light_bg),
                                    );
                                    let name_col = if layer.visible {
                                        Color32::from_rgb(232, 236, 245)
                                    } else {
                                        Color32::from_rgb(125, 132, 146)
                                    };
                                    ui.label(RichText::new(&layer.name).size(12.5).color(name_col));
                                    if layer.frozen {
                                        ui.label(
                                            RichText::new("冻")
                                                .size(10.0)
                                                .color(Color32::from_rgb(120, 190, 255)),
                                        );
                                    }
                                    if layer.locked {
                                        ui.label(
                                            RichText::new("锁")
                                                .size(10.0)
                                                .color(Color32::from_rgb(235, 185, 95)),
                                        );
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if layer.entity_count > 0 {
                                            ui.label(
                                                RichText::new(format!("{}", layer.entity_count))
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(125, 134, 150)),
                                            );
                                        }
                                    });
                                });
                            }
                        });
                });
        });
}

/// 底部左下角实时 CAD 坐标栏 + 模型/布局切换标签
pub fn draw_cad_hud_extras(session: &mut CadSession, ctx: &egui::Context, canvas_rect: Rect) {
    let Some(view) = &session.view else {
        return;
    };

    // 1. 左下角实时光标坐标胶囊
    if let Some(pt) = session.snap_point.or(session.cursor_world) {
        let unit = if view.units_label.is_empty() {
            String::new()
        } else {
            format!(" {}", view.units_label)
        };
        let snap_tag = if session.snap_point.is_some() {
            "  [端点捕捉]"
        } else if session.measure_mode {
            "  [测距中 · 右键清空]"
        } else {
            ""
        };
        egui::Area::new(egui::Id::new("fv_cad_coords"))
            .fixed_pos(Pos2::new(
                canvas_rect.left() + 14.0,
                canvas_rect.bottom() - 38.0,
            ))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(16, 18, 24, 215))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                    ))
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "X: {:.2}   Y: {:.2}{}",
                                    pt[0], pt[1], unit
                                ))
                                .size(11.5)
                                .monospace()
                                .color(Color32::from_rgb(200, 215, 235)),
                            );
                            if !snap_tag.is_empty() {
                                ui.label(
                                    RichText::new(snap_tag)
                                        .size(11.5)
                                        .color(Color32::from_rgb(70, 230, 140)),
                                );
                            }
                        });
                    });
            });
    }

    // 2. 多布局空间切换胶囊（当图纸包含 Paper Space Layout 时自动显示在左上/顶部栏下方）
    if view.spaces.len() > 1 {
        let mut switch_to: Option<usize> = None;
        let left_x = if session.show_layers { 298.0 } else { 14.0 };
        egui::Area::new(egui::Id::new("fv_cad_spaces"))
            .fixed_pos(Pos2::new(canvas_rect.left() + left_x, canvas_rect.top() + 44.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(18, 20, 26, 220))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 26),
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(6, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            for (idx, sp) in view.spaces.iter().enumerate() {
                                let active = idx == session.active_space;
                                let fill = if active {
                                    Color32::from_rgb(48, 118, 235)
                                } else {
                                    Color32::TRANSPARENT
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(&sp.name)
                                                .size(12.0)
                                                .color(Color32::WHITE),
                                        )
                                        .fill(fill)
                                        .corner_radius(CornerRadius::same(5)),
                                    )
                                    .clicked()
                                {
                                    switch_to = Some(idx);
                                }
                            }
                        });
                    });
            });

        if let Some(idx) = switch_to {
            if idx != session.active_space {
                session.active_space = idx;
                session.clear_measure();
                session.fit_to_rect(canvas_rect);
            }
        }
    }
}

/// 右侧半透明 CAD 图纸详情面板（I 键开关）
pub fn draw_cad_info_panel(session: &CadSession, ctx: &egui::Context, canvas_rect: Rect) {
    let Some(view) = &session.view else {
        return;
    };
    let panel_w = 286.0_f32;

    egui::Area::new(egui::Id::new("fv_cad_info_panel"))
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
                        RichText::new("CAD 图纸信息")
                            .size(14.5)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.separator();

                    cad_info_row(
                        ui,
                        "文件名",
                        view.path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("-"),
                    );
                    cad_info_row(ui, "格式版本", &view.format_label);
                    cad_info_row(ui, "文件大小", &format_bytes(view.file_size));
                    cad_info_row(ui, "解析耗时", &format!("{} ms", view.load_ms));
                    cad_info_row(
                        ui,
                        "图纸单位",
                        if view.units_label.is_empty() {
                            "无单位 (Unitless)"
                        } else {
                            view.units_label
                        },
                    );
                    let vis_layers = view.layers.iter().filter(|l| l.visible).count();
                    cad_info_row(
                        ui,
                        "图层数",
                        &format!("{} 可见 / {} 总计", vis_layers, view.layers.len()),
                    );

                    if let Some(sp) = session.current_space() {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!("当前空间: {}", sp.name))
                                .size(12.5)
                                .strong()
                                .color(Color32::from_rgb(100, 210, 235)),
                        );
                        cad_info_row(ui, "顶级实体", &format!("{}", sp.entity_count));
                        cad_info_row(ui, "矢量线段", &format!("{}", sp.polylines.len()));
                        if !sp.triangles.is_empty() {
                            cad_info_row(ui, "填充面片", &format!("{}", sp.triangles.len()));
                        }
                        if !sp.texts.is_empty() {
                            cad_info_row(ui, "文字标注", &format!("{}", sp.texts.len()));
                        }
                        if let Some([x0, y0, x1, y1]) = sp.bounds {
                            let u = if view.units_label.is_empty() {
                                ""
                            } else {
                                view.units_label
                            };
                            cad_info_row(
                                ui,
                                "图纸范围",
                                &format!("{:.1} × {:.1} {}", (x1 - x0).abs(), (y1 - y0).abs(), u),
                            );
                        }
                    }

                    if view.recovered_warnings > 0 || view.truncated {
                        ui.add_space(6.0);
                        ui.separator();
                        if view.recovered_warnings > 0 {
                            cad_info_row(
                                ui,
                                "容错恢复",
                                &format!("跳过 {} 条非标准/代理记录", view.recovered_warnings),
                            );
                        }
                        if view.truncated {
                            cad_info_row(ui, "内存保护", "超大图纸已按上限截断部分图元");
                        }
                    }
                });
        });
}

fn cad_info_row(ui: &mut egui::Ui, key: &str, val: &str) {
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
