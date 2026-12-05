//! egui 界面：会话侧栏 + 聊天流式渲染 + 设置页。
//!
//! UI 只做渲染与输入；所有智能体工作在 tokio runtime 里跑，
//! 事件经 [`rustagent_core::AgentRun`] 推回 UI 线程。

use std::sync::Arc;

use eframe::egui;
use egui::{Color32, RichText, ScrollArea};

use rustagent_core::{
    rebuild_history, spawn_turn, AppSettings, AgentConfig, AgentEvent, AgentRun, LlmClient, Store,
    ToolRegistry,
};
use rustagent_msb_client::{GatewayClient, GatewayConfig, SandboxRunTool};

#[derive(Clone, Copy, PartialEq)]
enum Role {
    User,
    Assistant,
    SystemNotice,
}

struct ChatMsg {
    role: Role,
    text: String,
    tool: Option<ToolCard>,
}

#[derive(Default, Clone)]
struct ToolCard {
    name: String,
    args: String,
    result: String,
    running: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Chat,
    Settings,
}

pub struct App {
    page: Page,
    store: Arc<Store>,
    settings: AppSettings,
    registry: Arc<ToolRegistry>,
    sessions: Vec<rustagent_core::SessionMeta>,
    active_session: Option<u64>,
    view: Vec<ChatMsg>,
    input: String,
    run: Option<AgentRun>,
    live_text: String,
    live_tool: Option<String>,
    save_note: Option<(String, std::time::Instant)>,
    ime_focused: bool,
}

const DEFAULT_SYSTEM_PROMPT: &str = "\
你是 RustAgent，一个完全运行在用户 Android 设备上的智能体（Rust 原生实现）。
能力与约定：
- fs_* 工具读写 App 私有存储（相对路径，不可越界）。
- http_fetch 抓网页/调 API；sandbox_run 在远程 microVM 沙箱隔离执行不可信代码——
  任何要执行用户代码/复杂计算的任务都应走 sandbox_run。
- device_* / permissions_* 访问设备能力；敏感操作（通讯录/短信/通话记录）先查
  permissions_status，未授权时调用 permissions_request 并向用户解释用途。
- 回答用中文、简洁；执行完工具后给出结论而不是罗列原始输出。";

