//! The backend file editor (`controls/script-editor.js`).
//!
//! The file being edited lives on the renderer, not here: the editor asks for
//! its content over OSC and saves it the same way, so editing a scriptable
//! backend works when orender runs on another machine — bytes travel, never a
//! path that means nothing at the other end. The native Browse dialog is
//! therefore shown only when the renderer is this machine.
//!
//! The web hosts CodeMirror and offers eleven of its colour themes, because
//! CodeMirror's default is a light editor dropped into a dark panel. Here the
//! editor is drawn in the Studio's own palette and there is nothing to
//! correct, so the picker has no port: the highlighter below is the whole of
//! it, one Lua pass over the buffer.

use egui::text::LayoutJob;
use egui::{Color32, FontId, RichText, TextFormat, Ui};

use crate::app::StudioSpike;
use crate::host::commands::SharedState;
use crate::host::commands::layout_io::SessionToken;
use crate::i18n::{t, tf};
use crate::ui::{theme, widgets};

/// What the editor is editing: the param whose file it is, and what the
/// renderer says that file is.
#[derive(Clone, Debug, Default)]
pub struct ScriptEditor {
    /// Identity of this document navigation, independent of text edits.
    pub navigation: std::sync::Arc<()>,
    pub backend: String,
    pub key: String,
    /// The renderer session and profile the buffer was opened from: a save
    /// anywhere else is asked about first.
    owner: Option<SessionToken>,
    /// A read whose content came and was not adopted, the buffer having been
    /// edited meanwhile: the name shown then, and the file asked for.
    unread: Option<(String, Option<String>)>,
    pub language: Option<String>,
    pub extensions: Vec<String>,
    /// The name field: what a save writes under.
    pub name: String,
    /// The buffer.
    pub text: String,
    pub status: Option<(String, bool)>,
    /// Snapshot of the view buffer at request time, to protect ongoing typing.
    pending: Option<Pending>,
    saved_text: String,
    saved_name: String,
    confirm: Option<Action>,
}

#[derive(Clone, Debug)]
enum Pending {
    Load {
        text: String,
        /// Whom the content was asked of.
        owner: Option<SessionToken>,
        /// The file asked for; none is the one the param uses.
        asked: Option<String>,
    },
    Save {
        text: String,
        name: String,
    },
}

impl ScriptEditor {
    fn accepts_navigation(&self, navigation: &std::sync::Arc<()>) -> bool {
        std::sync::Arc::ptr_eq(&self.navigation, navigation)
    }

    fn dirty(&self) -> bool {
        self.text != self.saved_text || self.name != self.saved_name
    }
    fn needs_confirmation(&self) -> bool {
        self.dirty() || self.pending.is_some()
    }

    fn request_action(&mut self, action: Action) -> Option<Action> {
        if !matches!(action, Action::Save) && self.needs_confirmation() {
            self.confirm = Some(action);
            None
        } else {
            self.confirm = None;
            Some(action)
        }
    }

    fn cancel_wait(&mut self) {
        self.pending = None;
        self.status = Some((t("backend.file.editor.waitCancelled").to_owned(), false));
    }

    /// Ask the renderer for content: a name previews a managed file, none
    /// reads the param's current handle. The name and the owner shown stay
    /// those of the buffer until the content is there: a read that fails must
    /// not leave one file's text under another's name.
    fn request(&mut self, host: &SharedState, name: Option<String>, owner: SessionToken) {
        self.status = Some((t("backend.file.editor.loading").to_owned(), false));
        self.unread = None;
        self.pending = Some(Pending::Load {
            text: self.text.clone(),
            owner: Some(owner),
            asked: name.clone(),
        });
        let (backend, key) = (self.backend.clone(), self.key.clone());
        crate::host::commands::render::backend_file_get(host, backend, key, name);
    }

    /// What Reload asks for: the file named, or the one that came and was not
    /// taken (its message says to reload), until another name is typed. A
    /// read refused or given up leaves Reload to the name shown.
    fn reload_name(&self) -> Option<String> {
        match &self.unread {
            Some((shown, asked)) if *shown == self.name => asked.clone(),
            _ => Some(self.name.trim().to_owned()).filter(|name| !name.is_empty()),
        }
    }

