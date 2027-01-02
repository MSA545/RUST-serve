#![windows_subsystem = "windows"]
mod admin;
mod audit;
mod config;
mod custom_args;
mod detect;
mod discover;
mod engine;
mod job;
mod locks;
mod memcap;
mod probe;
mod router;
mod scan;
mod toml_edit;
mod update;
mod ui;

use router::resolve_launch_path;
use crate::scan::DiscModel;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Align, Color32, FontId, Layout, Margin, Mesh, Pos2, CornerRadius, Sense, Stroke, Vec2};

// Matte charcoal theme tokens
const BG: Color32 = Color32::from_rgb(32, 32, 34);            // #202022
fn card() -> Color32 { Color32::from_rgba_unmultiplied(38, 42, 52, 200) }
const SECONDARY: Color32 = Color32::from_rgb(47, 47, 51);     // #2f2f33
const ACCENT: Color32 = Color32::from_rgb(54, 54, 59);        // #36363b
const BORDER: Color32 = Color32::from_rgb(50, 50, 54);        // subtle rgba(255,255,255,0.08) on #202022
const BORDER_STRONG: Color32 = Color32::from_rgb(68, 68, 74); // subtle rgba(255,255,255,0.14) on #202022
const FG: Color32 = Color32::from_rgb(230, 230, 233);         // #e6e6e9
const MUTED: Color32 = Color32::from_rgb(186, 186, 192);      // #babac0 — brighter for contrast
const LOG_FG: Color32 = Color32::from_rgb(200, 200, 206);     // #c8c8ce
const CYAN: Color32 = Color32::from_rgb(118, 179, 189);       // #76b3bd (--chart-1)
const CYAN_SUB: Color32 = Color32::from_rgb(138, 170, 181);   // #8aaab5 (--sidebar-primary)
const DESTRUCTIVE: Color32 = Color32::from_rgb(212, 115, 108);// #d4736c (--destructive)
const GIB: f64 = 1073741824.0;
const MEM_HIST_LEN: usize = 60;

const ICO_LLAMA: &[u8] = include_bytes!("../assets/icons/llama.png");
const ICO_EXLLAMAV3: &[u8] = include_bytes!("../assets/icons/exllamav3.png");
const ICO_MAYA: &[u8] = include_bytes!("../assets/icons/maya.png");
const ICO_BASALT: &[u8] = include_bytes!("../assets/icons/basalt.png");
const ICO_STRATA: &[u8] = include_bytes!("../assets/icons/strata.png");
const ICO_EXTERNAL: &[u8] = include_bytes!("../assets/icons/external.png");

#[derive(PartialEq, Clone, Copy)]
enum View {
    Panel,
    Engines,
    Models,
    Log,
    Processes,
}

#[derive(PartialEq, Clone, Copy)]
enum EngineFilter {
    All,
    Installed,
}

pub(crate) struct InstallModalState {
    pub(crate) engine: String,
    pub(crate) engine_dir: String,
    pub(crate) cudart_dir: String,
}

struct ServeApp {
    state: Arc<router::AppState>,
    view: View,
    sys: sysinfo::System,
    rt: tokio::runtime::Handle,
    last_refresh: Instant,
    running: Vec<bool>,
    vram: Arc<std::sync::Mutex<Option<(f64, f64)>>>,
    vram_hist: VecDeque<f32>,
    ram_hist: VecDeque<f32>,
    icons: HashMap<&'static str, egui::TextureHandle>,
    cudart_bufs: Arc<std::sync::Mutex<HashMap<String, String>>>,
    cap_status: Option<String>,
    // Engines view state
    eng_filter: EngineFilter,
    updates_checked: bool,
    checking_updates: Arc<AtomicBool>,
    remove_confirm: Option<(String, Instant)>,
    removed_engines: HashSet<String>,
    selected_model_engine: HashMap<String, String>,
    update_notice: Arc<std::sync::Mutex<Option<(String, bool)>>>,
    engines_foot_flash: Option<(String, bool, Instant)>,
    install_modal: Option<InstallModalState>,
    // Models view state
    model_search: String,
    model_engine_filter: String,
    focus_model_search: bool,
    models_foot_flash: Option<(String, Instant)>,
    scan_results: Vec<DiscModel>,
    scan_attempted: bool,
    scan_truncated: bool,
    collapsed_engines: HashSet<String>,
    engine_custom_args: custom_args::CustomArgs,
    /// Profile-aware args editor: (engine, active selection, per-profile drafts).
    /// Selection is `"*"`, a profile key, or `"+ New"`. Drafts retain unsaved
    /// edits while the modal is open; Cancel/Escape discards them.
    args_editor: Option<(String, String, BTreeMap<String, String>)>,
    scan_roots_extra: Vec<String>,
    serving_busy: Arc<AtomicBool>,
    serve_notice: Arc<std::sync::Mutex<Option<(String, bool, bool)>>>,
    // Log view state
    app_logs: Vec<String>,
    log_text: String,
    log_bytes: u64,
    logs_dir: PathBuf,
}

impl ServeApp {
    fn new(
        ctx: &egui::Context,
        state: Arc<router::AppState>,
        rt: tokio::runtime::Handle,
        vram: Arc<std::sync::Mutex<Option<(f64, f64)>>>,
    ) -> Self {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();

        let ram_pct = memory_pct(sys.used_memory() as f64, sys.total_memory().max(1) as f64);
        let vram_pct = locks::lock_recover(&vram)
            .map(|(u, t)| memory_pct(u, t.max(0.001)))
            .unwrap_or(0.0);

        let mut icons = HashMap::new();
        for (k, bytes) in [
            ("llama", ICO_LLAMA),
            ("exllamav3", ICO_EXLLAMAV3),
            ("maya", ICO_MAYA),
            ("basalt", ICO_BASALT),
            ("strata", ICO_STRATA),
            ("external", ICO_EXTERNAL),
        ] {
            if let Some(tex) = decode_png_texture(ctx, k, bytes) {
                icons.insert(k, tex);
            }
        }

        let logs_dir = state
            .cfg_path
            .parent()
            .map(|p| p.join("logs"))
            .unwrap_or_else(|| PathBuf::from("logs"));

        let mut app_logs = Vec::new();
        app_logs.push(format!(
            "{} serve-win: router listening on http://127.0.0.1:{} ({})",
            now_stamp(),
            state.cfg.router.port,
            if state.cfg.router.auto_swap { "auto-swap, best-effort drain" } else { "co-serving" }
        ));
        let engine_custom_args = locks::read_recover(&state.custom_args).clone();
        let engine_count = state.cfg.engines.len();

        let mut app = Self {
            state,
            view: View::Panel,
            sys,
            rt,
            last_refresh: Instant::now() - Duration::from_secs(2),
            running: vec![false; engine_count],
            vram,
            vram_hist: VecDeque::from(vec![vram_pct; 12]),
            ram_hist: VecDeque::from(vec![ram_pct; 12]),
            icons,
            cudart_bufs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cap_status: None,
            eng_filter: EngineFilter::All,
            updates_checked: false,
            checking_updates: Arc::new(AtomicBool::new(false)),
            remove_confirm: None,
            removed_engines: HashSet::new(),
            selected_model_engine: HashMap::new(),
            update_notice: Arc::new(std::sync::Mutex::new(None)),
            engines_foot_flash: None,
            install_modal: None,
            model_search: String::new(),
            model_engine_filter: "all".to_string(),
            focus_model_search: false,
            models_foot_flash: None,
            scan_results: Vec::new(),
            scan_roots_extra: Vec::new(),
            scan_attempted: false,
            scan_truncated: false,
            collapsed_engines: HashSet::new(),
            engine_custom_args,
            args_editor: Option::None,
            serving_busy: Arc::new(AtomicBool::new(false)),
            serve_notice: Arc::new(std::sync::Mutex::new(None)),
            app_logs,
            log_text: String::new(),
            log_bytes: 0,
            logs_dir,
        };
        app.refresh_logs();
        app
    }

    fn is_installed(&self, e: &config::EngineCfg) -> bool {
        if self.removed_engines.contains(&e.name) {
            return false;
        }
        if !router::effective_enabled(&self.state, e) {
            return false;
        }
        let cmd = router::effective_cmd(&self.state, e);
        // External engines have no installable binary: a configured,
        // enabled cmd is enough to show Start/Stop. Update/Remove/Models/
        // Custom Args are gated on EngineKind::Llama in the UI.
        !cmd.trim().is_empty() && !cmd.contains("CHANGE-ME")
    }

    fn is_gated(&self, e: &config::EngineCfg) -> bool {
        e.hardware_gate.is_some() && !locks::read_recover(&self.state.routable).contains(&e.name)
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        self.app_logs.push(format!("{} serve-win: {}", now_stamp(), msg.into()));
        if self.app_logs.len() > 200 {
            self.app_logs.drain(0..self.app_logs.len() - 200);
        }
        if self.view == View::Log {
            self.refresh_logs();
        }
    }

    fn refresh_logs(&mut self) {
        let mut lines: Vec<String> = self.app_logs.clone();
        let mut total_bytes: u64 = self.app_logs.iter().map(|l| l.len() as u64 + 1).sum();

        for e in &self.state.cfg.engines {
            if let Some(p) = &e.log {
                if let Ok(meta) = std::fs::metadata(p) {
                    total_bytes += meta.len();
                }
                if let Some(tail) = read_log_tail_lines(p, 24) {
                    for l in tail {
                        lines.push(format!("[{}] {}", e.name, l));
                    }
                }
            }
            let upath = self.logs_dir.join(format!("{}-update.log", e.name));
            if let Ok(meta) = std::fs::metadata(&upath) {
                total_bytes += meta.len();
            }
            if let Some(tail) = read_log_tail_lines(&upath.to_string_lossy(), 8) {
                for l in tail {
                    lines.push(format!("[{}:update] {}", e.name, l));
                }
            }
        }

        self.log_text = lines.join("\n");
        self.log_bytes = total_bytes;
    }