/// 内嵌中文字体（Noto Sans SC，OFL 许可），保证 Android/桌面都有 CJK 字形
const NOTO_SANS_SC: &[u8] = include_bytes!("../assets/fonts/NotoSansSC-Regular.ttf");

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(16, 17, 22);
        visuals.window_fill = Color32::from_rgb(22, 24, 30);
        visuals.extreme_bg_color = Color32::from_rgb(12, 13, 17);
        visuals.selection.bg_fill = Color32::from_rgb(60, 90, 170);
        cc.egui_ctx.set_visuals(visuals);

        // 注册中文字体（追加到默认字体族之后，Latin 仍走默认字体）
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "noto_sans_sc".into(),
            std::sync::Arc::new(egui::FontData::from_static(NOTO_SANS_SC)),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("noto_sans_sc".into());
        }
        cc.egui_ctx.set_fonts(fonts);

        let data_dir = crate::platform::data_dir();
        let store = Arc::new(Store::open(data_dir.join("agent.redb")).expect("打开本地存储失败"));
        let settings = store.load_settings();

        let mut sessions = store.list_sessions();
        if sessions.is_empty() {
            let s = store.create_session("新会话").expect("创建会话失败");
            sessions.push(s);
        }
        let active_session = sessions.first().map(|s| s.id);

        let registry = Self::build_registry(&settings, &data_dir);
        let mut app = Self {
            page: Page::Chat,
            store,
            settings,
            registry,
            sessions,
            active_session,
            view: Vec::new(),
            input: String::new(),
            run: None,
            live_text: String::new(),
            live_tool: None,
            save_note: None,
            ime_focused: false,
        };
        app.reload_view();
        app
    }

    /// 组装工具注册表（fs/http/clock + 设备工具 + 远程沙箱）
    fn build_registry(settings: &AppSettings, data_dir: &std::path::Path) -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        let root = data_dir.to_path_buf();
        reg.register(Arc::new(rustagent_core::FsReadTool { root: root.clone() }));
        reg.register(Arc::new(rustagent_core::FsWriteTool { root: root.clone() }));
        reg.register(Arc::new(rustagent_core::FsListTool { root: root.clone() }));
        reg.register(Arc::new(rustagent_core::FsDeleteTool { root: root.clone() }));
        reg.register(Arc::new(rustagent_core::HttpFetchTool));
        reg.register(Arc::new(rustagent_core::ClockTool));

        rustagent_tools_device::register_all(&mut reg);

        let gw = GatewayConfig {
            url: settings.gateway_url.clone(),
            token: settings.gateway_token.clone(),
        };
        if gw.enabled() {
            match GatewayClient::new(gw) {
                Ok(client) => SandboxRunTool::new(Arc::new(client), settings.sandbox_image.clone())
                    .register(&mut reg),
                Err(e) => log::warn!("网关客户端构建失败: {e:#}"),
            }
        }
        Arc::new(reg)
    }

    fn session_meta(&self) -> Option<&rustagent_core::SessionMeta> {
        self.sessions.iter().find(|s| Some(s.id) == self.active_session)
    }

    fn reload_view(&mut self) {
        self.view.clear();
        self.live_tool = None;
        let Some(meta) = self.session_meta().cloned() else { return };
        for m in self.store.messages(meta.id) {
            match m.role {
                rustagent_core::Role::User => self.view.push(ChatMsg {
                    role: Role::User,
                    text: m.content,
                    tool: None,
                }),
                rustagent_core::Role::Assistant => {
                    let tool = m.tool_calls.first().map(|c| ToolCard {
                        name: c.name.clone(),
                        args: c.arguments.clone(),
                        result: String::new(),
                        running: false,
                    });
                    if !m.content.is_empty() {
                        self.view.push(ChatMsg { role: Role::Assistant, text: m.content, tool });
                    } else if let Some(t) = tool {
                        self.view.push(ChatMsg {
                            role: Role::SystemNotice,
                            text: String::new(),
                            tool: Some(t),
                        });
                    }
                }
                rustagent_core::Role::Tool => {
                    // 追加到最近一张同名片子
                    if let Some(card) = self.view.iter_mut().rev().find_map(|v| v.tool.as_mut()) {
                        card.result = m.content;
                        card.running = false;
                    }
                }
                rustagent_core::Role::System => self.view.push(ChatMsg {
                    role: Role::SystemNotice,
                    text: m.content,
                    tool: None,
                }),
            }
        }
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        let mut reload = false;
        if let Some(run) = &mut self.run {
            while let Some(ev) = run.try_recv() {
                match ev {
                    AgentEvent::UserMessage(_) => {}
                    AgentEvent::AssistantDelta(d) => self.live_text.push_str(&d),
                    AgentEvent::ToolStarted { name, args, .. } => {
                        self.live_text.push('\n');
                        self.live_tool = Some(format!("{name} {args}"));
                        reload = false;
                    }
                    AgentEvent::ToolFinished { .. } => reload = true,
                    AgentEvent::AssistantDone(_) => reload = true,
                    AgentEvent::Error(e) => {
                        self.view.push(ChatMsg {
                            role: Role::SystemNotice,
                            text: format!("⚠ {e}"),
                            tool: None,
                        });
                    }
                    AgentEvent::TurnDone => {
                        reload = true;
                        self.run = None;
                        break;
                    }
                }
            }
        }
        if reload {
            self.live_text.clear();
            self.live_tool = None;
            self.reload_view();
            self.sync_session_list();
        }
        if self.run.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        if let Some((_, at)) = self.save_note {
            if at.elapsed() > std::time::Duration::from_secs(3) {
                self.save_note = None;
            }
        }
    }

    fn sync_session_list(&mut self) {
        self.sessions = self.store.list_sessions();
        if self.sessions.is_empty() {
            let s = self.store.create_session("新会话").expect("创建会话失败");
            let id = s.id;
            self.sessions.push(s);
            self.active_session = Some(id);
        }
    }

    fn is_busy(&self) -> bool {
        self.run.as_ref().map(|r| r.is_busy()).unwrap_or(false)
    }
}

impl eframe::App for App {
    /// 非 UI 逻辑：轮询智能体事件流（隐藏窗口时也会被调用）
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_sidebar(ui);
        match self.page {
            Page::Chat => self.draw_chat(ui),
            Page::Settings => self.draw_settings(ui),
        }
    }
}

