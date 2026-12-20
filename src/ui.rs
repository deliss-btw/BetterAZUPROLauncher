use crate::{
    api::Release,
    diagnostics, game, launcher_update,
    manifest::Manifest,
    state,
    update::{self, Plan},
    verify::{self, Event, Progress},
};
use eframe::egui::{self, Color32, RichText, Vec2};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Instant,
};

const PAPER: Color32 = Color32::from_rgb(239, 233, 222);
const MUTED: Color32 = Color32::from_rgb(170, 163, 152);
const GOLD: Color32 = Color32::from_rgb(215, 185, 124);

fn folder_label(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = text.strip_prefix(r"\\?\")
        && local.as_bytes().get(1) == Some(&b':')
    {
        local.to_owned()
    } else {
        text
    }
}

fn configure_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut style = egui::Style {
        visuals: egui::Visuals::dark(),
        ..Default::default()
    };
    style.visuals.panel_fill = Color32::from_rgb(22, 21, 20);
    style.visuals.override_text_color = Some(PAPER);
    style.visuals.selection.bg_fill = Color32::from_rgb(94, 79, 51);
    style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(42, 40, 36);
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(58, 54, 46);
    style.spacing.item_spacing = Vec2::new(12.0, 12.0);
    style.spacing.button_padding = Vec2::new(16.0, 12.0);
    for role in [egui::TextStyle::Body, egui::TextStyle::Button] {
        style
            .text_styles
            .insert(role, egui::FontId::proportional(16.0));
    }
    ctx.set_style_of(egui::Theme::Dark, style);
}

struct Installation {
    root: PathBuf,
    manifest: Option<Arc<Manifest>>,
    pending: Option<state::PendingUpdate>,
    warning: Option<String>,
}

enum Message {
    Loaded(Result<Installation, String>),
    Verify(Event),
    Prepared(Result<(Arc<Release>, Plan), String>),
    Update(update::Event),
    Updated(Result<Option<Manifest>, String>),
}

enum LauncherMessage {
    Checked(Result<Option<launcher_update::Available>, String>),
    Progress(u64, u64),
    Prepared(Result<launcher_update::Prepared, String>),
}

pub struct Launcher {
    installation: Option<Installation>,
    cover: Option<egui::TextureHandle>,
    receiver: Option<Receiver<Message>>,
    cancel: Arc<AtomicBool>,
    progress: Option<Progress>,
    status: String,
    error: bool,
    installing: bool,
    release: Option<Arc<Release>>,
    damaged: HashSet<String>,
    paused: bool,
    launcher_sender: Sender<LauncherMessage>,
    launcher_receiver: Receiver<LauncherMessage>,
    launcher_release: Option<launcher_update::Available>,
    launcher_status: String,
    launcher_busy: bool,
    launcher_downloading: bool,
    launcher_progress: Option<(u64, u64)>,
    launcher_cancel: Arc<AtomicBool>,
    launcher_prepared: Option<launcher_update::Prepared>,
    startup_frames: u8,
    transfer_sample: Option<(Instant, u64)>,
    transfer_speed: f64,
}

