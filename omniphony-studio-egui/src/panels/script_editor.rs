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
use crate::i18n::t;
use crate::ui::{theme, widgets};

/// What the editor is editing: the param whose file it is, and what the
/// renderer says that file is.
#[derive(Clone, Debug, Default)]
pub struct ScriptEditor {
    /// Identity of this document navigation, independent of text edits.
    pub navigation: std::sync::Arc<()>,
    pub backend: String,
    pub key: String,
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
    /// The renderer session and profile the document was opened from: the
    /// only ones it is read from again or saved to. The same backend, key
    /// and file name can exist on another renderer, or mean another file
    /// under another profile.
    owner: Option<crate::host::commands::layout_io::DraftContext>,
}

/// The file-name field of the editor as egui knows it. Its identity is the
/// document's: the selection, and above all the undo history, of the name
/// of one document never reach the field of the next (an Undo there
/// brought back the other document's name, and Save wrote under it). Kept
/// by the application, since the editor goes when it is closed and the
/// state of its last field is still to be removed then.
#[derive(Default)]
pub struct ScriptNameField {
    generation: u64,
    shown: Option<egui::Id>,
    /// The buffer's own field, which is the document's as much as its
    /// name's: an Undo there brought the other document's text back.
    body: Option<egui::Id>,
    retired: Vec<egui::Id>,
}

impl ScriptNameField {
    /// Another document is in the editor, or none.
    pub(crate) fn replace(&mut self) {
        self.retired.extend(self.shown.take());
        self.retired.extend(self.body.take());
        self.generation = self.generation.wrapping_add(1);
    }

    /// The identity of the buffer's field for the document shown.
    fn show_body(&mut self, ui: &egui::Ui) -> egui::Id {
        let id = ui.make_persistent_id(("script-file-body", self.generation));
        self.body = Some(id);
        id
    }

    /// The identity of the field for the document shown, recorded as shown.
    fn show(&mut self, ui: &egui::Ui) -> egui::Id {
        let id = ui.make_persistent_id(("script-file-name", self.generation));
        self.shown = Some(id);
        id
    }

    /// Remove from egui the state of the fields no longer shown.
    pub(crate) fn forget_retired(&mut self, ctx: &egui::Context) {
        for id in self.retired.drain(..) {
            ctx.data_mut(|data| data.remove::<egui::text_edit::TextEditState>(id));
        }
    }
}

#[derive(Clone, Debug)]
enum Pending {
    Load { text: String },
    Save { text: String, name: String },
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

    /// Returns whether another document replaced the one in the editor.
    fn accept_content(&mut self, file: crate::osc::dispatch::BackendFile) -> bool {
        match self.pending.take() {
            Some(Pending::Load { text }) if text == self.text => {
                self.text = file.content;
                self.name = file.name;
                self.saved_text.clone_from(&self.text);
                self.saved_name.clone_from(&self.name);
                self.status = Some((t("backend.file.editor.loaded").to_owned(), false));
                return true;
            }
            Some(Pending::Load { .. }) => {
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
        false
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
            language,
            extensions,
            // The row the editor was opened from was drawn under the
            // frame's session and profile: the document is theirs, not
            // those of a profile announced since the frame began.
            owner: self.draft_scope.context().cloned(),
            ..Default::default()
        });
        self.script_name_field.replace();
        // The list and the document are asked of the row's owner together,
        // or neither: an editor opened while the connection changes says
        // so and shows nothing.
        self.commit_draft(|host| {
            crate::host::commands::render::backend_file_list(host, backend.to_owned())
        });
        self.request_backend_file(None);
    }

