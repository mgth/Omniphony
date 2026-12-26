//! OSC connection status (`#oscPanelRoot`): the status line, the banners that
//! explain a connection that is missing, degraded or not ours, and the
//! reconnect form of `controls/osc.js`.

use std::sync::atomic::Ordering;

use egui::Color32;

use crate::app::StudioSpike;
use crate::host::commands::app as app_cmd;
use crate::host::commands::mpv_config::MpvOrenderState;
use crate::host::commands::orender::RendererMismatch;
use crate::host::services::watchdog::EngineStartProgress;
use crate::i18n::{t, tf};
use crate::model::app_state::BridgeProblemKind;
use crate::ui::section::Section;
use crate::ui::{theme, widgets};

/// `status.connectingHint`'s link, unwrapped from the HTML the web renders.
const MPV_RELEASES: &str = "https://github.com/mgth/mpv-omniphony/releases";

pub use crate::osc::ConnectionState as OscState;

trait ConnectionPresentation {
    fn key(self) -> &'static str;
    fn colour(self) -> Color32;
}

impl ConnectionPresentation for OscState {
    fn key(self) -> &'static str {
        match self {
            OscState::Initializing => "status.initializing",
            OscState::Connected => "status.connected",
            OscState::Reconnecting => "status.reconnecting",
        }
    }

    fn colour(self) -> Color32 {
        match self {
            OscState::Initializing => theme::INFO,
            OscState::Connected => theme::OK,
            OscState::Reconnecting => theme::WARN,
        }
    }
}

impl StudioSpike {
    pub(crate) fn osc_state(&self) -> OscState {
        self.osc_stats.connection_state()
    }

