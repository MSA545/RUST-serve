//! View rendering for `ServeApp`.

use eframe::egui::{self, Align, Color32, FontId, Layout, Margin, Sense, Stroke, Vec2};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config;
use crate::custom_args;
use crate::locks;
use crate::memcap;
use crate::router;
use crate::update;
use crate::{
    ARGS_PLACEHOLDER, BORDER, BORDER_STRONG, CYAN, CYAN_SUB, DESTRUCTIVE, FG, GIB, Glyph, LOG_FG,
    MUTED, SECONDARY, ServeApp, View, EngineFilter, args_icon_box, badge, card, format_bytes,
    hairline, memory_pct, menu_row, open_in_explorer, open_url, paint_dual_stock_chart,
    paint_glyph, paint_tps_panel, sh_button, short_engine_version,
};
use crate::router::extract_model_path;
use crate::scan::{
    DiscModel, ScannedCatalog, build_scanned_catalog, infer_quant_note, scan_discovered_capped,
};

impl crate::ServeApp {
    /// View 1: Panel (clean overview: no Check updates, no Start/Stop, no Update/Install)
    pub(crate) fn view_panel(&mut self, ui: &mut egui::Ui) {
        let active = self.running.iter().filter(|r| **r).count();
        let t_r = ui.available_rect_before_wrap();
        ui.painter().text(egui::pos2(12.0, t_r.top() + 9.0), egui::Align2::LEFT_CENTER,
            "RUST-SERVE", egui::FontId::proportional(15.0), FG);
        ui.add_space(22.0);
        ui.label(
            egui::RichText::new(format!("serving · {} active", active))
                .size(11.5)
                .color(CYAN_SUB),
        );
        ui.add_space(10.0);

        let engines_len = self.state.cfg.engines.len();
        let visible_cards = egui::ScrollArea::vertical()
            .id_salt("panel_engines")
            .max_height((ui.available_height() - 210.0).max(160.0))
            .show(ui, |ui| -> usize {
                let mut visible_cards = 0;
                for i in 0..engines_len {
                    let e = self.state.cfg.engines[i].clone();
                    let running = self.running.get(i).copied().unwrap_or(false);
                    let is_external = e.kind == config::EngineKind::External;
                    let installed = self.is_installed(&e);
                    let unavailable = is_external && !installed;
                    if !is_external && !router::effective_enabled(&self.state, &e) { continue; }
                    let ext_ready = is_external
                        && matches!(
                            locks::lock_recover(&self.state.external_state).get(&e.name),
                            Some(router::ExternalStatus::Ready)
                        );
                    let is_active = if is_external { ext_ready || running } else { running };
                    if visible_cards > 0 {
                        ui.add_space(6.0);
                    }
                    visible_cards += 1;

                    egui::Frame::NONE
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(4.0)
                        .inner_margin(Margin { left: 10, right: 10, top: 18, bottom: 18 })
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                self.paint_engine_icon(ui, &e, 28.0, if unavailable { false } else { is_active });
                                ui.add_space(8.0);
                                ui.add(
                                    egui::Label::new(egui::RichText::new(&e.name).size(13.5).strong().color(if unavailable { Color32::from_rgba_unmultiplied(146, 146, 153, 140) } else { FG }))
                                        .truncate(),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(59.0, 20.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                    egui::Frame::NONE
                                        .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 8))
                                        .stroke(Stroke::new(1.0_f32, BORDER))
                                        .corner_radius(3.0)
                                        .inner_margin(Margin::symmetric(7, 2))
                                        .show(ui, |ui| {
                                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                                ui.spacing_mut().item_spacing.x = 5.0;
                                                let (dot_rect, _) = ui.allocate_exact_size(
                                                    Vec2::splat(6.5),
                                                    Sense::hover(),
                                                );
                                                ui.painter().circle_filled(
                                                    dot_rect.center(),
                                                    3.25,
                                                    if is_active {
                                                        CYAN
                                                    } else {
                                                        Color32::from_rgba_unmultiplied(146, 146, 153, 95)
                                                    },
                                                );
                                                ui.label(
                                                    egui::RichText::new(format!(":{}", e.port))
                                                        .size(10.0)
                                                        .monospace()
                                                        .color(if unavailable { Color32::from_rgba_unmultiplied(146, 146, 153, 130) } else { MUTED }),
                                                );
                                            });
                                        });
                                        },
                                    );
                                });
                            });
                        });
                }
                visible_cards
            }).inner;
        if visible_cards == 0 {
            ui.label(
                egui::RichText::new("No engines enabled — enable or install one in Engines.")
                    .size(11.5)
                    .color(MUTED),
            );
            ui.add_space(6.0);
        }

        ui.add_space(8.0);
        // Router strip
        let active_pair = locks::lock_recover(&self.state.active_model).clone();
        let active_strip = active_pair.filter(|(_, eng_name)| {
            self.state
                .cfg
                .engines
                .iter()
                .position(|e| &e.name == eng_name)
                .and_then(|idx| self.running.get(idx).copied())
                .unwrap_or(false)
        });
        egui::Frame::NONE.fill(card()).stroke(Stroke::new(1.0_f32, BORDER)).corner_radius(4.0).inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("Router :{}", self.state.cfg.router.port))
                            .size(11.0)
                            .monospace()
                            .color(CYAN),
                    );
                    let (right_txt, right_col) = if let Some((m, eng)) = active_strip {
                        (format!("{} · {}", m, eng), CYAN_SUB)
                    } else if self.state.cfg.router.auto_swap {
                        ("auto-swap · best-effort drain".to_string(), MUTED)
                    } else {
                        ("co-serving".to_string(), MUTED)
                    };
                    let right_w = (ui.available_width() - 4.0).max(40.0);
                    ui.allocate_ui_with_layout(Vec2::new(right_w, 16.0), Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(right_txt).size(10.5).monospace().color(right_col))
                                .truncate(),
                        );
                    });
                });
            });

        // Push bottom navigation menu to bottom of Panel
        let avail = ui.available_height();
        if avail > 152.0 {
            ui.add_space(avail - 152.0);
        } else {
            ui.add_space(10.0);
        }

        let vram_hint = locks::lock_recover(&self.vram)
            .map(|(u, t)| format!("{:.0}% VRAM", memory_pct(u, t.max(0.001))))
            .unwrap_or_else(|| "—".to_string());

        if menu_row(ui, Glyph::Process, "Memory & Process", Some(&vram_hint), CYAN_SUB, true) {
            self.view = View::Processes;
        }
        if menu_row(ui, Glyph::Models, "Models", None, MUTED, true) {
            self.view = View::Models;
        }
        if menu_row(ui, Glyph::Engines, "Engines", None, MUTED, true) {
            self.view = View::Engines;
        }
        let cap_eligible = self.rt.block_on(async {
            for name in self.state.cfg.engines.iter().map(|e| e.name.clone()) {
                if let Some(args) = self.state.mgr.stored_args(&name).await {
                    if router::args_have_qwen4_ngram_ple(&args) {
                        return true;
                    }
                }
            }
            false
        });
        let (cap_hint, cap_col) = if cap_eligible {
            (self.cap_status.as_deref().unwrap_or("4 GiB max"), if self.cap_status.is_some() { CYAN } else { MUTED })
        } else {
            ("Qwen4 PLE only", MUTED)
        };
        if cap_eligible && menu_row(ui, Glyph::Gauge, "Llama Memory Cap", Some(cap_hint), cap_col, false) {
            let pids = self.rt.block_on(self.state.mgr.active_pids());
            let summary = memcap::cap_llama_processes(&pids).summary();
            self.push_log(format!("memcap: {}", summary));
            self.cap_status = Some(summary);
        } else if !cap_eligible {
            let _ = menu_row(ui, Glyph::Gauge, "Llama Memory Cap", Some(cap_hint), cap_col, false);
        }
        if menu_row(ui, Glyph::Stop, "Stop Servers", None, MUTED, false) {
            self.stop_all_engines();
            self.last_refresh = Instant::now() - Duration::from_secs(2);
            self.push_log("stopped all active engines");
        }
    }

    fn cudart_bar(&self, ui: &mut egui::Ui, name: &str, root: Option<&str>) {
        let mut map = locks::lock_recover(&self.cudart_bufs);
        if !map.contains_key(name) {
            map.insert(name.to_string(), root.unwrap_or("").to_string());
        }
        let buf = map.get_mut(name).unwrap();
        let mut typed = false;
        let mut browse = false;

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("cudart").size(10.5).monospace().color(MUTED));
            let w = (ui.available_width() - 62.0).max(90.0);
            let resp = ui.add(
                egui::TextEdit::singleline(buf)
                    .desired_width(w)
                    .font(FontId::monospace(10.5)),
            );
            if ui
                .add(
                    egui::Button::new(egui::RichText::new("Browse").size(10.5).color(FG))
                        .fill(SECONDARY)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(4.0),
                )
                .clicked()
            {
                browse = true;
            }
            if resp.lost_focus() {
                typed = true;
            }
        });

        if typed {
            let st = Arc::clone(&self.state);
            let nm = name.to_string();
            let val = buf.clone();
            let unotice = Arc::clone(&self.update_notice);
            self.rt.spawn(async move {
                if let Err(err) = router::set_cudart_root(st, nm.clone(), val).await {
                    *locks::lock_recover(&unotice) = Some((format!("{}: cudart error: {}", nm, err), true));
                }
            });
        }
        if browse {
            if let Some(p) = self.rt.block_on(rfd::AsyncFileDialog::new().pick_folder()) {
                let path = p.path().to_string_lossy().into_owned();
                *buf = path.clone();
                let st = Arc::clone(&self.state);
                let nm = name.to_string();
                let unotice = Arc::clone(&self.update_notice);
                self.rt.spawn(async move {
                    if let Err(err) = router::set_cudart_root(st, nm.clone(), path).await {
                        *locks::lock_recover(&unotice) = Some((format!("{}: cudart error: {}", nm, err), true));
                    }
                });
            }
        }
    }

    fn show_args_modal(&mut self, ctx: &egui::Context) {
        let Some((eng_name, selection, mut drafts)) = self.args_editor.clone() else { return };
        // Known model ids for this engine: its catalog, registered/scanned, saved keys.
        let mut known: Vec<String> = Vec::new();
        if let Some(eng_cfg) = self.state.cfg.engines.iter().find(|e| e.name == eng_name) {
            for m in &eng_cfg.models {
                if !known.contains(&m.id) {
                    known.push(m.id.clone());
                }
            }
        }
        {
            let reg = locks::read_recover(&self.state.registered_models);
            for id in reg.keys() {
                if !known.contains(id) {
                    known.push(id.clone());
                }
            }
        }
        let saved_keys: Vec<String> = self
            .engine_custom_args
            .get(&eng_name)
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default();
        for k in &saved_keys {
            if k != "*" && !known.contains(k) {
                known.push(k.clone());
            }
        }
        known.sort();
        let can_delete = selection != "+ New"
            && saved_keys.iter().any(|k| k.eq_ignore_ascii_case(&selection));
        let mut buf = drafts
            .get(&selection)
            .cloned()
            .or_else(|| self.engine_custom_args.get(&eng_name).and_then(|p| p.get(&selection).cloned()))
            .unwrap_or_default();
        let screen = ctx.content_rect();
        let mut close = false;
        let mut save = false;
        let mut delete = false;
        let mut selection_changed: Option<String> = None;
        let parsed = custom_args::parse_custom_args(&buf);
        let modal_id = egui::Id::unique("args_modal");
        let modal_resp = egui::Modal::new(modal_id)
            .area(egui::Modal::default_area(modal_id).order(egui::Order::Middle))
            .backdrop_color(Color32::from_rgba_unmultiplied(14, 15, 18, 184))
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x23, 0x25, 0x2c))
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                    .corner_radius(6.0)
                    .shadow(egui::epaint::Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(165) })
                    .inner_margin(Margin::same(14)),
            )
            .show(ctx, |ui| {
                        ui.set_width(screen.width() - 24.0 - 30.0);
                        ui.spacing_mut().item_spacing.y = 10.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            args_icon_box(ui, 24.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(egui::RichText::new("Custom Serve Arguments").size(13.0).strong().color(FG));
                                ui.label(egui::RichText::new(&eng_name).size(11.0).monospace().color(CYAN_SUB));
                            });
                            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                                let (r, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                                if resp.hovered() {
                                    ui.painter().rect_filled(r, 4.0, SECONDARY);
                                }
                                let col = if resp.hovered() { FG } else { MUTED };
                                let c = r.center();
                                let st = Stroke::new(1.3_f32, col);
                                ui.painter().line_segment([c + Vec2::new(-4.0, -4.0), c + Vec2::new(4.0, 4.0)], st);
                                ui.painter().line_segment([c + Vec2::new(-4.0, 4.0), c + Vec2::new(4.0, -4.0)], st);
                                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                    close = true;
                                }
                            });
                        });
                        let mut job = egui::text::LayoutJob::default();
                        job.wrap.max_width = ui.available_width();
                        let plain = egui::TextFormat { font_id: FontId::proportional(11.0), color: MUTED, ..Default::default() };
                        let code = egui::TextFormat { font_id: FontId::monospace(11.0), color: FG, ..Default::default() };
                        for (txt, is_code) in [
                            ("Standard ", false), ("llama.cpp", true), (" CLI flags — quote paths with spaces. ", false),
                            ("--host", true), (" and ", false), ("--port", true),
                            (" are managed by RUST-serve. Used when serving the matching ", false),
                            ("--model", true), (" or ", false), ("--alias", true), (".", false),
                        ] {
                            job.append(txt, 0.0, if is_code { code.clone() } else { plain.clone() });
                        }
                        ui.label(job);
                        // Profile selector row: bounded ComboBox + Delete for saved profiles.
                        ui.horizontal(|ui| {
                            let del_w = if can_delete { 56.0 } else { 0.0 };
                            let cb_width = (ui.available_width() - del_w).max(60.0);
                            let selected_label = if selection == "*" {
                                "All models (default)".to_string()
                            } else if selection == "+ New" {
                                "+ New".to_string()
                            } else {
                                selection.clone()
                            };
                            egui::ComboBox::from_id_salt(("args_profile", &eng_name))
                                .selected_text(egui::RichText::new(selected_label).size(11.0).monospace().color(FG))
                                .width(cb_width)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(selection == "*", "All models (default)")
                                        .clicked()
                                        && selection != "*"
                                    {
                                        selection_changed = Some("*".to_string());
                                    }
                                    for id in &known {
                                        if ui.selectable_label(selection == *id, id).clicked()
                                            && selection != *id
                                        {
                                            selection_changed = Some(id.clone());
                                        }
                                    }
                                    if ui.selectable_label(selection == "+ New", "+ New").clicked()
                                        && selection != "+ New"
                                    {
                                        selection_changed = Some("+ New".to_string());
                                    }
                                });
                            if can_delete && sh_button(ui, "Delete", false, true).clicked() {
                                delete = true;
                            }
                        });
                        egui::Frame::NONE
                            .fill(Color32::from_rgb(0x17, 0x18, 0x1c))
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(4.0)
                            .inner_margin(Margin::same(10))
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical().id_salt("args_modal_ta").max_height(180.0).show(ui, |ui| {
                                    let resp = ui.add(
                                        egui::TextEdit::multiline(&mut buf)
                                            .frame(egui::Frame::NONE)
                                            .font(FontId::monospace(11.0))
                                            .desired_width(f32::INFINITY)
                                            .desired_rows(12)
                                            .lock_focus(true)
                                            .hint_text(
                                                egui::RichText::new(ARGS_PLACEHOLDER)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(Color32::from_rgba_unmultiplied(186, 186, 192, 184)),
                                            ),
                                    );
                                    if ui.memory(|m| m.focused().is_none()) {
                                        resp.request_focus();
                                    }
                                });
                            });
                        let (status, col) = if let Some(err) = &parsed.error {
                            (err.clone(), DESTRUCTIVE)
                        } else if parsed.tokens.is_empty() {
                            ("No custom flags — engine uses default args".to_string(), MUTED)
                        } else if !parsed.stripped.is_empty() {
                            (
                                format!("Ignored managed {} · {} flags ready", parsed.stripped.join(", "), parsed.flags),
                                Color32::from_rgb(224, 176, 106),
                            )
                        } else if selection == "+ New" {
                            let key = parsed.target().unwrap_or_else(|| "*".to_string());
                            if saved_keys.iter().any(|k| k.eq_ignore_ascii_case(&key)) {
                                (format!("Saving to existing profile: {} · {} flags ready", key, parsed.flags), CYAN_SUB)
                            } else {
                                (format!("New profile: {} · {} flags ready", key, parsed.flags), CYAN_SUB)
                            }
                        } else if selection == "*" {
                            (format!("Global override · {} flags (all models)", parsed.flags), CYAN_SUB)
                        } else {
                            (format!("Target: {} · {} flags ready", selection, parsed.flags), CYAN_SUB)
                        };
                        ui.add(egui::Label::new(egui::RichText::new(status).size(11.0).monospace().color(col)).truncate());
                        ui.horizontal(|ui| {
                            if sh_button(ui, "Clear", false, true).clicked() {
                                buf.clear();
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if sh_button(ui, "Save", true, parsed.error.is_none()).clicked() {
                                    save = true;
                                }
                                if sh_button(ui, "Cancel", false, true).clicked() {
                                    close = true;
                                }
                            });
                        });
            });
        if modal_resp.should_close() {
            close = true;
        }
        // Retain the current buffer as a draft for this selection.
        drafts.insert(selection.clone(), buf.clone());
        let resolve_key = |sel: &str, parsed: &custom_args::ParsedArgs| -> String {
            if sel == "+ New" {
                parsed.target().unwrap_or_else(|| "*".to_string())
            } else {
                sel.to_string()
            }
        };
        let invalidate = |self_: &mut ServeApp, affected: &HashSet<String>| {
            self_.selected_model_engine.retain(|model_id, _| {
                let model_id = model_id.to_lowercase();
                !affected
                    .iter()
                    .any(|target| custom_args::model_id_matches_alias(target, &model_id))
            });
        };
        if delete {
            let mut affected = HashSet::new();
            if let Some(old) = self
                .engine_custom_args
                .get(&eng_name)
                .and_then(|p| p.get(&selection))
                .cloned()
            {
                custom_args::add_model_arg_targets(&custom_args::parse_custom_args(&old), &mut affected);
            }
            if let Some(profiles) = self.engine_custom_args.get_mut(&eng_name) {
                profiles.retain(|k, _| !k.eq_ignore_ascii_case(&selection));
            }
            if self.engine_custom_args.get(&eng_name).map(BTreeMap::is_empty).unwrap_or(false) {
                self.engine_custom_args.remove(&eng_name);
            }
            match self.persist_custom_args() {
                Ok(()) => {
                    invalidate(self, &affected);
                    let msg = format!("{}: deleted profile {}", eng_name, selection);
                    self.engines_foot_flash = Some((msg.clone(), false, Instant::now()));
                    self.push_log(msg);
                    self.args_editor = None;
                }
                Err(err) => {
                    let msg = format!("{}: profile not deleted: {}", eng_name, err);
                    self.engines_foot_flash = Some((msg.clone(), true, Instant::now()));
                    self.push_log(msg);
                    self.args_editor = Some((eng_name, selection, drafts));
                }
            }
        } else if save {
            let t = buf.trim().to_string();
            let parsed = custom_args::parse_custom_args(&t);
            let key = resolve_key(&selection, &parsed);
            let mut affected = HashSet::new();
            if let Some(old) = self
                .engine_custom_args
                .get(&eng_name)
                .and_then(|p| p.keys().find(|k| k.eq_ignore_ascii_case(&key)).map(|k| p.get(k).cloned()))
                .flatten()
            {
                custom_args::add_model_arg_targets(&custom_args::parse_custom_args(&old), &mut affected);
            }
            if t.is_empty() {
                let msg = if selection == "+ New" {
                    format!("{}: new profile discarded (empty)", eng_name)
                } else {
                    format!("{}: cleared profile {}", eng_name, key)
                };
                if let Some(profiles) = self.engine_custom_args.get_mut(&eng_name) {
                    profiles.remove(&key);
                }
                if self.engine_custom_args.get(&eng_name).map(BTreeMap::is_empty).unwrap_or(false) {
                    self.engine_custom_args.remove(&eng_name);
                }
                match custom_args::save_engine_custom_args(&self.state.cfg_path, &self.engine_custom_args) {
                    Ok(()) => {
                        *locks::write_recover(&self.state.custom_args) = self.engine_custom_args.clone();
                        invalidate(self, &affected);
                        self.engines_foot_flash = Some((msg.clone(), false, Instant::now()));
                        self.push_log(msg);
                        self.args_editor = None;
                    }
                    Err(err) => {
                        let msg = format!("{}: profile not cleared: {}", eng_name, err);
                        self.engines_foot_flash = Some((msg.clone(), true, Instant::now()));
                        self.push_log(msg);
                        self.args_editor = Some((eng_name, selection, drafts));
                    }
                }
            } else {
                custom_args::add_model_arg_targets(&parsed, &mut affected);
                let overwrite = self
                    .engine_custom_args
                    .get(&eng_name)
                    .map(|p| p.keys().any(|k| k.eq_ignore_ascii_case(&key)))
                    .unwrap_or(false);
                self.engine_custom_args
                    .entry(eng_name.clone())
                    .or_default()
                    .insert(key.clone(), t);
                let msg = if selection == "+ New" && overwrite {
                    format!("{}: overwrote existing profile {} ({} flags)", eng_name, key, parsed.flags)
                } else {
                    format!("{}: saved profile {} ({} flags)", eng_name, key, parsed.flags)
                };
                match custom_args::save_engine_custom_args(&self.state.cfg_path, &self.engine_custom_args) {
                    Ok(()) => {
                        *locks::write_recover(&self.state.custom_args) = self.engine_custom_args.clone();
                        invalidate(self, &affected);
                        self.engines_foot_flash = Some((msg.clone(), false, Instant::now()));
                        self.push_log(msg);
                        self.args_editor = None;
                    }
                    Err(err) => {
                        let msg = format!("{}: profile not saved: {}", eng_name, err);
                        self.engines_foot_flash = Some((msg.clone(), true, Instant::now()));
                        self.push_log(msg);
                        self.args_editor = Some((eng_name, selection, drafts));
                    }
                }
            }
        } else if close {
            self.args_editor = None;
        } else if let Some(new_selection) = selection_changed {
            self.args_editor = Some((eng_name, new_selection, drafts));
        } else {
            self.args_editor = Some((eng_name, selection, drafts));
        }
    }
    fn show_install_modal(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.install_modal.take() else { return };
        let screen = ctx.content_rect();
        let mut close = false;
        let modal_id = egui::Id::unique("install_modal");
        let modal_resp = egui::Modal::new(modal_id)
            .area(egui::Modal::default_area(modal_id).order(egui::Order::Middle))
            .backdrop_color(Color32::from_rgba_unmultiplied(14, 15, 18, 184))
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x23, 0x25, 0x2c))
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                    .corner_radius(6.0)
                    .shadow(egui::epaint::Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(165) })
                    .inner_margin(Margin::same(14)),
            )
            .show(ctx, |ui| {
                ui.set_width(screen.width() - 24.0 - 30.0);
                ui.label(egui::RichText::new(format!("Install {}", st.engine)).size(13.0).strong().color(FG));
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Download latest").size(12.0).strong().color(CYAN_SUB));
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Engine folder").size(11.0).color(MUTED));
                    ui.add(egui::TextEdit::singleline(&mut st.engine_dir).desired_width(200.0));
                    if sh_button(ui, "Browse", false, true).clicked() {
                        if let Some(f) = self.rt.block_on(rfd::AsyncFileDialog::new().pick_folder()) {
                            st.engine_dir = f.path().to_string_lossy().into_owned();
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("cudart folder").size(11.0).color(MUTED));
                    ui.add(egui::TextEdit::singleline(&mut st.cudart_dir).desired_width(200.0));
                    if sh_button(ui, "Browse", false, true).clicked() {
                        if let Some(f) = self.rt.block_on(rfd::AsyncFileDialog::new().pick_folder()) {
                            st.cudart_dir = f.path().to_string_lossy().into_owned();
                        }
                    }
                });
                if sh_button(ui, "Download & Install", true, true).clicked() {
                    let nm = st.engine.clone();
                    let engine_dest = std::path::PathBuf::from(st.engine_dir.clone());
                    let cudart_dest = std::path::PathBuf::from(st.cudart_dir.clone());
                    if engine_dest.as_os_str().is_empty() || cudart_dest.as_os_str().is_empty() {
                        *locks::lock_recover(&self.update_notice) = Some((format!("{nm}: pick both folders first"), true));
                    } else {
                        self.removed_engines.remove(&nm);
                        *locks::lock_recover(&self.update_notice) = Some((format!("{nm}: downloading & installing..."), false));
                        let st_bg = Arc::clone(&self.state);
                        let unotice = Arc::clone(&self.update_notice);
                        self.rt.spawn(async move {
                            match update::install_llama_fresh(st_bg, nm.clone(), engine_dest, cudart_dest).await {
                                Ok(v) => *locks::lock_recover(&unotice) = Some((format!("{nm}: installed {v}"), false)),
                                Err(err) => *locks::lock_recover(&unotice) = Some((format!("{nm}: install failed: {err}"), true)),
                            }
                        });
                        close = true;
                    }
                }
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Use existing folder").size(12.0).strong().color(CYAN_SUB));
                if sh_button(ui, "Pick existing llama folder", false, true).clicked() {
                    if let Some(folder) = self.rt.block_on(rfd::AsyncFileDialog::new().pick_folder()) {
                        let dir = folder.path().to_string_lossy().into_owned();
                        let nm = st.engine.clone();
                        self.removed_engines.remove(&nm);
                        let st_bg = Arc::clone(&self.state);
                        let unotice = Arc::clone(&self.update_notice);
                        self.rt.spawn(async move {
                            if let Err(err) = router::install_engine_dir(st_bg, nm.clone(), dir).await {
                                *locks::lock_recover(&unotice) = Some((format!("{nm}: install failed: {err}"), true));
                            }
                        });
                        close = true;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if sh_button(ui, "Cancel", false, true).clicked() { close = true; }
                });
            });
        if modal_resp.should_close() { close = true; }
        if !close { self.install_modal = Some(st); }
    }
    /// Persist custom args to disk and sync live into `AppState` on success.
    fn persist_custom_args(&mut self) -> Result<(), String> {
        custom_args::save_engine_custom_args(&self.state.cfg_path, &self.engine_custom_args)
            .map(|()| *locks::write_recover(&self.state.custom_args) = self.engine_custom_args.clone())
    }


    /// View 2: Engines (Accepted Variant 3: slim editorial hairline, All|Installed, Check for Updates, Start/Stop, Update, 2-step Remove, Install)
    /// Populate `scan_results` and `state.registered_models` once if not yet scanned.
    fn ensure_models_scanned(&mut self) {
        if self.scan_attempted {
            return;
        }
        let mut roots = self.state.cfg.scan_roots.clone();
        roots.extend(self.scan_roots_extra.iter().cloned());
        let (results, truncated) = scan_discovered_capped(&roots);
        self.scan_results = results;
        self.scan_truncated = truncated;
        self.scan_attempted = true;
        let installed_engines: HashSet<String> = self
            .state
            .cfg
            .engines
            .iter()
            .filter(|engine| self.is_installed(engine))
            .map(|engine| engine.name.clone())
            .collect();
        let ScannedCatalog { registered, .. } = build_scanned_catalog(
            &self.state,
            &installed_engines,
            &self.engine_custom_args,
            &self.scan_results,
            &mut self.selected_model_engine,
        );
        self.state.register_models(registered);
    }

    /// Which model the Engines "Start" button launches: what this engine
    /// served last, else the first (BTreeMap order) saved custom-args
    /// profile carrying a --model, else the first compatible model (scanning
    /// local roots first if not yet scanned).
    pub(crate) fn start_model_for(&mut self, e: &config::EngineCfg) -> Option<String> {
        if let Some(mid) = locks::lock_recover(&self.state.last_served).get(&e.name).cloned() {
            return Some(mid);
        }
        if let Some(profiles) = self.engine_custom_args.get(&e.name) {
            for (key, raw) in profiles {
                if key != "*" {
                    let p = custom_args::parse_custom_args(raw);
                    if p.error.is_none() && custom_args::extract_model_value(&p.tokens).is_some() {
                        return Some(key.clone());
                    }
                }
            }
            if let Some(raw) = profiles.get("*") {
                let p = custom_args::parse_custom_args(raw);
                if p.error.is_none() && custom_args::extract_model_value(&p.tokens).is_some() {
                    if let Some(mid) = p.target() {
                        return Some(mid);
                    }
                }
            }
        }
        self.ensure_models_scanned();
        self.supported_models_for(&e.name).into_iter().next().map(|m| m.id)
    }

    /// Launch path for a Start-resolved model: catalog `path` first, then the
    /// scanned-model registry. `serve_model_on_engine` falls back to the
    /// --model token in effective args when this is None.
    pub(crate) fn start_path_for(&self, e: &config::EngineCfg, model_id: &str) -> Option<String> {
        e.models
            .iter()
            .find(|m| m.id == model_id)
            .and_then(|m| m.path.clone())
            .or_else(|| {
                locks::read_recover(&self.state.registered_models)
                    .get(model_id)
                    .cloned()
            })
    }

    pub(crate) fn view_engines(&mut self, ui: &mut egui::Ui) {
        let updates: HashMap<String, String> = self.rt.block_on(self.state.updates.lock()).clone();
        let updating: HashSet<String> = self.rt.block_on(self.state.updating.lock()).clone();

        let total = self.state.cfg.engines.len();
        let installed_count = self.state.cfg.engines.iter().filter(|e| self.is_installed(e)).count();
        let updates_avail = if self.updates_checked {
            self.state
                .cfg
                .engines
                .iter()
                .filter(|e| router::effective_enabled(&self.state, e) && self.is_installed(e) && updates.contains_key(&e.name))
                .count()
        } else {
            0
        };

        let summary = if !self.updates_checked {
            format!("{} of {} installed", installed_count, total)
        } else if updates_avail > 0 {
            format!("{} of {} · {} update", installed_count, total, updates_avail)
        } else {
            format!("{} of {} · up to date", installed_count, total)
        };
        self.back_header(ui, &summary, false);
        ui.add_space(4.0);

        // Toolbar: All | Installed  ---  Check for Updates
        ui.horizontal(|ui| {
            egui::Frame::NONE
                .fill(card())
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(4.0)
                .inner_margin(Margin::same(2))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (label, f) in [("All", EngineFilter::All), ("Installed", EngineFilter::Installed)] {
                        let active = self.eng_filter == f;
                        let btn = ui.add(
                            egui::Button::new(
                                egui::RichText::new(label)
                                    .size(11.0)
                                    .color(if active { FG } else { MUTED }),
                            )
                            .fill(if active { SECONDARY } else { Color32::TRANSPARENT })
                            .stroke(Stroke::NONE)
                            .corner_radius(3.0),
                        );
                        if btn.clicked() {
                            self.eng_filter = f;
                        }
                    }
                });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let busy = self.checking_updates.load(Ordering::Relaxed);
                let label = if busy { "Checking..." } else { "Check for Updates" };
                let btn = ui.add_enabled(
                    !busy,
                    egui::Button::new(egui::RichText::new(label).size(11.0).color(FG))
                        .fill(SECONDARY)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                );
                if btn.clicked() {
                    self.updates_checked = true;
                    self.checking_updates.store(true, Ordering::Relaxed);
                    let st = Arc::clone(&self.state);
                    let flag = Arc::clone(&self.checking_updates);
                    let unotice = Arc::clone(&self.update_notice);
                    self.rt.spawn(async move {
                        let errs = update::check_updates(st).await;
                        if let Some(first) = errs.into_iter().next() {
                            *locks::lock_recover(&unotice) = Some((first, true));
                        }
                        flag.store(false, Ordering::Relaxed);
                    });
                    self.push_log("checking GitHub releases for installed engines...");
                }
            });
        });
        ui.add_space(4.0);

        let engines_len = self.state.cfg.engines.len();
        egui::ScrollArea::vertical()
            .id_salt("engines_mgr_list")
            .max_height((ui.available_height() - 32.0).max(120.0))
            .show(ui, |ui| {
                for i in 0..engines_len {
                    let e = self.state.cfg.engines[i].clone();
                    let installed = self.is_installed(&e);
                    if self.eng_filter == EngineFilter::Installed && !installed {
                        continue;
                    }
                    // Keep disabled engines visible so they can be re-installed / re-enabled.
                    let running = self.running.get(i).copied().unwrap_or(false);
                    let gated = self.is_gated(&e);
                    let is_external = e.kind == config::EngineKind::External;
                    let ext_status = if is_external {
                        locks::lock_recover(&self.state.external_state).get(&e.name).copied()
                    } else {
                        None
                    };
                    let ext_transitioning = matches!(
                        ext_status,
                        Some(router::ExternalStatus::Starting) | Some(router::ExternalStatus::Stopping)
                    );
                    let ext_ready = matches!(ext_status, Some(router::ExternalStatus::Ready));
                    let is_updating = updating.contains(&e.name);
                    let avail_tag = if self.updates_checked { updates.get(&e.name) } else { None };

                    ui.add_space(12.0);
                    // Primary row: icon + name  ---  Start/Stop or Install
                    ui.horizontal(|ui| {
                        let ext_show_stop = ext_ready || matches!(ext_status, Some(router::ExternalStatus::Stopping));
                        let btn_lbl = if is_external {
                            if ext_show_stop { "Stop" } else { "Start" }
                        } else if installed {
                            if running { "Stop" } else { "Start" }
                        } else {
                            if is_updating { "Installing..." } else { "Install" }
                        };
                        let btn_w = ui
                            .painter()
                            .layout_no_wrap(btn_lbl.to_string(), FontId::proportional(11.0), FG)
                            .size()
                            .x
                            + ui.spacing().button_padding.x * 2.0
                            + 4.0;
                        self.paint_engine_icon(ui, &e, 24.0, if is_external { ext_ready } else { running });
                        ui.add_space(4.0);
                        let left_w = (ui.available_width() - btn_w - ui.spacing().item_spacing.x).max(40.0);
                        ui.allocate_ui_with_layout(Vec2::new(left_w, 24.0), Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&e.name).size(13.0).strong().color(if is_external && !installed { MUTED } else { FG }))
                                    .truncate(),
                            );
                        });

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if is_external {
                                let (lbl, fill, col, border) = if !installed {
                                    ("Start", Color32::TRANSPARENT, MUTED, BORDER)
                                } else if ext_show_stop {
                                    ("Stop", Color32::TRANSPARENT, DESTRUCTIVE, Color32::from_rgba_unmultiplied(212, 115, 108, 95))
                                } else {
                                    ("Start", SECONDARY, CYAN, Color32::from_rgba_unmultiplied(118, 179, 189, 85))
                                };
                                let b = ui.add_enabled(
                                    installed && !ext_transitioning,
                                    egui::Button::new(egui::RichText::new(lbl).size(11.0).color(col))
                                        .fill(fill)
                                        .stroke(Stroke::new(1.0_f32, border))
                                        .corner_radius(4.0),
                                );
                                if b.clicked() {
                                    let st = Arc::clone(&self.state);
                                    let nm = e.name.clone();
                                    if ext_ready {
                                        self.push_log(format!("{}: stopping", nm));
                                        self.rt.spawn(async move {
                                            router::stop_external(&st, &nm).await;
                                        });
                                    } else {
                                        let notice = Arc::clone(&self.serve_notice);
                                        self.push_log(format!("{}: starting", nm));
                                        self.rt.spawn(async move {
                                            match router::start_external(&st, &nm).await {
                                                Ok(()) => {
                                                    *locks::lock_recover(&notice) = Some((format!("{}: ready", nm), false, true));
                                                }
                                                Err((_, err)) => {
                                                    *locks::lock_recover(&notice) = Some((format!("{}: start failed: {}", nm, err), true, true));
                                                }
                                            }
                                        });
                                    }
                                }
                            } else if installed {
                                let (lbl, fill, col, border) = if running {
                                    (
                                        "Stop",
                                        Color32::TRANSPARENT,
                                        DESTRUCTIVE,
                                        Color32::from_rgba_unmultiplied(212, 115, 108, 95),
                                    )
                                } else {
                                    (
                                        "Start",
                                        SECONDARY,
                                        CYAN,
                                        Color32::from_rgba_unmultiplied(118, 179, 189, 85),
                                    )
                                };
                                let b = ui.add_enabled(
                                    !is_updating && (running || !self.serving_busy.load(Ordering::Relaxed)),
                                    egui::Button::new(egui::RichText::new(lbl).size(11.0).color(col))
                                        .fill(fill)
                                        .stroke(Stroke::new(1.0_f32, border))
                                        .corner_radius(4.0),
                                );
                                if b.clicked() {
                                    if running {
                                        let drain_s = self.state.cfg.router.swap.drain_timeout_s;
                                        let st = Arc::clone(&self.state);
                                        let nm = e.name.clone();
                                        self.rt.spawn(async move {
                                            let _swap = st.swap_lock.lock().await;
                                            let _drain = crate::router::DrainGuard::enter(st.clone());
                                            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(drain_s);
                                            while st.in_flight.load(std::sync::atomic::Ordering::SeqCst) > 0
                                                && std::time::Instant::now() < deadline {
                                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                                            }
                                            st.mgr.stop(&nm).await;
                                            let mut active = locks::lock_recover(&st.active_model);
                                            if active.as_ref().map(|(_, eng)| eng == &nm).unwrap_or(false) {
                                                *active = None;
                                            }
                                        });
                                        self.push_log(format!("{}: stopping", e.name));
                                    } else {
                                        // Start goes through the same path as the
                                        // Models view so per-model custom args
                                        // (effective_args) actually apply. Starting
                                        // the raw EngineCfg here bypassed them and
                                        // left llama-server up with no model loaded.
                                        let model_id = self.start_model_for(&e);
                                        match model_id {
                                            Some(mid) => {
                                                let raw_path = self.start_path_for(&e, &mid);
                                                self.serve_model_on_engine(e.clone(), mid, raw_path);
                                            }
                                            None => {
                                                let msg = format!("{}: no model to serve — pick one in Models", e.name);
                                                self.engines_foot_flash = Some((msg.clone(), true, Instant::now()));
                                                self.push_log(msg);
                                            }
                                        }
                                    }
                                }
                            } else {
                                let install_disabled = gated || is_updating;
                                let (col, border) = if install_disabled {
                                    (MUTED, BORDER)
                                } else {
                                    (CYAN, Color32::from_rgba_unmultiplied(118, 179, 189, 85))
                                };
                                let b = ui.add_enabled(
                                    !install_disabled,
                                    egui::Button::new(egui::RichText::new(btn_lbl).size(11.0).color(col))
                                        .fill(SECONDARY)
                                        .stroke(Stroke::new(1.0_f32, border))
                                        .corner_radius(4.0),
                                );
                                if b.clicked() {
                                    let cudart_dir = self.state.cfg.engines.iter().find(|x| x.name == e.name).and_then(|x| x.cudart_root.clone()).unwrap_or_default();
                                    self.install_modal = Some(crate::InstallModalState {
                                        engine: e.name.clone(),
                                        engine_dir: String::new(),
                                        cudart_dir,
                                    });
                                }
                            }
                        });
                    });

                    // Secondary row (indented 34px under name): version · model  ---  Update  Remove
                    let confirming = self
                        .remove_confirm
                        .as_ref()
                        .map(|(n, _)| n == &e.name)
                        .unwrap_or(false);
                    let rm_lbl = if confirming { "Confirm?" } else { "Remove" };
                    let (upd_lbl, upd_enabled, upd_col) = if is_updating {
                        ("Updating...".to_string(), false, CYAN)
                    } else if let Some(tag) = avail_tag {
                        (format!("Update {}", tag), true, CYAN)
                    } else {
                        (
                            "Update".to_string(),
                            false,
                            Color32::from_rgba_unmultiplied(146, 146, 153, 82),
                        )
                    };
                    // Reserve width for the right-side buttons so the left text truncates
                    // instead of overlapping them.
                    let pad_x = ui.spacing().button_padding.x * 2.0;
                    let rm_w = ui
                        .painter()
                        .layout_no_wrap(rm_lbl.to_string(), FontId::proportional(11.0), MUTED)
                        .size()
                        .x
                        + pad_x;
                    let upd_w = ui
                        .painter()
                        .layout_no_wrap(upd_lbl.clone(), FontId::proportional(11.0), upd_col)
                        .size()
                        .x
                        + pad_x;
                    let right_w = if is_external { 0.0 } else { rm_w + upd_w + ui.spacing().item_spacing.x };
                    let cur_ver = self.rt.block_on(self.state.versions.lock()).get(&e.name).cloned()
                        .or_else(|| e.version.clone())
                        .map(|version| short_engine_version(&version));
                    let active_pair = locks::lock_recover(&self.state.active_model).clone();
                    let supported = if installed && !gated && !is_external {
                        self.supported_models_for(&e.name)
                    } else {
                        Vec::new()
                    };
                    let (subtitle, sub_active) =
                        router::engine_subtitle(
    &e.name,
    running,
    active_pair.as_ref(),
    locks::lock_recover(&self.state.last_served).get(&e.name).cloned().as_deref(),
    &supported,
);
                    ui.horizontal(|ui| {
                        ui.add_space(34.0);
                        let left_w = (ui.available_width() - right_w - ui.spacing().item_spacing.x).max(30.0);
                        ui.allocate_ui_with_layout(Vec2::new(left_w, 20.0), Layout::left_to_right(Align::Center), |ui| {
                            if is_external && !installed {
                                ui.add(egui::Label::new(egui::RichText::new("Unavailable").size(11.0).monospace().color(MUTED)).truncate());
                            } else if is_external {
                                let (badge_txt, badge_col) = match ext_status {
                                    Some(router::ExternalStatus::Starting) => ("Starting…", CYAN_SUB),
                                    Some(router::ExternalStatus::Ready) => ("Ready", CYAN_SUB),
                                    Some(router::ExternalStatus::Stopping) => ("Stopping…", CYAN_SUB),
                                    None => ("Stopped", MUTED),
                                };
                                let line = match &e.model_id {
                                    Some(m) if ext_ready => format!("{badge_txt} · {m}"),
                                    _ => badge_txt.to_string(),
                                };
                                ui.add(egui::Label::new(egui::RichText::new(line).size(11.0).monospace().color(badge_col)).truncate());
                            } else if installed {
                                let line = match (cur_ver.as_deref(), subtitle.is_empty()) {
                                    (Some(v), false) => format!("{v} · {subtitle}"),
                                    (Some(v), true) => v.to_string(),
                                    (None, false) => subtitle.clone(),
                                    (None, true) => String::new(),
                                };
                                if !line.is_empty() {
                                    let sub_col = if sub_active { CYAN_SUB } else { MUTED };
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(line).size(11.0).monospace().color(sub_col),
                                        )
                                        .truncate(),
                                    );
                                }
                            } else if gated {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new("Requires Blackwell (sm_120)")
                                            .size(11.0)
                                            .monospace()
                                            .color(MUTED),
                                    )
                                    .truncate(),
                                );
                            } else {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new("Not installed")
                                            .size(11.0)
                                            .monospace()
                                            .color(MUTED),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                        if !is_external {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let rm_col = if confirming { DESTRUCTIVE } else { MUTED };
                            let rm_btn = ui.add(
                                egui::Button::new(egui::RichText::new(rm_lbl).size(11.0).color(rm_col))
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                            );
                            if rm_btn.clicked() {
                                if !confirming {
                                    self.remove_confirm = Some((e.name.clone(), Instant::now()));
                                } else {
                                    self.remove_confirm = None;
                                    self.removed_engines.insert(e.name.clone());
                                    let st = Arc::clone(&self.state);
                                    let nm = e.name.clone();
                                    let unotice = Arc::clone(&self.update_notice);
                                    self.rt.spawn(async move {
                                        if let Err(err) = router::remove_engine(st, nm.clone()).await {
                                            *locks::lock_recover(&unotice) = Some((format!("{}: remove failed: {}", nm, err), true));
                                        }
                                    });
                                    self.push_log(format!("{}: removed (model weights untouched)", e.name));
                                }
                            }
                            let upd_btn = ui.add_enabled(
                                upd_enabled,
                                egui::Button::new(egui::RichText::new(upd_lbl).size(11.0).color(upd_col))
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                            );
                            if upd_btn.clicked() {
                                let st = Arc::clone(&self.state);
                                let nm = e.name.clone();
                                if update::is_llama_repo(e.repo.as_deref()) {
                                    let unotice = Arc::clone(&self.update_notice);
                                    self.rt.spawn(async move {
                                        let msg = match update::run_llama_update(st, nm.clone()).await {
                                            Ok(tag) => (format!("{}: updated to {}", nm, tag), false),
                                            Err(err) => (format!("{}: update failed: {}", nm, err), true),
                                        };
                                        *locks::lock_recover(&unotice) = Some(msg);
                                    });
                                    self.push_log(format!("{}: updating via GitHub release zip...", e.name));
                                } else if e.update_cmd.is_some() {
                                    self.rt.spawn(update::run_update(st, nm));
                                    self.push_log(format!("{}: running update_cmd...", e.name));
                                } else if let Some(repo) = &e.repo {
                                    if let Err(err) = open_url(&format!("https://github.com/{}/releases/latest", repo)) {
                                        self.push_log(format!("{}: open_url failed: {}", e.name, err));
                                    }
                                }
                            }
                        });
                        }
                    });
                    if !is_external {
                    let det_open = !self.collapsed_engines.contains(&e.name);
                    {
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 18.0), Sense::click());
                        let p = ui.painter();
                        p.text(
                            egui::pos2(rect.left() + 34.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            "Serve args & cudart",
                            FontId::monospace(11.0),
                            MUTED,
                        );
                        let (cx, cy) = (rect.right() - 9.0, rect.center().y);
                        let st = Stroke::new(1.3_f32, if det_open { FG } else { MUTED });
                        let pts = if det_open {
                            [egui::pos2(cx - 3.5, cy - 2.0), egui::pos2(cx, cy + 2.0), egui::pos2(cx + 3.5, cy - 2.0)]
                        } else {
                            [egui::pos2(cx - 2.0, cy - 3.5), egui::pos2(cx + 2.0, cy), egui::pos2(cx - 2.0, cy + 3.5)]
                        };
                        p.line_segment([pts[0], pts[1]], st);
                        p.line_segment([pts[1], pts[2]], st);
                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            if det_open {
                                self.collapsed_engines.insert(e.name.clone());
                            } else {
                                self.collapsed_engines.remove(&e.name);
                            }
                        }
                    }
                    if det_open {
                        ui.add_space(8.0);
                        hairline(ui, 0.0);
                        ui.add_space(8.0);
                        egui::Frame::NONE
                            .inner_margin(Margin { left: 34, right: 0, top: 0, bottom: 0 })
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 7.0;
                                let profiles = self.engine_custom_args.get(&e.name);
                                let model_count = profiles.map(|p| p.keys().filter(|k| *k != "*").count()).unwrap_or(0);
                                let has_global = profiles.map(|p| p.contains_key("*")).unwrap_or(false);
                                let has = !profiles.is_none_or(BTreeMap::is_empty);
                                let preview = if !has {
                                    "None · click to add flags".to_string()
                                } else {
                                    let parts = [
                                        if model_count > 0 { Some(format!("{} model args", model_count)) } else { None },
                                        if has_global { Some("1 global arg".to_string()) } else { None },
                                    ];
                                    let joined = parts.into_iter().flatten().collect::<Vec<_>>().join(" · ");
                                    format!("{} · click to edit", joined)
                                };
                                let fr = egui::Frame::NONE
                                    .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 6))
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if has { Color32::from_rgba_unmultiplied(118, 179, 189, 87) } else { BORDER },
                                    ))
                                    .corner_radius(4.0)
                                    .inner_margin(Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            args_icon_box(ui, 22.0);
                                            let copy_w = (ui.available_width() - 48.0).max(40.0);
                                            ui.allocate_ui_with_layout(Vec2::new(copy_w, 28.0), Layout::top_down(Align::Min), |ui| {
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                ui.label(egui::RichText::new("Custom Serve Arguments").size(11.5).strong().color(FG));
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(preview)
                                                            .size(11.0)
                                                            .monospace()
                                                            .color(if has { CYAN_SUB } else { MUTED }),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                ui.label(egui::RichText::new("Edit ›").size(11.0).color(MUTED));
                                            });
                                        });
                                    });
                                let click = ui
                                    .interact(fr.response.rect, ui.scope_id().with(("args_btn", &e.name)), Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                                if click.clicked() {
                                    self.args_editor = Some((e.name.clone(), "*".to_string(), BTreeMap::new()));
                                }
                                self.cudart_bar(ui, &e.name, e.cudart_root.as_deref());
                            });
                    }
                    }
                    ui.add_space(12.0);
                    hairline(ui, 0.0);
                }
            });

        self.show_args_modal(ui.ctx());
        self.show_install_modal(ui.ctx());
        // Footer
        let avail = ui.available_height();
        if avail > 24.0 {
            ui.add_space(avail - 24.0);
        }
        ui.horizontal(|ui| {
            let (foot_txt, foot_col) = if let Some((msg, is_err, _)) = &self.engines_foot_flash {
                (msg.as_str(), if *is_err { DESTRUCTIVE } else { CYAN })
            } else {
                ("Model weights are never deleted", MUTED)
            };
            let right_w = ui
                .painter()
                .layout_no_wrap("GitHub Releases".to_string(), FontId::proportional(10.5), MUTED)
                .size()
                .x;
            let left_w = (ui.available_width() - right_w - ui.spacing().item_spacing.x).max(40.0);
            ui.allocate_ui_with_layout(Vec2::new(left_w, 16.0), Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(foot_txt)
                            .size(10.5)
                            .color(foot_col),
                    )
                    .truncate(),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(egui::RichText::new("GitHub Releases").size(10.5).color(MUTED));
            });
        });
    }

    /// View 3: Models (search + engine dropdown + bold header + quant note + open file location)
    pub(crate) fn view_models(&mut self, ui: &mut egui::Ui) {
        let refresh_scan = !self.scan_attempted;
        if refresh_scan {
            let mut roots = self.state.cfg.scan_roots.clone();
            roots.extend(self.scan_roots_extra.iter().cloned());
            let (results, truncated) = scan_discovered_capped(&roots);
            self.scan_results = results;
            self.scan_truncated = truncated;
            self.scan_attempted = true;
        }

        let installed_engines: HashSet<String> = self.state.cfg.engines.iter()
            .filter(|engine| self.is_installed(engine))
            .map(|engine| engine.name.clone())
            .collect();
        let ScannedCatalog {
            rows: discovered_rows,
            registered,
            catalog_ids,
        } = build_scanned_catalog(
            &self.state,
            &installed_engines,
            &self.engine_custom_args,
            &self.scan_results,
            &mut self.selected_model_engine,
        );
        if refresh_scan {
            self.state.register_models(registered);
        }

        let mut rows: Vec<(config::EngineCfg, config::ModelCfg, bool, Option<String>, String, bool)> =
            Vec::new();
        for (i, e) in self.state.cfg.engines.iter().enumerate() {
            if !router::effective_enabled(&self.state, e) { continue; }
            let running = self.running.get(i).copied().unwrap_or(false);
            for m in &e.models {
                let path = m.path.clone().or_else(|| extract_model_path(e));
                let quant = infer_quant_note(&m.id, path.as_deref(), e);
                rows.push((e.clone(), m.clone(), running, path, quant, false));
            }
        }
        for discovered in discovered_rows {
            let running = self.is_engine_running(&discovered.engine.name);
            rows.push((
                discovered.engine,
                discovered.model,
                running,
                Some(discovered.path),
                discovered.quant,
                true,
            ));
        }

        let q = self.model_search.trim().to_lowercase();
        let filtered: Vec<_> = rows
            .into_iter()
            .filter(|(e, m, _, _, quant, _)| {
                let match_eng = self.model_engine_filter == "all" || e.name == self.model_engine_filter;
                let match_q = q.is_empty()
                    || m.id.to_lowercase().contains(&q)
                    || quant.to_lowercase().contains(&q)
                    || e.name.to_lowercase().contains(&q);
                match_eng && match_q
            })
            .collect();

        let shown = filtered.len();
        let total_gb: f64 = filtered.iter().map(|(_, m, _, _, _, _)| m.size_gib).sum();
        let summary = format!(
            "{} model{} · {:.1} GB",
            shown,
            if shown == 1 { "" } else { "s" },
            total_gb
        );

        self.back_header(ui, &summary, false);
        if self.scan_truncated {
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("Scan truncated (10s / 20k entry cap reached)")
                        .size(10.5)
                        .color(DESTRUCTIVE),
                );
            });
        }
        egui::Frame::NONE
            .inner_margin(Margin { left: 10, right: 10, top: 8, bottom: 8 })
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let search_w = (ui.available_width() - 132.0).max(80.0);
                    let resp = egui::Frame::NONE
                        .fill(Color32::from_rgb(26, 26, 29))
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(4.0)
                        .inner_margin(Margin::symmetric(7, 4))
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.model_search)
                                    .frame(egui::Frame::NONE)
                                    .hint_text("Search models...")
                                    .desired_width((search_w - 16.0).max(64.0)),
                            )
                        })
                        .inner;
                    if self.focus_model_search {
                        resp.request_focus();
                        self.focus_model_search = false;
                    }
                    let add_btn = ui
                        .add_sized(
                            Vec2::splat(24.0),
                            egui::Button::new(egui::RichText::new("+").size(14.0).color(MUTED))
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(4.0),
                        )
                        .on_hover_text("Tambah scan root (picker)");
                    if add_btn.clicked() {
                        if let Some(p) = self.rt.block_on(rfd::AsyncFileDialog::new().pick_folder()) {
                            let new_root = p.path().to_string_lossy().into_owned();
                            let norm = |s: &str| s.trim_end_matches(|c| c == '\\' || c == '/').to_ascii_lowercase();
                            let new_norm = norm(&new_root);
                            let mut all_roots = self.state.cfg.scan_roots.clone();
                            all_roots.extend(self.scan_roots_extra.iter().cloned());
                            if all_roots.iter().any(|r| norm(r) == new_norm) {
                                self.models_foot_flash = Some((format!("Root already exists: {}", p.path().display()), Instant::now()));
                            } else {
                                all_roots.push(new_root.clone());
                                let val = toml::Value::Array(
                                    all_roots.into_iter().map(toml::Value::String).collect(),
                                );
                                let flash = match crate::toml_edit::set_top_level_field(&self.state.cfg_path, "scan_roots", &val) {
                                    Ok(()) => format!("Root saved: {}", p.path().display()),
                                    Err(e) => format!("Root added (save failed: {e})"),
                                };
                                self.scan_roots_extra.push(new_root);
                                self.scan_attempted = false;
                                self.models_foot_flash = Some((flash, Instant::now()));
                            }
                        }
                    }
                    let cur_lbl = if self.model_engine_filter == "all" {
                        "All engines".to_string()
                    } else {
                        self.model_engine_filter.clone()
                    };
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(26, 26, 29))
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(4.0)
                        .inner_margin(Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            egui::ComboBox::from_id_salt("model_engine_filter")
                                .width(84.0)
                                .selected_text(egui::RichText::new(cur_lbl.as_str()).size(10.5))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.model_engine_filter, "all".to_string(), "All engines");
                                    for e in self.state.cfg.engines.iter().filter(|e| e.kind == config::EngineKind::Llama) {
                                        ui.selectable_value(&mut self.model_engine_filter, e.name.clone(), &e.name);
                                    }
                                });
                        });
                });
            });
        hairline(ui, 0.0);
        ui.add_space(6.0);

        let models_list_h = (ui.available_height() - 30.0).max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("models_list")
            .max_height(models_list_h)
            .show(ui, |ui| {
                if filtered.is_empty() {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        ui.label(egui::RichText::new("No models match current filter").size(11.5).color(MUTED));
                    });
                } else {
                    let active_snapshot = locks::lock_recover(&self.state.active_model).clone();
                    let serve_busy = self.serving_busy.load(Ordering::Relaxed);
                    for (e, m, running, path, quant, _) in &filtered {
                        let compat = if m.non_routable {
                            Vec::new()
                        } else {
                            self.compatible_engines_for(&m.id, path.as_deref())
                        };
                        let chosen_eng = if compat.is_empty() {
                            e.clone()
                        } else {
                            let sel_name = self
                                .selected_model_engine
                                .get(&m.id)
                                .filter(|name| compat.iter().any(|c| &c.name == *name))
                                .cloned()
                                .unwrap_or_else(|| compat[0].name.clone());
                            self.selected_model_engine.insert(m.id.clone(), sel_name.clone());
                            compat
                                .iter()
                                .find(|c| c.name == sel_name)
                                .cloned()
                                .unwrap_or_else(|| compat[0].clone())
                        };

                        let row_active = if let Some((am, ae)) = &active_snapshot {
                            self.is_engine_running(ae)
                                && am == &m.id
                                && (ae == &e.name || compat.iter().any(|c| &c.name == ae))
                        } else {
                            *running && !m.non_routable
                        };
                        let uses_model_preset = chosen_eng.args.iter().any(|arg| arg == "--models-preset");
                        let can_serve = !m.non_routable
                            && !compat.is_empty()
                            && (path.is_some() || uses_model_preset);
                        ui.add_space(6.0);
                        // Primary line: model name (bold) + Active badge --- size + Serve + open location button
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            let size_txt = format!("{:.1} GB", m.size_gib);
                            let size_w = ui
                                .painter()
                                .layout_no_wrap(size_txt, FontId::monospace(11.0), MUTED)
                                .size()
                                .x;
                            let serve_w = if can_serve { 42.0 + ui.spacing().item_spacing.x } else { 0.0 };
                            let right_w = 22.0 + serve_w + size_w + 26.0;
                            let badge_w = if row_active {
                                ui.painter()
                                    .layout_no_wrap("Active".to_string(), FontId::proportional(9.5), CYAN)
                                    .size()
                                    .x
                                    + 10.0
                                    + ui.spacing().item_spacing.x
                            } else {
                                0.0
                            };
                            let left_w = (ui.available_width() - right_w - badge_w).max(40.0);
                            ui.allocate_ui_with_layout(Vec2::new(left_w, 20.0), Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(&m.id).size(11.5).strong().color(FG))
                                        .truncate(),
                                );
                            });
                            ui.add_space(4.0);
                            if row_active {
                                badge(
                                    ui,
                                    "Active",
                                    Color32::from_rgba_unmultiplied(118, 179, 189, 36),
                                    CYAN,
                                );
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add_space(10.0);
                                let has_path = path.is_some();
                                let tip = path
                                    .as_deref()
                                    .map(|p| format!("Open file location: {}", p))
                                    .unwrap_or_else(|| "No local path configured".to_string());
                                let (frect, fresp) = ui.allocate_exact_size(
                                    Vec2::splat(22.0),
                                    if has_path { Sense::click() } else { Sense::hover() },
                                );
                                if has_path && fresp.hovered() {
                                    ui.painter().rect_filled(frect, 4.0, SECONDARY);
                                    ui.painter().rect_stroke(frect, 4.0, Stroke::new(1.0_f32, BORDER), egui::StrokeKind::Middle);
                                }
                                let fcol = if !has_path {
                                    Color32::from_rgba_unmultiplied(146, 146, 153, 80)
                                } else if fresp.hovered() {
                                    FG
                                } else {
                                    MUTED
                                };
                                paint_glyph(ui.painter(), frect.shrink(4.0), Glyph::Folder, fcol);
                                let open_btn = fresp.on_hover_text(tip);
                                if has_path && open_btn.clicked() {
                                    if let Some(p) = path {
                                        let msg = match open_in_explorer(p, true) {
                                            Ok(()) => format!("Explorer -> {}", p),
                                            Err(err) => err,
                                        };
                                        self.models_foot_flash = Some((msg, Instant::now()));
                                    }
                                }
                                if can_serve {
                                    let sbtn = ui.add_enabled_ui(!serve_busy, |ui| {
                                        ui.add_sized(
                                            Vec2::new(42.0, 18.0),
                                            egui::Button::new(egui::RichText::new("Serve").size(10.0).color(CYAN))
                                                .fill(SECONDARY)
                                                .stroke(Stroke::new(
                                                    1.0_f32,
                                                    Color32::from_rgba_unmultiplied(118, 179, 189, 85),
                                                ))
                                                .corner_radius(4.0),
                                        )
                                    });
                                    if sbtn.inner.clicked() {
                                        self.serve_model_on_engine(chosen_eng.clone(), m.id.clone(), path.clone());
                                    }
                                }
                                ui.label(
                                    egui::RichText::new(format!("{:.1} GB", m.size_gib))
                                        .size(11.0)
                                        .monospace()
                                        .color(MUTED),
                                );
                            });
                        });

                        // Secondary line: quant · engine (mockup layout)
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            let missing = path.as_deref().map(|p| !Path::new(p).exists()).unwrap_or(false);
                            if missing {
                                badge(
                                    ui,
                                    "missing",
                                    Color32::from_rgba_unmultiplied(179, 98, 98, 36),
                                    Color32::from_rgb(224, 106, 106),
                                );
                            }
                            if m.non_routable {
                                badge(
                                    ui,
                                    "catalog-only",
                                    Color32::from_rgba_unmultiplied(179, 138, 118, 36),
                                    Color32::from_rgb(224, 176, 106),
                                );
                            }
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} · {}",
                                    if quant.ends_with(" · GGUF") { &quant[..quant.len() - 7] } else { quant },
                                    chosen_eng.name
                                ))
                                .size(10.5)
                                .monospace()
                                .color(MUTED),
                            );
                            if compat.len() > 1 {
                                egui::ComboBox::from_id_salt(("model_eng_pick_meta", &m.id))
                                    .selected_text(egui::RichText::new(&chosen_eng.name).size(10.0).color(FG))
                                    .show_ui(ui, |ui| {
                                        let sel = self.selected_model_engine.get_mut(&m.id).unwrap();
                                        for ce in &compat {
                                            ui.selectable_value(sel, ce.name.clone(), &ce.name);
                                        }
                                    });
                            }
                            ui.add_space(10.0);
                        });
                        ui.add_space(6.0);
                        hairline(ui, 0.0);
                    }
                }
                let registered_models = locks::read_recover(&self.state.registered_models);
                let unattached: Vec<DiscModel> = self.scan_results.iter()
                    .filter(|d| !catalog_ids.contains(&d.id) && !registered_models.contains_key(&d.id))
                    .cloned().collect();
                if !unattached.is_empty() {
                    ui.add_space(6.0);
                    hairline(ui, 4.0);
                    let txt = unattached
                        .iter()
                        .map(|d| {
                            let kind = if d.kind.eq_ignore_ascii_case("gguf") {
                                "GGUF"
                            } else {
                                d.kind
                            };
                            format!("{} ({} {:.1} GB)", d.id, kind, d.size_gib)
                        })
                        .collect::<Vec<_>>()
                        .join(" · ");
                    egui::Frame::NONE
                        .inner_margin(Margin::symmetric(10, 0))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!("DISCOVERED · UNATTACHED: {}", txt))
                                    .size(9.5)
                                    .monospace()
                                    .color(MUTED),
                            );
                        });
                }
            });

        let avail = ui.available_height();
        if avail > 24.0 {
            ui.add_space(avail - 24.0);
        }
        hairline(ui, 0.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            let (foot_txt, foot_col) = if let Some((msg, _)) = &self.models_foot_flash {
                (msg.as_str(), CYAN)
            } else {
                (summary.as_str(), MUTED)
            };
            let right_w = ui
                .painter()
                .layout_no_wrap("Ctrl+F search".to_string(), FontId::monospace(10.0), MUTED)
                .size()
                .x;
            let left_w = (ui.available_width() - right_w - ui.spacing().item_spacing.x - 10.0).max(40.0);
            ui.allocate_ui_with_layout(Vec2::new(left_w, 16.0), Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(foot_txt).size(10.0).monospace().color(foot_col))
                        .truncate(),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Ctrl+F search").size(10.0).monospace().color(MUTED));
            });
        });
    }

    /// View 4: Log (plain CLI stream, no cards, Show in Explorer + Clear Log footer)
    pub(crate) fn view_log(&mut self, ui: &mut egui::Ui) {
        self.back_header(ui, "Log", true);
        ui.add_space(4.0);

        let stream_h = (ui.available_height() - 36.0).max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("plain_cli_log")
            .max_height(stream_h)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if self.log_text.is_empty() {
                    ui.label(egui::RichText::new("(log kosong)").size(10.5).monospace().color(MUTED));
                } else {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&self.log_text)
                                .size(10.5)
                                .monospace()
                                .color(LOG_FG),
                        )
                        .wrap()
                        .selectable(true),
                    );
                }
            });

        let avail = ui.available_height();
        if avail > 54.0 {
            ui.add_space(avail - 54.0);
        }
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{} · max 1 MB", format_bytes(self.log_bytes)))
                    .size(10.0)
                    .monospace()
                    .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("Clear Log").size(10.5).color(FG))
                            .fill(SECONDARY)
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(4.0),
                    )
                    .clicked()
                {
                    self.clear_logs();
                }
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("Show in Explorer").size(10.5).color(FG))
                            .fill(SECONDARY)
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(4.0),
                    )
                    .clicked()
                {
                    if let Err(err) = std::fs::create_dir_all(&self.logs_dir) {
                        self.push_log(format!("Explorer error: {err}"));
                    } else if let Err(err) = open_in_explorer(&self.logs_dir.to_string_lossy(), false) {
                        self.push_log(err);
                    }
                }
            });
        });
    }

    /// View 5: Memory & Process (unified dual-series stock-style live area chart + aligned process list)
    pub(crate) fn view_processes(&mut self, ui: &mut egui::Ui) {
        let active = self.running.iter().filter(|r| **r).count();
        self.back_header(ui, &format!("{} active · 60s", active), false);
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .id_salt("processes_view_scroll")
            .show(ui, |ui| {
                let ram_total = self.sys.total_memory().max(1) as f64 / GIB;
                let ram_used = self.sys.used_memory() as f64 / GIB;
                let ram_pct = memory_pct(ram_used, ram_total);
                let vram = *locks::lock_recover(&self.vram);
                let (vram_used, vram_total, vram_pct) = match vram {
                    Some((u, t)) => (u, t, memory_pct(u, t.max(0.001))),
                    None => (0.0, 0.0, 0.0),
                };

                // Unified Live Dual-Series Stock Chart Card
                egui::Frame::NONE
                    .fill(card())
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(4.0)
                    .inner_margin(Margin::symmetric(12, 11))
                    .show(ui, |ui| {
                        // Single-line ticker header
                        ui.horizontal(|ui| {
                            let (d1, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                            ui.painter().circle_filled(d1.center(), 3.5, DESTRUCTIVE);
                            ui.label(egui::RichText::new("VRAM").size(10.0).strong().color(MUTED));
                            ui.label(
                                egui::RichText::new(format!("{:.0}%", vram_pct))
                                    .size(16.5)
                                    .strong()
                                    .monospace()
                                    .color(DESTRUCTIVE),
                            );
                            if vram_total > 0.0 {
                                ui.label(
                                    egui::RichText::new(format!("{:.1}/{:.0}G", vram_used, vram_total))
                                        .size(10.0)
                                        .monospace()
                                        .color(MUTED),
                                );
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    egui::RichText::new(format!("{:.1}/{:.0}G", ram_used, ram_total))
                                        .size(10.0)
                                        .monospace()
                                        .color(MUTED),
                                );
                                ui.label(
                                    egui::RichText::new(format!("{:.0}%", ram_pct))
                                        .size(16.5)
                                        .strong()
                                        .monospace()
                                        .color(CYAN),
                                );
                                ui.label(egui::RichText::new("RAM").size(10.0).strong().color(MUTED));
                                let (d2, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                                ui.painter().circle_filled(d2.center(), 3.5, CYAN);
                            });
                        });

                        ui.add_space(8.0);
                        paint_dual_stock_chart(ui, &self.vram_hist, &self.ram_hist);
                    });

                ui.add_space(10.0);
                // Throughput (live /slots telemetry + router-observed final timings)
                {
                    let (prefill_pts, decode_vals, last_prompt_n, last_cache_n, has_tps) = {
                        let h = locks::lock_recover(&self.state.tps_hist);
                        (
                            h.prefill.iter().copied().collect::<Vec<_>>(),
                            h.decode.iter().copied().collect::<Vec<_>>(),
                            h.last_prompt_n,
                            h.last_cache_n,
                            !h.is_empty(),
                        )
                    };
                    let tps_meta: Option<(String, String)> =
                        locks::lock_recover(&self.state.tps_last_meta).clone();
                    let tps_live = *locks::lock_recover(&self.state.tps_live);
                    egui::Frame::NONE
                        .fill(card())
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(4.0)
                        .inner_margin(Margin::symmetric(12, 11))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("THROUGHPUT").size(10.0).strong().color(MUTED),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let count_txt = if !has_tps {
                                        format!("live /slots · :{}", self.state.cfg.router.port)
                                    } else {
                                        format!("pp {} · tg {}", prefill_pts.len(), decode_vals.len())
                                    };
                                    ui.label(
                                        egui::RichText::new(count_txt)
                                            .size(9.5)
                                            .monospace()
                                            .color(MUTED),
                                    );
                                    match tps_live.phase {
                                        router::LivePhase::Idle => {}
                                        router::LivePhase::Prefill => {
                                            ui.label(
                                                egui::RichText::new("LIVE · PP")
                                                    .size(9.5)
                                                    .strong()
                                                    .monospace()
                                                    .color(CYAN),
                                            );
                                            let (d, _) = ui.allocate_exact_size(
                                                Vec2::splat(6.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().circle_filled(d.center(), 3.0, CYAN);
                                        }
                                        router::LivePhase::Decode => {
                                            ui.label(
                                                egui::RichText::new("LIVE · TG")
                                                    .size(9.5)
                                                    .strong()
                                                    .monospace()
                                                    .color(DESTRUCTIVE),
                                            );
                                            let (d, _) = ui.allocate_exact_size(
                                                Vec2::splat(6.0),
                                                Sense::hover(),
                                            );
                                            ui.painter()
                                                .circle_filled(d.center(), 3.0, DESTRUCTIVE);
                                        }
                                    }
                                });
                            });
                            if has_tps {
                                ui.add_space(6.0);
                                let mean = |iter: &mut dyn Iterator<Item = f32>| -> Option<f32> {
                                    let (sum, n) =
                                        iter.fold((0.0_f32, 0usize), |(s, c), v| (s + v, c + 1));
                                    (n > 0).then(|| sum / n as f32)
                                };
                                let prefill_avg = mean(
                                    &mut prefill_pts
                                        .iter()
                                        .filter(|p| p.prompt_n >= 16 && p.tps > 0.0)
                                        .map(|p| p.tps),
                                )
                                .or_else(|| {
                                    mean(&mut prefill_pts.iter().filter(|p| p.tps > 0.0).map(|p| p.tps))
                                });
                                let decode_avg = mean(
                                    &mut decode_vals.iter().copied().filter(|&v| v > 0.0),
                                );
                                let prefill_vals: Vec<f32> =
                                    prefill_pts.iter().map(|p| p.tps).collect();
                                let last_prefill =
                                    prefill_pts.last().map(|p| p.tps).unwrap_or(0.0);
                                let last_decode = decode_vals.last().copied().unwrap_or(0.0);

                                let paint_series_header = |ui: &mut egui::Ui,
                                                           label: &str,
                                                           val: f32,
                                                           avg: Option<f32>,
                                                           avg_prec: usize,
                                                           col: Color32| {
                                    ui.horizontal(|ui| {
                                        let (d, _) =
                                            ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                                        ui.painter().circle_filled(d.center(), 3.5, col);
                                        ui.label(
                                            egui::RichText::new(label)
                                                .size(10.0)
                                                .strong()
                                                .color(MUTED),
                                        );
                                        ui.label(
                                            egui::RichText::new(if val > 0.0 {
                                                format!("{:.1}", val)
                                            } else {
                                                "—".into()
                                            })
                                            .size(13.5)
                                            .strong()
                                            .monospace()
                                            .color(col),
                                        );
                                        ui.label(
                                            egui::RichText::new("t/s")
                                                .size(9.5)
                                                .monospace()
                                                .color(MUTED),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.label(
                                                egui::RichText::new(match avg {
                                                    Some(v) => format!("avg {:.*}", avg_prec, v),
                                                    None => "avg —".into(),
                                                })
                                                .size(9.5)
                                                .monospace()
                                                .color(MUTED),
                                            );
                                        });
                                    });
                                };

                                // Top Panel — Prefill (CYAN)
                                paint_series_header(ui, "PREFILL", last_prefill, prefill_avg, 0, CYAN);
                                paint_tps_panel(ui, &prefill_vals, CYAN, false);
                                ui.add_space(4.0);
                                // Bottom Panel — Decode (DESTRUCTIVE)
                                paint_series_header(
                                    ui,
                                    "DECODE",
                                    last_decode,
                                    decode_avg,
                                    1,
                                    DESTRUCTIVE,
                                );
                                paint_tps_panel(ui, &decode_vals, DESTRUCTIVE, true);
                                ui.add_space(6.0);
                                if let Some((model, engine)) = &tps_meta {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(format!("{} · {}", model, engine))
                                                .size(9.5)
                                                .monospace()
                                                .color(MUTED),
                                        )
                                        .truncate(),
                                    );
                                }
                                match tps_live.phase {
                                    router::LivePhase::Prefill => {
                                        let txt = if tps_live.prompt_total > 0 {
                                            format!(
                                                "prefill {}/{} tok · cache {}",
                                                tps_live.prompt_n,
                                                tps_live.prompt_total,
                                                tps_live.cache_n
                                            )
                                        } else {
                                            format!(
                                                "prefill {} tok · cache {}",
                                                tps_live.prompt_n, tps_live.cache_n
                                            )
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(txt)
                                                    .size(9.5)
                                                    .monospace()
                                                    .color(CYAN),
                                            )
                                            .truncate(),
                                        );
                                    }
                                    router::LivePhase::Decode => {
                                        let total_prompt = tps_live
                                            .prompt_total
                                            .max(tps_live.prompt_n.saturating_add(tps_live.cache_n));
                                        let txt = if total_prompt > 0 {
                                            let cache_pct = (tps_live.cache_n as f32
                                                / total_prompt as f32)
                                                * 100.0;
                                            format!(
                                                "decode {} tok · cache {}/{} ({:.0}%)",
                                                tps_live.n_decoded,
                                                tps_live.cache_n,
                                                total_prompt,
                                                cache_pct
                                            )
                                        } else {
                                            format!("decode {} tok", tps_live.n_decoded)
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(txt)
                                                    .size(9.5)
                                                    .monospace()
                                                    .color(DESTRUCTIVE),
                                            )
                                            .truncate(),
                                        );
                                    }
                                    router::LivePhase::Idle => {
                                        let total_prompt =
                                            last_prompt_n.saturating_add(last_cache_n);
                                        if total_prompt > 0 {
                                            let cache_pct = (last_cache_n as f32
                                                / total_prompt as f32)
                                                * 100.0;
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(format!(
                                                        "cache {}/{} ({:.0}%) · prefill {} tok",
                                                        last_cache_n,
                                                        total_prompt,
                                                        cache_pct,
                                                        last_prompt_n
                                                    ))
                                                    .size(9.5)
                                                    .monospace()
                                                    .color(MUTED),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    }
                                }
                            } else {
                                ui.add_space(12.0);
                                let empty_txt = match tps_live.phase {
                                    router::LivePhase::Prefill if tps_live.prompt_total > 0 => {
                                        format!(
                                            "Prefilling {}/{} tok…",
                                            tps_live.prompt_n, tps_live.prompt_total
                                        )
                                    }
                                    router::LivePhase::Prefill => "Prefilling…".to_string(),
                                    router::LivePhase::Decode => {
                                        format!("Decoding {} tok…", tps_live.n_decoded)
                                    }
                                    router::LivePhase::Idle => format!(
                                        "Waiting for inference (live /slots + :{})",
                                        self.state.cfg.router.port
                                    ),
                                };
                                ui.label(
                                    egui::RichText::new(empty_txt)
                                        .size(11.0)
                                        .color(if tps_live.phase == router::LivePhase::Idle {
                                            MUTED
                                        } else {
                                            FG
                                        }),
                                );
                                ui.add_space(12.0);
                            }
                        });
                }

                ui.add_space(12.0);
                // Processes list header
                let installed_engines: Vec<(usize, config::EngineCfg)> = self
                    .state
                    .cfg
                    .engines
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        self.is_installed(e) && router::effective_enabled(&self.state, e)
                    })
                    .map(|(i, e)| (i, e.clone()))
                    .collect();
                let running_installed = installed_engines
                    .iter()
                    .filter(|(i, _)| self.running.get(*i).copied().unwrap_or(false))
                    .count();

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("PROCESSES").size(10.0).strong().color(MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} of {} running",
                                running_installed,
                                installed_engines.len()
                            ))
                            .size(10.5)
                            .monospace()
                            .color(MUTED),
                        );
                    });
                });
                ui.add_space(6.0);

                egui::Frame::NONE
                    .fill(card())
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(4.0)
                    .inner_margin(Margin::symmetric(11, 4))
                    .show(ui, |ui| {
                        for (idx, (i, e)) in installed_engines.iter().enumerate() {
                            let running = self.running.get(*i).copied().unwrap_or(false);
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                let (dr, _) =
                                    ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                                let dot_col = if running {
                                    CYAN
                                } else {
                                    Color32::from_rgba_unmultiplied(146, 146, 153, 115)
                                };
                                ui.painter().circle_filled(dr.center(), 3.5, dot_col);
                                ui.add_space(6.0);
                                ui.label(egui::RichText::new(&e.name).size(11.5).strong().color(FG));
                                ui.add_space(8.0);
                                let right_w = ui.available_width().max(40.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(right_w, 16.0),
                                    Layout::right_to_left(Align::Center),
                                    |ui| {
                                        let sub = if running {
                                            let active_m = locks::lock_recover(&self.state.active_model)
                                                .clone()
                                                .and_then(|(m, eng)| {
                                                    if eng == e.name { Some(m) } else { None }
                                                });
                                            let m = active_m
                                                .as_deref()
                                                .or_else(|| e.models.first().map(|m| m.id.as_str()))
                                                .unwrap_or("active");
                                            format!(":{} · {}", e.port, m)
                                        } else {
                                            format!(":{} · idle", e.port)
                                        };
                                        let resp = ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&sub)
                                                    .size(9.5)
                                                    .monospace()
                                                    .color(MUTED),
                                            )
                                            .truncate(),
                                        );
                                        if running {
                                            resp.on_hover_text(&sub);
                                        }
                                    },
                                );
                            });
                            ui.add_space(5.0);
                            if idx + 1 < installed_engines.len() {
                                hairline(ui, 0.0);
                            }
                        }
                    });
            });

    }
}