    /// Save where the buffer was opened from. A save writes the file, and
    /// makes it the one the current profile uses: once the session or the
    /// profile changed, that is the user's to confirm, and `here` is where
    /// they did.
    fn save(&mut self, host: &SharedState, here: Option<SessionToken>) {
        let name = self.name.trim().to_owned();
        if name.is_empty() {
            self.status = Some((t("backend.file.editor.nameRequired").to_owned(), true));
            return;
        }
        let put = || {
            crate::host::commands::render::backend_file_put(
                host,
                self.backend.clone(),
                self.key.clone(),
                name.clone(),
                self.text.clone(),
            );
        };
        let taken = [here, self.owner.clone()]
            .into_iter()
            .flatten()
            .find(|owner| owner.with_current(host, put).is_some());
        if taken.is_some() {
            self.owner = taken;
            self.unread = None;
            self.status = Some((t("backend.file.editor.saving").to_owned(), false));
            self.pending = Some(Pending::Save {
                text: self.text.clone(),
                name,
            });
            return;
        }
        let here = SessionToken::new(host);
        if here.is_current(host) {
            self.confirm = Some(Action::SaveHere(here));
        } else {
            // Between two renderers: there is no "here" to ask about.
            self.status = Some((t("backend.file.editor.connectionChanged").to_owned(), true));
        }
    }

    fn accept_content(&mut self, file: crate::osc::dispatch::BackendFile) {
        match self.pending.take() {
            Some(Pending::Load { text, owner, .. }) if text == self.text => {
                self.owner = owner;
                self.unread = None;
                self.text = file.content;
                self.name = file.name;
                self.saved_text.clone_from(&self.text);
                self.saved_name.clone_from(&self.name);
                self.status = Some((t("backend.file.editor.loaded").to_owned(), false));
            }
            Some(Pending::Load { asked, .. }) => {
                self.unread = Some((self.name.clone(), asked));
                self.status = Some((t("backend.file.editor.editedDuringLoad").to_owned(), true));
            }
            Some(Pending::Save { text, name }) => {
                self.saved_text = text;
                self.saved_name = name;
                // Acknowledgement is about the submitted revision. Typing and
                // filename edits made since Save belong to the next revision.
                self.status = Some((t("backend.file.editor.saved").to_owned(), false));
            }
            None => {}
        }
    }
}

/// What one run of the highlighter found. Ranges are byte offsets into the
/// source, contiguous and covering it end to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Plain,
    Comment,
    Str,
    Number,
    Keyword,
}

const KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// Split Lua source into coloured runs.
///
/// Deliberately a lexer and not a parser: it has to be right about where a
/// comment or a string ends, because that is what mis-colours the rest of the
/// file, and it has to be cheap enough to run on the buffer every frame the
/// editor is open.
pub fn tokenize(src: &str) -> Vec<(usize, usize, Tok)> {
    let bytes = src.as_bytes();
    let mut out: Vec<(usize, usize, Tok)> = Vec::new();
    let push = |out: &mut Vec<(usize, usize, Tok)>, start: usize, end: usize, tok: Tok| {
        if start >= end {
            return;
        }
        // Neighbouring plain runs are one run: a format change per character
        // would be a section in the layout job for every space.
        if let Some(last) = out.last_mut()
            && last.2 == tok
            && last.1 == start
        {
            last.1 = end;
            return;
        }
        out.push((start, end, tok));
    };
    let mut i = 0;
    while i < bytes.len() {
        let rest = &src[i..];
        if rest.starts_with("--") {
            let end = if rest[2..].starts_with("[[") {
                rest[4..]
                    .find("]]")
                    .map(|p| i + 4 + p + 2)
                    .unwrap_or(bytes.len())
            } else {
                rest.find('\n').map(|p| i + p).unwrap_or(bytes.len())
            };
            push(&mut out, i, end, Tok::Comment);
            i = end;
            continue;
        }
        if rest.starts_with("[[") {
            let end = rest[2..]
                .find("]]")
                .map(|p| i + 2 + p + 2)
                .unwrap_or(bytes.len());
            push(&mut out, i, end, Tok::Str);
            i = end;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let mut j = i + 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'\\' => j += 2,
                    // An unterminated string stops at the line end rather than
                    // painting the rest of the file: a half-typed quote is the
                    // normal state of a buffer being edited.
                    b'\n' => break,
                    c if c == quote => {
                        j += 1;
                        break;
                    }
                    _ => j += 1,
                }
            }
            let end = j.min(bytes.len());
            push(&mut out, i, end, Tok::Str);
            i = end;
            continue;
        }
        if bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'.' || bytes[j] == b'_')
            {
                j += 1;
            }
            push(&mut out, i, j, Tok::Number);
            i = j;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let tok = if KEYWORDS.contains(&&src[i..j]) {
                Tok::Keyword
            } else {
                Tok::Plain
            };
            push(&mut out, i, j, tok);
            i = j;
            continue;
        }
        // Anything else is one character of plain text, and multi-byte
        // characters are stepped over whole.
        let step = src[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        push(&mut out, i, i + step, Tok::Plain);
        i += step;
    }
    out
}