    fn clear_logs(&mut self) {
        self.app_logs.clear();
        for e in &self.state.cfg.engines {
            if let Some(p) = &e.log {
                if Path::new(p).exists() {
                    let _ = std::fs::write(p, "");
                }
            }
            let upath = self.logs_dir.join(format!("{}-update.log", e.name));
            if upath.exists() {
                let _ = std::fs::write(&upath, "");
            }
        }
        self.log_text.clear();
        self.log_bytes = 0;
    }

    fn paint_engine_icon(&self, ui: &mut egui::Ui, e: &config::EngineCfg, size: f32, running: bool) {
        let find_icon = |name: &str| -> Option<&egui::TextureHandle> {
            self.icons
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v)
        };
        let fallback = match e.kind {
            config::EngineKind::Llama => "llama",
            config::EngineKind::External => "external",
        };
        let tex = e
            .icon
            .as_deref()
            .and_then(find_icon)
            .or_else(|| find_icon(e.name.as_str()))
            .or_else(|| find_icon(fallback));
        let installed = self.is_installed(e);
        let running = running && installed;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
        let rounding = if size <= 16.0 { 3.0 } else { 5.0 };
        if let Some(tex) = tex {
            let tint = if !installed {
                Color32::from_rgba_unmultiplied(180, 180, 185, 85)
            } else if running {
                Color32::WHITE
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 210)
            };
            let img = egui::Image::from_texture((tex.id(), Vec2::splat(size)))
                .corner_radius(CornerRadius::same(rounding as u8))
                .tint(tint);
            img.paint_at(ui, rect);
        } else {
            ui.painter().rect_filled(rect, rounding, card());
        }
        let border_col = if running && size > 16.0 {
            Color32::from_rgba_unmultiplied(CYAN.r(), CYAN.g(), CYAN.b(), 110)
        } else {
            BORDER
        };
        ui.painter().rect_stroke(rect, rounding, Stroke::new(1.0_f32, border_col), egui::StrokeKind::Middle);
    }

    fn back_header(&mut self, ui: &mut egui::Ui, right_text: &str, right_bold: bool) {
        ui.horizontal(|ui| {
            ui.style_mut().spacing.button_padding.x = 0.0;
            let back = ui.add(
                egui::Button::new(egui::RichText::new("‹  Back").size(15.0).color(MUTED))
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(4.0)
            );
            if back.clicked() {
                self.view = View::Panel;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let rt = if right_bold {
                    egui::RichText::new(right_text).size(13.5).strong().color(FG)
                } else {
                    egui::RichText::new(right_text).size(11.0).monospace().color(MUTED)
                };
                ui.label(rt);
            });
        });
        hairline(ui, 6.0);
    }
    fn compatible_engines_for(&self, model_id: &str, explicit_path: Option<&str>) -> Vec<config::EngineCfg> {
        let reg = locks::read_recover(&self.state.registered_models);
        router::compatible_engines_for_model(
            &self.state,
            &reg,
            model_id,
            explicit_path,
            &self.engine_custom_args,
        )
        .into_iter()
        .filter(|e| self.is_installed(e))
        .cloned()
        .collect()
    }

    fn supported_models_for(&self, engine_name: &str) -> Vec<router::SupportedModel> {
        let reg = locks::read_recover(&self.state.registered_models);
        router::supported_models_for_engine(&self.state, &reg, engine_name, &self.engine_custom_args)
    }
    fn is_engine_running(&self, engine_name: &str) -> bool {
        self.state
            .cfg
            .engines
            .iter()
            .position(|e| e.name == engine_name)
            .and_then(|idx| self.running.get(idx).copied())
            .unwrap_or(false)
    }

    fn serve_model_on_engine(&mut self, eng: config::EngineCfg, model_id: String, raw_path: Option<String>) {
        // Read-only effective-args computation for path resolution only;
        // spawn_and_wait recomputes the identical effective args.
        let effective = custom_args::effective_args(&eng, &model_id, raw_path.as_deref(), &self.engine_custom_args);
        let has_model = custom_args::custom_args_have_model_arg(&effective);
        let launch = if has_model {
            raw_path.as_deref().and_then(|p| resolve_launch_path(p, &model_id))
                .or_else(|| custom_args::extract_model_value(&effective))
        } else {
            raw_path
        };
        if has_model && launch.is_none() {
            let msg = format!("No shard .gguf found for {}", model_id);
            self.models_foot_flash = Some((msg.clone(), Instant::now()));
            self.engines_foot_flash = Some((msg.clone(), true, Instant::now()));
            self.push_log(msg);
            return;
        }
        self.trigger_manual_serve(eng, model_id, launch);
    }
    fn trigger_manual_serve(&mut self, eng: config::EngineCfg, model_id: String, path: Option<String>) {
        let eng = router::effective_engine_cfg(&self.state, &eng);
        // Read-only pre-check on effective args (including custom --ple), before
        let effective = custom_args::effective_args(&eng, &model_id, path.as_deref(), &self.engine_custom_args);
        if let Some(p) = &path {
            if let Some(missing) = router::missing_shards_with_ple(p, &effective) {
                let msg = format!("Shard hilang: {}", missing);
                self.models_foot_flash = Some((msg.clone(), Instant::now()));
                self.engines_foot_flash = Some((msg, true, Instant::now()));
                self.push_log(format!("{}: serve ditolak, {} tidak ada di disk", eng.name, missing));
                return;
            }
        }
        if self.serving_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let msg = format!("Serving {} on {}...", model_id, eng.name);
        self.models_foot_flash = Some((msg.clone(), Instant::now()));
        self.engines_foot_flash = Some((msg, false, Instant::now()));
        self.push_log(format!("{}: serving {}", eng.name, model_id));
        let st = Arc::clone(&self.state);
        let busy = Arc::clone(&self.serving_busy);
        let notice = Arc::clone(&self.serve_notice);
        self.rt.spawn(async move {
            struct BusyGuard(Arc<AtomicBool>);
            impl Drop for BusyGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _busy = BusyGuard(busy);
            let _swap = st.swap_lock.lock().await;
            let res = router::spawn_and_wait(&st, &eng, &model_id, path.as_deref()).await;
            let (msg, is_err) = match res {
                Ok(()) => (format!("{}: serving {} (:{})", eng.name, model_id, eng.port), false),
                Err((_, err)) => (format!("{}: serve failed: {}", eng.name, err), true),
            };
            *locks::lock_recover(&notice) = Some((msg, is_err, true));
        });
    }

    pub(crate) fn stop_all_engines(&mut self) {
        self.rt.block_on(self.state.mgr.stop_all());
        *locks::lock_recover(&self.state.active_model) = None;
        locks::lock_recover(&self.state.external_state).clear();
    }
}