impl Launcher {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_style(&cc.egui_ctx);
        let (launcher_sender, launcher_receiver) = mpsc::channel();
        let mut app = Self {
            installation: None,
            cover: image::load_from_memory(include_bytes!("../assets/cover.png"))
                .ok()
                .map(|image| {
                    let rgba = image.to_rgba8();
                    cc.egui_ctx.load_texture(
                        "game-cover",
                        egui::ColorImage::from_rgba_unmultiplied(
                            [rgba.width() as usize, rgba.height() as usize],
                            &rgba,
                        ),
                        egui::TextureOptions::LINEAR,
                    )
                }),
            receiver: None,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
            status: "choose your game folder to get started".into(),
            error: false,
            installing: false,
            release: None,
            damaged: HashSet::new(),
            paused: false,
            launcher_sender,
            launcher_receiver,
            launcher_release: None,
            launcher_status: String::new(),
            launcher_busy: false,
            launcher_downloading: false,
            launcher_progress: None,
            launcher_cancel: Arc::new(AtomicBool::new(false)),
            launcher_prepared: None,
            startup_frames: 0,
            transfer_sample: None,
            transfer_speed: 0.0,
        };
        match state::Settings::load() {
            Ok(settings) => {
                if let Some(root) = settings.game_dir.or_else(game::discover) {
                    app.load(root, &cc.egui_ctx);
                }
            }
            Err(error) => {
                app.status = format!(
                    "could not load settings: {}",
                    diagnostics::report("settings", &error)
                );
                app.error = true;
            }
        }
        if let Some(error) = diagnostics::failure() {
            app.status = format!("could not write the diagnostic log: {error}");
            app.error = true;
        }
        app.check_launcher(&cc.egui_ctx);
        if std::env::args_os().any(|arg| arg == "--launcher-update-failed") {
            app.launcher_status =
                "the launcher update failed; the previous version was restored".into();
        }
        app
    }

    fn check_launcher(&mut self, ctx: &egui::Context) {
        if self.launcher_busy {
            return;
        }
        self.launcher_busy = true;
        self.launcher_status = "checking launcher updates".into();
        let sender = self.launcher_sender.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                update::runtime()?.block_on(launcher_update::latest())
            })()
            .map_err(|error| diagnostics::report("launcher check", &error));
            let _ = sender.send(LauncherMessage::Checked(result));
            ctx.request_repaint();
        });
    }

    fn update_launcher(&mut self, ctx: &egui::Context) {
        let Some(release) = self.launcher_release.clone() else {
            return;
        };
        if self.launcher_busy || self.receiver.is_some() {
            return;
        }
        self.launcher_busy = true;
        self.launcher_downloading = true;
        self.launcher_status = "downloading launcher update".into();
        self.launcher_progress = None;
        self.launcher_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.launcher_cancel.clone();
        let sender = self.launcher_sender.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                update::runtime()?.block_on(launcher_update::prepare(
                    release,
                    &cancel,
                    |bytes, total| {
                        let _ = sender.send(LauncherMessage::Progress(bytes, total));
                        ctx.request_repaint();
                    },
                ))
            })()
            .map_err(|error| diagnostics::report("launcher download", &error));
            let _ = sender.send(LauncherMessage::Prepared(result));
            ctx.request_repaint();
        });
    }

    fn receive_launcher(&mut self, ctx: &egui::Context) {
        for message in self.launcher_receiver.try_iter() {
            match message {
                LauncherMessage::Checked(result) => {
                    self.launcher_busy = false;
                    match result {
                        Ok(release) => {
                            self.launcher_status = release
                                .as_ref()
                                .map(|release| format!("launcher {} is available", release.version))
                                .unwrap_or_else(|| "the launcher is up to date".into());
                            self.launcher_release = release;
                        }
                        Err(error) => {
                            self.launcher_status =
                                format!("could not check launcher updates: {error}")
                        }
                    }
                }
                LauncherMessage::Progress(bytes, total) => {
                    self.launcher_progress = Some((bytes, total))
                }
                LauncherMessage::Prepared(result) => {
                    self.launcher_busy = false;
                    self.launcher_downloading = false;
                    self.launcher_progress = None;
                    match result {
                        Ok(prepared) => {
                            self.launcher_prepared = Some(prepared);
                            self.launcher_status = "restarting the launcher".into();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(error) => {
                            self.launcher_status = format!("could not update the launcher: {error}")
                        }
                    }
                }
            }
        }
    }

    fn load(&mut self, root: PathBuf, ctx: &egui::Context) {
        diagnostics::record("load", &root.display().to_string());
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        self.status = "reading the installed version".into();
        self.error = false;
        self.progress = None;
        self.release = None;
        self.paused = false;
        self.damaged.clear();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = (|| -> anyhow::Result<Installation> {
                let root = root.canonicalize()?;
                let (manifest, pending) = update::restore(&root)?;
                let warning = state::Settings::remember(&root).err().map(|error| {
                    format!(
                        "could not save settings: {}",
                        diagnostics::report("settings", &error)
                    )
                });
                Ok(Installation {
                    root,
                    manifest: manifest.map(Arc::new),
                    pending,
                    warning,
                })
            })()
            .map_err(|error| diagnostics::report("load", &error));
            let _ = sender.send(Message::Loaded(result));
            ctx.request_repaint();
        });
    }

    fn verify(&mut self, ctx: &egui::Context) {
        self.transfer_sample = None;
        let Some(installation) = &self.installation else {
            return;
        };
        let root = installation.root.clone();
        diagnostics::record("verify", &root.display().to_string());
        let Some(manifest) = installation.manifest.clone() else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        self.status = "checking game files".into();
        self.error = false;
        self.progress = Some(Progress::default());
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = verify::run(&root, &manifest, &cancel, |event| {
                let _ = sender.send(Message::Verify(event));
                ctx.request_repaint();
            });
            if let Err(error) = result {
                diagnostics::error("verify", &error);
                let _ = sender.send(Message::Verify(Event::Error(format!("{error:#}"))));
                ctx.request_repaint();
            }
        });
    }

    fn check_updates(&mut self, ctx: &egui::Context) {
        self.transfer_sample = None;
        let Some(installation) = &self.installation else {
            return;
        };
        let root = installation.root.clone();
        diagnostics::record("check updates", &root.display().to_string());
        let damaged = self.damaged.clone();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        self.progress = None;
        self.status = "fetching manifest".into();
        self.error = false;
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                update::runtime()?.block_on(update::prepare(&root, &cancel, &damaged))
            })()
            .map(|(release, plan)| (Arc::new(release), plan))
            .map_err(|error| diagnostics::report("check updates", &error));
            let _ = sender.send(Message::Prepared(result));
            ctx.request_repaint();
        });
    }

    fn download(&mut self, ctx: &egui::Context) {
        self.transfer_sample = Some((Instant::now(), 0));
        self.transfer_speed = 0.0;
        let (Some(installation), Some(release)) = (&self.installation, &self.release) else {
            return;
        };
        let root = installation.root.clone();
        diagnostics::record("download", &root.display().to_string());
        let release = release.clone();
        let damaged = self.damaged.clone();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        self.progress = Some(Progress::default());
        self.installing = false;
        self.status = "preparing download".into();
        self.error = false;
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                update::runtime()?.block_on(update::run(
                    &root,
                    release,
                    &damaged,
                    cancel,
                    |event| {
                        let _ = sender.send(Message::Update(event));
                        ctx.request_repaint();
                    },
                ))
            })()
            .map_err(|error| diagnostics::report("download", &error));
            let _ = sender.send(Message::Updated(result));
            ctx.request_repaint();
        });
    }

    fn paint_background(&self, ui: &egui::Ui) {
        let rect = ui.max_rect().expand(32.0);
        if let Some(texture) = &self.cover {
            let source = texture.size_vec2();
            let scale = (rect.width() / source.x).max(rect.height() / source.y);
            let visible = rect.size() / (source * scale);
            let uv = egui::Rect::from_center_size(egui::pos2(0.5, 0.5), visible);
            egui::Image::from_texture(texture).uv(uv).paint_at(ui, rect);
        }
        let top = egui::Rect::from_min_size(rect.min, Vec2::new(rect.width(), 108.0));
        let bottom =
            egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 280.0), rect.max);
        ui.painter()
            .rect_filled(top, 0.0, Color32::from_black_alpha(184));
        ui.painter().rect_filled(
            bottom,
            0.0,
            Color32::from_rgba_unmultiplied(22, 21, 20, 240),
        );
    }

    fn receive(&mut self) {
        let messages: Vec<_> = self
            .receiver
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for message in messages {
            let previous_status = self.status.clone();
            match message {
                Message::Loaded(result) => {
                    self.receiver = None;
                    match result {
                        Ok(mut installation) => {
                            self.status = if let Some(pending) = installation.pending.take() {
                                self.paused = true;
                                self.damaged = pending.damaged;
                                let status = format!(
                                    "download paused, version {}; resume when ready",
                                    pending.release.manifest.version
                                );
                                self.release = Some(pending.release);
                                status
                            } else if installation.manifest.is_some() {
                                String::new()
                            } else {
                                "folder selected, ready to install".into()
                            };
                            if let Some(warning) = installation.warning.take() {
                                self.status = warning;
                                self.error = true;
                            }
                            self.installation = Some(installation);
                        }
                        Err(error) => {
                            self.status = error;
                            self.error = true;
                        }
                    }
                }
                Message::Verify(Event::Progress(progress)) => self.progress = Some(progress),
                Message::Verify(Event::Finished(progress, damaged)) => {
                    self.damaged = damaged.into_iter().collect();
                    self.receiver = None;
                    self.error = progress.damaged > 0;
                    self.status = if self.error {
                        format!(
                            "files needing repair: {}, select repair files to continue",
                            progress.damaged
                        )
                    } else {
                        "check complete, all files match".into()
                    };
                    self.progress = Some(progress);
                }
                Message::Verify(Event::Cancelled) => {
                    self.receiver = None;
                    self.status = "file check stopped".into();
                }
                Message::Prepared(result) => {
                    self.receiver = None;
                    match result {
                        Ok((release, plan)) => {
                            let same_version = self
                                .installation
                                .as_ref()
                                .and_then(|game| game.manifest.as_ref())
                                .is_some_and(|manifest| {
                                    manifest.version == release.manifest.version
                                });
                            if plan.downloads.is_empty() && plan.removals.is_empty() && same_version
                            {
                                self.release = None;
                                self.paused = false;
                                self.status = format!(
                                    "no changes found, version {}",
                                    release.manifest.version
                                );
                            } else {
                                self.paused = false;
                                self.status = format!(
                                    "version {}, {} files, {:.2} GB free, {:.2} GB needed",
                                    release.manifest.version,
                                    plan.downloads.len(),
                                    plan.space.available as f64 / 1e9,
                                    plan.space.required as f64 / 1e9
                                );
                                if let Err(error) = plan.space.ensure() {
                                    self.status = diagnostics::report("disk space", &error);
                                    self.error = true;
                                }
                                self.progress = Some(Progress {
                                    bytes: plan.space.reused,
                                    total: plan.bytes,
                                    files: plan.downloads.len(),
                                    ..Progress::default()
                                });
                                self.release = Some(release);
                            }
                        }
                        Err(error) => {
                            self.error = !self.cancel.load(Ordering::Relaxed);
                            self.status = if self.error {
                                error
                            } else {
                                "update check stopped".into()
                            };
                        }
                    }
                }
                Message::Update(update::Event::Status(status)) => self.status = status,
                Message::Update(update::Event::Installing) => {
                    self.installing = true;
                    self.status = "installing verified files".into();
                }
                Message::Update(update::Event::Progress(progress)) => {
                    let now = Instant::now();
                    if let Some((time, bytes)) = self.transfer_sample {
                        let elapsed = now.duration_since(time).as_secs_f64();
                        if elapsed >= 0.5 {
                            let speed = progress.network.saturating_sub(bytes) as f64 / elapsed;
                            let weight = 1.0 - (-elapsed / 3.0).exp();
                            self.transfer_speed += weight * (speed - self.transfer_speed);
                            self.transfer_sample = Some((now, progress.network));
                        }
                    }
                    self.progress = Some(progress)
                }
                Message::Updated(result) => {
                    self.receiver = None;
                    self.installing = false;
                    match result {
                        Ok(Some(manifest)) => {
                            self.status = format!("ready to play, version {}", manifest.version);
                            if let Some(game) = &mut self.installation {
                                game.manifest = Some(Arc::new(manifest));
                            }
                            self.release = None;
                            self.paused = false;
                            self.damaged.clear();
                        }
                        Ok(None) => {
                            self.paused = true;
                            self.status = "download paused, prepared files are saved".into()
                        }
                        Err(error) => {
                            self.paused = self.installation.as_ref().is_some_and(|game| {
                                game.root.join(".better-azupro/pending.json").is_file()
                            });
                            self.status = error;
                            self.error = true;
                        }
                    }
                }
                Message::Verify(Event::Error(error)) => {
                    self.receiver = None;
                    self.status = error;
                    self.error = true;
                }
            }
            if self.status != previous_status && !self.status.is_empty() {
                diagnostics::record(if self.error { "error" } else { "status" }, &self.status);
            }
        }
    }
}