fn colour(tok: Tok) -> Color32 {
    match tok {
        Tok::Plain => theme::TEXT,
        Tok::Comment => theme::TEXT_DIM,
        Tok::Str => theme::OK,
        Tok::Number => theme::WARN,
        Tok::Keyword => theme::ACCENT,
    }
}

/// The buffer as a layout job, one section per coloured run.
fn highlight(src: &str, language: Option<&str>, wrap_width: f32) -> LayoutJob {
    let font = FontId::monospace(theme::FONT_SIZE);
    let mut job = LayoutJob {
        wrap: egui::text::TextWrapping {
            max_width: wrap_width,
            ..Default::default()
        },
        ..Default::default()
    };
    // Only Lua is coloured, as in the web: a file of unknown language is shown
    // as it is rather than lit up by another language's rules.
    if language != Some("lua") {
        job.append(
            src,
            0.0,
            TextFormat::simple(font.clone(), colour(Tok::Plain)),
        );
        return job;
    }
    for (start, end, tok) in tokenize(src) {
        job.append(
            &src[start..end],
            0.0,
            TextFormat::simple(font.clone(), colour(tok)),
        );
    }
    job
}

#[derive(Debug, PartialEq)]
enum QuitPrompt {
    None,
    Script,
    /// The renderer holds edits its config file does not.
    Unsaved,
}
/// Hold a close back when something would be lost, most local first: the
/// script being typed, then the renderer's unsaved edits.
fn guard_quit_request(
    ctx: &egui::Context,
    script_pending: bool,
    engine_unsaved: bool,
) -> QuitPrompt {
    if !ctx.input(|i| i.viewport().close_requested()) || (!script_pending && !engine_unsaved) {
        return QuitPrompt::None;
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
    if script_pending {
        QuitPrompt::Script
    } else {
        QuitPrompt::Unsaved
    }
}

impl StudioSpike {
    /// eframe also calls logic while hidden; quit guards must not depend on UI.
    pub(crate) fn guard_unsaved_quit(&mut self, ctx: &egui::Context) {
        self.advance_unsaved_quit(ctx);
        match guard_quit_request(
            ctx,
            self.script_editor
                .as_ref()
                .is_some_and(ScriptEditor::needs_confirmation),
            self.quit_would_lose_edits(),
        ) {
            QuitPrompt::Script => {
                if let Some(editor) = &mut self.script_editor {
                    editor.confirm = Some(Action::Quit);
                }
            }
            QuitPrompt::Unsaved => {
                if self.unsaved_quit == crate::panels::unsaved_quit::UnsavedQuit::Idle {
                    self.unsaved_quit = crate::panels::unsaved_quit::UnsavedQuit::Asking;
                }
            }
            QuitPrompt::None => {}
        }
    }

    /// Open the editor for one backend file param.
    pub(crate) fn open_script_editor(
        &mut self,
        backend: &str,
        key: &str,
        language: Option<String>,
        extensions: Vec<String>,
    ) {
        self.script_editor = Some(ScriptEditor {
            backend: backend.to_owned(),
            key: key.to_owned(),
            owner: Some(SessionToken::new(&self.host)),
            language,
            extensions,
            ..Default::default()
        });
        crate::host::commands::render::backend_file_list(&self.host, backend.to_owned());
        self.request_backend_file(None);
    }

    fn request_backend_file(&mut self, name: Option<String>) {
        let owner = SessionToken::new(&self.host);
        if let Some(editor) = &mut self.script_editor {
            editor.request(&self.host, name, owner);
        }
    }

    pub(crate) fn script_editor_modal(&mut self, ctx: &egui::Context) {
        self.poll_backend_file();
        if self.script_editor.is_none() {
            return;
        }
        let modal = egui::Modal::new(egui::Id::unique("script-editor"))
            .frame(widgets::modal_frame())
            .show(ctx, |ui| {
                let content = ctx.content_rect();
                ui.set_width((content.width() * 0.92).min(840.0));
                self.script_editor_body(ui, (content.height() * 0.88).min(660.0));
            });
        if !modal.should_close() {
            return;
        }
        if let Some(editor) = &mut self.script_editor
            && matches!(editor.confirm, Some(Action::SaveHere(_)))
        {
            // Escape answers the question asked, and closes nothing.
            editor.confirm = None;
        } else {
            self.request_script_action(Action::Close, ctx);
        }
    }

    fn request_script_action(&mut self, action: Action, ctx: &egui::Context) {
        let ready = self
            .script_editor
            .as_mut()
            .and_then(|editor| editor.request_action(action));
        if let Some(action) = ready {
            self.apply_script_action(action, ctx);
        }
        ctx.request_repaint();
    }

    fn script_editor_body(&mut self, ui: &mut Ui, height: f32) {
        let Some(editor) = &self.script_editor else {
            return;
        };
        let (backend, key) = (editor.backend.clone(), editor.key.clone());
        let renderer_is_local = crate::host::commands::app::renderer_is_local(&self.host);
        let files: Vec<String> = {
            let live = self.host.read();
            live.backend_files
                .get(&backend)
                .cloned()
                .unwrap_or_default()
        };
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(t("backend.file.editor.title"))
                    .size(theme::FONT_SIZE_TITLE)
                    .color(theme::TEXT_STRONG),
            );
            ui.label(
                RichText::new(format!("{backend} · {key}"))
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(t("backend.file.editor.close")).clicked() {
                    close = true;
                }
            });
        });
        if close {
            self.request_script_action(Action::Close, ui.ctx());
        }
        let mut confirmed = None;
        if let Some(editor) = &mut self.script_editor
            && let Some(asked) = &editor.confirm
        {
            let (prompt, go) = match asked {
                Action::SaveHere(_) => (
                    tf(
                        "backend.file.editor.saveHerePrompt",
                        &[("name", editor.name.trim())],
                    ),
                    "backend.file.editor.saveHere",
                ),
                _ => (
                    t("backend.file.editor.discardPrompt").to_owned(),
                    "backend.file.editor.discard",
                ),
            };
            ui.colored_label(theme::WARN, prompt);
            ui.horizontal(|ui| {
                if ui.button(t("backend.file.editor.keepEditing")).clicked() {
                    editor.confirm = None;
                }
                if ui.button(t(go)).clicked() {
                    confirmed = editor.confirm.take();
                }
            });
        }
        if let Some(action) = confirmed {
            self.apply_script_action(action, ui.ctx());
        }
        if self.script_editor.is_none() {
            return;
        }
        ui.add_space(theme::ROW_GAP);

        let mut open: Option<String> = None;
        let mut action = None;
        let busy = self
            .script_editor
            .as_ref()
            .is_some_and(|e| e.pending.is_some());
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                egui::ComboBox::from_id_salt("script-editor-managed")
                    .selected_text(t("backend.file.editor.pickerDefault"))
                    .width(140.0)
                    .show_ui(ui, |ui| {
                        for name in &files {
                            if ui.selectable_label(false, name).clicked() {
                                open = Some(name.clone());
                            }
                        }
                    });
                let Some(editor) = &mut self.script_editor else {
                    return;
                };
                ui.add(
                    egui::TextEdit::singleline(&mut editor.name)
                        .desired_width(160.0)
                        .hint_text(t("backend.file.editor.filenamePlaceholder")),
                );
                if renderer_is_local && ui.button(t("backend.file.browse")).clicked() {
                    action = Some(Action::Browse);
                }
                if ui.button(t("backend.file.editor.new")).clicked() {
                    action = Some(Action::New);
                }
                if ui.button(t("backend.file.editor.reload")).clicked() {
                    action = Some(Action::Reload);
                }
                if ui.button(t("backend.file.editor.save")).clicked() {
                    action = Some(Action::Save);
                }
            });
        });

        if busy
            && ui.button(t("backend.file.editor.cancelWait")).clicked()
            && let Some(editor) = &mut self.script_editor
        {
            editor.cancel_wait();
            crate::host::services::backend_files::cancel(&self.host);
        }

        // The editor itself takes what the toolbar and the status line leave.
        let body_height = (height - 90.0).max(160.0);
        let language = self.script_editor.as_ref().and_then(|e| e.language.clone());
        if let Some(editor) = &mut self.script_editor {
            let mut layouter = |ui: &Ui, buffer: &dyn egui::TextBuffer, wrap_width: f32| {
                let job = highlight(buffer.as_str(), language.as_deref(), wrap_width);
                ui.ctx().fonts_mut(|f| f.layout_job(job))
            };
            egui::ScrollArea::vertical()
                .max_height(body_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_sized(
                        [ui.available_width(), body_height],
                        egui::TextEdit::multiline(&mut editor.text)
                            .code_editor()
                            .desired_width(f32::INFINITY)
                            .layouter(&mut layouter),
                    );
                });
            if let Some((text, error)) = &editor.status {
                ui.label(
                    RichText::new(text)
                        .size(theme::FONT_SIZE_SMALL)
                        .color(if *error {
                            theme::ERROR
                        } else {
                            theme::TEXT_MUTED
                        }),
                );
            } else {
                ui.label(RichText::new(" ").size(theme::FONT_SIZE_SMALL));
            }
        }

        if let Some(name) = open {
            self.request_script_action(Action::Open(name), ui.ctx());
        }
        if let Some(action) = action {
            self.request_script_action(action, ui.ctx());
        }
    }

    pub(crate) fn open_picked_script(
        &mut self,
        ctx: &egui::Context,
        backend: &str,
        key: &str,
        path: String,
        navigation: std::sync::Arc<()>,
        session: std::sync::Arc<crate::host::commands::layout_io::SessionToken>,
    ) {
        if self.script_editor.as_ref().is_some_and(|editor| {
            editor.backend == backend && editor.key == key && editor.accepts_navigation(&navigation)
        }) {
            self.request_script_action(
                Action::Picked {
                    path,
                    navigation,
                    session,
                },
                ctx,
            );
        }
    }

    fn apply_script_action(&mut self, action: Action, ctx: &egui::Context) {
        if matches!(action, Action::Open(_) | Action::New | Action::Reload)
            && let Some(editor) = &mut self.script_editor
        {
            editor.navigation = std::sync::Arc::new(());
        }
        match action {
            Action::Picked {
                path,
                navigation,
                session,
            } => {
                if !self
                    .script_editor
                    .as_ref()
                    .is_some_and(|editor| editor.accepts_navigation(&navigation))
                {
                    return;
                }
                let host = self.host.clone();
                if session
                    .with_local_target(&host, || {
                        if let Some(editor) = &mut self.script_editor {
                            editor.navigation = std::sync::Arc::new(());
                            editor.request(&host, Some(path), (*session).clone());
                        }
                    })
                    .is_none()
                {
                    if let Some(editor) = &mut self.script_editor {
                        editor.status = Some((
                            "File choice discarded: renderer session or profile changed".into(),
                            true,
                        ));
                    }
                }
            }
            Action::Close | Action::Quit => {
                crate::host::services::backend_files::cancel(&self.host);
                self.script_editor = None;
                if matches!(action, Action::Quit) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Action::Open(name) => self.request_backend_file(Some(name)),
            Action::Browse => {
                if let Some(editor) = &self.script_editor {
                    let purpose = crate::ui::file_dialogs::Purpose::Script {
                        navigation: editor.navigation.clone(),
                        backend: editor.backend.clone(),
                        key: editor.key.clone(),
                    };
                    let extensions = editor.extensions.clone();
                    self.pick_files(ctx, purpose, &extensions);
                }
            }
            Action::New => {
                crate::host::services::backend_files::cancel(&self.host);
                if let Some(editor) = &mut self.script_editor {
                    let ext = editor
                        .extensions
                        .first()
                        .cloned()
                        .unwrap_or("txt".to_owned());
                    editor.name = format!("untitled.{ext}");
                    editor.text.clear();
                    editor.owner = Some(SessionToken::new(&self.host));
                    editor.unread = None;
                    editor.pending = None;
                    editor.status = Some((t("backend.file.editor.new").to_owned(), false));
                }
            }
            Action::Reload => {
                let name = self
                    .script_editor
                    .as_ref()
                    .and_then(ScriptEditor::reload_name);
                self.request_backend_file(name);
            }
            Action::Save => {
                if let Some(editor) = &mut self.script_editor {
                    editor.save(&self.host, None);
                }
            }
            Action::SaveHere(here) => {
                if let Some(editor) = &mut self.script_editor {
                    editor.save(&self.host, Some(here));
                }
            }
        }
    }

    /// Adopt a content message addressed to the open editor. Taking it rather
    /// than reading it is what makes "the answer to my request" well defined:
    /// the field holds one message, and a second editor session must not adopt
    /// the first one's.
    fn poll_backend_file(&mut self) {
        let Some(editor) = &self.script_editor else {
            return;
        };
        if editor.pending.is_none() {
            return;
        }
        let (backend, key) = (editor.backend.clone(), editor.key.clone());
        if let Some(message) =
            crate::host::commands::app::take_backend_file_error(&self.host, &backend, &key)
        {
            if let Some(editor) = &mut self.script_editor {
                editor.pending = None;
                use crate::osc::dispatch::BackendFileFailure;
                let message = match message {
                    BackendFileFailure::Renderer(message) => message,
                    BackendFileFailure::TimedOut => t("backend.file.editor.timedOut").to_owned(),
                    BackendFileFailure::ConnectionChanged => {
                        t("backend.file.editor.connectionChanged").to_owned()
                    }
                };
                editor.status = Some((message, true));
            }
            return;
        }
        if let Some(file) =
            crate::host::commands::app::take_backend_file(&self.host, &backend, &key)
            && let Some(editor) = &mut self.script_editor
        {
            editor.accept_content(file);
        }
    }
}