impl eframe::App for ServeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui_glass::show_backdrop(ui, ui.max_rect());
        if self.view == View::Models && ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
            self.focus_model_search = true;
        }

        if let Some((_, t0)) = &self.remove_confirm {
            if t0.elapsed() >= Duration::from_secs(3) {
                self.remove_confirm = None;
            }
        }
        if let Some((_, t0)) = &self.models_foot_flash {
            if t0.elapsed() >= Duration::from_secs(3) {
                self.models_foot_flash = None;
            }
        }
        if let Some((_, _, t0)) = &self.engines_foot_flash {
            if t0.elapsed() >= Duration::from_secs(6) {
                self.engines_foot_flash = None;
            }
        }
        let notice = locks::lock_recover(&self.serve_notice).take();
        if let Some((msg, is_err, refresh)) = notice {
            self.models_foot_flash = Some((msg.clone(), Instant::now()));
            self.engines_foot_flash = Some((msg.clone(), is_err, Instant::now()));
            self.push_log(msg);
            if refresh {
                self.last_refresh = Instant::now() - Duration::from_secs(2);
            }
        }
        let unotice = locks::lock_recover(&self.update_notice).take();
        if let Some((msg, is_err)) = unotice {
            self.engines_foot_flash = Some((msg.clone(), is_err, Instant::now()));
            self.push_log(msg);
        }
        if self.last_refresh.elapsed() >= Duration::from_secs(1) {
            self.last_refresh = Instant::now();
            self.sys.refresh_memory();
            let running: Vec<bool> = self
                .state
                .cfg
                .engines
                .iter()
                .map(|e| self.rt.block_on(self.state.mgr.is_running(&e.name)))
                .collect();
            self.running = running;
            // Prune only Ready externals whose process died; Starting /
            // Stopping are never cleared here.
            self.rt.block_on(crate::router::prune_dead_ready_externals(&self.state));
            if !self.serving_busy.load(Ordering::Relaxed) {
                let mut active = locks::lock_recover(&self.state.active_model);
                if let Some((_, eng_name)) = active.as_ref() {
                    let eng_running = self
                        .state
                        .cfg
                        .engines
                        .iter()
                        .position(|e| &e.name == eng_name)
                        .and_then(|idx| self.running.get(idx).copied())
                        .unwrap_or(false);
                    if !eng_running {
                        *active = None;
                    }
                }
            }
            let ram_pct = memory_pct(self.sys.used_memory() as f64, self.sys.total_memory().max(1) as f64);
            let vram_pct = locks::lock_recover(&self.vram)
                .map(|(u, t)| memory_pct(u, t.max(0.001)))
                .unwrap_or(0.0);
            if self.ram_hist.len() >= MEM_HIST_LEN {
                self.ram_hist.pop_front();
            }
            self.ram_hist.push_back(ram_pct);
            if self.vram_hist.len() >= MEM_HIST_LEN {
                self.vram_hist.pop_front();
            }
            self.vram_hist.push_back(vram_pct);

            if self.view == View::Log {
                self.refresh_logs();
            }
        }

        let mut glass_style = egui_glass::GlassStyle::panel_dark();
        glass_style.corner_radius = 0.0;
        egui_glass::Glass::new(glass_style)
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
            let drag_resp = ui.interact(ui.max_rect(), ui.scope_id().with("drag_area"), Sense::click_and_drag());
            if drag_resp.drag_started() {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            let view_h = (ui.available_height() - 26.0).max(0.0);
            ui.vertical(|ui| {
                ui.set_height(view_h);
                match self.view {
                View::Panel => self.view_panel(ui),
                View::Engines => self.view_engines(ui),
                View::Models => self.view_models(ui),
                View::Log => self.view_log(ui),
                View::Processes => self.view_processes(ui),
            }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let quit_w = ui.painter().layout_no_wrap("Quit".to_string(), FontId::proportional(11.5), FG).size().x + 31.0;
                let log_w = ui.painter().layout_no_wrap("Log".to_string(), FontId::proportional(11.5), FG).size().x + 31.0;
                let right_w = quit_w + log_w + 25.0 + 8.0;
                let (ir, _) = ui.allocate_exact_size(Vec2::splat(13.0), Sense::hover());
                paint_glyph(ui.painter(), ir, Glyph::Info, FG);
                let ver_w = (ui.available_width() - right_w - ui.spacing().item_spacing.x).max(24.0);
                ui.allocate_ui_with_layout(Vec2::new(ver_w, 22.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .size(11.0)
                                .monospace()
                                .color(FG),
                        )
                        .truncate(),
                    );
                });
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.style_mut().spacing.item_spacing.x = 4.0;
                    if footer_icon_btn(ui, Glyph::Power, "Quit", false, true) {
                        self.stop_all_engines();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    let log_active = self.view == View::Log;
                    if footer_icon_btn(ui, Glyph::Doc, "Log", log_active, false) {
                        self.view = View::Log;
                        self.refresh_logs();
                    }
                    if footer_icon_btn(ui, Glyph::Minimize, "", false, false) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                });
            });
        });

        let repaint_interval = if self.view == View::Processes {
            let live_active = locks::lock_recover(&self.state.tps_live).phase
                != router::LivePhase::Idle
                || self.state.in_flight.load(Ordering::Relaxed) > 0;
            if live_active {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(400)
            }
        } else {
            Duration::from_secs(1)
        };
        ctx.request_repaint_after(repaint_interval);
    }

    fn on_exit(&mut self) {
        self.stop_all_engines();
    }
}


fn paint_dual_stock_chart(ui: &mut egui::Ui, vram_hist: &VecDeque<f32>, ram_hist: &VecDeque<f32>) {
    let w = ui.available_width().max(220.0);
    let h = 148.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let p = ui.painter();

    let x0 = rect.left() + 30.0;
    let x1 = rect.right() - 4.0;
    let y0 = rect.top() + 8.0;
    let y1 = rect.bottom() - 20.0;
    let plot_h = (y1 - y0).max(1.0);
    let plot_w = (x1 - x0).max(1.0);

    // Horizontal grid lines (100%, 75% dashed, 50%, 0%)
    for (pct, label) in [(100.0, "100%"), (50.0, "50%"), (0.0, "0%")] {
        let y = y1 - plot_h * (pct / 100.0);
        p.line_segment([Pos2::new(x0, y), Pos2::new(x1, y)], Stroke::new(1.0_f32, BORDER));
        p.text(
            Pos2::new(x0 - 4.0, y),
            egui::Align2::RIGHT_CENTER,
            label,
            FontId::monospace(10.0),
            FG,
        );
    }
    let y75 = y1 - plot_h * 0.75;
    p.add(egui::Shape::dashed_line(
        &[Pos2::new(x0, y75), Pos2::new(x1, y75)],
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 26)),
        3.0,
        3.0,
    ));

    let to_pts = |hist: &VecDeque<f32>| -> Vec<Pos2> {
        let n = hist.len().max(2);
        hist.iter()
            .enumerate()
            .map(|(i, &v)| {
                let fx = i as f32 / (n - 1) as f32;
                let fy = (v.clamp(0.0, 100.0)) / 100.0;
                Pos2::new(x0 + plot_w * fx, y1 - plot_h * fy)
            })
            .collect()
    };

    let v_pts = to_pts(vram_hist);
    let r_pts = to_pts(ram_hist);

    // Gradient area fills + crisp polylines + live tail dots
    paint_area_series(p, &v_pts, y1, DESTRUCTIVE, 66);
    paint_area_series(p, &r_pts, y1, CYAN, 56);

    // X-axis time labels
    let axis_y = rect.bottom() - 6.0;
    p.text(Pos2::new(x0, axis_y), egui::Align2::LEFT_CENTER, "-60s", FontId::monospace(10.0), FG);
    p.text(
        Pos2::new(x0 + plot_w * 0.33, axis_y),
        egui::Align2::CENTER_CENTER,
        "-40s",
        FontId::monospace(10.0),
        FG,
    );
    p.text(
        Pos2::new(x0 + plot_w * 0.67, axis_y),
        egui::Align2::CENTER_CENTER,
        "-20s",
        FontId::monospace(10.0),
        FG,
    );
    p.text(Pos2::new(x1, axis_y), egui::Align2::RIGHT_CENTER, "Now", FontId::monospace(10.0), FG);
}

fn paint_area_series(p: &egui::Painter, pts: &[Pos2], baseline_y: f32, col: Color32, top_alpha: u8) {
    if pts.len() < 2 {
        return;
    }
    let top_col = Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), top_alpha);
    let bot_col = Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 3);
    let mut mesh = Mesh::default();
    for pair in pts.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(a, top_col);
        mesh.colored_vertex(b, top_col);
        mesh.colored_vertex(Pos2::new(b.x, baseline_y), bot_col);
        mesh.colored_vertex(Pos2::new(a.x, baseline_y), bot_col);
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    p.add(egui::Shape::mesh(mesh));
    p.add(egui::Shape::line(pts.to_vec(), Stroke::new(1.8_f32, col)));

    let start = pts.len().saturating_sub(3);
    for (idx, &pt) in pts[start..].iter().enumerate() {
        let is_last = start + idx + 1 == pts.len();
        let r = if is_last { 3.2 } else { 2.3 };
        p.circle(pt, r, col, Stroke::new(1.2_f32, card()));
    }
}

fn nice_tps_ceil(max_val: f32) -> f32 {
    if !max_val.is_finite() || max_val <= 0.0 {
        return 10.0;
    }
    let mag = 10f32.powf(max_val.log10().floor());
    let norm = max_val / mag;
    let step = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    (mag * step).max(10.0)
}

fn format_tps_axis(v: f32) -> String {
    if !v.is_finite() {
        return "—".to_string();
    }
    if v >= 1000.0 {
        let k = v / 1000.0;
        if k.fract().abs() < f32::EPSILON {
            format!("{:.0}k", k)
        } else {
            format!("{:.1}k", k)
        }
    } else {
        format!("{:.0}", v)
    }
}

pub(crate) fn paint_tps_panel(ui: &mut egui::Ui, values: &[f32], col: Color32, show_x_axis: bool) {
    let w = ui.available_width().max(220.0);
    let h = if show_x_axis { 76.0 } else { 62.0 };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let p = ui.painter();

    let x0 = rect.left() + 36.0;
    let x1 = rect.right() - 4.0;
    let y0 = rect.top() + 6.0;
    let y1 = rect.bottom() - if show_x_axis { 18.0 } else { 6.0 };
    let plot_h = (y1 - y0).max(1.0);
    let plot_w = (x1 - x0).max(1.0);
    let max_v = nice_tps_ceil(values.iter().copied().fold(0.0_f32, f32::max));

    for v in [max_v, max_v * 0.5, 0.0] {
        let y = y1 - plot_h * (v / max_v);
        p.line_segment([Pos2::new(x0, y), Pos2::new(x1, y)], Stroke::new(1.0_f32, BORDER));
        p.text(
            Pos2::new(x0 - 4.0, y),
            egui::Align2::RIGHT_CENTER,
            format_tps_axis(v),
            FontId::monospace(10.0),
            FG,
        );
    }

    match values.len() {
        0 => {}
        1 => {
            let pt = Pos2::new(x1, y1 - plot_h * (values[0].clamp(0.0, max_v) / max_v));
            p.circle(pt, 3.2, col, Stroke::new(1.2_f32, card()));
        }
        n => {
            let pts: Vec<Pos2> = values
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let fx = i as f32 / (n - 1) as f32;
                    let fy = v.clamp(0.0, max_v) / max_v;
                    Pos2::new(x0 + plot_w * fx, y1 - plot_h * fy)
                })
                .collect();
            paint_area_series(p, &pts, y1, col, 60);
        }
    }

    if show_x_axis {
        let axis_y = rect.bottom() - 7.0;
        p.text(Pos2::new(x0, axis_y), egui::Align2::LEFT_CENTER, "#1", FontId::monospace(10.0), FG);
        p.text(Pos2::new(x1, axis_y), egui::Align2::RIGHT_CENTER, "Now", FontId::monospace(10.0), FG);
    }
}

