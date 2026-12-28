use crate::exif_meta::format_bytes;
use crate::video::{format_duration, VideoEngine};
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, Rect, RichText, Sense, Stroke,
    Vec2,
};

pub enum VideoOverlayEvent {
    None,
    StepVideo(isize),
    ToggleFullscreen,
    ToggleInfo,
    CopyFrame,
    OpenDialog,
    RevealExplorer,
    RequestDelete,
    RotateCw,
    RotateCcw,
    ResetView,
    ReloadGrowing,
    PickReferenceMp4,
    Toast(String),
}

/// 底部悬浮视频播放控制胶囊（自动淡出；暂停或悬停时保持常显）
pub fn draw_video_toolbar(
    video: &mut VideoEngine,
    ctx: &egui::Context,
    canvas_rect: Rect,
    show_info: bool,
    zoom: f32,
) -> VideoOverlayEvent {
    let mut ev = VideoOverlayEvent::None;
    let bar_w = (canvas_rect.width() - 48.0).clamp(520.0, 980.0);
    let multi = video.siblings.len() > 1;

    egui::Area::new(egui::Id::new("fv_video_toolbar"))
        .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -18.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(18, 20, 26, 232))
                .stroke(Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 30),
                ))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.set_width(bar_w - 28.0);

                    // Row 1: 可拖拽/点击精确跳转的时间进度条（支持未知时长的未完成视频按百分比拖动）
                    let dur = video.duration.max(0.0);
                    let has_dur = dur > 0.01;
                    let pos = if has_dur {
                        video.time_pos.clamp(0.0, dur)
                    } else {
                        video.time_pos.max(0.0)
                    };
                    let frac = if has_dur {
                        (pos / dur).clamp(0.0, 1.0) as f32
                    } else {
                        (video.percent_pos / 100.0).clamp(0.0, 1.0) as f32
                    };

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format_duration(pos))
                                .size(11.5)
                                .monospace()
                                .color(Color32::from_rgb(215, 224, 240)),
                        );

                        let right_lbl = if has_dur {
                            format_duration(dur)
                        } else {
                            "未知时长".to_string()
                        };
                        let right_w = if has_dur { 56.0 } else { 66.0 };
                        let slider_w = (ui.available_width() - right_w).max(120.0);
                        let (track_rect, resp) = ui.allocate_exact_size(
                            Vec2::new(slider_w, 18.0),
                            Sense::click_and_drag(),
                        );

                        let bar_y = track_rect.center().y;
                        let bar_h = if resp.hovered() || resp.dragged() {
                            6.0
                        } else {
                            4.0
                        };
                        let bg_r = Rect::from_min_max(
                            Pos2::new(track_rect.left(), bar_y - bar_h * 0.5),
                            Pos2::new(track_rect.right(), bar_y + bar_h * 0.5),
                        );
                        ui.painter()
                            .rect_filled(bg_r, 3.0, Color32::from_rgba_unmultiplied(255, 255, 255, 42));

                        let fill_x = bg_r.left() + bg_r.width() * frac;
                        let fill_r = Rect::from_min_max(bg_r.min, Pos2::new(fill_x, bg_r.max.y));
                        let bar_color = if video.play_mode.is_rescued_or_tolerant() {
                            Color32::from_rgb(245, 166, 35)
                        } else {
                            Color32::from_rgb(56, 152, 255)
                        };
                        ui.painter().rect_filled(fill_r, 3.0, bar_color);

                        // 进度圆点手柄
                        let knob_r = if resp.hovered() || resp.dragged() {
                            6.5
                        } else {
                            4.5
                        };
                        ui.painter().circle_filled(
                            Pos2::new(fill_x, bar_y),
                            knob_r,
                            Color32::WHITE,
                        );

                        // 悬停时间/百分比预览气泡 + 点击/拖拽即时跳转
                        if resp.hovered() {
                            if let Some(hp) = resp.hover_pos() {
                                let hf = ((hp.x - bg_r.left()) / bg_r.width()).clamp(0.0, 1.0) as f64;
                                let preview_t = if has_dur {
                                    format_duration(hf * dur)
                                } else {
                                    format!("{:.0}%", hf * 100.0)
                                };
                                let tip_pos = Pos2::new(hp.x, bg_r.top() - 16.0);
                                ui.painter().text(
                                    tip_pos,
                                    Align2::CENTER_CENTER,
                                    preview_t,
                                    FontId::monospace(11.0),
                                    Color32::from_rgb(235, 242, 255),
                                );
                            }
                        }
                        if resp.clicked() || resp.dragged() {
                            if let Some(p) = resp.interact_pointer_pos() {
                                let nf = ((p.x - bg_r.left()) / bg_r.width()).clamp(0.0, 1.0) as f64;
                                if has_dur {
                                    video.seek_absolute(nf * dur);
                                } else {
                                    video.seek_percent(nf * 100.0);
                                }
                            }
                        }

                        ui.label(
                            RichText::new(right_lbl)
                                .size(11.5)
                                .monospace()
                                .color(Color32::from_rgb(155, 164, 180)),
                        );
                    });

                    ui.add_space(4.0);

                    // Row 2: 播放控制、音量、倍速、循环、音轨/字幕、旋转、截帧、全屏
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        if multi {
                            if v_btn(ui, "⏮", "上一个视频 (PgUp / 侧键)").clicked() {
                                ev = VideoOverlayEvent::StepVideo(-1);
                            }
                        }
                        let play_lbl = if video.paused || video.eof_reached {
                            "▶ 播放"
                        } else {
                            "⏸ 暂停"
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(play_lbl).size(12.5).color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(48, 120, 240))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .on_hover_text("播放 / 暂停 (Space)")
                            .clicked()
                        {
                            video.toggle_pause();
                        }
                        if multi {
                            if v_btn(ui, "⏭", "下一个视频 (PgDn / 侧键)").clicked() {
                                ev = VideoOverlayEvent::StepVideo(1);
                            }
                        }
                        if v_btn(ui, "−5s", "快退 5 秒 (←)").clicked() {
                            video.seek_relative(-5.0);
                        }
                        if v_btn(ui, "+5s", "快进 5 秒 (→)").clicked() {
                            video.seek_relative(5.0);
                        }

                        ui.separator();

                        // 静音开关 + 音量滑块
                        let vol_icon = if video.muted || video.volume <= 0.1 {
                            "🔇"
                        } else if video.volume < 50.0 {
                            "🔉"
                        } else {
                            "🔊"
                        };
                        if v_btn(ui, vol_icon, "静音切换 (M)").clicked() {
                            video.set_muted(!video.muted);
                        }
                        let mut vol_f32 = if video.muted { 0.0 } else { video.volume as f32 };
                        ui.spacing_mut().slider_width = 64.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut vol_f32, 0.0..=150.0)
                                    .show_value(false),
                            )
                            .on_hover_text(format!("音量 {:.0}% (↑/↓ 或滚轮调节)", video.volume))
                            .changed()
                        {
                            video.set_volume(vol_f32 as f64);
                        }

                        ui.separator();

                        // 倍速循环胶囊
                        let speed_lbl = format!("{:.2}x", video.speed)
                            .trim_end_matches('0')
                            .trim_end_matches('.')
                            .to_string()
                            + "x";
                        let speed_lbl = speed_lbl.replace("xx", "x");
                        if v_btn(ui, &speed_lbl, "切换播放倍速 ([ / ] 调速，\\ 恢复 1x)").clicked()
                        {
                            let presets = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
                            let next = presets
                                .iter()
                                .copied()
                                .find(|&s| s > video.speed + 0.05)
                                .unwrap_or(0.5);
                            video.set_speed(next);
                            ev = VideoOverlayEvent::Toast(format!("播放速度: {:.2}x", next));
                        }

                        if v_toggle(ui, "循环", video.loop_file, "单视频循环播放").clicked() {
                            video.toggle_loop();
                            ev = VideoOverlayEvent::Toast(if video.loop_file {
                                "单视频循环: 开启".to_string()
                            } else {
                                "单视频循环: 关闭".to_string()
                            });
                        }

                        if v_toggle(
                            ui,
                            video.deband_mode.short_btn_label(),
                            video.deband_mode.is_on(),
                            "暗场去色块 / 去色带 (D：关 / 轻度 / 标准 / 强力，暂停时也可实时对比)",
                        )
                        .clicked()
                        {
                            let msg = video.cycle_deband_mode();
                            ev = VideoOverlayEvent::Toast(msg);
                        }

                        if !video.meta.sub_tracks.is_empty() {
                            let sub_active = video.meta.current_sid > 0;
                            if v_toggle(ui, "字幕", sub_active, "切换/开关字幕轨 (S)").clicked() {
                                let msg = video.cycle_sub_track();
                                ev = VideoOverlayEvent::Toast(msg);
                            }
                        }
                        if video.meta.audio_tracks.len() > 1 {
                            if v_btn(ui, "音轨", "切换音轨 (A)").clicked() {
                                let msg = video.cycle_audio_track();
                                ev = VideoOverlayEvent::Toast(msg);
                            }
                        }
                        if video.is_partial_file || video.play_mode.is_rescued_or_tolerant() {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("⟳ 续载")
                                            .size(11.5)
                                            .color(Color32::from_rgb(255, 210, 115)),
                                    )
                                    .fill(Color32::from_rgba_unmultiplied(217, 130, 24, 42))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .on_hover_text("重新加载持续增长中的下载文件并保持当前播放进度 (F5)")
                                .clicked()
                            {
                                ev = VideoOverlayEvent::ReloadGrowing;
                            }
                        }
                        if video.needs_reference_mp4 {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("参考修复")
                                            .size(11.5)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(48, 120, 240))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .on_hover_text("选择同源完整 MP4 参考视频重建索引预览")
                                .clicked()
                            {
                                ev = VideoOverlayEvent::PickReferenceMp4;
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("删除")
                                            .size(12.0)
                                            .color(Color32::from_rgb(248, 120, 120)),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .on_hover_text("安全移入回收站 (Del)")
                                .clicked()
                            {
                                ev = VideoOverlayEvent::RequestDelete;
                            }
                            if v_btn(ui, "全屏", "全屏切换 (F / F11 / 双击)").clicked() {
                                ev = VideoOverlayEvent::ToggleFullscreen;
                            }
                            if v_btn(ui, "打开", "打开新文件 (Ctrl+O)").clicked() {
                                ev = VideoOverlayEvent::OpenDialog;
                            }
                            if v_btn(ui, "定位", "在资源管理器中定位 (E)").clicked() {
                                ev = VideoOverlayEvent::RevealExplorer;
                            }
                            if v_toggle(ui, "信息", show_info, "视频编码与流详情 (I)").clicked() {
                                ev = VideoOverlayEvent::ToggleInfo;
                            }
                            if v_btn(ui, "截帧", "复制当前高清帧到剪贴板 (Ctrl+C)").clicked() {
                                ev = VideoOverlayEvent::CopyFrame;
                            }
                            if v_btn(ui, "↻", "顺时针旋转 90° (R)").clicked() {
                                ev = VideoOverlayEvent::RotateCw;
                            }
                            if v_btn(ui, "↺", "逆时针旋转 90° (L)").clicked() {
                                ev = VideoOverlayEvent::RotateCcw;
                            }
                            if (zoom - 1.0).abs() > 0.02 {
                                if v_btn(ui, "复位", "恢复适应窗口 (0)").clicked() {
                                    ev = VideoOverlayEvent::ResetView;
                                }
                            }
                        });
                    });
                });
        });

    ev
}

