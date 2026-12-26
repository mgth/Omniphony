//! Pair a device (#1048): let another machine control the engine on this
//! one, without `orender pair` in a terminal (`docs/remote-control.md`,
//! part B).
//!
//! Shown while Studio is connected to an engine on this machine, the only
//! one that takes these requests (and, launched to pair a device, before:
//! to say what is missing). The core asks the engine and holds what it
//! answered (`host::commands::pairing_desk`); this panel draws a snapshot
//! and returns at most one intent. Nothing here is remembered: the name being
//! typed is view state, and the code lives in the core while it lasts.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use egui::Ui;

use crate::app::StudioSpike;
use crate::host::commands::pairing_desk as cmd;
use crate::i18n::{t, tf};
use crate::ui::group::Group;
use crate::ui::section::Section;
use crate::ui::{theme, widgets};

/// The section's id, for its open state and for opening it from elsewhere.
pub const SECTION_ID: &str = "pairingSection";

/// View state owned by this panel.
pub struct PairingPanel {
    /// The new device's name, as typed.
    name: String,
    role: cmd::Role,
    /// The address chosen for the link; the likely one until one is picked.
    host: Option<Ipv4Addr>,
    /// A revocation asked for and not confirmed yet.
    revoke_confirm: Option<String>,
    /// Studio was launched to pair a device (`--pair-device`): the section
    /// shows even without an engine on this machine, to say so.
    launched_for: bool,
}

impl Default for PairingPanel {
    fn default() -> Self {
        Self {
            name: String::new(),
            // The live controls, which is what a remote control is for; admin
            // is a deliberate choice.
            role: cmd::Role::Operator,
            host: None,
            revoke_confirm: None,
            launched_for: false,
        }
    }
}

impl PairingPanel {
    /// The panel of a Studio starting, launched to pair a device or not: if
    /// it is, the section opens on the first frame, and is scrolled to.
    pub fn at_launch(ctx: &egui::Context, launched_for: bool) -> Self {
        if launched_for {
            crate::ui::section::request_open(ctx, SECTION_ID);
        }
        Self {
            launched_for,
            ..Self::default()
        }
    }

    /// The section, when it shows, and whether it is open: with an engine on
    /// this machine, or launched to pair. At most one intent.
    fn section(&mut self, ui: &mut Ui, snapshot: &cmd::Snapshot) -> (bool, Option<cmd::Action>) {
        if !snapshot.local && !self.launched_for {
            return (false, None);
        }
        let shown = Section::new(SECTION_ID, "pairing.title")
            .icon(&crate::ui::icons::SECTION_PAIRING)
            .info("pairing")
            .show(ui, |ui| self.show(ui, snapshot));
        (shown.is_some(), shown.flatten())
    }
}

impl StudioSpike {
    pub(crate) fn pairing_section(&mut self, ui: &mut Ui) {
        let now = Instant::now();
        let snapshot = cmd::Snapshot::read(&self.host, now);
        let (shown_open, action) = self.pairing.section(ui, &snapshot);
        if let Some(action) = action {
            cmd::apply(&self.host, action);
        }
        if snapshot.code.is_some() && shown_open {
            // On screen: the core follows the list, to see the device pair,
            // and the countdown is redrawn each second. Folded, neither: the
            // core drops the code on its own clock when it expires.
            cmd::want_follow(&self.host, now);
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    }
}

/// Which engine this section pairs devices with, in a line.
fn engine_line(engine: Option<cmd::EngineKind>) -> &'static str {
    match engine {
        Some(cmd::EngineKind::Service) => t("pairing.engine.service"),
        Some(cmd::EngineKind::Player) => t("pairing.engine.player"),
        Some(cmd::EngineKind::Standalone) => t("pairing.engine.standalone"),
        None => t("pairing.engine.unknown"),
    }
}

fn role_label(role: cmd::Role) -> &'static str {
    match role {
        cmd::Role::Viewer => t("pairing.role.viewer"),
        cmd::Role::Operator => t("pairing.role.operator"),
        cmd::Role::Admin => t("pairing.role.admin"),
    }
}

fn role_note(role: cmd::Role) -> &'static str {
    match role {
        cmd::Role::Viewer => t("pairing.roleNote.viewer"),
        cmd::Role::Operator => t("pairing.roleNote.operator"),
        cmd::Role::Admin => t("pairing.roleNote.admin"),
    }
}

/// A role as the engine names it, in the reader's language when it is one
/// of the three.
fn engine_role_label(role: &str) -> String {
    cmd::Role::ALL
        .into_iter()
        .find(|known| known.as_str() == role)
        .map_or_else(|| role.to_string(), |known| role_label(known).to_string())
}