    /// The status line: a coloured dot and one line of text, like the web
    /// `#oscStatus` row.
    pub(crate) fn connection_line(&mut self, ui: &mut egui::Ui) {
        if let Some(error) = self.prefs_writer.error() {
            ui.colored_label(
                theme::WARN,
                tf("status.preferencesSaveError", &[("error", &error)]),
            );
        }
        if let Some(error) = self.host.config_error() {
            ui.colored_label(
                theme::WARN,
                tf("status.connectionConfigError", &[("error", &error)]),
            );
        }
        let port = self.osc_stats.listen_port.load(Ordering::Relaxed);
        let state = self.osc_state();
        let mut text = t(state.key()).to_owned();
        // Name the flavour of the connected renderer, so the user can tell
        // what they are talking to: "mpv" for the embedded player, "cli" for a
        // standalone one.
        if state == OscState::Connected
            && let Some(flavour) = self.producer_flavour()
        {
            text.push_str(" · ");
            text.push_str(&flavour);
        }
        text.push_str(&format!(" · udp/{port}"));
        ui.horizontal(|ui| {
            widgets::status_dot(ui, state.colour(), text);
            // `#aboutBtn`: the box's second entry point, beside the status it
            // reports on.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("?").small())
                    .on_hover_text(t("about.open"))
                    .clicked()
                {
                    self.about_open = true;
                }
            });
        });
        self.connection_banners(ui);
    }

    /// `producerHost() || producerVariant()`: what the renderer says it is.
    ///
    /// The web has a third answer, "service", for the OS-managed instance. It
    /// reads a flag refreshed by a host command that shells out to the service
    /// manager; that belongs with the service controls themselves, so this
    /// reports the handshake's own answer until then.
    fn producer_flavour(&self) -> Option<String> {
        let live = self.host.read();
        let caps = live.app.producer_capabilities.as_ref()?;
        caps.get("host")
            .and_then(|h| h.as_str())
            .or_else(|| caps.get("variant").and_then(|v| v.as_str()))
            .map(str::to_owned)
    }

    /// How the renderer answering differs from the one this Studio would
    /// launch (`rendererIsForeign`, plus a rebuilt binary): `None` while
    /// either path is unknown, and never for an embedded producer.
    fn renderer_mismatch(&self) -> Option<RendererMismatch> {
        let live = self.host.read();
        let embedded = live
            .app
            .producer_capabilities
            .as_ref()
            .and_then(|c| c.get("variant"))
            .and_then(|v| v.as_str())
            == Some("embedded");
        crate::host::commands::orender::renderer_mismatch(
            embedded,
            live.app.render_executable.as_deref(),
            self.expected_orender_path.as_deref(),
        )
    }

    /// The three things that can be wrong with a connection, in the order the
    /// web shows them.
    fn connection_banners(&mut self, ui: &mut egui::Ui) {
        let bridge_problem = self.host.read().app.bridge_problem();
        // While no renderer is connected, say how to bring one up — but not
        // when there is a more specific banner to show. This is what a first
        // run sees, so it speaks of the audio engine rather than of orender,
        // and offers the one action that fixes it where Studio can take it:
        // starting the engine on this machine.
        if bridge_problem.is_none() && self.osc_state() != OscState::Connected {
            let can_start = crate::host::capabilities::ActionPolicy::of(&self.host).manage_process;
            self.poll_host_operations();
            let pending = self.host_operations.pending();
            // What the watchdog is about to do, or has just done: a launch
            // under way here is a start as much as one it made.
            let progress_shows_launch = self.host_operations.launching();
            let progress = if !can_start {
                EngineStartProgress::None
            } else if progress_shows_launch {
                EngineStartProgress::Starting
            } else {
                EngineStartProgress::of(&self.host)
            };
            if let Some(after) = progress.repaint_after() {
                ui.ctx().request_repaint_after(after);
            }
            let mut start = false;
            widgets::banner_with(
                ui,
                // Not an error on a first run: nothing has failed yet.
                widgets::Severity::Warning,
                t("status.noEngine.title"),
                |ui| {
                    ui.label(
                        egui::RichText::new(t(if can_start {
                            "status.noEngine.body"
                        } else {
                            "status.noEngine.bodyRemote"
                        }))
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::TEXT_MUTED),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if can_start {
                            let (text, shown) = match progress {
                                EngineStartProgress::None => {
                                    ("status.noEngine.start", widgets::ButtonProgress::Idle)
                                }
                                EngineStartProgress::Countdown { fraction } => (
                                    "status.noEngine.start",
                                    widgets::ButtonProgress::Fill(fraction),
                                ),
                                EngineStartProgress::Starting => {
                                    ("status.noEngine.starting", widgets::ButtonProgress::Busy)
                                }
                            };
                            // Clicking during the countdown starts the
                            // engine at once; a busy button takes no click.
                            // Another operation under way holds it, as before.
                            start = ui
                                .add_enabled_ui(!pending, |ui| {
                                    widgets::progress_button(
                                        ui,
                                        t(text),
                                        &[
                                            t("status.noEngine.start"),
                                            t("status.noEngine.starting"),
                                        ],
                                        shown,
                                    )
                                })
                                .inner
                                .clicked();
                            // A launch shows on the button itself.
                            if pending && !progress_shows_launch {
                                ui.spinner();
                            }
                        }
                        ui.hyperlink_to(
                            egui::RichText::new(t("status.noEngine.getPlayer"))
                                .size(theme::FONT_SIZE_SMALL)
                                .color(theme::ACCENT),
                            MPV_RELEASES,
                        );
                    });
                    if let Some(error) = &self.host_operations.error {
                        ui.label(
                            egui::RichText::new(error)
                                .size(theme::FONT_SIZE_SMALL)
                                .color(theme::WARN),
                        );
                    }
                    // The watchdog tried on its own and failed: say why and
                    // where the engine's log is, rather than only in Studio's
                    // log, which a first-time user never opens.
                    if let Some((error, log)) =
                        crate::host::commands::orender::autostart_failure(&self.host)
                    {
                        ui.label(
                            egui::RichText::new(tf(
                                "status.noEngine.autostartFailed",
                                &[("error", &error), ("log", &log.display().to_string())],
                            ))
                            .size(theme::FONT_SIZE_SMALL)
                            .color(theme::WARN),
                        );
                    }
                },
            );
            if start {
                self.host_operations.request(
                    &self.host,
                    crate::host::services::operations::Action::Launch,
                );
            }
        }
        // The renderer came up without its decoder bridge: it is running, and
        // it decodes no film soundtrack. Finding none is the standby
        // renderer's normal state while the player, which has its own bridge,
        // plays films: a warning. A bridge that was asked for or found and
        // would not load is something to fix: an error.
        if let Some(problem) = bridge_problem {
            let (severity, title, hint) = match problem.kind {
                BridgeProblemKind::NoDecoder => (
                    widgets::Severity::Warning,
                    "status.bridgeMissingTitle",
                    "status.bridgeMissingHint",
                ),
                BridgeProblemKind::LoadFailed => (
                    widgets::Severity::Error,
                    "status.bridgeErrorTitle",
                    "status.bridgeErrorHint",
                ),
            };
            widgets::banner_with(ui, severity, t(title), |ui| {
                // What to do first, in the user's words; the engine's own
                // report (search paths, config keys) after it.
                ui.label(
                    egui::RichText::new(tf(
                        hint,
                        &[
                            ("section", t("section.audioInput")),
                            ("field", t("input.bridgeBinary")),
                        ],
                    ))
                    .size(theme::FONT_SIZE_SMALL),
                );
                ui.label(
                    egui::RichText::new(&problem.report)
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::TEXT_MUTED),
                );
            });
        }
        match self.renderer_mismatch() {
            None => {}
            // Ours, but its binary was rebuilt under it: still the older
            // build, until a restart loads the new one.
            Some(RendererMismatch::Replaced { path }) => self.replaced_renderer_banner(ui, &path),
            // Attached to someone else's renderer: the connection looks
            // perfectly healthy, so this has to be said out loud or every
            // control it does not implement just vanishes.
            Some(RendererMismatch::Foreign { running, expected }) => widgets::banner(
                ui,
                widgets::Severity::Warning,
                t("status.foreignRendererTitle"),
                Some(&tf(
                    "status.foreignRendererDetail",
                    &[("running", &running), ("expected", &expected)],
                )),
            ),
        }
    }

    /// The renderer runs an older build of the executable this Studio would
    /// launch. Offers the restart that fixes it when Studio manages that
    /// renderer: the one it launched, or the OS service.
    fn replaced_renderer_banner(&mut self, ui: &mut egui::Ui, path: &str) {
        let restart = self.host_operations.restart_action(&self.host);
        self.poll_host_operations();
        let pending = self.host_operations.pending();
        let mut clicked = false;
        widgets::banner_with(
            ui,
            widgets::Severity::Warning,
            t("status.replacedRendererTitle"),
            |ui| {
                ui.label(
                    egui::RichText::new(tf("status.replacedRendererDetail", &[("path", path)]))
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::TEXT_MUTED),
                );
                // The spinner outlives the button: between the old
                // renderer's exit and the new one's launch there is, for a
                // frame, no renderer of ours to restart.
                if restart.is_some() || pending {
                    ui.horizontal_wrapped(|ui| {
                        if restart.is_some() {
                            clicked = ui
                                .add_enabled(
                                    !pending,
                                    egui::Button::new(t("status.replacedRendererRestart")),
                                )
                                .clicked();
                        }
                        if pending {
                            ui.spinner();
                        }
                    });
                }
                if let Some(error) = &self.host_operations.error {
                    ui.label(
                        egui::RichText::new(error)
                            .size(theme::FONT_SIZE_SMALL)
                            .color(theme::WARN),
                    );
                }
            },
        );
        if let Some(action) = restart.filter(|_| clicked) {
            self.host_operations.request(&self.host, action);
        }
    }
}