/// 右侧半透明视频编码与媒体流信息面板（I 键开关）
pub fn draw_video_info_panel(video: &VideoEngine, ctx: &egui::Context, canvas_rect: Rect) {
    let m = &video.meta;
    let panel_w = 290.0_f32;

    egui::Area::new(egui::Id::new("fv_video_info_panel"))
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
                        RichText::new("视频与解码信息")
                            .size(14.5)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.separator();

                    v_info_row(
                        ui,
                        "文件名",
                        video
                            .path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("-"),
                    );
                    if !m.file_format.is_empty() {
                        v_info_row(ui, "封装格式", &m.file_format);
                    }
                    if m.width > 0 && m.height > 0 {
                        v_info_row(ui, "显示分辨率", &format!("{} × {}", m.width, m.height));
                    }
                    if m.fps > 0.1 {
                        v_info_row(ui, "帧率", &format!("{:.2} fps", m.fps));
                    }
                    if video.duration > 0.0 {
                        v_info_row(ui, "时长", &format_duration(video.duration));
                    }
                    v_info_row(ui, "文件大小", &format_bytes(m.file_size));

                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("libmpv 解码管线")
                            .size(12.5)
                            .strong()
                            .color(Color32::from_rgb(130, 175, 255)),
                    );
                    if !m.video_codec.is_empty() {
                        v_info_row(ui, "视频编码", &m.video_codec);
                    }
                    if !m.audio_codec.is_empty() {
                        v_info_row(ui, "音频编码", &m.audio_codec);
                    }
                    v_info_row(ui, "硬件加速", &m.hwdec_current);
                    v_info_row(ui, "渲染后端", m.render_backend);
                    v_info_row(
                        ui,
                        "暗场去色块",
                        &format!("{} (D 键切换)", video.deband_mode.label()),
                    );
                    v_info_row(ui, "播放策略", &video.play_mode.summary());
                    if video.probe_report.has_download_suffix {
                        v_info_row(ui, "下载状态", "未完成临时文件（支持 F5 续载）");
                    }
                    if let Some(kind) = video.probe_report.container {
                        v_info_row(ui, "魔数识别", kind.label());
                    }
                    if !m.audio_tracks.is_empty() {
                        v_info_row(ui, "音轨数量", &format!("{} 条", m.audio_tracks.len()));
                    }
                    if !m.sub_tracks.is_empty() {
                        v_info_row(ui, "字幕轨", &format!("{} 条", m.sub_tracks.len()));
                    }
                });
        });
}

fn v_btn(ui: &mut egui::Ui, label: &str, tip: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .size(12.0)
                .color(Color32::from_rgb(232, 236, 244)),
        )
        .fill(Color32::TRANSPARENT)
        .corner_radius(CornerRadius::same(6)),
    )
    .on_hover_text(tip)
}

fn v_toggle(ui: &mut egui::Ui, label: &str, active: bool, tip: &str) -> egui::Response {
    let fill = if active {
        Color32::from_rgb(48, 118, 235)
    } else {
        Color32::TRANSPARENT
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(Color32::WHITE))
            .fill(fill)
            .corner_radius(CornerRadius::same(6)),
    )
    .on_hover_text(tip)
}

fn v_info_row(ui: &mut egui::Ui, key: &str, val: &str) {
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