impl App {
    fn draw_sidebar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("sessions")
            .resizable(false)
            .default_size(130.0)
            .show(ui, |ui| {
                ui.add_space(8.0);
                if ui.selectable_label(self.page == Page::Chat, "💬 会话").clicked() {
                    self.page = Page::Chat;
                }
                if ui.selectable_label(self.page == Page::Settings, "⚙ 设置").clicked() {
                    self.page = Page::Settings;
                }
                ui.separator();
                ScrollArea::vertical().show(ui, |ui| {
                    let active = self.active_session;
                    let is_chat = self.page == Page::Chat;
                    let mut clicked: Option<(u64, String)> = None;
                    for s in &self.sessions {
                        let selected = Some(s.id) == active && is_chat;
                        if ui.selectable_label(selected, &s.title).clicked() {
                            clicked = Some((s.id, s.title.clone()));
                        }
                    }
                    if let Some((id, _)) = clicked {
                        self.active_session = Some(id);
                        self.page = Page::Chat;
                        self.live_text.clear();
                        self.reload_view();
                    }
                });
                ui.separator();
                if ui.button("＋ 新会话").clicked() {
                    let s = self.store.create_session("新会话").expect("创建会话失败");
                    let id = s.id;
                    self.sessions.push(s);
                    self.active_session = Some(id);
                    self.page = Page::Chat;
                    self.live_text.clear();
                    self.reload_view();
                }
            });
    }

    fn draw_chat(&mut self, ui: &mut egui::Ui) {
        let busy = self.is_busy();

        egui::Panel::top("chat_header")
            .exact_size(38.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(
                        RichText::new(self.session_meta().map(|s| s.title.as_str()).unwrap_or("会话"))
                            .size(18.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if busy && ui.button("停止").clicked() {
                            if let Some(r) = &self.run {
                                r.cancel();
                            }
                        }
                        ui.label(RichText::new(if busy { "运行中" } else { "就绪" }).small().weak());
                    });
                });
            });

        egui::Panel::bottom("chat_input")
            .exact_size(56.0)
            .show(ui, |ui| {
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let send = ui.add(
                        egui::TextEdit::singleline(&mut self.input)
                            .hint_text(if busy { "任务执行中…" } else { "给智能体下达任务…" })
                            .desired_width(ui.available_width() - 72.0),
                    );
                    let was_focused = self.ime_focused;
                    let focused = send.has_focus();
                    if focused {
                        send.request_focus();
                    }
                    if focused && !was_focused {
                        // 获得焦点时拉起 Android 软键盘
                        #[cfg(target_os = "android")]
                        if let Some(app) = crate::platform::android_app() {
                            app.show_soft_input(true);
                        }
                    }
                    if !focused && was_focused {
                        #[cfg(target_os = "android")]
                        if let Some(app) = crate::platform::android_app() {
                            app.hide_soft_input(false);
                        }
                    }
                    self.ime_focused = focused;
                    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let clicked = ui.button("发送").clicked() || (enter && focused);
                    if clicked {
                        self.send();
                    }
                });
            });

        egui::CentralPanel::default().show(ui, |ui| {
            ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for m in &self.view {
                        draw_msg(ui, m);
                    }
                    if self.view.is_empty() {
                        ui.centered_and_justified(|ui| {
                            ui.weak("发一条消息开始对话");
                        });
                    }
                    // 工具运行指示
                    if let Some(t) = &self.live_tool {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(14.0));
                            ui.weak(RichText::new(format!("工具执行中: {t}")).small());
                        });
                    }
                    // 流式中的助手回复
                    if !self.live_text.trim().is_empty() {
                        bubble(
                            ui,
                            self.live_text.trim_end(),
                            Color32::from_rgb(34, 38, 48),
                            Color32::from_rgb(232, 234, 240),
                        );
                    }
                });
        });
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("⚙ 设置");
            ui.add_space(6.0);

            ui.group(|ui| {
                ui.label(RichText::new("LLM（OpenAI 兼容 API）").strong());
                ui.add_space(4.0);
                egui::Grid::new("llm_settings").num_columns(2).show(ui, |ui| {
                    ui.label("Base URL");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.llm.base_url)
                            .desired_width(240.0),
                    );
                    ui.end_row();
                    ui.label("API Key");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.llm.api_key)
                            .password(true)
                            .desired_width(240.0),
                    );
                    ui.end_row();
                    ui.label("Model");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.llm.model)
                            .desired_width(240.0),
                    );
                    ui.end_row();
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.label(RichText::new("microsandbox 网关（远程沙箱）").strong());
                ui.add_space(4.0);
                egui::Grid::new("msb_settings").num_columns(2).show(ui, |ui| {
                    ui.label("网关 URL");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.gateway_url)
                            .hint_text("http://10.0.2.2:8765")
                            .desired_width(240.0),
                    );
                    ui.end_row();
                    ui.label("Token");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.gateway_token)
                            .password(true)
                            .desired_width(240.0),
                    );
                    ui.end_row();
                    ui.label("默认镜像");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.sandbox_image)
                            .desired_width(240.0),
                    );
                    ui.end_row();
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.label(RichText::new("系统提示词（可留空用默认）").strong());
                let mut sp = self.settings.system_prompt.clone();
                if ui.add(
                    egui::TextEdit::multiline(&mut sp)
                        .desired_rows(3)
                        .desired_width(ui.available_width()),
                )
                .changed()
                {
                    self.settings.system_prompt = sp;
                }
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("保存设置").clicked() {
                    match self.store.save_settings(&self.settings) {
                        Ok(()) => {
                            self.registry = Self::build_registry(&self.settings.clone(), &crate::platform::data_dir());
                            self.save_note =
                                Some(("已保存，工具集已按新配置重建".into(), std::time::Instant::now()));
                        }
                        Err(e) => {
                            self.save_note =
                                Some((format!("保存失败: {e:#}"), std::time::Instant::now()));
                        }
                    }
                }
                if let Some((msg, _)) = &self.save_note {
                    ui.label(RichText::new(msg).small());
                }
            });
            ui.weak("模拟器内网关地址用 http://10.0.2.2:8765（宿主机回环）");
        });
    }

    fn send(&mut self) {
        let text = std::mem::take(&mut self.input);
        if text.trim().is_empty() {
            return;
        }
        if self.is_busy() {
            self.view.push(ChatMsg {
                role: Role::SystemNotice,
                text: "⚠ 当前有任务在执行，请先等待完成或点击停止".into(),
                tool: None,
            });
            self.input = text;
            return;
        }

        // 兜底确保会话存在
        self.sync_session_list();
        let Some(meta) = self.session_meta().cloned() else { return };

        // 用首条用户消息命名会话
        if meta.title == "新会话" {
            let t: String = text.chars().take(14).collect();
            let _ = self.store.touch_title(meta.id, t);
            self.sync_session_list();
        }

        let prompt = if self.settings.system_prompt.trim().is_empty() {
            DEFAULT_SYSTEM_PROMPT.to_string()
        } else {
            self.settings.system_prompt.clone()
        };
        let history = rebuild_history(&self.store, &meta, &prompt);

        let llm = match LlmClient::new(self.settings.llm.clone()) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                self.view.push(ChatMsg {
                    role: Role::SystemNotice,
                    text: format!("⚠ LLM 客户端构建失败: {e:#}"),
                    tool: None,
                });
                self.input = text;
                return;
            }
        };

        let cfg = AgentConfig {
            llm,
            registry: self.registry.clone(),
            system_prompt: prompt,
            max_iterations: self.settings.max_iterations,
            store: Some(self.store.clone()),
            session_id: Some(meta.id),
            rt: Some(crate::platform::runtime().handle().clone()),
        };
        log::info!("发起智能体回合: session={}", meta.id);
        self.live_text.clear();
        self.run = Some(spawn_turn(cfg, history, text));
    }
}