    /// Ask the renderer for content: a name previews a managed file, none
    /// reads the param's current handle.
    fn request_backend_file(&mut self, name: Option<String>) {
        let Some(editor) = &mut self.script_editor else {
            return;
        };
        let Some(owner) = editor.owner.clone() else {
            return;
        };
        let (backend, key) = (editor.backend.clone(), editor.key.clone());
        // Read from the renderer and profile the document is of, or not at
        // all: the buffer and its name stay as they are.
        let asked = self.commit_for_profile(&owner, |host| {
            crate::host::commands::render::backend_file_get(host, backend, key, name)
        });
        let Some(editor) = &mut self.script_editor else {
            return;
        };
        if asked {
            editor.status = Some((t("backend.file.editor.loading").to_owned(), false));
            editor.pending = Some(Pending::Load {
                text: editor.text.clone(),
            });
        } else {
            editor.status = Some((t("backend.file.editor.connectionChanged").to_owned(), true));
        }
    }

    pub(crate) fn script_editor_modal(&mut self, ctx: &egui::Context) {
        self.poll_backend_file();
        self.script_name_field.forget_retired(ctx);
        if self.script_editor.is_none() {
            return;
        }
        let modal = egui::Modal::new(egui::Id::new("script-editor"))
            .frame(widgets::modal_frame())
            .show(ctx, |ui| {
                let content = ctx.content_rect();
                ui.set_width((content.width() * 0.92).min(840.0));
                self.script_editor_body(ui, (content.height() * 0.88).min(660.0));
            });
        if modal.should_close() {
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
        let can_browse = self.picker_opens(editor.owner.as_ref(), false);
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
            && editor.confirm.is_some()
        {
            ui.colored_label(theme::WARN, t("backend.file.editor.discardPrompt"));
            ui.horizontal(|ui| {
                if ui.button(t("backend.file.editor.keepEditing")).clicked() {
                    editor.confirm = None;
                }
                if ui.button(t("backend.file.editor.discard")).clicked() {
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
                            // By its name: a press on one released on the
                            // file that took its place is no click.
                            let clicked = ui
                                .push_id(name, |ui| ui.selectable_label(false, name).clicked())
                                .inner;
                            if clicked {
                                open = Some(name.clone());
                            }
                        }
                    });
                let Some(editor) = &mut self.script_editor else {
                    return;
                };
                let name_field = self.script_name_field.show(ui);
                ui.add(
                    egui::TextEdit::singleline(&mut editor.name)
                        .id(name_field)
                        .desired_width(160.0)
                        .hint_text(t("backend.file.editor.filenamePlaceholder")),
                );
                if renderer_is_local
                    && ui
                        .add_enabled(can_browse, egui::Button::new(t("backend.file.browse")))
                        .clicked()
                {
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
                    let body = self.script_name_field.show_body(ui);
                    ui.add_sized(
                        [ui.available_width(), body_height],
                        egui::TextEdit::multiline(&mut editor.text)
                            .id(body)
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
        // The field and the buffer are replaced where the document is: an
        // action refused, or a reload that brings nothing, leaves the user
        // their cursor and their undo history.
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
                // The token only says the choice is still for this local
                // renderer. The read is asked once it is released: the
                // document's owner takes the same locks to check itself.
                let chosen = session.with_local_target(&host, || ()).is_some();
                if chosen {
                    // The name, the buffer and their widgets change
                    // together, when the file's content is accepted: a
                    // read that fails leaves the document that was there,
                    // under its own name.
                    if let Some(editor) = &mut self.script_editor {
                        editor.navigation = std::sync::Arc::new(());
                    }
                    self.request_backend_file(Some(path));
                } else {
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
                self.script_name_field.replace();
                if matches!(action, Action::Quit) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            // As for a picked file: nothing of the document changes until
            // the content asked for is accepted.
            Action::Open(name) => {
                self.request_backend_file(Some(name));
            }
            Action::Browse => {
                if let Some(editor) = &self.script_editor
                    && let Some(owner) = editor.owner.clone()
                {
                    let purpose = crate::ui::file_dialogs::Purpose::Script {
                        navigation: editor.navigation.clone(),
                        backend: editor.backend.clone(),
                        key: editor.key.clone(),
                    };
                    let extensions = editor.extensions.clone();
                    self.pick_files_for(ctx, purpose, &extensions, &owner);
                }
            }
            Action::New => {
                crate::host::services::backend_files::cancel(&self.host);
                self.script_name_field.replace();
                if let Some(editor) = &mut self.script_editor {
                    let ext = editor
                        .extensions
                        .first()
                        .cloned()
                        .unwrap_or("txt".to_owned());
                    editor.name = format!("untitled.{ext}");
                    editor.text.clear();
                    editor.pending = None;
                    editor.status = Some((t("backend.file.editor.new").to_owned(), false));
                }
            }
            Action::Reload => {
                let name = self
                    .script_editor
                    .as_ref()
                    .map(|e| e.name.trim().to_owned())
                    .filter(|n| !n.is_empty());
                self.request_backend_file(name);
            }
            Action::Save => self.save_backend_file(),
        }
    }

    fn save_backend_file(&mut self) {
        let Some(editor) = &mut self.script_editor else {
            return;
        };
        let name = editor.name.trim().to_owned();
        if name.is_empty() {
            editor.status = Some((t("backend.file.editor.nameRequired").to_owned(), true));
            return;
        }
        let Some(owner) = editor.owner.clone() else {
            return;
        };
        let (backend, key, content) = (
            editor.backend.clone(),
            editor.key.clone(),
            editor.text.clone(),
        );
        // Saved to the renderer and profile the document was opened from,
        // or not at all: another one would have its own file of that name
        // overwritten and selected. The text stays in the editor, for the
        // user to take elsewhere.
        let put_name = name.clone();
        let sent = self.commit_for_profile(&owner, |host| {
            crate::host::commands::render::backend_file_put(host, backend, key, put_name, content)
        });
        let Some(editor) = &mut self.script_editor else {
            return;
        };
        if sent {
            editor.status = Some((t("backend.file.editor.saving").to_owned(), false));
            editor.pending = Some(Pending::Save {
                text: editor.text.clone(),
                name,
            });
        } else {
            editor.status = Some((t("backend.file.editor.connectionChanged").to_owned(), true));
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
            && editor.accept_content(file)
        {
            self.script_name_field.replace();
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The name field of each document is a widget of its own: what egui
    /// keeps for one (its undo history above all) is not there for the
    /// next, and is removed once the field is no longer shown.
    #[test]
    fn the_name_field_of_another_document_starts_without_the_history_of_the_last() {
        let ctx = egui::Context::default();
        let mut field = ScriptNameField::default();
        let mut name = String::from("A.lua");
        let draw = |field: &mut ScriptNameField, name: &mut String, events| {
            let mut shown = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    field.forget_retired(ui.ctx());
                    let id = field.show(ui);
                    let edit = ui.add(egui::TextEdit::singleline(name).id(id));
                    edit.request_focus();
                    let body = field.show_body(ui);
                    assert_ne!(body, id);
                    shown = Some(id);
                },
            );
            output.textures_delta.clear();
            shown.unwrap()
        };
        let of_a = draw(&mut field, &mut name, vec![]);
        draw(&mut field, &mut name, vec![egui::Event::Text("x".into())]);
        assert_eq!(name, "A.luax");
        assert!(egui::TextEdit::load_state(&ctx, of_a).is_some());
        // Another document, twenty times over.
        let mut seen = vec![of_a];
        for _ in 0..20 {
            field.replace();
            name = "B.lua".into();
            let id = draw(&mut field, &mut name, vec![]);
            assert!(!seen.contains(&id));
            assert!(egui::TextEdit::load_state(&ctx, *seen.last().unwrap()).is_none());
            seen.push(id);
        }
        // Closed: the last one goes too.
        field.replace();
        let mut output = ctx.run_ui(Default::default(), |ui| field.forget_retired(ui.ctx()));
        output.textures_delta.clear();
        for id in seen {
            assert!(egui::TextEdit::load_state(&ctx, id).is_none(), "{id:?}");
        }
        assert!(field.retired.is_empty() && field.shown.is_none() && field.body.is_none());
    }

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