/// `m:ss`.
fn countdown(remaining: Duration) -> String {
    let seconds = remaining.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

impl PairingPanel {
    /// Draw from a snapshot and return at most one intent.
    pub fn show(&mut self, ui: &mut Ui, snapshot: &cmd::Snapshot) -> Option<cmd::Action> {
        let mut action = None;
        if !snapshot.local {
            // Launched to pair, and no engine on this machine (yet).
            widgets::note(ui, t("pairing.notLocal"));
            return None;
        }
        // Opened, or Studio moved to another engine: ask this one.
        if snapshot.stale && !snapshot.busy {
            action = Some(cmd::Action::Refresh);
        }
        // A revocation armed for a device of another engine, or for one no
        // longer listed, is not this one's to confirm.
        if snapshot.stale
            || self
                .revoke_confirm
                .as_ref()
                .is_some_and(|name| !snapshot.clients.iter().any(|client| &client.name == name))
        {
            self.revoke_confirm = None;
        }
        widgets::note(ui, engine_line(snapshot.engine));
        match &snapshot.listener {
            cmd::Listener::Off { why, how } => {
                widgets::banner_with(
                    ui,
                    widgets::Severity::Warning,
                    t("pairing.off.title"),
                    |ui| match how {
                        // Not asked for: what to set, in the reader's language.
                        Some(cmd::ListenerOff::Unconfigured) => {
                            widgets::note(ui, t("pairing.off.howTo"))
                        }
                        // Asked for and failed, or an engine that does not
                        // say: its own words.
                        Some(cmd::ListenerOff::Failed) | None => widgets::note(ui, why),
                    },
                );
                if ui
                    .add_enabled(!snapshot.busy, egui::Button::new(t("pairing.off.retry")))
                    .clicked()
                {
                    action = Some(cmd::Action::Refresh);
                }
                // A check that failed (no answer, another engine) says so:
                // the banner above is what the engine said before.
                if let Some(error) = &snapshot.error {
                    error_line(ui, error);
                }
                return action;
            }
            cmd::Listener::Unknown => {
                if snapshot.busy || snapshot.stale {
                    widgets::note(ui, t("pairing.asking"));
                    return action;
                }
                // No answer (the engine is starting, another program holds
                // the port, or the request died): say so if known, and let
                // the user ask again.
                if let Some(error) = &snapshot.error {
                    error_line(ui, error);
                }
                if ui.button(t("pairing.off.retry")).clicked() {
                    action = Some(cmd::Action::Refresh);
                }
                return action;
            }
            cmd::Listener::On => {}
        }
        if let Some(code) = &snapshot.code {
            action = self.code_group(ui, code, snapshot).or(action);
        } else {
            action = self.new_device_group(ui, snapshot).or(action);
        }
        action = self.devices_group(ui, snapshot).or(action);
        action
    }

    /// The form for a new device: its name, its role, the address its link
    /// names.
    fn new_device_group(&mut self, ui: &mut Ui, snapshot: &cmd::Snapshot) -> Option<cmd::Action> {
        // An address no longer offered (the network changed) is not kept.
        if self
            .host
            .is_some_and(|host| !snapshot.addresses.contains(&host))
        {
            self.host = None;
        }
        let host = self.host.or_else(|| snapshot.addresses.first().copied());
        let mut action = None;
        let mut group = Group::new(t("pairing.new")).help("help.pairing.new");
        if snapshot.busy {
            group = group.status(t("pairing.busy"), theme::TEXT_MUTED);
        }
        group.show(ui, |ui| {
            widgets::label_row_help(ui, t("pairing.name"), "help.pairing.name", |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.name)
                        .hint_text(t("pairing.nameHint"))
                        .char_limit(64)
                        .desired_width(140.0),
                );
            });
            widgets::label_row_help(ui, t("pairing.role"), "help.pairing.role", |ui| {
                widgets::bounded_combo(ui, 140.0, |ui, width| {
                    egui::ComboBox::from_id_salt("pairing-role")
                        .selected_text(role_label(self.role))
                        .width(width)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for role in cmd::Role::ALL {
                                ui.selectable_value(&mut self.role, role, role_label(role))
                                    .on_hover_text(role_note(role));
                            }
                        })
                });
            });
            widgets::label_row_help(ui, t("pairing.address"), "help.pairing.address", |ui| {
                widgets::bounded_combo(ui, 140.0, |ui, width| {
                    egui::ComboBox::from_id_salt("pairing-address")
                        .selected_text(host.map(|h| h.to_string()).unwrap_or_default())
                        .width(width)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for address in &snapshot.addresses {
                                if ui
                                    .selectable_label(host == Some(*address), address.to_string())
                                    .clicked()
                                {
                                    self.host = Some(*address);
                                }
                            }
                        })
                });
            });
            let name = self.name.trim();
            let ready = !snapshot.busy
                && !name.is_empty()
                && host.is_some()
                && snapshot.shown_for.is_some();
            if ui
                .add_enabled(ready, egui::Button::new(t("pairing.begin")))
                .clicked()
                && let (Some(host), Some(on)) = (host, snapshot.shown_for)
            {
                action = Some(cmd::Action::Begin {
                    on,
                    name: name.to_string(),
                    role: self.role,
                    host,
                });
            }
            // Notes last, under the rows: nothing above a control moves.
            widgets::note(ui, role_note(self.role));
            if snapshot.addresses.is_empty() {
                widgets::note(ui, t("pairing.noAddress"));
            }
            if let Some(name) = &snapshot.paired {
                ui.label(
                    egui::RichText::new(tf("pairing.paired", &[("name", name)]))
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::OK),
                );
            }
            // An address gone with none left to pick: the note above says
            // it, and "pick another" would point at an empty list.
            let nothing_to_pick =
                snapshot.addresses.is_empty() && snapshot.error == Some(cmd::Problem::AddressGone);
            if let Some(error) = snapshot.error.as_ref().filter(|_| !nothing_to_pick) {
                error_line(ui, error);
            }
        });
        action
    }

    /// The code the engine gave, its link, and how long it lasts.
    fn code_group(
        &mut self,
        ui: &mut Ui,
        code: &cmd::CodeView,
        snapshot: &cmd::Snapshot,
    ) -> Option<cmd::Action> {
        let mut action = None;
        let status = if snapshot.busy {
            t("pairing.busy").to_string()
        } else {
            tf("pairing.validFor", &[("time", &countdown(code.remaining))])
        };
        Group::new(tf(
            "pairing.codeFor",
            &[("name", &code.name), ("role", role_label(code.role))],
        ))
        .status(status, theme::TEXT_MUTED)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(&code.code)
                    .monospace()
                    .size(theme::FONT_SIZE * 2.0)
                    .color(theme::TEXT_STRONG),
            );
            widgets::label_row(ui, t("pairing.link"), |ui| {
                if ui
                    .button(t("pairing.copy"))
                    .on_hover_text(t("pairing.copyHover"))
                    .clicked()
                {
                    ui.ctx().copy_text(code.link.clone());
                }
            });
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&code.link)
                        .monospace()
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::TEXT_MUTED),
                )
                .wrap(),
            );
            widgets::note(ui, t("pairing.howToUse"));
            if let Some(qr) = &code.qr
                && draw_qr(ui, qr)
            {
                widgets::note(ui, t("pairing.qrNote"));
            }
            // Wrapped: at the narrowest panel, in a longer language, the two
            // do not fit on one line.
            ui.horizontal_wrapped(|ui| {
                if code.withdrawable
                    && let Some(on) = snapshot.shown_for
                    && ui
                        .add_enabled(!snapshot.busy, egui::Button::new(t("pairing.withdraw")))
                        .on_hover_text(t("pairing.withdrawHover"))
                        .clicked()
                {
                    action = Some(cmd::Action::Withdraw { on });
                }
                if ui
                    .button(t("pairing.done"))
                    .on_hover_text(t("pairing.doneHover"))
                    .clicked()
                {
                    action = Some(cmd::Action::Dismiss);
                }
            });
            // Notes last, under the buttons: nothing above a control moves.
            if code.replaces {
                widgets::note(ui, &tf("pairing.repairNote", &[("name", &code.name)]));
            }
            if !code.withdrawable {
                widgets::note(ui, t("pairing.noWithdrawNote"));
            }
            if let Some(error) = &snapshot.error {
                error_line(ui, error);
            }
        });
        action
    }

    /// The devices the engine lists, each with Revoke.
    fn devices_group(&mut self, ui: &mut Ui, snapshot: &cmd::Snapshot) -> Option<cmd::Action> {
        let mut action = None;
        let mut refresh = false;
        let busy = snapshot.busy;
        Group::new(t("pairing.devices"))
            .help("help.pairing.devices")
            .actions(|ui| {
                refresh = ui
                    .add_enabled(!busy, egui::Button::new(t("pairing.refresh")))
                    .clicked();
            })
            .show(ui, |ui| {
                if snapshot.clients.is_empty() {
                    widgets::note(ui, t("pairing.noDevices"));
                }
                for client in &snapshot.clients {
                    let label = tf(
                        "pairing.device",
                        &[
                            ("name", &client.name),
                            ("role", &engine_role_label(&client.role)),
                        ],
                    );
                    if self.revoke_confirm.as_deref() != Some(client.name.as_str()) {
                        widgets::label_row(ui, label, |ui| {
                            if ui
                                .add_enabled(!busy, egui::Button::new(t("pairing.revoke")))
                                .on_hover_text(t("pairing.revokeHover"))
                                .clicked()
                            {
                                self.revoke_confirm = Some(client.name.clone());
                            }
                        });
                        continue;
                    }
                    // Confirming: the device named in full on its own row,
                    // the buttons under it from the right edge, where Revoke
                    // was. Beside them, at the narrowest panel in a longer
                    // language, the name had no room left.
                    ui.add(egui::Label::new(label).wrap());
                    ui.with_layout(
                        // Top, not centre: in a scroll area the height is unbounded.
                        egui::Layout::right_to_left(egui::Align::Min).with_main_wrap(true),
                        |ui| {
                            // Cancel covers at least the place of Revoke:
                            // the rows below moved down by this one, and a
                            // second click where the next device's Revoke
                            // was cancels rather than confirms.
                            let revoke = egui::WidgetText::from(t("pairing.revoke"))
                                .into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Extend),
                                    f32::INFINITY,
                                    egui::TextStyle::Button,
                                )
                                .size()
                                .x
                                + 2.0 * ui.spacing().button_padding.x;
                            if ui
                                .add(
                                    egui::Button::new(t("pairing.cancel"))
                                        .min_size(egui::vec2(revoke, 0.0)),
                                )
                                .clicked()
                            {
                                self.revoke_confirm = None;
                            }
                            if let Some(on) = snapshot.shown_for
                                && ui
                                    .add_enabled(
                                        !busy,
                                        egui::Button::new(t("pairing.revokeConfirm")),
                                    )
                                    .clicked()
                            {
                                self.revoke_confirm = None;
                                action = Some(cmd::Action::Revoke {
                                    on,
                                    name: client.name.clone(),
                                });
                            }
                        },
                    );
                }
            });
        if refresh {
            action = Some(cmd::Action::Refresh);
        }
        action
    }
}