fn draw_msg(ui: &mut egui::Ui, m: &ChatMsg) {
    match m.role {
        Role::User => {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                bubble(ui, &m.text, Color32::from_rgb(46, 88, 160), Color32::WHITE);
            });
        }
        Role::Assistant => {
            bubble(ui, &m.text, Color32::from_rgb(34, 38, 48), Color32::from_rgb(232, 234, 240));
        }
        Role::SystemNotice => {
            if m.text.is_empty() {
                // 只有工具卡片
            } else {
                ui.centered_and_justified(|ui| {
                    ui.weak(RichText::new(&m.text).small());
                });
            }
        }
    }
    if let Some(tool) = &m.tool {
        let state = if tool.running { "⏳ " } else { "🔧 " };
        let header = format!("{state}{}（点击展开）", tool.name);
        ui.indent("tool", |ui| {
            egui::CollapsingHeader::new(RichText::new(header).small())
                .default_open(false)
                .show(ui, |ui| {
                    ui.monospace(RichText::new(format!("参数: {}", tool.args)).small());
                    ui.separator();
                    ui.monospace(RichText::new(&tool.result).small());
                });
        });
    }
    ui.add_space(4.0);
}

fn bubble(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    egui::Frame::default()
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() * 0.82);
            ui.label(RichText::new(text).color(fg));
        });
}