impl eframe::App for Launcher {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.receive();
        self.receive_launcher(ctx);
        if self.startup_frames < 2 {
            self.startup_frames += 1;
            if self.startup_frames == 2 {
                launcher_update::announce_ready();
            } else {
                ctx.request_repaint();
            }
        }
        let busy = self.receiver.is_some()
            || self.launcher_downloading
            || self.launcher_prepared.is_some();
        let installed = self
            .installation
            .as_ref()
            .is_some_and(|game| game.manifest.is_some());
        let primary = if self.paused && self.release.is_some() {
            "resume"
        } else if !self.damaged.is_empty() {
            "repair files"
        } else if !installed {
            "install game"
        } else if self.release.is_some() {
            "update"
        } else {
            "play"
        };
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(22, 21, 20))
                    .inner_margin(32),
            )
            .show(ctx, |ui| {
                self.paint_background(ui);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Better AZUPRO").size(20.0));
                    ui.label(RichText::new("/ jp").color(GOLD));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.menu_button("help", |ui| {
                            ui.label(format!("launcher {}", env!("CARGO_PKG_VERSION")));
                            ui.label(&self.launcher_status);
                            if ui
                                .add_enabled(
                                    !self.launcher_busy,
                                    egui::Button::new("check launcher updates"),
                                )
                                .clicked()
                            {
                                self.check_launcher(ctx);
                            }
                            ui.separator();
                            if ui.button("open logs folder").clicked() {
                                if let Err(error) = diagnostics::open_folder() {
                                    self.status = diagnostics::report("open logs", &error);
                                    self.error = true;
                                }
                                ui.close();
                            }
                            if ui.button("licenses").clicked() {
                                if let Err(error) = diagnostics::open_licenses() {
                                    self.status = diagnostics::report("open licenses", &error);
                                    self.error = true;
                                }
                                ui.close();
                            }
                        });
                        if self.launcher_release.is_some() && !self.launcher_downloading {
                            if ui
                                .add_enabled(
                                    !busy && !self.launcher_busy,
                                    egui::Button::new("update and restart"),
                                )
                                .clicked()
                            {
                                self.update_launcher(ctx);
                            }
                        } else if let Some((bytes, total)) = self.launcher_progress {
                            ui.label(format!(
                                "launcher update: {:.0}%",
                                bytes as f64 * 100.0 / total as f64
                            ));
                        } else if self.launcher_downloading {
                            ui.label("downloading launcher update");
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new("game folder"))
                            .clicked()
                            && let Some(root) = rfd::FileDialog::new()
                                .set_title("azur promilia jp folder")
                                .pick_folder()
                        {
                            self.load(root, ctx);
                        }
                    });
                });
                ui.add_space((ui.available_height() - 224.0).max(96.0));
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Azur Promilia").size(32.0));
                        let version = self
                            .installation
                            .as_ref()
                            .map(|game| {
                                game.manifest
                                    .as_ref()
                                    .map(|manifest| format!("japan, version {}", manifest.version))
                                    .unwrap_or_else(|| "japan, not installed".into())
                            })
                            .unwrap_or_else(|| "japan, no game selected".into());
                        ui.label(RichText::new(version).color(MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                !busy && self.installation.is_some(),
                                egui::Button::new(
                                    RichText::new(primary).color(Color32::from_rgb(30, 27, 22)),
                                )
                                .fill(GOLD)
                                .min_size(Vec2::new(144.0, 48.0)),
                            )
                            .clicked()
                        {
                            if self.release.is_some() {
                                self.download(ctx);
                            } else if !self.damaged.is_empty()
                                || self
                                    .installation
                                    .as_ref()
                                    .is_some_and(|game| game.manifest.is_none())
                            {
                                self.check_updates(ctx);
                            } else if let Some(game) = &self.installation {
                                match game::launch(&game.root) {
                                    Ok(()) => {
                                        diagnostics::record(
                                            "play",
                                            &game.root.display().to_string(),
                                        );
                                        self.status = "game client started".into();
                                        self.error = false;
                                    }
                                    Err(error) => {
                                        self.status = diagnostics::report("play", &error);
                                        self.error = true;
                                    }
                                }
                            }
                        }
                        if busy {
                            if ui
                                .add_enabled(
                                    !self.installing && self.launcher_prepared.is_none(),
                                    egui::Button::new("stop"),
                                )
                                .clicked()
                            {
                                if self.launcher_downloading {
                                    self.launcher_cancel.store(true, Ordering::Relaxed);
                                } else {
                                    self.cancel.store(true, Ordering::Relaxed);
                                }
                            }
                        } else {
                            if ui
                                .add_enabled(
                                    self.installation.is_some(),
                                    egui::Button::new("check updates"),
                                )
                                .clicked()
                            {
                                self.check_updates(ctx);
                            }
                            if ui
                                .add_enabled(
                                    self.installation
                                        .as_ref()
                                        .is_some_and(|game| game.manifest.is_some()),
                                    egui::Button::new("check files"),
                                )
                                .clicked()
                            {
                                self.verify(ctx);
                            }
                        }
                    });
                });
                ui.add_space(20.0);
                ui.separator();
                ui.add_space(8.0);
                ui.label(RichText::new(&self.status).color(if self.error {
                    Color32::from_rgb(235, 155, 136)
                } else {
                    MUTED
                }));
                if let Some(progress) = &self.progress {
                    let fraction = if progress.total == 0 {
                        0.0
                    } else {
                        progress.bytes as f32 / progress.total as f32
                    };
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .fill(GOLD)
                            .desired_height(4.0),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} / {} files, {:.2} / {:.2} GB",
                            progress.checked,
                            progress.files,
                            progress.bytes as f64 / 1e9,
                            progress.total as f64 / 1e9
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                    if busy
                        && self.transfer_sample.is_some()
                        && !self.installing
                        && self.release.is_some()
                    {
                        let remaining = progress.total.saturating_sub(progress.bytes);
                        let eta = if self.transfer_speed >= 1024.0 {
                            let seconds = (remaining as f64 / self.transfer_speed).ceil() as u64;
                            format!("about {}m {}s remaining", seconds / 60, seconds % 60)
                        } else {
                            "estimating time remaining".into()
                        };
                        ui.label(
                            RichText::new(format!(
                                "{:.1} MB/s, {:.2} GB remaining, {eta}",
                                self.transfer_speed / 1e6,
                                remaining as f64 / 1e9
                            ))
                            .size(12.0)
                            .color(MUTED),
                        );
                    }
                    if busy {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&progress.current).size(12.0).color(MUTED),
                            )
                            .truncate(),
                        );
                    }
                } else {
                    ui.label(RichText::new("beep beep boop boop").size(12.0).color(MUTED));
                }
                if let Some(game) = &self.installation {
                    ui.add(
                        egui::Label::new(
                            RichText::new(folder_label(&game.root))
                                .size(12.0)
                                .color(MUTED),
                        )
                        .truncate(),
                    );
                }
            });
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.launcher_cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_style_survives_system_theme_changes() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let ctx = egui::Context::default();
            let _ = ctx.run(
                egui::RawInput {
                    system_theme: Some(theme),
                    ..Default::default()
                },
                |_| {},
            );
            configure_style(&ctx);
            let _ = ctx.run(
                egui::RawInput {
                    system_theme: Some(egui::Theme::Light),
                    ..Default::default()
                },
                |_| {},
            );
            let style = ctx.style();
            assert!(style.visuals.dark_mode);
            assert_eq!(style.visuals.override_text_color, Some(PAPER));
            assert_eq!(style.spacing.button_padding, Vec2::new(16.0, 12.0));
            assert_eq!(style.text_styles[&egui::TextStyle::Button].size, 16.0);
        }
    }
}