/// The QR code, dark on light whatever the theme (a reader needs the
/// contrast), its modules on whole pixels, with its quiet margin, within the
/// width there is. Where even one pixel per module does not fit (a narrow
/// panel, zoomed far out), a note says so instead: a clipped code does not
/// scan, and the link above it still works. Whether it drew the code.
fn draw_qr(ui: &mut Ui, qr: &cmd::Qr) -> bool {
    let modules = qr.width() + 2 * cmd::Qr::QUIET;
    let ppp = ui.ctx().pixels_per_point();
    let wanted = ui.available_width().min(QR_SIDE);
    // Whole pixels per module: a module split across pixels blurs.
    let module_px = ((wanted * ppp) / modules as f32).floor();
    if module_px < 1.0 {
        widgets::note(ui, t("pairing.qrTooSmall"));
        return false;
    }
    let module = module_px / ppp;
    let side = module * modules as f32;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    let origin = egui::pos2(
        (rect.min.x * ppp).round() / ppp,
        (rect.min.y * ppp).round() / ppp,
    );
    // One mesh of plain quads: no anti-aliasing feather, which would leave
    // light seams between rows of modules.
    let mut mesh = egui::Mesh::default();
    mesh.add_colored_rect(
        egui::Rect::from_min_size(origin, egui::vec2(side, side)),
        egui::Color32::WHITE,
    );
    let quiet = cmd::Qr::QUIET as f32;
    for y in 0..qr.width() {
        // One rectangle per run of dark modules in a row.
        let mut x = 0;
        while x < qr.width() {
            if !qr.dark(x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < qr.width() && qr.dark(x, y) {
                x += 1;
            }
            let min =
                origin + egui::vec2((start as f32 + quiet) * module, (y as f32 + quiet) * module);
            mesh.add_colored_rect(
                egui::Rect::from_min_size(min, egui::vec2((x - start) as f32 * module, module)),
                egui::Color32::BLACK,
            );
        }
    }
    ui.painter_at(rect.expand(1.0)).add(egui::Shape::mesh(mesh));
    response.on_hover_text(t("pairing.qrHover"));
    true
}

/// The QR code's side at most, in points: large enough for a phone held at
/// arm's length, small enough for the panel.
const QR_SIDE: f32 = 200.0;

/// Why the last request came to nothing, in the reader's language; the
/// engine's refusal and the system's errors in their own words.
fn problem_text(problem: &cmd::Problem) -> String {
    use cmd::Failure;
    match problem {
        cmd::Problem::Failed(Failure::Refused { why, .. }) if !why.is_empty() => why.clone(),
        cmd::Problem::Failed(Failure::Refused { .. }) => t("pairing.error.refused").to_string(),
        cmd::Problem::Failed(Failure::NotHere) => t("pairing.error.notHere").to_string(),
        cmd::Problem::Failed(Failure::NoEngine(error)) => {
            tf("pairing.error.noEngine", &[("error", error)])
        }
        cmd::Problem::Failed(Failure::Broken(error)) => {
            tf("pairing.error.broken", &[("error", error)])
        }
        cmd::Problem::Failed(Failure::NoAnswer) => t("pairing.error.noAnswer").to_string(),
        cmd::Problem::Failed(Failure::Malformed) => t("pairing.error.malformed").to_string(),
        cmd::Problem::NoCode => t("pairing.error.noCode").to_string(),
        cmd::Problem::CodeGone => t("pairing.error.codeGone").to_string(),
        // The desk reports another engine as such; the same words if not.
        cmd::Problem::EngineChanged | cmd::Problem::Failed(Failure::OtherEngine(_)) => {
            t("pairing.error.engineChanged").to_string()
        }
        cmd::Problem::NotStarted => t("pairing.error.notStarted").to_string(),
        cmd::Problem::AddressGone => t("pairing.error.addressGone").to_string(),
    }
}

fn error_line(ui: &mut Ui, problem: &cmd::Problem) {
    ui.label(
        egui::RichText::new(tf("pairing.error", &[("error", &problem_text(problem))]))
            .size(theme::FONT_SIZE_SMALL)
            .color(theme::WARN),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(listener: cmd::Listener) -> cmd::Snapshot {
        cmd::Snapshot {
            local: true,
            engine: Some(cmd::EngineKind::Service),
            listener,
            addresses: vec![Ipv4Addr::new(192, 168, 1, 20)],
            ..Default::default()
        }
    }

    /// What an engine says when its listener is off, in these tests.
    const REASON: &str = "the engine's own reason";

    fn off(how: Option<cmd::ListenerOff>) -> cmd::Listener {
        cmd::Listener::Off {
            why: REASON.into(),
            how,
        }
    }

    fn frame(panel: &mut PairingPanel, snapshot: &cmd::Snapshot) -> Option<cmd::Action> {
        drawn(panel, snapshot).0
    }

    /// The text a shape draws, one line per label; a label cut short is
    /// not read whole, as it is not shown whole.
    fn collect_text(shape: &egui::Shape, into: &mut String) {
        match shape {
            egui::Shape::Text(text) if text.galley.elided => {
                into.push_str("(cut short)\n");
            }
            egui::Shape::Text(text) => {
                into.push_str(text.galley.text());
                into.push('\n');
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect_text(shape, into)),
            _ => {}
        }
    }

    /// The intent of a frame, and the text it drew.
    fn drawn(panel: &mut PairingPanel, snapshot: &cmd::Snapshot) -> (Option<cmd::Action>, String) {
        let ctx = egui::Context::default();
        let mut intent = None;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            intent = panel.show(ui, snapshot);
        });
        output.textures_delta.clear();
        let mut text = String::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut text);
        }
        (intent, text)
    }

    /// How wide the panel draws `snapshot` in a column `width` points wide:
    /// wider than `width` when something in it does not wrap.
    fn width_drawn(panel: &mut PairingPanel, snapshot: &cmd::Snapshot, width: f32) -> f32 {
        width_drawn_at(panel, snapshot, width, 1.0).0
    }

    /// The width a frame drew in a ui of `width` points at `zoom`, whether it
    /// drew a mesh (the QR code), and the text it drew.
    fn width_drawn_at(
        panel: &mut PairingPanel,
        snapshot: &cmd::Snapshot,
        width: f32,
        zoom: f32,
    ) -> (f32, bool, String) {
        let ctx = egui::Context::default();
        // The Studio's own fonts and spacing: egui's defaults are narrower.
        crate::ui::theme::install(&ctx);
        ctx.set_zoom_factor(zoom);
        let mut drawn = 0.0;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert_eq!(ui.ctx().pixels_per_point(), zoom);
            ui.allocate_ui(egui::vec2(width, f32::INFINITY), |ui| {
                ui.set_max_width(width);
                panel.show(ui, snapshot);
                drawn = ui.min_rect().width();
            });
        });
        output.textures_delta.clear();
        let mut text = String::new();
        let mut mesh = false;
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut text);
            mesh |= matches!(clipped.shape, egui::Shape::Mesh(_));
        }
        (drawn, mesh, text)
    }

    /// A code on show, for the tests.
    fn code_view() -> cmd::CodeView {
        let link = "omniphony://192.168.1.20:9443/?fp=sha384:ab&code=ABCD-EFGH-JKLM";
        cmd::CodeView {
            name: "tablet".into(),
            role: cmd::Role::Operator,
            code: "ABCD-EFGH-JKLM".into(),
            link: link.into(),
            qr: cmd::Qr::of(link).map(std::sync::Arc::new),
            remaining: Duration::from_secs(300),
            withdrawable: true,
            replaces: true,
        }
    }

    /// At the narrowest panel, nothing the section draws is wider than the
    /// panel: the code and its buttons (on one line, 277 points in English
    /// before they wrapped), the form, the devices with a revocation armed,
    /// the listener off.
    #[test]
    fn nothing_is_wider_than_the_narrowest_panel() {
        let width = crate::ui::layout::MIN_WIDTH;
        let clients = vec![cmd::Client {
            name: "living-room-tablet".into(),
            role: "operator".into(),
        }];
        let mut with_code = snapshot(cmd::Listener::On);
        with_code.code = Some(code_view());
        with_code.shown_for = Some(cmd::EngineId::unmatched());
        with_code.clients = clients.clone();
        let mut form = snapshot(cmd::Listener::On);
        form.clients = clients;
        form.shown_for = Some(cmd::EngineId::unmatched());
        form.error = Some(cmd::Problem::AddressGone);
        let mut off = snapshot(off(Some(cmd::ListenerOff::Unconfigured)));
        off.error = Some(cmd::Problem::Failed(cmd::Failure::NoAnswer));
        for (what, shown) in [("code", &with_code), ("form", &form), ("off", &off)] {
            let mut panel = PairingPanel {
                revoke_confirm: Some("living-room-tablet".into()),
                ..Default::default()
            };
            let drawn = width_drawn(&mut panel, shown, width);
            assert!(drawn <= width, "{what}: {drawn} > {width}");
        }
    }

    /// The longest link a code can have (an IPv4 address of full length, the
    /// highest port, a SHA-512 fingerprint): its QR code stays inside the
    /// narrowest panel zoomed out, down to one pixel per module, and gives
    /// way to a note where even that does not fit.
    #[test]
    fn the_qr_code_fits_the_narrowest_panel_zoomed_out() {
        let width = crate::ui::layout::MIN_WIDTH;
        let link = format!(
            "omniphony://192.168.100.200:65535/?fp=sha512:{}&code=ABCD-EFGH-JKLM",
            "f".repeat(128)
        );
        let mut shown = snapshot(cmd::Listener::On);
        shown.shown_for = Some(cmd::EngineId::unmatched());
        let qr = cmd::Qr::of(&link).expect("a QR code for the longest link");
        shown.code = Some(cmd::CodeView {
            qr: Some(std::sync::Arc::new(qr)),
            link,
            ..code_view()
        });
        for (zoom, qr_shown) in [(1.0, true), (0.5, true), (0.25, false)] {
            let mut panel = PairingPanel::default();
            let (drawn, mesh, text) = width_drawn_at(&mut panel, &shown, width, zoom);
            assert!(drawn <= width, "zoom {zoom}: {drawn} > {width}");
            // The code and its "scan" note, or the note that replaces both.
            assert_eq!(
                (
                    mesh,
                    text.contains(t("pairing.qrNote")),
                    text.contains(t("pairing.qrTooSmall"))
                ),
                (qr_shown, qr_shown, !qr_shown),
                "zoom {zoom}"
            );
        }
    }

    /// Asked to confirm a revocation at the narrowest panel, the section
    /// still names the device in full, and the buttons stay inside.
    #[test]
    fn a_revocation_names_the_device_at_the_narrowest_panel() {
        let width = crate::ui::layout::MIN_WIDTH;
        let name = "living-room-tablet-by-the-window";
        let mut shown = snapshot(cmd::Listener::On);
        shown.shown_for = Some(cmd::EngineId::unmatched());
        shown.clients = vec![cmd::Client {
            name: name.into(),
            role: "operator".into(),
        }];
        let label = tf(
            "pairing.device",
            &[("name", name), ("role", &engine_role_label("operator"))],
        );
        let mut panel = PairingPanel {
            revoke_confirm: Some(name.into()),
            ..Default::default()
        };
        let (drawn, _, text) = width_drawn_at(&mut panel, &shown, width, 1.0);
        assert!(drawn <= width, "{drawn} > {width}");
        assert!(text.contains(&label), "{text}");
        assert!(text.contains(t("pairing.revokeConfirm")), "{text}");
        assert!(text.contains(t("pairing.cancel")), "{text}");
    }

    /// Arming Revoke moves the devices below it down by the confirmation
    /// row: a second click where the next device's Revoke was cancels, and
    /// never confirms the first device's revocation.
    #[test]
    fn a_second_click_where_revoke_was_does_not_confirm() {
        let width = crate::ui::layout::MIN_WIDTH;
        let mut shown = snapshot(cmd::Listener::On);
        shown.shown_for = Some(cmd::EngineId::unmatched());
        shown.clients = ["first", "second"]
            .map(|name| cmd::Client {
                name: name.into(),
                role: "operator".into(),
            })
            .to_vec();
        let ctx = egui::Context::default();
        crate::ui::theme::install(&ctx);
        let mut panel = PairingPanel::default();
        let frame = |panel: &mut PairingPanel, events: Vec<egui::Event>| {
            let mut action = None;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui(egui::vec2(width, f32::INFINITY), |ui| {
                    ui.set_max_width(width);
                    action = panel.show(ui, &shown);
                });
            });
            output.textures_delta.clear();
            let mut revokes = Vec::new();
            for clipped in &output.shapes {
                if let egui::Shape::Text(text) = &clipped.shape
                    && text.galley.text() == t("pairing.revoke")
                {
                    revokes.push(egui::Rect::from_min_size(text.pos, text.galley.size()));
                }
            }
            (action, revokes)
        };
        let click = |at: egui::Pos2| {
            [true, false].map(|pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            })
        };
        let (_, revokes) = frame(&mut panel, Vec::new());
        assert_eq!(revokes.len(), 2);
        let (first, second) = (revokes[0], revokes[1]);
        // Arm the first device's revocation.
        let [down, up] = click(first.center());
        frame(
            &mut panel,
            vec![egui::Event::PointerMoved(first.center()), down],
        );
        frame(&mut panel, vec![up]);
        assert_eq!(panel.revoke_confirm.as_deref(), Some("first"));
        // Anywhere along the second device's Revoke button, where it was:
        // its label and the padding around it.
        let pad = ctx.style_of(egui::Theme::Dark).spacing.button_padding.x;
        for x in [
            second.left() - pad + 1.0,
            second.center().x,
            second.right() + pad - 1.0,
        ] {
            let at = egui::pos2(x, second.center().y);
            let mut armed = PairingPanel {
                revoke_confirm: Some("first".into()),
                ..Default::default()
            };
            // A frame drawn armed first: egui finds what a press is on
            // from the frame before, as a hand moving there gives it.
            frame(&mut armed, vec![egui::Event::PointerMoved(at)]);
            let [down, up] = click(at);
            let (a, _) = frame(&mut armed, vec![down]);
            let (b, _) = frame(&mut armed, vec![up]);
            assert_eq!((a, b), (None, None), "at x = {x}");
            assert_eq!(armed.revoke_confirm, None, "at x = {x}: not cancelled");
        }
    }

    /// Asked again while the listener is off, a check that failed says so
    /// under the engine's earlier reason.
    #[test]
    fn a_failed_check_shows_under_the_listener_off() {
        let mut panel = PairingPanel::default();
        let mut shown = snapshot(off(Some(cmd::ListenerOff::Unconfigured)));
        shown.error = Some(cmd::Problem::Failed(cmd::Failure::NoAnswer));
        let (_, text) = drawn(&mut panel, &shown);
        assert!(text.contains(t("pairing.off.howTo")), "{text}");
        assert!(text.contains(t("pairing.error.noAnswer")), "{text}");
    }

    /// An address gone with none left says the machine has no address, not
    /// to pick another from an empty list; with addresses left, it says to
    /// pick one.
    #[test]
    fn an_address_gone_with_none_left_does_not_ask_to_pick() {
        let mut panel = PairingPanel::default();
        let mut shown = snapshot(cmd::Listener::On);
        shown.shown_for = Some(cmd::EngineId::unmatched());
        shown.error = Some(cmd::Problem::AddressGone);
        shown.addresses.clear();
        let (_, text) = drawn(&mut panel, &shown);
        assert!(text.contains(t("pairing.noAddress")), "{text}");
        assert!(!text.contains(t("pairing.error.addressGone")), "{text}");
        shown.addresses = vec![std::net::Ipv4Addr::new(10, 0, 0, 7)];
        let (_, text) = drawn(&mut panel, &shown);
        assert!(text.contains(t("pairing.error.addressGone")), "{text}");
    }

    /// Opened on an engine not asked yet, the section asks it; not while a
    /// request is under way, and not again once it has answered.
    #[test]
    fn a_stale_section_asks_the_engine_once() {
        let mut panel = PairingPanel::default();
        let mut shown = snapshot(cmd::Listener::Unknown);
        shown.stale = true;
        assert_eq!(frame(&mut panel, &shown), Some(cmd::Action::Refresh));
        shown.busy = true;
        assert_eq!(frame(&mut panel, &shown), None);
        assert_eq!(frame(&mut panel, &snapshot(cmd::Listener::On)), None);
        assert_eq!(frame(&mut panel, &snapshot(off(None))), None);
    }

    /// The engine not known and nothing under way (the request died, or
    /// failed without words): the section says nothing is coming and offers
    /// to ask again, instead of waiting for ever.
    #[test]
    fn an_unknown_engine_with_nothing_under_way_can_be_asked_again() {
        let mut panel = PairingPanel::default();
        let (intent, text) = drawn(&mut panel, &snapshot(cmd::Listener::Unknown));
        assert_eq!(intent, None);
        assert!(text.contains(t("pairing.off.retry")), "{text}");
        assert!(!text.contains(t("pairing.asking")), "{text}");
    }

    /// A revocation armed for a device that is no longer listed (another
    /// engine took the port, or the device was revoked elsewhere) is
    /// disarmed.
    #[test]
    fn a_revocation_for_a_device_gone_is_disarmed() {
        let mut panel = PairingPanel {
            revoke_confirm: Some("phone".into()),
            ..Default::default()
        };
        let mut shown = snapshot(cmd::Listener::On);
        shown.clients = vec![cmd::Client {
            name: "phone".into(),
            role: "viewer".into(),
        }];
        frame(&mut panel, &shown);
        assert_eq!(panel.revoke_confirm.as_deref(), Some("phone"));
        shown.stale = true;
        frame(&mut panel, &shown);
        assert_eq!(panel.revoke_confirm, None);
        panel.revoke_confirm = Some("phone".into());
        frame(&mut panel, &snapshot(cmd::Listener::On));
        assert_eq!(panel.revoke_confirm, None);
    }

    /// An address the user picked that this machine no longer has is not
    /// put in a link.
    #[test]
    fn an_address_that_left_is_dropped() {
        let mut panel = PairingPanel {
            host: Some(Ipv4Addr::new(10, 0, 0, 5)),
            ..Default::default()
        };
        frame(&mut panel, &snapshot(cmd::Listener::On));
        assert_eq!(panel.host, None);
    }

    /// A code on show draws without asking anything.
    #[test]
    fn a_code_is_drawn_without_an_intent() {
        let mut panel = PairingPanel::default();
        let mut shown = snapshot(cmd::Listener::On);
        shown.code = Some(cmd::CodeView {
            name: "tablet".into(),
            role: cmd::Role::Operator,
            code: "ABCD-EFGH-JKLM".into(),
            link: "omniphony://192.168.1.20:9443/?fp=sha384:ab&code=ABCD-EFGH-JKLM".into(),
            qr: cmd::Qr::of("omniphony://192.168.1.20:9443/?fp=sha384:ab&code=ABCD-EFGH-JKLM")
                .map(std::sync::Arc::new),
            remaining: Duration::from_secs(300),
            withdrawable: true,
            replaces: false,
        });
        shown.shown_for = Some(cmd::EngineId::unmatched());
        let (intent, text) = drawn(&mut panel, &shown);
        assert_eq!(intent, None);
        assert!(text.contains(t("pairing.withdraw")), "{text}");
        assert!(!text.contains(t("pairing.noWithdrawNote")), "{text}");
        if let Some(code) = &mut shown.code {
            code.withdrawable = false;
            code.replaces = true;
        }
        let (intent, text) = drawn(&mut panel, &shown);
        assert_eq!(intent, None);
        // Under the code, what applies to it: an engine that cannot take it
        // back, and a device it would replace.
        assert!(text.contains(t("pairing.noWithdrawNote")), "{text}");
        assert!(
            text.contains(&tf("pairing.repairNote", &[("name", "tablet")])),
            "{text}"
        );
        assert!(!text.contains(t("pairing.withdraw")), "{text}");
    }

    /// The left panel of a Studio starting, short, with the section below
    /// what it shows: the text in view once the scroll has settled, and the
    /// intents on the way.
    fn first_frames(launched: bool, snapshot: &cmd::Snapshot) -> (String, Vec<cmd::Action>) {
        let ctx = egui::Context::default();
        let mut panel = PairingPanel::at_launch(&ctx, launched);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 200.0));
        let (mut text, mut intents) = (String::new(), Vec::new());
        for frame in 0..60 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(f64::from(frame) / 30.0),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(600.0);
                    intents.extend(panel.section(ui, snapshot).1);
                    ui.add_space(600.0);
                });
            });
            output.textures_delta.clear();
            text.clear();
            for clipped in &output.shapes {
                let seen = clipped.clip_rect.intersect(screen);
                if seen.intersects(clipped.shape.visual_bounding_rect()) {
                    collect_text(&clipped.shape, &mut text);
                }
            }
        }
        (text, intents)
    }

    /// Launched to pair, the section opens and comes into view from below
    /// the panel's fold: with no engine on this machine it says so and asks
    /// nothing, with one it asks it.
    #[test]
    fn launched_to_pair_the_section_opens_in_view() {
        let (text, intents) = first_frames(true, &cmd::Snapshot::default());
        assert!(text.contains(t("pairing.title")), "{text}");
        assert!(text.contains(t("pairing.notLocal")), "{text}");
        assert!(!text.contains(t("pairing.asking")), "{text}");
        assert!(intents.is_empty(), "{intents:?}");

        let mut local = snapshot(cmd::Listener::On);
        local.stale = true;
        let (text, intents) = first_frames(true, &local);
        assert!(text.contains(t("pairing.title")), "{text}");
        assert!(!text.contains(t("pairing.notLocal")), "{text}");
        assert!(intents.contains(&cmd::Action::Refresh), "{intents:?}");
    }

    /// Launched otherwise, nothing moves: the section stays folded where it
    /// is with an engine on this machine, and does not show without one.
    #[test]
    fn launched_otherwise_the_section_stays_where_it_is() {
        let mut local = snapshot(cmd::Listener::On);
        local.stale = true;
        let away = cmd::Snapshot::default();
        for shown in [&away, &local] {
            let (text, intents) = first_frames(false, shown);
            assert_eq!(text, "");
            assert!(intents.is_empty(), "{intents:?}");
        }
        // In view, only the engine's presence shows it.
        for (shown, there) in [(&away, false), (&local, true)] {
            let ctx = egui::Context::default();
            let mut panel = PairingPanel::at_launch(&ctx, false);
            let mut open = true;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                open = panel.section(ui, shown).0;
            });
            output.textures_delta.clear();
            let mut text = String::new();
            for clipped in &output.shapes {
                collect_text(&clipped.shape, &mut text);
            }
            assert_eq!(text.contains(t("pairing.title")), there, "{text}");
            assert!(!open);
        }
    }

    /// No address in the config: what to set, in the reader's language.
    /// The listener failed, or an engine that does not say: the engine's own
    /// words, and no advice to set a port that is set.
    #[test]
    fn the_listener_off_says_what_applies() {
        let mut panel = PairingPanel::default();
        let (intent, unset) = drawn(
            &mut panel,
            &snapshot(off(Some(cmd::ListenerOff::Unconfigured))),
        );
        assert_eq!(intent, None);
        assert!(unset.contains(t("pairing.off.howTo")), "{unset}");
        assert!(!unset.contains(REASON), "{unset}");
        for how in [Some(cmd::ListenerOff::Failed), None] {
            let (intent, text) = drawn(&mut panel, &snapshot(off(how)));
            assert_eq!(intent, None);
            assert!(text.contains(REASON), "{text}");
            assert!(!text.contains(t("pairing.off.howTo")), "{text}");
        }
    }

    /// Every reason a request fails reads as words, the engine's when it
    /// gave some.
    #[test]
    fn every_problem_reads_as_words() {
        use cmd::{Failure, Problem};
        let problems = [
            Problem::Failed(Failure::refused("no such client")),
            Problem::Failed(Failure::refused("")),
            Problem::Failed(Failure::NotHere),
            Problem::Failed(Failure::NoEngine("refused".into())),
            Problem::Failed(Failure::Broken("timed out".into())),
            Problem::Failed(Failure::NoAnswer),
            Problem::Failed(Failure::Malformed),
            Problem::NoCode,
            Problem::EngineChanged,
            Problem::NotStarted,
            Problem::CodeGone,
            Problem::Failed(Failure::OtherEngine(Some(4))),
            Problem::AddressGone,
        ];
        let texts: Vec<String> = problems.iter().map(problem_text).collect();
        assert_eq!(texts[0], "no such client");
        assert!(texts[3].contains("refused") && texts[4].contains("timed out"));
        for text in &texts {
            assert!(!text.is_empty() && !text.starts_with("pairing."), "{text}");
        }
    }

    #[test]
    fn the_countdown_reads_minutes_and_seconds() {
        assert_eq!(countdown(Duration::from_secs(600)), "10:00");
        assert_eq!(countdown(Duration::from_millis(61_900)), "1:01");
        assert_eq!(countdown(Duration::ZERO), "0:00");
    }

    #[test]
    fn a_role_the_engine_names_is_translated_when_known() {
        assert_eq!(engine_role_label("admin"), role_label(cmd::Role::Admin));
        assert_eq!(engine_role_label("superuser"), "superuser");
    }
}