impl StudioSpike {
    /// The OSC configuration form (`#oscConfigForm`, `controls/osc.js`): the
    /// renderer's host and port, this client's listen port and the metering
    /// switch, with a Connect button that re-registers.
    pub(crate) fn osc_section(&mut self, ui: &mut egui::Ui) {
        self.poll_host_operations();
        let listen_port = self.osc_stats.listen_port.load(Ordering::Relaxed);
        let shown = Section::new("oscSection", "osc.configTitle")
            .icon(&crate::ui::icons::SECTION_CONNECTION)
            .info("osc")
            .summary(format!("{}:{}", self.osc_host, self.osc_port))
            .show(ui, |ui| {
                widgets::label_row_help(ui, t("osc.host"), "help.osc.host", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.osc_host).desired_width(140.0));
                });
                widgets::label_row_help(
                    ui,
                    t("osc.omniphonyPort"),
                    "help.osc.omniphonyPort",
                    |ui| {
                        ui.add(egui::DragValue::new(&mut self.osc_port).range(1..=65535));
                    },
                );
                widgets::label_row_help(ui, t("osc.listenPort"), "help.osc.listenPort", |ui| {
                    ui.label(
                        egui::RichText::new(listen_port.to_string())
                            .monospace()
                            .color(theme::TEXT_MUTED),
                    );
                });
                self.host_switches(ui);
                if ui
                    .add_enabled(
                        !self.host_operations.pending(),
                        egui::Button::new(t("osc.connect")),
                    )
                    .clicked()
                {
                    self.connect();
                }
                self.pairing_rows(ui);
                ui.separator();
                self.renderer_controls(ui);
            });
        // mpv.conf can change outside Studio (a hand edit, another machine),
        // so it is re-read every time the section opens rather than cached.
        if shown.is_none() {
            self.mpv_orender.invalidate();
        }
    }

    /// `#oscMeteringToggle` and `#oscMeteringRateSelect`, which the web puts
    /// at the head of the Objects section, over the meters they feed: whether
    /// this client receives levels at all, and how often the renderer
    /// publishes them. The switch is saved to `osc_config.json`, as the
    /// Tauri host's `control_osc_metering` does, so it holds across
    /// restarts; the rate is the renderer's own, echoed in its snapshot.
    pub(crate) fn metering_row(&mut self, ui: &mut egui::Ui) {
        const RATES_HZ: [u32; 5] = [10, 20, 50, 100, 200];
        let (metering_on, rate) = {
            let live = self.host.read();
            (
                live.app.osc_metering_enabled.unwrap_or(0) != 0,
                live.app.meter_rate_hz.map_or(50, |hz| hz.round() as u32),
            )
        };
        let mut metering = metering_on;
        let mut chosen = rate;
        let toggled = widgets::label_row_help(ui, t("osc.metering"), "help.osc.metering", |ui| {
            widgets::bounded_combo(ui, 80.0, |ui, w| {
                egui::ComboBox::from_id_salt("meter-rate")
                    .selected_text(format!("{rate} Hz"))
                    .width(w)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for hz in RATES_HZ {
                            ui.selectable_value(&mut chosen, hz, format!("{hz} Hz"));
                        }
                    })
                    .response
                    .on_hover_text(
                        "Audio meter publish rate (Hz) — drives the level meters only. \
                         Diag publication has its own rate in the diag plot controls.",
                    );
            });
            widgets::switch(ui, &mut metering, t("osc.metering")).changed()
        });
        if toggled {
            app_cmd::set_metering_enabled(&self.host, metering);
            self.log(
                "info",
                "osc",
                t(if metering {
                    "log.oscMeteringEnabled"
                } else {
                    "log.oscMeteringDisabled"
                }),
            );
        }
        if chosen != rate {
            app_cmd::set_meter_rate_hz(&self.host, chosen as f32);
        }
    }

    /// The switches under the form: auto-start and keep-alive for a local
    /// renderer, and the mpv.conf opt-in. Each takes effect when flipped —
    /// the first two are read by the watchdog and at quit, the third edits
    /// mpv.conf — so none waits for Connect.
    fn host_switches(&mut self, ui: &mut egui::Ui) {
        let mut auto_start = self.osc_auto_start;
        if widgets::switch_row_help(
            ui,
            t("osc.autoStartRenderer"),
            "help.osc.autoStartRenderer",
            &mut auto_start,
        ) {
            self.osc_auto_start = auto_start;
            self.save_host_switches();
            if auto_start {
                // Turning it back on after installing the service lifts the
                // suppression the install set; the watchdog decides the rest.
                app_cmd::resume_watchdog(&self.host);
            }
        }
        let mut keep_alive = self.osc_keep_alive;
        if widgets::switch_row_help(
            ui,
            t("osc.keepRendererAlive"),
            "help.osc.keepRendererAlive",
            &mut keep_alive,
        ) {
            self.osc_keep_alive = keep_alive;
            self.save_host_switches();
        }

        self.mpv_orender.refresh(&self.host);
        let Some(status) = self.mpv_orender.status.clone() else {
            ui.spinner();
            return;
        };
        let (mut enabled, conflict) = match &status {
            Ok(status) => (
                status.state == MpvOrenderState::Enabled,
                status.state == MpvOrenderState::Conflict,
            ),
            Err(_) => (false, false),
        };
        // A hand-written `ad=` wins: Studio never edits a line it did not
        // write, so the switch is inert until the user resolves it.
        let flipped = ui
            .add_enabled_ui(
                !conflict && status.is_ok() && !self.mpv_orender.pending(),
                |ui| {
                    widgets::switch_row_help(
                        ui,
                        t("osc.mpvOrender"),
                        "help.osc.mpvOrender",
                        &mut enabled,
                    )
                },
            )
            .inner;
        if flipped {
            self.mpv_orender.set_enabled(&self.host, enabled);
        }
        if self.mpv_orender.pending() {
            ui.spinner();
        }
        let (note, colour) = match &status {
            Ok(status) if conflict => (
                tf(
                    "osc.mpvOrenderConflict",
                    &[
                        (
                            "line",
                            &status
                                .conflict_line
                                .map_or_else(|| "?".to_owned(), |line| line.to_string()),
                        ),
                        ("text", status.conflict_text.as_deref().unwrap_or("").trim()),
                    ],
                ),
                theme::WARN,
            ),
            Ok(status) => (
                tf("osc.mpvOrenderPath", &[("path", &status.path)]),
                theme::TEXT_MUTED,
            ),
            Err(error) => (error.clone(), theme::WARN),
        };
        ui.add(
            egui::Label::new(
                egui::RichText::new(note)
                    .size(theme::FONT_SIZE_SMALL)
                    .color(colour),
            )
            .wrap(),
        );
    }

    /// Patch the shared host configuration and queue its atomic persistence.
    fn save_host_switches(&self) {
        if let Err(e) =
            app_cmd::set_host_switches(&self.host, self.osc_auto_start, self.osc_keep_alive)
        {
            log::warn!("[osc] could not save the configuration: {e}");
        }
    }

    /// At quit, take a renderer this Studio launched down with it: the core
    /// owns the child and the two-second grace.
    pub(crate) fn stop_launched_renderer(&mut self) {
        crate::host::commands::orender::stop_launched_renderer(&self.host);
    }

    /// Pairing with an engine on another machine (`docs/remote-control.md`):
    /// the link `orender pair` prints there, or, once paired with the engine
    /// Studio is pointed at, who this Studio is to it.
    fn pairing_rows(&mut self, ui: &mut egui::Ui) {
        use crate::host::services::operations::Action;
        let status = crate::host::commands::remote::status(&self.host);
        let idle = !self.host_operations.pending();
        if let Some((name, role)) = &status.paired {
            // The role of the open session when there is one: the engine's
            // word, which a later re-pairing there may have changed.
            let role = status.role.as_deref().unwrap_or(role);
            ui.label(
                egui::RichText::new(tf("osc.pairedAs", &[("name", name), ("role", role)]))
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_MUTED),
            );
            if let Some(error) = &status.error {
                ui.label(
                    egui::RichText::new(tf("osc.pairingError", &[("error", error)]))
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::WARN),
                );
            }
            if ui
                .add_enabled(idle, egui::Button::new(t("osc.forgetPairing")))
                .clicked()
            {
                self.host_operations
                    .request(&self.host, Action::ForgetPairing);
            }
            return;
        }
        if status.held_offline {
            if let Some(error) = &status.error {
                ui.label(
                    egui::RichText::new(tf("osc.pairingError", &[("error", error)]))
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::WARN),
                );
            }
            if status.held_names.is_empty() {
                if ui
                    .add_enabled(idle, egui::Button::new(t("osc.forgetPairing")))
                    .clicked()
                {
                    self.host_operations
                        .request(&self.host, Action::ForgetPairing);
                }
            } else {
                // Several engines were last reached here: one button each.
                for (host, port) in &status.held_names {
                    let name = if host.contains(':') && !host.starts_with('[') {
                        format!("[{host}]:{port}")
                    } else {
                        format!("{host}:{port}")
                    };
                    if ui
                        .add_enabled(
                            idle,
                            egui::Button::new(tf("osc.forgetPairingNamed", &[("name", &name)])),
                        )
                        .clicked()
                    {
                        self.host_operations.request(
                            &self.host,
                            Action::ForgetPairingNamed {
                                host: host.clone(),
                                port: *port,
                            },
                        );
                    }
                }
            }
        }
        widgets::label_row_help(ui, t("osc.pairingLink"), "help.osc.pairingLink", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.pairing_link)
                    .hint_text("omniphony://…")
                    .desired_width(140.0),
            );
        });
        let ready = idle && !self.pairing_link.trim().is_empty();
        if ui
            .add_enabled(ready, egui::Button::new(t("osc.pair")))
            .clicked()
            && self.host_operations.request(
                &self.host,
                Action::Pair {
                    link: self.pairing_link.clone(),
                },
            )
        {
            self.pairing_link.clear();
        }
    }

    /// Take the host operation's result: after a pairing, the form shows
    /// (and its Connect uses) the engine paired with, not the one before.
    fn poll_host_operations(&mut self) {
        self.host_operations.poll();
        if let Some((host, port)) = self.host_operations.paired.take() {
            self.osc_host = host;
            self.osc_port = port;
        }
    }

    /// Point the client at the configured renderer and save the choice, like
    /// `save_osc_config` + the host's `Reconnect`.
    fn connect(&mut self) {
        self.host_operations.request(
            &self.host,
            crate::host::services::operations::Action::Connect {
                host: self.osc_host.clone(),
                port: self.osc_port,
            },
        );
    }
}