#[derive(Clone, Debug)]
enum Action {
    Close,
    Quit,
    Open(String),
    Picked {
        path: String,
        navigation: std::sync::Arc<()>,
        session: std::sync::Arc<crate::host::commands::layout_io::SessionToken>,
    },
    Browse,
    New,
    Reload,
    Save,
    /// Save although the buffer was opened elsewhere: the session and profile
    /// the user was asked about, checked again when it is sent.
    SaveHere(SessionToken),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_choice_identity_survives_typing_but_not_navigation_or_reopening() {
        let mut editor = ScriptEditor::default();
        let pending = editor.navigation.clone();
        editor.text.push_str("new typing");
        assert!(editor.accepts_navigation(&pending));
        assert!(editor.needs_confirmation());
        editor.navigation = std::sync::Arc::new(());
        assert!(!editor.accepts_navigation(&pending));
        let reopened = ScriptEditor::default();
        assert!(!reopened.accepts_navigation(&pending));
    }

    fn reply() -> crate::osc::dispatch::BackendFile {
        crate::osc::dispatch::BackendFile {
            backend: "script".into(),
            key: "file".into(),
            name: "saved.lua".into(),
            content: "remote".into(),
        }
    }

    #[test]
    fn cancelling_wait_preserves_buffer_and_ignores_the_abandoned_reply() {
        let mut editor = ScriptEditor {
            text: "unsaved".into(),
            name: "next.lua".into(),
            pending: Some(Pending::Save {
                text: "submitted".into(),
                name: "saved.lua".into(),
            }),
            ..Default::default()
        };
        editor.cancel_wait();
        editor.accept_content(reply());
        assert!(editor.pending.is_none());
        assert_eq!(editor.text, "unsaved");
        assert_eq!(editor.name, "next.lua");
    }