#[derive(Clone, Copy)]
enum Glyph {
    Process,
    Models,
    Engines,
    Gauge,
    Stop,
    Info,
    Doc,
    Power,
    Folder,
    Minimize,
}

fn paint_glyph(p: &egui::Painter, rect: egui::Rect, g: Glyph, col: Color32) {
    let s = Stroke::new(1.3_f32, col);
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.45;
    match g {
        Glyph::Process => {
            let r1 = egui::Rect::from_min_size(Pos2::new(c.x - r, c.y - r * 0.8), Vec2::new(r * 1.25, r * 0.95));
            let r2 = egui::Rect::from_min_size(Pos2::new(c.x - r * 0.25, c.y - r * 0.15), Vec2::new(r * 1.25, r * 0.95));
            p.rect_stroke(r1, 1.5, s, egui::StrokeKind::Middle);
            p.rect_stroke(r2, 1.5, s, egui::StrokeKind::Middle);
        }
        Glyph::Models => {
            let top = [
                Pos2::new(c.x, c.y - r),
                Pos2::new(c.x + r, c.y - r * 0.35),
                Pos2::new(c.x, c.y + r * 0.25),
                Pos2::new(c.x - r, c.y - r * 0.35),
                Pos2::new(c.x, c.y - r),
            ];
            p.add(egui::Shape::line(top.to_vec(), s));
            p.add(egui::Shape::line(
                vec![Pos2::new(c.x - r, c.y + r * 0.15), Pos2::new(c.x, c.y + r * 0.72), Pos2::new(c.x + r, c.y + r * 0.15)],
                s,
            ));
            p.add(egui::Shape::line(
                vec![Pos2::new(c.x - r, c.y + r * 0.55), Pos2::new(c.x, c.y + r * 1.05), Pos2::new(c.x + r, c.y + r * 0.55)],
                s,
            ));
        }
        Glyph::Engines => {
            let box_r = egui::Rect::from_min_max(Pos2::new(c.x - r * 0.85, c.y - r * 0.3), Pos2::new(c.x + r * 0.85, c.y + r * 0.9));
            p.rect_stroke(box_r, 1.5, s, egui::StrokeKind::Middle);
            p.line_segment([Pos2::new(c.x, c.y - r), Pos2::new(c.x, c.y + r * 0.25)], s);
            p.add(egui::Shape::line(
                vec![Pos2::new(c.x - r * 0.38, c.y - r * 0.1), Pos2::new(c.x, c.y + r * 0.28), Pos2::new(c.x + r * 0.38, c.y - r * 0.1)],
                s,
            ));
        }
        Glyph::Gauge => {
            p.circle_stroke(c, r * 0.9, s);
            p.line_segment([c, Pos2::new(c.x + r * 0.55, c.y - r * 0.5)], s);
            p.circle_filled(c, 1.4, col);
        }
        Glyph::Stop => {
            p.circle_stroke(c, r * 0.9, s);
            p.rect_filled(egui::Rect::from_center_size(c, Vec2::splat(r * 0.75)), 1.0, col);
        }
        Glyph::Info => {
            p.circle_stroke(c, r * 0.9, s);
            p.circle_filled(Pos2::new(c.x, c.y - r * 0.38), 1.0, col);
            p.line_segment([Pos2::new(c.x, c.y - r * 0.05), Pos2::new(c.x, c.y + r * 0.45)], s);
        }
        Glyph::Doc => {
            let dr = egui::Rect::from_min_max(Pos2::new(c.x - r * 0.7, c.y - r * 0.9), Pos2::new(c.x + r * 0.7, c.y + r * 0.9));
            p.rect_stroke(dr, 1.5, s, egui::StrokeKind::Middle);
            p.line_segment([Pos2::new(c.x - r * 0.35, c.y - r * 0.1), Pos2::new(c.x + r * 0.35, c.y - r * 0.1)], s);
            p.line_segment([Pos2::new(c.x - r * 0.35, c.y + r * 0.35), Pos2::new(c.x + r * 0.2, c.y + r * 0.35)], s);
        }
        Glyph::Power => {
            p.circle_stroke(Pos2::new(c.x, c.y + r * 0.08), r * 0.78, s);
            p.rect_filled(egui::Rect::from_center_size(Pos2::new(c.x, c.y - r * 0.65), Vec2::new(r * 0.7, r * 0.55)), 0.0, BG);
            p.line_segment([Pos2::new(c.x, c.y - r * 0.95), Pos2::new(c.x, c.y + r * 0.05)], s);
        }
        Glyph::Folder => {
            let fr = egui::Rect::from_min_max(Pos2::new(c.x - r * 0.95, c.y - r * 0.45), Pos2::new(c.x + r * 0.95, c.y + r * 0.75));
            p.rect_stroke(fr, 1.5, s, egui::StrokeKind::Middle);
            p.line_segment([Pos2::new(c.x - r * 0.95, c.y - r * 0.45), Pos2::new(c.x - r * 0.95, c.y - r * 0.75)], s);
            p.line_segment([Pos2::new(c.x - r * 0.95, c.y - r * 0.75), Pos2::new(c.x - r * 0.15, c.y - r * 0.75)], s);
            p.line_segment([Pos2::new(c.x - r * 0.15, c.y - r * 0.75), Pos2::new(c.x + r * 0.05, c.y - r * 0.45)], s);
        }
        Glyph::Minimize => {
            p.line_segment([Pos2::new(c.x - r * 0.7, c.y + r * 0.3), Pos2::new(c.x + r * 0.7, c.y + r * 0.3)], s);
        }
    }
}

fn footer_icon_btn(ui: &mut egui::Ui, glyph: Glyph, label: &str, active: bool, destructive_hover: bool) -> bool {
    let galley = ui.painter().layout_no_wrap(label.to_string(), FontId::proportional(11.5), FG);
    let w = if label.is_empty() { 25.0 } else { galley.size().x + 31.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 22.0), Sense::click());
    if active || resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, card());
    }
    let col = if destructive_hover && resp.hovered() {
        DESTRUCTIVE
    } else if active || resp.hovered() {
        FG
    } else {
        FG
    };
    let ico_rect = egui::Rect::from_center_size(Pos2::new(rect.left() + 12.5, rect.center().y), Vec2::splat(13.0));
    paint_glyph(ui.painter(), ico_rect, glyph, col);
    ui.painter().text(
        Pos2::new(rect.left() + 25.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.5),
        col,
    );
    resp.clicked()
}

fn menu_row(
    ui: &mut egui::Ui,
    ico: Glyph,
    label: &str,
    hint: Option<&str>,
    hint_col: Color32,
    chevron: bool,
) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, card());
    }
    let text_col = if resp.hovered() { FG } else { Color32::from_rgb(212, 212, 218) };
    let ico_rect = egui::Rect::from_center_size(Pos2::new(rect.left() + 6.5, rect.center().y), Vec2::splat(13.0));
    paint_glyph(ui.painter(), ico_rect, ico, MUTED);
    ui.painter().text(
        Pos2::new(rect.left() + 28.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        text_col,
    );
    let mut rx = rect.right() - 8.0;
    if chevron {
        ui.painter().text(
            Pos2::new(rx, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            "›",
            FontId::proportional(13.0),
            MUTED,
        );
        rx -= 12.0;
    }
    if let Some(h) = hint {
        ui.painter().text(
            Pos2::new(rx, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            h,
            FontId::monospace(10.5),
            hint_col,
        );
    }
    resp.clicked()
}


const ARGS_PLACEHOLDER: &str = "--alias \"my-model\"\n--model \"C:\\models\\my-model-Q4_K_M.gguf\"\n--ctx-size 32768 --flash-attn on";

fn args_icon_box(ui: &mut egui::Ui, size: f32) {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    ui.painter().rect_filled(r, 4.0, Color32::from_rgba_unmultiplied(118, 179, 189, 31));
    ui.painter().rect_stroke(r, 4.0, Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(118, 179, 189, 71)), egui::StrokeKind::Middle);
    ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, "{}", FontId::monospace(10.0), CYAN);
}

fn sh_button(ui: &mut egui::Ui, label: &str, primary: bool, enabled: bool) -> egui::Response {
    let (col, border) = if primary {
        (CYAN, Color32::from_rgba_unmultiplied(118, 179, 189, 84))
    } else {
        (FG, BORDER)
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(egui::RichText::new(label).size(11.0).color(col))
            .fill(SECONDARY)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(4.0)
            .min_size(Vec2::new(0.0, 20.0)),
    )
}

fn badge(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(9.5), fg);
    let size = galley.size() + Vec2::new(10.0, 4.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, 3.0, bg);
    ui.painter().galley(rect.min + Vec2::new(5.0, 2.0), galley, fg);
}

fn hairline(ui: &mut egui::Ui, pad: f32) {
    if pad > 0.0 {
        ui.add_space(pad);
    }
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, BORDER);
    if pad > 0.0 {
        ui.add_space(pad);
    }
}

fn memory_pct(used: f64, total: f64) -> f32 {
    ((used / total.max(0.001)) * 100.0).clamp(0.0, 100.0) as f32
}