    #[test]
    fn save_ack_does_not_replace_newer_typing() {
        let mut editor = ScriptEditor {
            text: "newer revision".into(),
            name: "next.lua".into(),
            pending: Some(Pending::Save {
                text: "submitted".into(),
                name: "saved.lua".into(),
            }),
            ..Default::default()
        };
        editor.accept_content(reply());
        assert_eq!(editor.text, "newer revision");
        assert_eq!(editor.name, "next.lua");
        assert!(editor.pending.is_none());
        assert!(!editor.status.unwrap().1);
    }

    #[test]
    fn load_preserves_typing_started_after_request() {
        let mut editor = ScriptEditor {
            text: "typed".into(),
            pending: Some(Pending::Load {
                text: String::new(),
                owner: None,
                asked: None,
            }),
            ..Default::default()
        };
        editor.accept_content(reply());
        assert_eq!(editor.text, "typed");
        assert!(editor.status.unwrap().1);
    }

    #[test]
    fn load_replaces_unchanged_buffer_once() {
        let mut editor = ScriptEditor {
            pending: Some(Pending::Load {
                text: String::new(),
                owner: None,
                asked: None,
            }),
            ..Default::default()
        };
        editor.accept_content(reply());
        assert_eq!(editor.text, "remote");
        editor.text = "typed".into();
        editor.accept_content(reply());
        assert_eq!(editor.text, "typed");
    }