fn decode_png_texture(ctx: &egui::Context, name: &str, bytes: &[u8]) -> Option<egui::TextureHandle> {
    let mut dec = png::Decoder::new(bytes);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => raw.chunks_exact(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::Grayscale => raw.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => raw.chunks_exact(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        _ => return None,
    };
    let img = egui::ColorImage::from_rgba_unmultiplied([info.width as usize, info.height as usize], &rgba);
    Some(ctx.load_texture(format!("ico_{}", name), img, egui::TextureOptions::LINEAR))
}


fn short_engine_version(version: &str) -> String {
    version
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|part| {
            part.len() > 1
                && part.as_bytes()[0].eq_ignore_ascii_case(&b'b')
                && part[1..].bytes().all(|c| c.is_ascii_digit())
        })
        .unwrap_or(version)
        .to_string()
}


fn format_bytes(b: u64) -> String {
    if b >= 1024 * 1024 {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{} KB", b / 1024)
    } else {
        format!("{} B", b)
    }
}

fn now_stamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = ((secs / 3600) + 7) % 24; // WIB (UTC+7)
    format!("{:02}:{:02}:{:02}", h, m, s)
}

fn query_vram() -> Option<(f64, f64)> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("nvidia-smi");
    cmd.args(["--query-gpu=memory.used,memory.total", "--format=csv,noheader,nounits"]);
    cmd.creation_flags(engine::CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let line = s.lines().next()?;
    let mut it = line.split(',').map(|x| x.trim().parse::<f64>().ok());
    Some((it.next()?? / 1024.0, it.next()?? / 1024.0))
}

fn read_log_tail_lines(path: &str, max_lines: usize) -> Option<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let start = len.saturating_sub(16384);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let s = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = s.lines().map(|l| l.to_string()).collect();
    let from = lines.len().saturating_sub(max_lines);
    Some(lines[from..].to_vec())
}

fn open_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("URL must start with https://".to_string());
    }
    if url.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"' || c == ',') {
        return Err("URL contains disallowed characters".to_string());
    }
    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer.exe")
        .arg(url)
        .creation_flags(engine::CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}


fn explorer_select_arg(path: &str) -> Result<String, &'static str> {
    if path.contains('"') {
        return Err("Explorer error: path contains quotes");
    }
    Ok(format!("/select,\"{path}\""))
}

fn open_in_explorer(path: &str, select_file: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    if path.contains('"') {
        return Err("Explorer error: path contains quotes".to_string());
    }
    let p = Path::new(path);
    if !p.exists() {
        eprintln!("open_in_explorer: path tidak ada, skip spawn: {path}");
        return Err(format!("Missing: {path}"));
    }
    let mut cmd = std::process::Command::new("explorer.exe");
    if select_file && p.is_file() {
        let raw = explorer_select_arg(path).map_err(|e| e.to_string())?;
        cmd.raw_arg(raw);
    } else {
        let dir = if p.is_file() { p.parent().unwrap_or(p) } else { p };
        cmd.arg(dir);
    }
    match cmd.creation_flags(engine::CREATE_NO_WINDOW).spawn() {
        Ok(_) => Ok(()),
        Err(e) => {
            eprintln!("open_in_explorer: spawn gagal ({path}): {e}");
            Err(format!("Explorer error: {e}"))
        }
    }
}

fn apply_matte_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(FG);
    v.panel_fill = BG;
    v.window_fill = BG;
    v.extreme_bg_color = card();
    v.faint_bg_color = card();
    v.selection.bg_fill = Color32::from_rgba_unmultiplied(CYAN.r(), CYAN.g(), CYAN.b(), 64);
    v.selection.stroke = Stroke::new(1.0_f32, CYAN);
    v.widgets.noninteractive.bg_fill = card();
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, FG);
    v.widgets.inactive.bg_fill = SECONDARY;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, FG);
    v.widgets.inactive.corner_radius = CornerRadius::same(4);
    v.widgets.hovered.bg_fill = ACCENT;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, FG);
    v.widgets.hovered.corner_radius = CornerRadius::same(4);
    v.widgets.active.bg_fill = ACCENT;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, CYAN);
    v.widgets.active.corner_radius = CornerRadius::same(4);
    ctx.set_visuals(v);
}

#[cfg(windows)]
fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CliArgs {
    headless: bool,
    config_path: Option<PathBuf>,
    port: Option<u16>,
    audit_log: Option<PathBuf>,
    admin: Option<bool>,
    show_version: bool,
}

const CLI_USAGE: &str =
    "Usage: rust-serve [--headless] [--config <path>] [--port <u16>] [--audit-log <path>] [--admin|--no-admin] [--version] [config-path]";

fn next_flag_value(
    flag: &str,
    inline: Option<String>,
    it: &mut impl Iterator<Item = String>,
) -> Result<String, String> {
    match inline {
        Some(v) if !v.is_empty() => Ok(v),
        Some(_) => Err(format!("missing value for {flag}")),
        None => it.next().ok_or_else(|| format!("missing value for {flag}")),
    }
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<CliArgs, String> {
    let mut cli = CliArgs::default();
    let mut it = args.into_iter().peekable();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        match flag.as_str() {
            "--headless" => {
                if inline.is_some() {
                    return Err("flag --headless takes no value".to_string());
                }
                cli.headless = true;
            }
            "--admin" => {
                if inline.is_some() {
                    return Err("flag --admin takes no value".to_string());
                }
                cli.admin = Some(true);
            }
            "--no-admin" => {
                if inline.is_some() {
                    return Err("flag --no-admin takes no value".to_string());
                }
                cli.admin = Some(false);
            }
            "--version" | "-V" => {
                if inline.is_some() {
                    return Err(format!("flag {flag} takes no value"));
                }
                cli.show_version = true;
            }
            "--config" => {
                cli.config_path = Some(PathBuf::from(next_flag_value(&flag, inline, &mut it)?));
            }
            "--port" => {
                let raw = next_flag_value(&flag, inline, &mut it)?;
                cli.port = Some(
                    raw.parse::<u16>()
                        .map_err(|_| format!("invalid --port value: {raw}"))?,
                );
            }
            "--audit-log" => {
                cli.audit_log = Some(PathBuf::from(next_flag_value(&flag, inline, &mut it)?));
            }
            _ if flag.starts_with('-') => return Err(format!("unknown flag: {flag}")),
            _ => {
                if cli.config_path.is_some() {
                    return Err(format!("duplicate config path: {arg}"));
                }
                cli.config_path = Some(PathBuf::from(arg));
            }
        }
    }
    Ok(cli)
}

fn main() -> anyhow::Result<()> {
    let cli = match parse_cli_args(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(msg) => {
            attach_parent_console();
            eprintln!("serve-win: {msg}");
            eprintln!("{CLI_USAGE}");
            std::process::exit(2);
        }
    };
    if cli.show_version {
        attach_parent_console();
        println!("rust-serve {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if cli.headless {
        attach_parent_console();
    }
    let path = match cli.config_path {
        Some(p) => p.to_string_lossy().into_owned(),
        None => {
            let mut cand: Option<PathBuf> = None;
            if Path::new("engines.toml").exists() {
                cand = Some("engines.toml".into());
            } else if let Ok(exe) = std::env::current_exe() {
                let mut dir = exe.parent().map(|p| p.to_path_buf());
                for _ in 0..4 {
                    let Some(d) = dir else { break };
                    let f = d.join("engines.toml");
                    if f.exists() {
                        cand = Some(f);
                        break;
                    }
                    dir = d.parent().map(|p| p.to_path_buf());
                }
            }
            cand.map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "engines.toml".into())
        }
    };
    let mut cfg = match config::Config::load(Path::new(&path)) {
        Ok(c) => c,
        Err(err) => {
            if cli.headless {
                eprintln!("serve-win: failed to load config '{}': {}", path, err);
                return Err(err.into());
            }
            let _ = rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("RUST-SERVE — Config Error")
                .set_description(format!("Failed to load config '{}':\n{}", path, err))
                .show();
            return Err(err.into());
        }
    };
    if let Some(p) = cli.port {
        cfg.router.port = p;
        if let Err(err) = cfg.validate_ports() {
            if cli.headless {
                eprintln!("serve-win: invalid config '{}': {}", path, err);
                return Err(err.into());
            }
            let _ = rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("RUST-SERVE — Config Error")
                .set_description(format!("Failed to validate config '{}':\n{}", path, err))
                .show();
            return Err(err.into());
        }
    }
    if let Some(p) = cli.audit_log {
        cfg.router.audit.enabled = true;
        cfg.router.audit.path = p.to_string_lossy().into_owned();
    }
    let admin_enabled = cli.admin.unwrap_or(cfg.router.admin_api || cli.headless);

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let disc = discover::discover_engines(&mut cfg, Path::new(&path), exe_dir.as_deref());

    let cap = detect::max_compute_cap();
    let mut routable = HashSet::new();
    for e in &cfg.engines {
        let ok = detect::gate_ok(e.hardware_gate.as_ref(), cap);
        if e.enabled && ok {
            routable.insert(e.name.clone());
        }
    }

    let cudart_roots = Arc::new(tokio::sync::Mutex::new(
        cfg.engines
            .iter()
            .filter_map(|e| e.cudart_root.clone().map(|v| (e.name.clone(), v)))
            .collect(),
    ));
    let loaded_custom_args = match custom_args::load_engine_custom_args(&Path::new(&path)) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("serve-win: custom arguments not loaded: {}", err);
            HashMap::new()
        }
    };

    let rt = tokio::runtime::Runtime::new()?;
    let vram_shared = Arc::new(std::sync::Mutex::new(None));
    let (audit_tx, audit_handle) = if cfg.router.audit.enabled {
        let (tx, handle) = rt.block_on(async {
            audit::spawn_audit_writer(
                PathBuf::from(&cfg.router.audit.path),
                cfg.router.audit.rotate_mb,
            )
        });
        (Some(tx), Some(handle))
    } else {
        (None, None)
    };
    let idle_stop_s = cfg.router.governance.idle_stop_s;
    let max_in_flight = cfg.router.governance.max_in_flight;
    let state = Arc::new(router::AppState {
        cfg,
        http: router::http_client(),
        mgr: engine::Manager::default(),
        routable: std::sync::RwLock::new(routable),
        cmd_override: std::sync::RwLock::new(disc.adopted_cmds),
        enabled_override: std::sync::RwLock::new(HashMap::new()),
        probe_cache: std::sync::Mutex::new(disc.probe_cache),
        swap_lock: tokio::sync::Mutex::new(()),
        in_flight: AtomicUsize::new(0),
        draining: AtomicBool::new(false),
        updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
        cfg_path: PathBuf::from(&path),
        cudart_roots,
        versions: Arc::new(tokio::sync::Mutex::new(disc.probed_versions)),
        registered_models: std::sync::RwLock::new(HashMap::new()),
        active_model: std::sync::Mutex::new(None),
        preferred: std::sync::Mutex::new(HashMap::new()),
        last_served: std::sync::Mutex::new(HashMap::new()),
        custom_args: std::sync::RwLock::new(loaded_custom_args),
        tps_hist: std::sync::Mutex::new(router::TpsHistory::default()),
        tps_last_meta: std::sync::Mutex::new(None),
        tps_live: std::sync::Mutex::new(router::LiveSlotState::default()),
        external_state: std::sync::Mutex::new(HashMap::new()),
        audit_tx,
        audit_dropped: std::sync::atomic::AtomicU64::new(0),
        audit_ring: std::sync::Mutex::new(VecDeque::new()),
        last_activity: std::sync::Mutex::new(Instant::now()),
        started_at: Instant::now(),
        headless: cli.headless,
        admin_enabled,
        vram: Arc::clone(&vram_shared),
    });
    if cli.headless {
        register_headless_scanned_models(&state);
    }
    let app = router::router(Arc::clone(&state));
    let addr = format!("127.0.0.1:{}", state.cfg.router.port);

    let listener = rt.block_on(tokio::net::TcpListener::bind(&addr))?;
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let poller_rx = shutdown_tx.subscribe();
    let mut server = rt.spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.changed().await;
            })
            .await?;
        Ok::<_, anyhow::Error>(())
    });
    let mut slots_poller = rt.spawn(router::run_slots_poller(Arc::clone(&state), poller_rx));
    let mut idle_watcher = if idle_stop_s > 0 {
        Some(rt.spawn(router::run_idle_stop_watcher(
            Arc::clone(&state),
            shutdown_tx.subscribe(),
        )))
    } else {
        None
    };

    {
        let v = Arc::clone(&vram_shared);
        std::thread::spawn(move || loop {
            if let Some(val) = query_vram() {
                *locks::lock_recover(&v) = Some(val);
            }
            std::thread::sleep(Duration::from_secs(1));
        });
    }

    if cli.headless {
        println!(
            "rust-serve headless: listening on 127.0.0.1:{} admin={} audit={} max_in_flight={} idle_stop_s={}",
            state.cfg.router.port,
            admin_enabled,
            state.cfg.router.audit.enabled,
            max_in_flight,
            idle_stop_s,
        );
        rt.block_on(async {
            let _ = tokio::signal::ctrl_c().await;
        });
    } else {
        let gui_state = Arc::clone(&state);
        let rt_handle = rt.handle().clone();
        let native_opts = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([348.0, 680.0])
                .with_min_inner_size([332.0, 560.0])
                .with_decorations(false)
                .with_icon(
                    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icons/rust-serve.png"))
                        .expect("decode icon"),
                ),
            ..Default::default()
        };

        eframe::run_native(
            "RUST-SERVE",
            native_opts,
            Box::new(move |cc| {
                apply_matte_theme(&cc.egui_ctx);
                let Some(rs) = cc.wgpu_render_state.as_ref() else {
                    return Err("eframe must use wgpu renderer".into());
                };
                egui_glass::init(rs, 1);
                let mut wallpaper = egui::ColorImage::filled([256, 256], egui::Color32::BLACK);
                let max_radius = ((0.75_f32 * 0.75) + (0.82_f32 * 0.82)).sqrt();
                for y in 0..256usize {
                    for x in 0..256usize {
                        let fx = x as f32 / 255.0;
                        let fy = y as f32 / 255.0;
                        let radius = (((fx - 0.25).powi(2) + (fy - 0.18).powi(2)).sqrt() / max_radius)
                            .clamp(0.0, 1.0);
                        let (start, end, t) = if radius <= 0.55 {
                            ([30.0_f32, 35.0, 42.0], [20.0_f32, 20.0, 23.0], radius / 0.55)
                        } else {
                            ([20.0_f32, 20.0, 23.0], [15.0_f32, 16.0, 19.0], (radius - 0.55) / 0.45)
                        };
                        let channel = |i: usize| (start[i] + (end[i] - start[i]) * t).round() as u8;
                        wallpaper[(x, y)] = Color32::from_rgb(channel(0), channel(1), channel(2));
                    }
                }
                egui_glass::set_backdrop(&cc.egui_ctx, rs, &wallpaper);
                Ok(Box::new(ServeApp::new(
                    &cc.egui_ctx,
                    Arc::clone(&gui_state),
                    rt_handle.clone(),
                    Arc::clone(&vram_shared),
                )))
            }),
        )
        .map_err(|e| anyhow::anyhow!("eframe: {}", e))?;
    }
    let _ = shutdown_tx.send(true);
    rt.block_on(async {
        if tokio::time::timeout(Duration::from_secs(3), &mut server).await.is_err() {
            server.abort();
            let _ = server.await;
        }
        if tokio::time::timeout(Duration::from_secs(1), &mut slots_poller).await.is_err() {
            slots_poller.abort();
            let _ = slots_poller.await;
        }
        if let Some(mut h) = idle_watcher.take() {
            if tokio::time::timeout(Duration::from_secs(1), &mut h).await.is_err() {
                h.abort();
                let _ = h.await;
            }
        }
    });
    rt.block_on(state.mgr.stop_all());
    drop(state);
    if let Some(handle) = audit_handle {
        let _ = rt.block_on(tokio::time::timeout(Duration::from_secs(2), handle));
    }
    rt.shutdown_background();
    Ok(())
}

fn register_headless_scanned_models(state: &router::AppState) {
    if state.cfg.scan_roots.is_empty() {
        return;
    }
    let (results, _truncated) = scan::scan_discovered_capped(&state.cfg.scan_roots);
    let installed_engines: HashSet<String> = state
        .cfg
        .engines
        .iter()
        .filter(|e| {
            router::effective_enabled(state, e) && {
                let cmd = router::effective_cmd(state, e);
                !cmd.trim().is_empty() && !cmd.contains("CHANGE-ME")
            }
        })
        .map(|e| e.name.clone())
        .collect();
    let custom = locks::read_recover(&state.custom_args).clone();
    let mut selected = HashMap::new();
    let scan::ScannedCatalog { registered, .. } = scan::build_scanned_catalog(
        state,
        &installed_engines,
        &custom,
        &results,
        &mut selected,
    );
    state.register_models(registered);
}
#[cfg(test)]
mod tests {
    use super::*;
use crate::scan::{build_scanned_catalog, scan_discovered, DiscModel};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("servewin-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_bytes(p: &Path, len: usize) {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, vec![0u8; len]).unwrap();
    }

    #[test]
    fn nice_tps_ceil_uses_1_2_5_steps_with_floor() {
        assert_eq!(nice_tps_ceil(0.0), 10.0);
        assert_eq!(nice_tps_ceil(-5.0), 10.0);
        assert_eq!(nice_tps_ceil(f32::NAN), 10.0);
        assert_eq!(nice_tps_ceil(f32::INFINITY), 10.0);
        assert_eq!(nice_tps_ceil(9.0), 10.0);
        assert_eq!(nice_tps_ceil(11.0), 20.0);
        assert_eq!(nice_tps_ceil(92.0), 100.0);
        assert_eq!(nice_tps_ceil(1140.0), 2000.0);
        assert_eq!(nice_tps_ceil(2000.0), 2000.0);
    }

    #[test]
    fn format_tps_axis_compact_labels() {
        assert_eq!(format_tps_axis(0.0), "0");
        assert_eq!(format_tps_axis(92.0), "92");
        assert_eq!(format_tps_axis(1000.0), "1k");
        assert_eq!(format_tps_axis(1500.0), "1.5k");
        assert_eq!(format_tps_axis(2000.0), "2k");
        assert_eq!(format_tps_axis(f32::NAN), "—");
    }