    #[test]
    fn destructive_actions_require_confirmation_and_save_acks_track_revisions() {
        let mut editor = ScriptEditor::default();
        assert!(editor.request_action(Action::Close).is_some());
        editor.text = "unsaved".into();
        for action in [
            Action::Close,
            Action::Quit,
            Action::New,
            Action::Reload,
            Action::Browse,
            Action::Open("another.lua".into()),
        ] {
            assert!(editor.request_action(action).is_none());
            assert!(editor.confirm.is_some());
            editor.confirm = None; // Keep editing
            assert_eq!(editor.text, "unsaved");
        }
        assert!(editor.request_action(Action::Save).is_some());
        editor.name = "saved.lua".into();
        editor.pending = Some(Pending::Save {
            text: editor.text.clone(),
            name: editor.name.clone(),
        });
        editor.accept_content(reply());
        assert!(!editor.dirty());
        editor.pending = Some(Pending::Save {
            text: editor.text.clone(),
            name: editor.name.clone(),
        });
        editor.text.push_str(" newer");
        editor.accept_content(reply());
        assert!(editor.dirty());
    }

    fn test_host() -> (
        SharedState,
        crate::osc::SharedLive,
        std::sync::mpsc::Receiver<crate::osc::Control>,
    ) {
        use std::sync::{Arc, Mutex};
        let live = Arc::new(Mutex::new(crate::osc::dispatch::Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (tx, rx) = std::sync::mpsc::channel();
        let host = SharedState::new(
            live.clone(),
            tx,
            "/nonexistent/omniphony-studio-test".into(),
            0,
            crate::host::commands::HostPaths::default(),
            crate::osc::OscStats::new(),
            Arc::new(|| {}),
        );
        (host, live, rx)
    }

    /// The buffer of a script opened in profile A, edited.
    fn opened_in_a(host: &SharedState, live: &crate::osc::SharedLive) -> ScriptEditor {
        live.lock().unwrap().app.active_profile = Some("A".into());
        let mut editor = ScriptEditor {
            backend: "script".into(),
            key: "file".into(),
            ..Default::default()
        };
        editor.request(host, None, SessionToken::new(host));
        editor.accept_content(reply());
        editor.text.push_str(" edited");
        editor
    }

    /// Saving makes the file the one the current profile uses.
    #[test]
    fn a_script_opened_in_one_profile_is_saved_in_another_only_when_confirmed() {
        let (host, live, rx) = test_host();
        let mut editor = opened_in_a(&host, &live);
        rx.try_iter().count();
        editor.save(&host, None);
        assert_eq!(rx.try_iter().count(), 1, "its own profile takes it");
        editor.accept_content(reply());

        live.lock().unwrap().app.active_profile = Some("B".into());
        editor.save(&host, None);
        assert_eq!(rx.try_iter().count(), 0, "another one does not");
        assert!(editor.pending.is_none());
        assert_eq!(editor.text, "remote edited", "and nothing is lost");
        let Some(Action::SaveHere(here)) = editor.confirm.take() else {
            panic!("the user is asked");
        };

        // The answer is about B: a third profile is asked about again.
        live.lock().unwrap().app.active_profile = Some("C".into());
        editor.save(&host, Some(here));
        assert_eq!(rx.try_iter().count(), 0);
        let Some(Action::SaveHere(here)) = editor.confirm.take() else {
            panic!("the user is asked again");
        };
        editor.save(&host, Some(here));
        assert_eq!(rx.try_iter().count(), 1, "confirmed, it is saved");
        editor.accept_content(reply());
        editor.save(&host, None);
        assert_eq!(rx.try_iter().count(), 1, "and it belongs there now");
    }

    /// The content is the owner's only once it is there.
    #[test]
    fn a_read_that_fails_leaves_the_buffer_its_name_and_its_owner() {
        let (host, live, rx) = test_host();
        let mut editor = opened_in_a(&host, &live);
        live.lock().unwrap().app.active_profile = Some("B".into());
        editor.request(&host, Some("other.lua".into()), SessionToken::new(&host));
        editor.cancel_wait();
        assert_eq!(editor.name, "saved.lua");
        rx.try_iter().count();
        editor.save(&host, None);
        assert_eq!(rx.try_iter().count(), 0, "still A's text");
    }

    /// B is asked about, and A is back before the answer: the buffer is A's.
    #[test]
    fn an_answer_about_a_profile_that_is_gone_does_not_move_the_buffer() {
        let (host, live, rx) = test_host();
        let mut editor = opened_in_a(&host, &live);
        live.lock().unwrap().app.active_profile = Some("B".into());
        editor.save(&host, None);
        let Some(Action::SaveHere(here)) = editor.confirm.take() else {
            panic!("the user is asked");
        };
        live.lock().unwrap().app.active_profile = Some("A".into());
        rx.try_iter().count();
        editor.save(&host, Some(here));
        assert_eq!(rx.try_iter().count(), 1, "A's own text goes to A");
        editor.accept_content(reply());
        live.lock().unwrap().app.active_profile = Some("B".into());
        editor.save(&host, None);
        assert_eq!(rx.try_iter().count(), 0, "and B is still asked about");
    }

    /// The buffer was edited while another file loaded: the message says to
    /// reload, and that is the file it means.
    #[test]
    fn reload_asks_again_for_the_file_that_was_not_taken() {
        let (host, live, _rx) = test_host();
        let mut editor = opened_in_a(&host, &live);
        assert_eq!(editor.reload_name().as_deref(), Some("saved.lua"));
        editor.request(&host, Some("other.lua".into()), SessionToken::new(&host));
        editor.text.push('!');
        editor.accept_content(reply());
        assert_eq!(editor.name, "saved.lua");
        assert_eq!(editor.reload_name().as_deref(), Some("other.lua"));
        editor.name = "typed.lua".into();
        assert_eq!(editor.reload_name().as_deref(), Some("typed.lua"));
    }

    /// A read refused, timed out or given up only stops being waited for: no
    /// message sends the user to Reload, which stays with the name shown.
    #[test]
    fn reload_stays_with_the_file_shown_after_a_read_that_did_not_come() {
        let (host, live, _rx) = test_host();
        let mut editor = opened_in_a(&host, &live);
        let ask = |editor: &mut ScriptEditor| {
            editor.request(&host, Some("other.lua".into()), SessionToken::new(&host));
        };
        ask(&mut editor);
        editor.cancel_wait();
        assert_eq!(editor.reload_name().as_deref(), Some("saved.lua"));

        // Also when the same file had come and was not taken before that.
        ask(&mut editor);
        editor.text.push('!');
        editor.accept_content(reply());
        ask(&mut editor);
        editor.cancel_wait();
        assert_eq!(editor.reload_name().as_deref(), Some("saved.lua"));
    }

    #[test]
    fn hidden_window_close_is_cancelled_without_a_ui_pass() {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
        viewport.minimized = Some(true);
        viewport.events.push(egui::ViewportEvent::Close);
        for (script, unsaved, expected) in [
            (true, false, QuitPrompt::Script),
            (true, true, QuitPrompt::Script),
            (false, true, QuitPrompt::Unsaved),
        ] {
            let output = ctx.run_logic(&input, |ctx| {
                assert_eq!(guard_quit_request(ctx, script, unsaved), expected)
            });
            let commands = &output.viewport_commands[&egui::ViewportId::ROOT];
            assert!(
                commands
                    .iter()
                    .any(|c| matches!(c, egui::ViewportCommand::CancelClose))
            );
            assert!(
                commands
                    .iter()
                    .any(|c| matches!(c, egui::ViewportCommand::Minimized(false)))
            );
        }
        let output = ctx.run_logic(&input, |ctx| {
            assert_eq!(guard_quit_request(ctx, false, false), QuitPrompt::None)
        });
        assert!(output.viewport_commands.is_empty());
    }

    fn kinds(src: &str) -> Vec<(&str, Tok)> {
        tokenize(src)
            .into_iter()
            .map(|(a, b, tok)| (&src[a..b], tok))
            .collect()
    }

    #[test]
    fn the_runs_cover_the_source_exactly() {
        let src = "local x = 1 -- note\n";
        let mut at = 0;
        for (start, end, _) in tokenize(src) {
            assert_eq!(start, at, "a gap or an overlap between runs");
            at = end;
        }
        assert_eq!(at, src.len());
    }

    #[test]
    fn keywords_strings_numbers_and_comments_are_told_apart() {
        assert_eq!(
            kinds("local s = \"hi\" -- why\n"),
            vec![
                ("local", Tok::Keyword),
                (" s = ", Tok::Plain),
                ("\"hi\"", Tok::Str),
                (" ", Tok::Plain),
                ("-- why", Tok::Comment),
                ("\n", Tok::Plain),
            ]
        );
        assert_eq!(kinds("0x1f")[0], ("0x1f", Tok::Number));
        // `local` inside a word is not the keyword.
        assert_eq!(kinds("locally")[0], ("locally", Tok::Plain));
    }

    /// The two ways a run can swallow the rest of the file if its end is got
    /// wrong: a long comment and a quote left open while typing.
    #[test]
    fn a_long_comment_ends_and_an_open_quote_stops_at_the_line() {
        assert_eq!(
            kinds("--[[ a ]] b"),
            vec![("--[[ a ]]", Tok::Comment), (" b", Tok::Plain)]
        );
        assert_eq!(
            kinds("x = \"open\nlocal y"),
            vec![
                ("x = ", Tok::Plain),
                ("\"open", Tok::Str),
                ("\n", Tok::Plain),
                ("local", Tok::Keyword),
                (" y", Tok::Plain),
            ]
        );
        // An escaped quote does not end the string.
        assert_eq!(kinds("\"a\\\"b\"")[0].1, Tok::Str);
    }

    #[test]
    fn a_multibyte_character_is_stepped_over_whole() {
        let src = "-- é\nx";
        assert_eq!(
            kinds(src),
            vec![("-- é", Tok::Comment), ("\nx", Tok::Plain)]
        );
    }
}