    fn test_catalog_config() -> config::Config {
        let prismml = config::EngineCfg {
            name: "llama-prismml".into(),
            cmd: "llama-server".into(),
            args: vec!["--model".into(), "base.gguf".into()],
            port: 8091,
            enabled: true,
            models: Vec::new(),
            hardware_gate: None,
            env: HashMap::new(),
            log: None,
            cwd: None,
            repo: None,
            version: None,
            update_cmd: None,
            cudart_root: None,
            ..Default::default()
        };
        let official = config::EngineCfg {
            name: "llama-official".into(),
            port: 9931,
            ..prismml.clone()
        };
        config::Config {
            router: config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
            },
            engines: vec![prismml, official],
            scan_roots: Vec::new(),
        }
    }
    #[test]
    fn scanned_gguf_is_registered_and_exposed_as_a_catalog_row() {
        let tmp = TempDir::new("scanned-catalog");
        write_bytes(&tmp.0.join("new-model.gguf"), 1024);
        let mut discovered = scan_discovered(&[tmp.0.to_string_lossy().into_owned()]);
        assert_eq!(discovered.len(), 1);
        discovered.push(discovered[0].clone());
        let cfg = test_catalog_config();
        let routable: HashSet<String> = [
            "llama-prismml".to_string(),
            "llama-official".to_string(),
        ].into_iter().collect();
        let installed = routable.clone();
        let mut selected = HashMap::new();

        let custom_args: custom_args::CustomArgs = HashMap::new();
        let state = test_app_state(cfg, routable);
        let catalog = build_scanned_catalog(
            &state,
            &installed,
            &custom_args,
            &discovered,
            &mut selected,
        );

        assert_eq!(catalog.rows.len(), 1);
        assert_eq!(catalog.rows[0].model.id, "new-model");
        assert_eq!(catalog.rows[0].engine.name, "llama-prismml");
        assert_eq!(catalog.registered.get("new-model"), Some(&discovered[0].path));
        let supported = router::supported_models_for_engine(
            &state,
            &catalog.registered,
            "llama-prismml",
            &custom_args,
        );
        assert!(supported.iter().any(|model| model.id == "new-model"));
        let official_supported = router::supported_models_for_engine(
            &state,
            &catalog.registered,
            "llama-official",
            &custom_args,
        );
        assert!(official_supported.iter().any(|model| model.id == "new-model"));
    }

    fn test_app_state(cfg: config::Config, routable: HashSet<String>) -> router::AppState {
        router::AppState {
            cfg,
            http: router::http_client(),
            mgr: engine::Manager::default(),
            routable: std::sync::RwLock::new(routable),
            cmd_override: std::sync::RwLock::new(HashMap::new()),
            enabled_override: std::sync::RwLock::new(HashMap::new()),
            probe_cache: std::sync::Mutex::new(probe::ProbeCache::new()),
            swap_lock: tokio::sync::Mutex::new(()),
            in_flight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            cfg_path: PathBuf::from("engines.toml"),
            cudart_roots: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            versions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            registered_models: std::sync::RwLock::new(HashMap::new()),
            active_model: std::sync::Mutex::new(None),
            preferred: std::sync::Mutex::new(HashMap::new()),
            last_served: std::sync::Mutex::new(HashMap::new()),
            custom_args: std::sync::RwLock::new(HashMap::new()),
            external_state: std::sync::Mutex::new(HashMap::new()),
            audit_tx: None,
            audit_dropped: std::sync::atomic::AtomicU64::new(0),
            audit_ring: std::sync::Mutex::new(VecDeque::new()),
            last_activity: std::sync::Mutex::new(Instant::now()),
            started_at: Instant::now(),
            headless: false,
            admin_enabled: false,
            vram: Arc::new(std::sync::Mutex::new(None)),
            tps_hist: std::sync::Mutex::new(router::TpsHistory::default()),
            tps_last_meta: std::sync::Mutex::new(None),
            tps_live: std::sync::Mutex::new(router::LiveSlotState::default()),
        }
    }

    #[test]
    fn matching_custom_model_args_prefer_their_engine_for_scanned_gguf() {
        let tmp = TempDir::new("custom-engine-scan");
        let qwen_path = tmp.0.join("Qwen4-35B-A3B-GSQ-RCO-Q3_K-00001-of-00002.gguf");
        let qwen_xl_path = tmp.0.join("Qwen4-35B-A3B-GSQ-RCO-Q3_K_XL-00001-of-00002.gguf");
        let near_path = tmp.0.join("Qwen4-35B-A3B-GSQ-RCOX-Q3_K-00001-of-00002.gguf");
        let other_path = tmp.0.join("unrelated.gguf");
        write_bytes(&qwen_path, 1024);
        write_bytes(&other_path, 1024);
        write_bytes(&qwen_xl_path, 1024);
        write_bytes(&near_path, 1024);

        let qwen_id = "Qwen4-35B-A3B-GSQ-RCO-Q3_K";
        let qwen_xl_id = "Qwen4-35B-A3B-GSQ-RCO-Q3_K_XL";
        let near_id = "Qwen4-35B-A3B-GSQ-RCOX-Q3_K";
        let discovered = vec![
            DiscModel {
                id: qwen_id.into(),
                size_gib: 15.5,
                path: qwen_path.to_string_lossy().into_owned(),
                kind: "GGUF",
            },
            DiscModel {
                id: qwen_xl_id.into(),
                size_gib: 17.5,
                path: qwen_xl_path.to_string_lossy().into_owned(),
                kind: "GGUF",
            },
            DiscModel {
                id: "unrelated".into(),
                size_gib: 1.0,
                path: other_path.to_string_lossy().into_owned(),
                kind: "GGUF",
            },
            DiscModel {
                id: near_id.into(),
                size_gib: 1.0,
                path: near_path.to_string_lossy().into_owned(),
                kind: "GGUF",
            },
        ];
        let mut cfg = test_catalog_config();
        cfg.engines.iter_mut().find(|engine| engine.name == "llama-official").unwrap().args =
            vec!["serve".into(), "--models-preset".into(), "presets.ini".into()];
        let raw_args = format!(
            r#"--alias "Qwen4-35B-A3B-GSQ-RCO" --model "{}" --ple "C:\models\sample\ngram-BF16.gguf""#,
            qwen_path.display()
        );
        let custom_args: custom_args::CustomArgs = HashMap::from([(
            "llama-official".to_string(),
            BTreeMap::from([("Qwen4-35B-A3B-GSQ-RCO".to_string(), raw_args)]),
        )]);
        let routable: HashSet<String> = ["llama-prismml", "llama-official"]
            .into_iter()
            .map(String::from)
            .collect();
        let installed = routable.clone();
        let state = test_app_state(cfg, routable);
        let registered = HashMap::new();

        let qwen_engines = router::compatible_engines_for_model(
            &state,
            &registered,
            qwen_id,
            Some(&discovered[0].path),
            &custom_args,
        );
        assert_eq!(
            qwen_engines.iter().map(|engine| engine.name.as_str()).collect::<Vec<_>>(),
            vec!["llama-official"]
        );
        let qwen_xl_engines = router::compatible_engines_for_model(
            &state,
            &registered,
            qwen_xl_id,
            Some(&discovered[1].path),
            &custom_args,
        );
        assert_eq!(
            qwen_xl_engines.iter().map(|engine| engine.name.as_str()).collect::<Vec<_>>(),
            vec!["llama-official"]
        );
        let only_prismml_routable = HashSet::from(["llama-prismml".to_string()]);
        let prev_routable = std::mem::replace(
            &mut *locks::write_recover(&state.routable),
            only_prismml_routable,
        );
        assert!(router::compatible_engines_for_model(
            &state,
            &registered,
            qwen_id,
            Some(&discovered[0].path),
            &custom_args,
        ).is_empty());
        *locks::write_recover(&state.routable) = prev_routable;
        let unrelated_engines = router::compatible_engines_for_model(
            &state,
            &registered,
            "unrelated",
            Some(&discovered[2].path),
            &custom_args,
        );
        assert_eq!(
            unrelated_engines.iter().map(|engine| engine.name.as_str()).collect::<Vec<_>>(),
            vec!["llama-prismml"]
        );
        let near_engines = router::compatible_engines_for_model(
            &state,
            &registered,
            near_id,
            Some(&discovered[3].path),
            &custom_args,
        );
        assert_eq!(
            near_engines.iter().map(|engine| engine.name.as_str()).collect::<Vec<_>>(),
            vec!["llama-prismml"]
        );

        let mut selected = HashMap::from([
            (qwen_id.to_string(), "llama-prismml".to_string()),
            (qwen_xl_id.to_string(), "llama-prismml".to_string()),
        ]);
        let catalog = build_scanned_catalog(
            &state,
            &installed,
            &custom_args,
            &discovered,
            &mut selected,
        );
        assert_eq!(
            catalog.rows.iter().find(|row| row.model.id == qwen_id).unwrap().engine.name,
            "llama-official"
        );
        assert_eq!(
            catalog.rows.iter().find(|row| row.model.id == qwen_xl_id).unwrap().engine.name,
            "llama-official"
        );
        assert_eq!(
            catalog.rows.iter().find(|row| row.model.id == "unrelated").unwrap().engine.name,
            "llama-prismml"
        );
        assert_eq!(
            catalog.rows.iter().find(|row| row.model.id == near_id).unwrap().engine.name,
            "llama-prismml"
        );
    }

    #[test]
    fn scanned_catalog_benchmark() {
        let cfg = test_catalog_config();
        let routable: HashSet<String> = [
            "llama-prismml".to_string(),
            "llama-official".to_string(),
        ].into_iter().collect();
        let installed = routable.clone();
        let discovered: Vec<DiscModel> = (0..128)
            .map(|index| DiscModel {
                id: format!("model-{index:03}"),
                size_gib: 1.0,
                path: format!("C:/models/model-{index:03}.gguf"),
                kind: "GGUF",
            })
            .collect();
        let mut selected = HashMap::new();
        let custom_args: custom_args::CustomArgs = HashMap::new();
        let state = test_app_state(cfg, routable);
        let warmup = build_scanned_catalog(
            &state,
            &installed,
            &custom_args,
            &discovered,
            &mut selected,
        );
        assert_eq!(warmup.rows.len(), discovered.len());

        let rounds = 512;
        let start = Instant::now();
        let mut total_rows = 0;
        for _ in 0..rounds {
            let catalog = build_scanned_catalog(
                &state,
                &installed,
                &custom_args,
                &discovered,
                &mut selected,
            );
            total_rows += catalog.rows.len();
        }
        let elapsed_ns = start.elapsed().as_nanos();
        assert_eq!(total_rows, discovered.len() * rounds);
        println!("METRIC scanned_catalog_build_ns={}", elapsed_ns / rounds as u128);
        println!("METRIC scanned_catalog_rows={}", total_rows / rounds);
    }

    #[test]
    fn scan_variable_width_shards_non_shard_of_and_parent_grouping() {
        let tmp = TempDir::new("shards-and-of");
        let dir_a = tmp.0.join("dir_a");
        let dir_b = tmp.0.join("dir_b");
        write_bytes(&dir_a.join("Qwen-01-of-03.gguf"), 1024);
        write_bytes(&dir_a.join("Qwen-02-of-03.gguf"), 1024);
        write_bytes(&dir_a.join("Qwen-3-of-3.gguf"), 1024);
        write_bytes(&dir_a.join("Lord-of-the-Rings-7B-Q4_K_M.gguf"), 512);
        write_bytes(&dir_a.join("Best-of-2025.gguf"), 512);
        write_bytes(&dir_a.join("Rule-of-3-7B.gguf"), 512);
        write_bytes(&dir_a.join("Game-of-Thrones-0001-of-0002.gguf"), 1024);
        write_bytes(&dir_a.join("Game-of-Thrones-0002-of-0002.gguf"), 1024);
        write_bytes(&dir_b.join("Qwen-01-of-02.gguf"), 4096);
        write_bytes(&dir_b.join("Qwen-02-of-02.gguf"), 4096);

        let res = scan_discovered(&[tmp.0.to_string_lossy().into_owned()]);
        assert_eq!(res.len(), 6, "unexpected entries: {:?}", res.iter().map(|d| (&d.id, d.kind, &d.path)).collect::<Vec<_>>());

        let find = |id: &str, path_substr: &str| {
            res.iter().find(|d| d.id == id && d.path.contains(path_substr)).unwrap()
        };
        let qwen_a = find("Qwen", "dir_a");
        assert_eq!(qwen_a.kind, "sharded");
        assert!((qwen_a.size_gib - (3072.0 / GIB)).abs() < 1e-12);

        let qwen_b = find("Qwen", "dir_b");
        assert_eq!(qwen_b.kind, "sharded");
        assert!((qwen_b.size_gib - (8192.0 / GIB)).abs() < 1e-12);

        let got = find("Game-of-Thrones", "dir_a");
        assert_eq!(got.kind, "sharded");
        assert!((got.size_gib - (2048.0 / GIB)).abs() < 1e-12);

        for standalone in ["Lord-of-the-Rings-7B-Q4_K_M", "Best-of-2025", "Rule-of-3-7B"] {
            let item = find(standalone, "dir_a");
            assert_eq!(item.kind, "GGUF");
            assert!((item.size_gib - (512.0 / GIB)).abs() < 1e-12);
        }
    }

    #[test]
    fn scan_overlapping_and_duplicate_roots_deduplicate() {
        let tmp = TempDir::new("overlap-roots");
        let sub = tmp.0.join("sub");
        write_bytes(&tmp.0.join("standalone.gguf"), 1024);
        write_bytes(&sub.join("shard-01-of-02.gguf"), 2048);
        write_bytes(&sub.join("shard-02-of-02.gguf"), 2048);

        let root_s = tmp.0.to_string_lossy().into_owned();
        let root_slash = format!("{root_s}\\");
        let sub_s = sub.to_string_lossy().into_owned();

        for order in [
            vec![root_s.clone(), root_slash, sub_s.clone()],
            vec![sub_s, root_s],
        ] {
            let res = scan_discovered(&order);
            assert_eq!(res.len(), 2);
            assert_eq!(res[0].id, "shard");
            assert!((res[0].size_gib - (4096.0 / GIB)).abs() < 1e-12);
            assert_eq!(res[1].id, "standalone");
            assert!((res[1].size_gib - (1024.0 / GIB)).abs() < 1e-12);
        }
    }

    #[test]
    fn explorer_helper_formats_raw_select_and_rejects_quotes_or_missing() {
        assert_eq!(
            explorer_select_arg(r"D:\My Models, v2\model, q4.gguf").unwrap(),
            r#"/select,"D:\My Models, v2\model, q4.gguf""#
        );
        assert!(explorer_select_arg(r#"D:\bad"quote\model.gguf"#).is_err());
        assert!(open_in_explorer(r#"D:\bad"quote\model.gguf"#, true).is_err());
        let missing = std::env::temp_dir().join(format!("servewin-missing-{}.gguf", std::process::id()));
        let err = open_in_explorer(&missing.to_string_lossy(), true).unwrap_err();
        assert!(err.contains("Missing"), "unexpected error: {err}");
    }

    #[test]
    fn shard_dir_resolves_to_first_shard_file() {
        let tmp = TempDir::new("shard-launch-path");
        let sub = tmp.0.join("bundle");
        write_bytes(&sub.join("Alpha-00002-of-00003.gguf"), 1024);
        write_bytes(&sub.join("Alpha-00003-of-00003.gguf"), 1024);
        write_bytes(&sub.join("Alpha-00001-of-00003.gguf"), 1024);
        write_bytes(&sub.join("Beta-00002-of-00002.gguf"), 512);
        write_bytes(&sub.join("Beta-00001-of-00002.gguf"), 512);
        write_bytes(&sub.join("mmproj-Alpha-00001-of-00001.gguf"), 256);
        write_bytes(&sub.join("standalone.gguf"), 2048);

        let res = scan_discovered(&[tmp.0.to_string_lossy().into_owned()]);
        let alpha = res.iter().find(|d| d.id == "Alpha").unwrap();
        let beta = res.iter().find(|d| d.id == "Beta").unwrap();
        let standalone = res.iter().find(|d| d.id == "standalone").unwrap();

        // Explorer location path remains the parent directory for sharded GGUFs
        assert_eq!(alpha.kind, "sharded");
        assert_eq!(Path::new(&alpha.path), sub.as_path());

        // Launch path resolves to lexicographically first matching shard file
        assert_eq!(
            resolve_launch_path(&alpha.path, &alpha.id).as_deref(),
            Some(sub.join("Alpha-00001-of-00003.gguf").to_string_lossy().as_ref())
        );
        assert_eq!(
            resolve_launch_path(&beta.path, &beta.id).as_deref(),
            Some(sub.join("Beta-00001-of-00002.gguf").to_string_lossy().as_ref())
        );
        assert_eq!(
            resolve_launch_path(&standalone.path, &standalone.id).as_deref(),
            Some(sub.join("standalone.gguf").to_string_lossy().as_ref())
        );
        assert!(resolve_launch_path(&sub.to_string_lossy(), "Missing").is_none());
    }
    fn cli_args(args: &[&str]) -> Result<CliArgs, String> {
        parse_cli_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parse_cli_headless_full_flags() {
        let cli = cli_args(&[
            "--headless",
            "--port",
            "9000",
            "--admin",
            "--audit-log",
            "logs/a.jsonl",
            "custom.toml",
        ])
        .expect("full flag parse");
        assert!(cli.headless);
        assert_eq!(cli.port, Some(9000));
        assert_eq!(cli.admin, Some(true));
        assert_eq!(cli.audit_log, Some(PathBuf::from("logs/a.jsonl")));
        assert_eq!(cli.config_path, Some(PathBuf::from("custom.toml")));
        assert!(!cli.show_version);
    }

    #[test]
    fn parse_cli_no_admin_and_version() {
        let cli = cli_args(&["--no-admin"]).expect("no-admin parse");
        assert_eq!(cli.admin, Some(false));
        assert!(cli_args(&["--version"]).unwrap().show_version);
        assert!(cli_args(&["-V"]).unwrap().show_version);
    }

    #[test]
    fn parse_cli_unknown_and_invalid_values_error() {
        assert!(cli_args(&["--bogus"]).is_err());
        assert!(cli_args(&["--port"]).is_err());
        assert!(cli_args(&["--port", "not-a-port"]).is_err());
        assert!(cli_args(&["--port", "99999"]).is_err());
    }

    #[test]
    fn parse_cli_positional_config_path_compat() {
        let cli = cli_args(&["my-engines.toml"]).expect("positional parse");
        assert_eq!(cli.config_path, Some(PathBuf::from("my-engines.toml")));
        assert!(!cli.headless);
        assert!(cli_args(&["a.toml", "b.toml"]).is_err());
    }

    #[test]
    fn headless_startup_registers_scanned_models_from_scan_roots() {
        let tmp = TempDir::new("headless-scan");
        write_bytes(&tmp.0.join("demo-model.gguf"), 1024);
        let mut cfg = test_catalog_config();
        cfg.scan_roots = vec![tmp.0.to_string_lossy().into_owned()];
        let routable: HashSet<String> = [
            "llama-official".to_string(),
            "llama-prismml".to_string(),
        ]
        .into_iter()
        .collect();
        let state = test_app_state(cfg, routable);
        assert!(locks::read_recover(&state.registered_models).is_empty());

        register_headless_scanned_models(&state);

        let reg = locks::read_recover(&state.registered_models);
        assert!(
            reg.contains_key("demo-model"),
            "expected demo-model to be registered, got: {:?}",
            reg.keys().collect::<Vec<_>>()
        );
    }
}
