//! The application: viewport in the central panel, fixed-extent panels
//! floated over it, camera input, picking, labels, stats.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Align2, Pos2, Rect};
use glam::{Quat, Vec3};

use crate::Args;
use crate::model::app_state::AppState;
use crate::model::layouts::load_layouts;
use crate::osc::dispatch::Live;
use crate::osc::{self, OscStats, SharedLive};
use crate::prefs::Prefs;
use crate::render::SceneRenderer;
use crate::render::camera::OrbitCamera;
use crate::stats::{FrameStats, ProcStats};
use crate::ui::layout::{OverlayLayout, Side};
use crate::ui::scene::{ViewportCallback, paint_shape, to_color32, to_pos2, to_screen_rect};
use crate::view::{self, Selection, ViewSettings, VolumeSettings, VolumeState};

/// How long after a selection change the lists keep the selected row in view,
/// long enough for the pinned editor to settle on its height.
const REVEAL_WINDOW: Duration = Duration::from_millis(400);

/// True when two layouts describe the same panels (they hold only floats and
/// flags, so a field-wise comparison is enough to know whether to persist).
fn layout_eq(a: &OverlayLayout, b: &OverlayLayout) -> bool {
    a.left.width == b.left.width
        && a.right.width == b.right.width
        && a.left.collapsed == b.left.collapsed
        && a.right.collapsed == b.right.collapsed
}

pub struct StudioSpike {
    pub(crate) args: Args,
    pub(crate) osc_stats: Arc<OscStats>,
    pub(crate) camera: OrbitCamera,
    /// The camera is still gliding (or being dragged): its resting place is
    /// what the preferences keep, not every frame on the way.
    pub(crate) camera_moving: bool,
    pub(crate) selection: Selection,
    pub(crate) settings: ViewSettings,
    pub(crate) frame_stats: FrameStats,
    pub(crate) proc_stats: ProcStats,
    pub(crate) last_print: Instant,
    /// Input events seen since the last stats line, to attribute repaints.
    pub(crate) input_events: u32,
    pub(crate) pointer_moves: u32,
    pub(crate) pointer_over: bool,
    /// Pick lists of the last built frame.
    pub(crate) pick_objects: Vec<(String, Vec3, f32)>,
    pub(crate) pick_speakers: Vec<(usize, Vec3, f32)>,
    pub(crate) volume_settings: VolumeSettings,
    pub(crate) volume_state: VolumeState,
    pub(crate) volume_input: view::volumes::VolumeInput,
    pub(crate) head_loaded: bool,
    /// Eased head-pose rotation (`scene/head-pose.js`, slerp 0.4 per frame).
    pub(crate) head_rotation: Quat,
    /// Side-panel widths and collapsed flags, persisted with the prefs.
    pub(crate) layout: OverlayLayout,
    pub(crate) prefs: Prefs,
    pub(crate) prefs_dirty: bool,
    pub(crate) prefs_writer: crate::host::json_store::Writer<Prefs>,
    /// Log overlay: expanded state and the filter box's text.
    pub(crate) log_expanded: bool,
    /// "Follow the sound": the scene shows each block when it is heard. View
    /// state, kept in the prefs; the core holds the stream (`osc::playout`).
    pub(crate) follow_sound: bool,
    /// The full control board (`true`) or the Essentials view: what most
    /// listeners need, the rest behind the switch. View state, kept in the
    /// prefs; see `panels::essentials`.
    pub(crate) advanced: bool,
    pub(crate) log_filter: String,
    /// OSC form fields (`osc_config.json`, the file the Tauri Studio wrote too).
    pub(crate) osc_host: String,
    pub(crate) osc_port: u16,
    /// `auto_start_renderer` / `keep_renderer_alive_on_quit`, as last saved:
    /// the switches write the file straight away, the rest of the form on
    /// Connect.
    pub(crate) osc_auto_start: bool,
    pub(crate) osc_keep_alive: bool,
    /// What the user's mpv.conf says about `ad=orender`, read when the OSC
    /// section opens (the file can change behind Studio's back) and dropped
    /// when it closes. `Err` is the read failure, shown in place of the path.
    pub(crate) mpv_orender: crate::host::services::mpv_config::MpvConfig,
    /// Which half of the renderer panel is showing.
    pub(crate) renderer_tab: crate::panels::renderer::RendererTab,
    /// Named-pipe path remembered while the file output is switched off.
    pub(crate) audio_pipe_path: String,
    /// The named-pipe switch was turned on here and no path is committed
    /// yet: the path field stays shown while the renderer still reports no
    /// file, until a path is committed, the switch is turned off or the
    /// session or profile changes.
    pub(crate) audio_pipe_wanted: bool,
    pub(crate) input_edits: crate::panels::audio_input::InputEdits,
    pub(crate) backend_path_edits: crate::panels::renderer::BackendPathDrafts,
    pub(crate) script_name_field: crate::panels::script_editor::ScriptNameField,
    pub(crate) output_path_edit: crate::ui::text_draft::TextDraft,
    pub(crate) speaker_name_edit: crate::ui::text_draft::TextDraft,
    pub(crate) head_address_edit: crate::ui::text_draft::TextDraft,
    /// A rename committed from the speaker name field: the place, the name
    /// the field was opened on, and the names the speaker may show while
    /// the renderer answers (the one it had, the ones asked for since). The field stays the
    /// same one when the renderer answers with the new name.
    /// The context changed: the pointer gesture in progress is forgotten
    /// before the next input is read.
    pub(crate) forget_gesture: bool,
    /// The frame being drawn follows a forgotten gesture: no control keeps
    /// or takes the keyboard focus in it.
    pub(crate) forget_focus: bool,
    /// The frame's hold on the picture: nothing the renderer sends is
    /// applied between the frame's input and its last draw.
    frame_hold: crate::host::frame_hold::FrameHold,
    /// The session and profile the drafts above were typed for.
    pub(crate) draft_scope:
        crate::ui::text_draft::DraftScope<crate::host::commands::layout_io::DraftContext>,
    /// Speaker editor: tab, and the test pane's own settings (the web keeps
    /// these in `localStorage`, keyed `speakerTest.*`).
    pub(crate) speaker_tab: crate::panels::speaker_editor::SpeakerTab,
    pub(crate) speaker_test_mode: String,
    pub(crate) speaker_test_isolation: String,
    pub(crate) speaker_test_level_db: f32,
    /// When the speaker-test idle feed was last armed (None = not armed).
    pub(crate) idle_feed_armed_at: Option<Instant>,
    /// Speaker selection of the previous frame, to notice a change.
    pub(crate) last_speaker_selection: Option<usize>,
    /// The selection the lists last scrolled to, and until when they keep
    /// making sure its row is in view (see `reveal_selected_row`).
    pub(crate) revealed_selection: Selection,
    pub(crate) reveal_until: Option<Instant>,
    /// Room dimensions as the form holds them, and whether this panel is the
    /// one that last changed them.
    pub(crate) room_edit: Option<crate::panels::room::RoomDimensions>,
    pub(crate) room_editing: bool,
    /// The parametric HRTF settings. They travel inside the source string, so
    /// the renderer never echoes them: this side owns them, as the web does.
    pub(crate) pinna_preset: String,
    pub(crate) pinna_d_scale: f32,
    pub(crate) pinna_depth: f32,
    pub(crate) prtf_depth: f32,
    pub(crate) prtf_freq_scale: f32,
    /// The renderer's last echo of the parametric settings above, so a new
    /// one (connect, profile switch, reload) is adopted once.
    /// What the renderer last reported of them (`None` inside: nothing),
    /// or `None` when what is shown is to be taken from it again.
    pub(crate) hrir_params_seen: Option<Option<serde_json::Value>>,
    /// The session and profile `hrir_params_seen` was reported under.
    pub(crate) hrir_params_owner: Option<crate::host::commands::layout_io::DraftContext>,
    /// Target latency being typed, until Apply.
    pub(crate) latency_target_edit: Option<f64>,
    /// The sync engine's loop settings being typed, until Apply: bandwidth,
    /// then realign threshold.
    pub(crate) sync_edits: [Option<f64>; 2],
    pub(crate) file_picker: Option<crate::ui::file_dialogs::PendingPicker>,
    pub(crate) layout_transfer: crate::ui::layout_transfer::LayoutTransfer,
    pub(crate) profiles: crate::panels::profiles::ProfilePanel,
    /// A bulk delay tool waiting for its confirmation: both rewrite every
    /// speaker, so neither runs on a single click.
    pub(crate) delay_tool_confirm: Option<crate::panels::speaker_editor::DelayTool>,
    /// "Reset channel layout" / "Use Generic entries" waiting for its
    /// confirmation, for the family it would clear.
    pub(crate) placement_reset_confirm: Option<crate::host::channels::Family>,
    /// Object injection: whether the test signal is playing, whether the list's
    /// M button silenced it, and what a sheet gesture is locked to.
    pub(crate) object_test_playing: bool,
    /// The core's count of object tests ended for the view, as last seen.
    pub(crate) object_test_ended_seen: u64,
    pub(crate) object_test_muted: bool,
    pub(crate) object_test_drag: Option<crate::panels::object_test_sheet::Target>,
    /// What a drag on the source bounds drawing holds, for the gesture.
    pub(crate) source_bounds_grab: Option<crate::panels::source_bounds::Grab>,
    pub(crate) object_test_focus: Option<usize>,
    /// The orbit path, rebuilt in place each frame so drawing it allocates
    /// nothing after the first.
    pub(crate) object_test_orbit: Vec<[f64; 3]>,
    /// The VBAP cartesian grid's nodes, keyed on the published interval
    /// counts they were built from: the object test's snap grid and the
    /// speaker gizmo's.
    pub(crate) vbap_grid_cache: Option<([u32; 4], [Vec<f64>; 3])>,
    /// The renderer's fixed-channel catalogue, digested once per publication.
    /// Which coordinate table the channel editor is showing.
    pub(crate) channel_coord_mode: crate::host::channels::CoordMode,
    /// The sample rate being typed, until it is applied or abandoned.
    pub(crate) sample_rate_edit: crate::ui::text_draft::TextDraft,
    /// Which gradient stop each custom-colormap editor has selected.
    pub(crate) object_stop_selected: Option<usize>,
    pub(crate) speaker_stop_selected: Option<usize>,
    /// Which long-form info modal is open, by its i18n key prefix.
    pub(crate) info_modal_open: Option<crate::ui::help::Overlay>,
    /// Which scene-effects flyout is open, if any.
    pub(crate) scene_fx_flyout_open: Option<crate::panels::scene_fx::Flyout>,
    /// The display settings panel over the scene-effects bar.
    pub(crate) display_panel_open: bool,
    /// Resample sparkline: whether it is showing, and what it has sampled.
    pub(crate) resample_plot_open: bool,
    pub(crate) resample_series: crate::host::diagnostics::Trace,
    /// Diagnostics plot: the sampled series, when the plot started, whether it
    /// is frozen, and when publication was last re-asserted.
    pub(crate) diag_trace: crate::host::diagnostics::Trace,
    pub(crate) diag_paused: bool,
    /// Whether the plot was on screen last frame, so its series is cleared
    /// once when it goes away.
    /// What the edit gizmo is on, and where: the drag handlers' anchor, kept
    /// from the last frame and moved locally while a drag is in flight.
    pub(crate) gizmo_target: Option<(crate::view::gizmos::GizmoTarget, glam::Vec3)>,
    /// A gizmo drag in progress.
    pub(crate) gizmo_drag: Option<crate::panels::gizmo_drag::GizmoDrag>,
    /// The object the editor is holding in place, and until when: `None` is a
    /// pin that lasts as long as the drag does.
    pub(crate) channel_edit_pin: Option<(String, glam::Vec3, Option<Instant>)>,
    /// The speaker the editor is holding in place, and until when: `None` is
    /// a pin that lasts as long as the drag does.
    pub(crate) speaker_edit_pin: Option<(usize, glam::Vec3, Option<Instant>)>,
    /// Where the frequency gauges were drawn last frame, so a click on one
    /// selects its speaker the way a click on the cube does.
    pub(crate) band_bar_hits: Vec<(usize, crate::view::screen::ScreenRect)>,
    /// The measuring rectangle on the diagnostics plot, while one is drawn.
    pub(crate) diag_selection: Option<crate::panels::diag_plot::DiagSelection>,
    /// The orender binary this Studio would launch, resolved once at start-up.
    /// A renderer answering from anywhere else is not one we started.
    pub(crate) expected_orender_path: Option<String>,
    /// Hybrid backend: which tab of its panel is showing, and which curve
    /// point is selected.
    pub(crate) hybrid_tab: crate::panels::hybrid::HybridTab,
    pub(crate) hybrid_point: Option<usize>,
    /// The speaker a drag picked up, until it is dropped on another row.
    pub(crate) speaker_drag: Option<usize>,
    /// Where each speaker row was laid out last frame, in the order shown:
    /// what a drag measures its pointer against, and the height its empty
    /// slot keeps.
    pub(crate) speaker_row_rects: Vec<(usize, egui::Rect)>,
    /// How far below the dragged row's top the pointer took hold of it.
    pub(crate) speaker_drag_grab: f32,
    /// A drop sent to the renderer and not yet echoed back: the list keeps
    /// showing the new order until the layout does, rather than flicking
    /// back to the old one for the round trip.
    pub(crate) speaker_move_pending: Option<crate::panels::lists::PendingMove>,
    /// The ear soloed from its S, kept as the web keeps it: the two raw
    /// mutes alone cannot tell a solo from a manual mute of the other ear.
    pub(crate) ear_solo: Option<usize>,
    /// Whether the About box is showing.
    pub(crate) about_open: bool,
    /// The at-rest bed markers this host owns, and what they were built from.
    /// Config directory this environment is assigned (`OMNIPHONY_CONFIG_DIR`).
    pub(crate) config_dir: std::path::PathBuf,
    /// A handle on the context, so a worker thread can ask for the frame that
    /// shows what it found.
    pub(crate) ctx: egui::Context,
    /// The SOFA browser, while it is open.
    pub(crate) sofa_browser: Option<crate::panels::sofa_browser::SofaBrowser>,
    /// The backend file editor, while it is open.
    pub(crate) script_editor: Option<crate::panels::script_editor::ScriptEditor>,
    /// The prompt held up by a close while the renderer has unsaved edits.
    pub(crate) unsaved_quit: crate::panels::unsaved_quit::UnsavedQuit,
    /// Why the last "save and quit" did not save, shown in the prompt.
    pub(crate) unsaved_quit_error: Option<String>,
    /// Reload was pressed with unsaved edits: the confirmation is open.
    pub(crate) reload_confirm_open: bool,
    /// The host's own `SharedState`, kept for the whole session because the
    /// watchdog and the tracked child live in it: a fresh one per call would
    /// forget the renderer it just started.
    pub(crate) host: std::sync::Arc<crate::host::commands::SharedState>,
    listener: crate::host::runtime::Worker,
    services: crate::host::services::ServiceRuntime,
    synthetic: Option<crate::host::runtime::Worker>,
    /// When the watchdog last ticked, and since when the link has been down.
    /// The OS service's state, and when it was last asked for. Asking means
    /// spawning a process, so it is not a per-frame question.
    pub(crate) host_operations: crate::host::services::operations::Operations,
}

impl StudioSpike {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        args: Args,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let rs = cc
            .wgpu_render_state
            .as_ref()
            .ok_or("eframe did not initialise wgpu")?;
        let head = match crate::render::head::load(&args.head_model) {
            Ok(mesh) => Some(mesh),
            Err(e) => {
                log::warn!("[head] {e}; drawing a placeholder sphere");
                None
            }
        };
        let head_loaded = head.is_some();
        rs.renderer
            .write()
            .callback_resources
            .insert(SceneRenderer::new(
                &rs.device,
                rs.target_format,
                crate::render::DEFAULT_SAMPLES,
                head,
            ));

        let layouts = load_layouts(&args.layouts_dir);
        log::info!(
            "[layouts] {} layouts from {}",
            layouts.len(),
            args.layouts_dir.display()
        );
        let mut app = AppState::new(layouts);
        let key = args.layout_key.clone().or_else(|| {
            app.layouts
                .iter()
                .find(|l| l.key == "7.1.4")
                .or_else(|| app.layouts.first())
                .map(|l| l.key.clone())
        });
        if let Some(k) = &key {
            if app.layouts.iter().any(|l| &l.key == k) {
                log::info!("[layouts] default layout: {k}");
            } else {
                log::warn!("[layouts] no layout with key {k:?}");
            }
        }
        app.selected_layout_key = key;
        // The config is read before the listener starts, because the register
        // carries the metering choice: a client that registers with metering
        // off gets no meters until someone touches the switch, and each client
        // is subscribed on its own.
        let config_dir = crate::host::startup::config_dir()?;
        let config_migration_error =
            crate::host::config::migrate_legacy(&config_dir, &args.layouts_dir).err();
        let osc_config = crate::host::config::load_config(&config_dir);
        let startup = crate::host::startup::Startup::new(
            &osc_config,
            args.register.as_deref(),
            args.listen_port,
            args.listen_only,
            args.synthetic > 0,
        )?;
        app.osc_metering_enabled = Some(u8::from(osc_config.osc_metering_enabled));
        let live: SharedLive = Arc::new(Mutex::new(Live::new(app)));

        let osc_stats = OscStats::new();
        // Two wakers over one context. Everything that can give the clock
        // something to do nudges it as well as repainting: an applied packet, a
        // finished job, an interest the view just declared. The clock's own
        // waker only repaints — nudging itself would spin.
        let clock = crate::host::services::ServiceClock::default();
        let repaint: osc::Waker = {
            let ctx = cc.egui_ctx.clone();
            Arc::new(move || ctx.request_repaint())
        };
        let waker: osc::Waker = {
            let repaint = repaint.clone();
            let clock = clock.clone();
            Arc::new(move || {
                repaint();
                clock.nudge();
            })
        };
        let (port, control, listener) = osc::spawn_listener(
            live.clone(),
            waker.clone(),
            osc_stats.clone(),
            osc::ListenerConfig {
                listen_port: startup.listen_port,
                register: None,
                metering: osc_config.osc_metering_enabled,
                // The prefs' choice follows in `restore_view`, before the
                // first frame.
                playout_sync: true,
            },
        )?;
        log::info!("[osc] listening on udp/{port}");
        let synthetic = if args.synthetic > 0 {
            let stop = (args.synthetic_stop_after > 0.0)
                .then(|| Duration::from_secs_f32(args.synthetic_stop_after));
            Some(osc::spawn_synthetic(args.synthetic, args.rate, port, stop)?)
        } else {
            None
        };

        let (mut prefs, prefs_error, prefs_writable) =
            crate::prefs::load(&config_dir, &args.layouts_dir.join(".studio-egui"));
        let prefs_writer = crate::prefs::writer(
            &config_dir,
            repaint.clone(),
            prefs_error.or(config_migration_error),
            prefs_writable,
        )?;
        // The language is applied before the first frame, so nothing is drawn
        // in English and then redrawn.
        crate::i18n::set_locale(prefs.locale.as_deref().unwrap_or("auto"));
        let mut layout = prefs.side_panels;
        layout.clamp_all(cc.egui_ctx.content_rect().width().max(800.0));
        prefs.side_panels = layout;
        // The OSC form starts from the same file the Tauri Studio wrote, so a
        // user coming from it keeps pointing at the same renderer.
        let (osc_host, osc_port) = startup
            .target
            .clone()
            .unwrap_or_else(|| (osc_config.host.clone(), osc_config.osc_rx_port));

        let live_for_host = live.clone();
        let control_for_host = control.clone();
        let object_field = args.object_field;
        // The Display panel as the user left it, then the command line, which
        // wins where it forces something: `--no-trails` and `--object-field`
        // are asked for on this launch, the prefs only say what was last set.
        let mut settings = ViewSettings::default();
        let mut volume_settings = VolumeSettings::default();
        prefs.display.apply(&mut settings, &mut volume_settings);
        if args.no_trails {
            settings.trails.enabled = false;
        }
        if object_field {
            volume_settings.object_field_enabled = true;
        }
        let host = std::sync::Arc::new(crate::host::commands::SharedState::new(
            live_for_host,
            control_for_host,
            config_dir.clone(),
            port,
            crate::host::commands::HostPaths::bundled().with_layouts_dir(args.layouts_dir.clone()),
            osc_stats.clone(),
            waker.clone(),
        ));
        // A shipped Studio hands its engine library to mpv; file copies, so
        // off the first paint.
        let _ = crate::host::services::jobs::run(&host, || {
            crate::host::engine_deploy::deploy(crate::host::bundle::resource_dir().as_deref())
        });
        if startup.passive {
            crate::host::commands::app::suppress_autostart(&host);
        }
        if let Some((target_host, target_port)) = startup.target {
            let request = crate::host::commands::app::begin_connection(&host);
            let connect_host = host.clone();
            // Resolution may block; neither first paint nor service deadlines
            // should depend on the network resolver.
            let _ = crate::host::services::jobs::run(&host, move || {
                crate::host::commands::app::connect_requested(
                    &connect_host,
                    &target_host,
                    target_port,
                    request,
                )
            });
        }
        // The core's own clock: it sleeps until a service is due or the waker
        // nudges it, so an idle Studio wakes for nothing.
        let services = crate::host::services::spawn(host.clone(), repaint, clock)?;

        let mut app = Self {
            listener,
            services,
            synthetic,
            args,
            osc_stats,
            camera: OrbitCamera::new(),
            camera_moving: false,
            selection: Selection::default(),
            settings,
            frame_stats: FrameStats::new(),
            proc_stats: ProcStats::new(),
            last_print: Instant::now(),
            input_events: 0,
            pointer_moves: 0,
            pointer_over: false,
            pick_objects: Vec::new(),
            pick_speakers: Vec::new(),
            volume_settings,
            volume_state: VolumeState::default(),
            volume_input: Default::default(),
            head_loaded,
            head_rotation: Quat::IDENTITY,
            layout,
            prefs,
            prefs_dirty: false,
            prefs_writer,
            log_expanded: false,
            follow_sound: true,
            advanced: false,
            log_filter: String::new(),
            osc_host,
            osc_port,
            osc_auto_start: osc_config.auto_start_renderer,
            osc_keep_alive: osc_config.keep_renderer_alive_on_quit,
            mpv_orender: Default::default(),
            renderer_tab: Default::default(),
            audio_pipe_path: String::new(),
            audio_pipe_wanted: false,
            input_edits: Default::default(),
            backend_path_edits: Default::default(),
            script_name_field: Default::default(),
            output_path_edit: Default::default(),
            speaker_name_edit: Default::default(),
            head_address_edit: Default::default(),
            draft_scope: Default::default(),
            forget_gesture: false,
            forget_focus: false,
            frame_hold: Default::default(),
            speaker_tab: Default::default(),
            speaker_test_mode: "toggle".to_owned(),
            speaker_test_isolation: "test_only".to_owned(),
            speaker_test_level_db: -8.0,
            idle_feed_armed_at: None,
            last_speaker_selection: None,
            revealed_selection: Selection::default(),
            reveal_until: None,
            room_edit: None,
            room_editing: false,
            pinna_preset: crate::model::binaural::ParametricHrir::default().pinna_preset,
            pinna_d_scale: 100.0,
            pinna_depth: 100.0,
            prtf_depth: 100.0,
            prtf_freq_scale: 100.0,
            hrir_params_seen: None,
            hrir_params_owner: None,
            latency_target_edit: None,
            sync_edits: [None; 2],
            file_picker: None,
            layout_transfer: Default::default(),
            profiles: Default::default(),
            delay_tool_confirm: None,
            placement_reset_confirm: None,
            object_test_playing: false,
            object_test_ended_seen: 0,
            object_test_muted: false,
            object_test_drag: None,
            source_bounds_grab: None,
            object_test_focus: None,
            object_test_orbit: Vec::new(),
            vbap_grid_cache: None,
            channel_coord_mode: crate::host::channels::CoordMode::Cartesian,
            // No bundle here, so the resolver falls through to the paths a
            // native build actually has: the repo's own build, then the
            // executable's own directory.
            sample_rate_edit: Default::default(),
            object_stop_selected: None,
            speaker_stop_selected: None,
            info_modal_open: None,
            scene_fx_flyout_open: None,
            display_panel_open: false,
            resample_plot_open: false,
            resample_series: Default::default(),
            diag_trace: Default::default(),
            diag_paused: false,
            gizmo_target: None,
            gizmo_drag: None,
            channel_edit_pin: None,
            speaker_edit_pin: None,
            band_bar_hits: Vec::new(),
            diag_selection: None,
            expected_orender_path: crate::host::commands::orender::expected_orender_path(
                &crate::host::commands::HostPaths::bundled(),
                None,
            ),
            hybrid_tab: "hybrid".to_owned(),
            hybrid_point: None,
            speaker_drag: None,
            speaker_row_rects: Vec::new(),
            speaker_drag_grab: 0.0,
            speaker_move_pending: None,
            ear_solo: None,
            about_open: false,
            host,
            host_operations: Default::default(),
            config_dir,
            ctx: cc.egui_ctx.clone(),
            sofa_browser: None,
            script_editor: None,
            unsaved_quit: Default::default(),
            unsaved_quit_error: None,
            reload_confirm_open: false,
        };
        app.restore_view(&cc.egui_ctx);
        Ok(app)
    }

    /// Head pose: only while the renderer is in binaural output mode; the
    /// wire quaternion is conjugated and permuted into the scene frame.
    fn ease_head_pose(&mut self, ctx: &egui::Context) {
        let target = {
            let live = self.host.read();
            let binaural = live.app.render_path().is_binaural();
            match (binaural, live.head_pose) {
                (true, Some([w, x, y, z])) => Quat::from_xyzw(-y, -z, -x, w).normalize(),
                _ => Quat::IDENTITY,
            }
        };
        if self.head_rotation.abs_diff_eq(target, 1e-4) {
            self.head_rotation = target;
            return;
        }
        self.head_rotation = self.head_rotation.slerp(target, 0.4);
        ctx.request_repaint();
    }

    /// `acquireGainTable` / `releaseGainTable`: say which tables the volumes
    /// are drawing. The core negotiates the versions, repairs the
    /// subscription on its heartbeat and releases it when nothing wants one.
    fn declare_gaintable_interest(&mut self) {
        let wanted = view::volumes::wanted_tables(&self.volume_settings, self.selection.speaker);
        crate::host::services::interests::set_gain_tables_wanted(&self.host, &wanted);
    }

    // -----------------------------------------------------------------------
    // Viewport
    // -----------------------------------------------------------------------

    fn viewport(&mut self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());

        let aspect = rect.width() / rect.height().max(1.0);
        // A gizmo drag takes the primary button before the camera does: an
        // orbit under a drag would move the thing being aimed with. The grab
        // is tested where the button went down, not where the pointer is now:
        // a widget that also senses clicks only reports the drag once the
        // pointer has travelled `max_click_dist`, and that much off a handle
        // a few points wide is a miss every time.
        if response.drag_started_by(egui::PointerButton::Primary)
            && let Some(p) = ui
                .input(|i| i.pointer.press_origin())
                .or_else(|| response.interact_pointer_pos())
        {
            self.begin_gizmo_drag(p, rect, aspect);
        }
        if self.gizmo_drag.is_some() {
            if let Some(p) = response.interact_pointer_pos() {
                // The command modifier (ctrl here) frees a cartesian drag
                // from the grid.
                let free = ui.input(|i| i.modifiers.command);
                self.update_gizmo_drag(p, rect, aspect, free);
            }
            // The drag ends when the button does, not when the pointer stops
            // moving: a pause mid-drag is not a release.
            if response.drag_stopped_by(egui::PointerButton::Primary)
                || ui.input(|i| !i.pointer.primary_down())
            {
                self.end_gizmo_drag();
            }
        }
        let dragging_gizmo = self.gizmo_drag.is_some();

        // OrbitControls: left rotate, middle dolly, right lens-shift pan, wheel dolly.
        if response.dragged_by(egui::PointerButton::Primary) && !dragging_gizmo {
            let d = response.drag_delta();
            self.camera.rotate(d.x, d.y, rect.height());
        }
        if response.dragged_by(egui::PointerButton::Middle) {
            self.camera.dolly_drag(response.drag_delta().y);
        }
        if response.dragged_by(egui::PointerButton::Secondary) {
            let d = response.drag_delta();
            self.camera.pan(d.x, d.y);
        }
        if response.hovered() {
            let (scroll, ctrl, shift) = ui.input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.modifiers.command,
                    i.modifiers.shift,
                )
            });
            if scroll != 0.0 {
                // Held with a modifier the wheel moves the target, not the
                // camera: fine with shift, coarse with ctrl.
                if (ctrl || shift) && self.gizmo_wheel(scroll, shift) {
                } else {
                    // egui: positive = wheel up; three.js deltaY < 0 for wheel up.
                    self.camera.dolly_wheel(-scroll);
                }
            }
        }
        if !ui.ctx().text_edit_focused() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.selection = Selection::default();
        }
        let gliding = self.camera.update();
        if gliding {
            ui.ctx().request_repaint();
        }
        self.camera_moving = gliding || ui.ctx().input(|i| i.pointer.any_down());
        self.ease_head_pose(ui.ctx());

        if response.clicked()
            && let Some(p) = response.interact_pointer_pos()
        {
            self.pick(p, rect, aspect);
        }

        // The curve editor's selection is the scene's too: the shape it draws
        // is what that point means.
        self.settings.hybrid_point = self.hybrid_point;
        // An expired pin is dropped here rather than in the drawing, so the
        // object goes back to the stream on the frame the pin runs out.
        if self
            .channel_edit_pin
            .as_ref()
            .and_then(|(_, _, until)| *until)
            .is_some_and(|until| Instant::now() >= until)
        {
            self.channel_edit_pin = None;
        }
        self.settings.channel_edit_pin = self
            .channel_edit_pin
            .as_ref()
            .map(|(id, at, _)| (id.clone(), *at));
        // The speaker pin expires the same way; nothing streams a speaker, so
        // the frame that drops it has to be asked for.
        match self
            .speaker_edit_pin
            .as_ref()
            .and_then(|(_, _, until)| *until)
        {
            Some(until) if Instant::now() >= until => self.speaker_edit_pin = None,
            Some(until) => ui
                .ctx()
                .request_repaint_after(until.saturating_duration_since(Instant::now())),
            None => {}
        }
        self.settings.speaker_edit_pin = self
            .speaker_edit_pin
            .as_ref()
            .map(|(index, at, _)| (*index, *at));
        let ppp = ui.ctx().pixels_per_point();
        // One band for everything: the band cursor and the Heatmaps select
        // write `heatmap_band_index`, and the volumes read it from here.
        self.volume_settings.band_index = self.settings.heatmap_band_index;
        self.settings.heatmap_all_bands = self.volume_settings.all_bands;
        let mut out = {
            let live = self.host.read();
            self.volume_input
                .capture(&live, &self.volume_settings, self.selection.speaker);
            view::build_frame(
                &live,
                &self.settings,
                &self.camera,
                to_screen_rect(rect),
                ppp,
                &self.selection,
                self.head_rotation,
                self.head_loaded,
                Instant::now(),
            )
        };
        // CPU volume sampling cannot retain the model guard: it only accepts
        // the owned inputs captured above. OSC and safety services can proceed.
        out.frame.volumes = view::volumes::build(
            &self.volume_input,
            &self.volume_settings,
            &mut self.volume_state,
            Instant::now(),
        );
        self.pick_objects = out.pick_objects;
        self.pick_speakers = out.pick_speakers;
        // A drag owns the anchor while it lasts: the frame's copy is the
        // position before the pointer moved.
        if self.gizmo_drag.is_none() {
            self.gizmo_target = out.gizmo_target;
        }

        let mut frame = out.frame;
        frame.backdrop = self.panel_backdrop(ui.ctx());
        ui.painter().add(egui_wgpu::Callback::new_paint_callback(
            rect,
            ViewportCallback(Arc::new(frame)),
        ));

        let painter = ui.painter().with_clip_rect(rect);
        // The gauges go under the labels, and far ones first, so a near
        // speaker's bar is not hidden behind a distant one's.
        let mut bars = out.band_bars;
        bars.sort_by(|a, b| b.depth.total_cmp(&a.depth));
        self.band_bar_hits.clear();
        for bar in &bars {
            for shape in bar.shapes() {
                paint_shape(&painter, shape);
            }
            self.band_bar_hits.push((bar.speaker, bar.rect()));
        }
        let mut labels = out.labels;
        labels.sort_by(|a, b| b.depth.total_cmp(&a.depth));
        for l in labels {
            painter.text(
                to_pos2(l.pos),
                Align2::CENTER_CENTER,
                l.text,
                egui::FontId::proportional(l.size),
                to_color32(l.color),
            );
        }
    }

    /// `picking.js`: speakers first, then objects; empty hit deselects.
    fn pick(&mut self, pointer: Pos2, rect: Rect, aspect: f32) {
        // A gauge is drawn over everything and picked before everything: it
        // sits beside its speaker precisely so it can be hit.
        if let Some((index, _)) = self
            .band_bar_hits
            .iter()
            .rev()
            .find(|(_, bar)| bar.contains(glam::Vec2::new(pointer.x, pointer.y)))
        {
            self.selection.speaker = Some(*index);
            self.selection.object = None;
            return;
        }
        let ndc_x = (pointer.x - rect.min.x) / rect.width() * 2.0 - 1.0;
        let ndc_y = 1.0 - (pointer.y - rect.min.y) / rect.height() * 2.0;
        let (origin, dir) = self
            .camera
            .ray(ndc_x, ndc_y, aspect, [rect.width(), rect.height()]);
        let hit = |c: Vec3, r: f32| -> Option<f32> {
            let t = (c - origin).dot(dir);
            if t <= 0.0 {
                return None;
            }
            ((origin + dir * t - c).length() <= r).then_some(t)
        };
        let mut best_speaker: Option<(f32, usize)> = None;
        for (index, pos, radius) in &self.pick_speakers {
            if let Some(t) = hit(*pos, *radius)
                && best_speaker.is_none_or(|(bt, _)| t < bt)
            {
                best_speaker = Some((t, *index));
            }
        }
        if let Some((_, index)) = best_speaker {
            self.selection = Selection {
                object: None,
                speaker: Some(index),
            };
            return;
        }
        let mut best_object: Option<(f32, &str)> = None;
        for (id, pos, radius) in &self.pick_objects {
            if let Some(t) = hit(*pos, *radius)
                && best_object.is_none_or(|(bt, _)| t < bt)
            {
                best_object = Some((t, id.as_str()));
            }
        }
        self.selection = Selection {
            object: best_object.map(|(_, id)| id.to_owned()),
            speaker: None,
        };
    }

    // -----------------------------------------------------------------------
    // Overlay panels
    // -----------------------------------------------------------------------

    /// Both side overlays. They float above the viewport, so resizing or
    /// collapsing one never changes the scene's size.
    fn overlays(&mut self, ctx: &egui::Context) {
        // A new selection opens its editor in the pinned slot at the foot of
        // the overlay, which shortens the list above and can hide the very
        // row that was picked. The web scrolls it back into view after layout
        // (`scrollIntoView({ block: 'nearest' })`); here the slot only settles
        // on its height a frame later, so the lists keep checking for a moment
        // rather than once.
        if self.selection != self.revealed_selection {
            self.speaker_name_edit.discard();
            self.revealed_selection = self.selection.clone();
            let picked = self.selection.object.is_some() || self.selection.speaker.is_some();
            self.reveal_until = picked.then(|| Instant::now() + REVEAL_WINDOW);
        }
        if self.reveal_until.is_some_and(|t| Instant::now() < t) {
            ctx.request_repaint();
        } else {
            self.reveal_until = None;
        }
        // `OverlayLayout` is `Copy`: take it out so the panel bodies can
        // borrow `self`, then write back what the chrome changed.
        let mut layout = self.layout;
        layout.clamp_all(ctx.content_rect().width());
        crate::ui::overlay::show(ctx, Side::Left, &mut layout, |ui| {
            self.brand_row(ui);
            self.connection_line(ui);
            self.profiles_row(ui);
            self.updates_panel(ui);
            self.language_row(ui);
            self.view_mode_row(ui);
            // What comes *in* sits on the left and what goes *out* on the
            // right, as in the web: the objects are the program arriving, so
            // they follow the input sections here, and their two editors take
            // the left overlay's pinned slot. The right panel keeps the output
            // chain, from the device to the speakers.
            if self.object_test_editor_open() || self.selected_channel().is_some() {
                crate::ui::overlay::pinned_slot(ui, "overlay-left-pinned", |ui| {
                    self.object_test_editor(ui);
                    self.channel_editor(ui);
                });
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show_inside(ui, |ui| {
                    let height = ui.available_height();
                    crate::ui::overlay::panel_scroll(
                        ui,
                        "overlay-left-scroll",
                        Some(height),
                        |ui| {
                            // The Essentials view keeps what a listener
                            // needs (`panels::essentials`).
                            if self.advanced {
                                self.osc_section(ui);
                                self.audio_input_section(ui);
                                self.sources_2d_section(ui);
                                self.room_geometry_section(ui);
                                self.drc_section(ui);
                                self.source_bounds_section(ui);
                            }
                            self.objects_section(ui);
                        },
                    );
                });
        });
        crate::ui::overlay::show(ctx, Side::Right, &mut layout, |ui| {
            if self.selection.speaker.is_some() {
                crate::ui::overlay::pinned_slot(ui, "overlay-right-pinned", |ui| {
                    self.speaker_editor(ui);
                });
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show_inside(ui, |ui| {
                    let height = ui.available_height();
                    crate::ui::overlay::panel_scroll(
                        ui,
                        "overlay-right-scroll",
                        Some(height),
                        |ui| {
                            self.audio_output_section(ui);
                            if self.advanced {
                                self.latency_section(ui);
                                self.diagnostics_section(ui);
                            }
                            self.master_section(ui);
                            if self.advanced {
                                self.renderer_section(ui);
                            } else {
                                self.listening_section(ui);
                            }
                            self.headphones_section(ui);
                            self.speakers_section(ui);
                        },
                    );
                });
        });
        self.log_overlay(ctx, &layout);
        self.path_badge(ctx, &mut layout);
        self.config_banner(ctx, &layout);
        self.scene_fx_bar(ctx);
        self.save_footer(ctx);
        self.band_cursor(ctx, &layout);
        self.about_modal(ctx);
        self.info_modal(ctx);
        self.delay_tool_modal(ctx);
        self.placement_reset_modal(ctx);
        crate::ui::help::end_frame(ctx);
        self.sofa_browser_modal(ctx);
        self.script_editor_modal(ctx);
        self.unsaved_quit_modal(ctx);
        self.reload_confirm_modal(ctx);
        if !layout_eq(&layout, &self.layout) {
            self.layout = layout;
            self.prefs.side_panels = layout;
            self.prefs_dirty = true;
        }
        // The web writes its display prefs to `localStorage` on every change;
        // here a change marks the file for the same debounced write as the
        // panel widths. The comparison allocates nothing, so it can run every
        // frame; the snapshot is only rebuilt when a setting actually moved.
        if !self
            .prefs
            .display
            .matches(&self.settings, &self.volume_settings)
        {
            let next =
                crate::prefs::display::DisplayPrefs::capture(&self.settings, &self.volume_settings);
            self.prefs.display = next;
            self.mark_prefs_dirty();
        }
        self.remember_view(ctx, self.camera_moving);
    }

    /// Where the two side panels sit, in framebuffer pixels, so the renderer
    /// can blur what lies behind them (`backdrop-filter: blur(8px)` in the
    /// web). A folded panel is a button, not glass, and gets none. The rects
    /// are last frame's — the panels are laid out after the viewport — so a
    /// panel edge being dragged is one frame behind, which does not show.
    fn panel_backdrop(&self, ctx: &egui::Context) -> crate::render::Backdrop {
        let ppp = ctx.pixels_per_point();
        let mut backdrop = crate::render::Backdrop {
            radius_px: f32::from(crate::ui::theme::PANEL_RADIUS) * ppp,
            ..Default::default()
        };
        for (id, folded) in [
            ("overlay-left", self.layout.left.collapsed),
            ("overlay-right", self.layout.right.collapsed),
            (
                crate::panels::scene_fx::DISPLAY_PANEL_ID,
                !self.display_panel_open,
            ),
        ] {
            if folded {
                continue;
            }
            if let Some(r) = ctx.memory(|m| m.area_rect(egui::Id::new(id))) {
                backdrop.rects[backdrop.count as usize] =
                    [r.min.x * ppp, r.min.y * ppp, r.max.x * ppp, r.max.y * ppp];
                backdrop.count += 1;
            }
        }
        backdrop
    }

    fn persist_prefs(&mut self) {
        if self.prefs_dirty {
            self.prefs_writer.submit(self.prefs.clone());
            self.prefs_dirty = false;
        }
    }

    /// Mark the preferences file for a (debounced) rewrite, restarting the
    /// debounce so a burst of changes writes once.
    pub(crate) fn mark_prefs_dirty(&mut self) {
        self.prefs_dirty = true;
    }

    fn maybe_print_stats(&mut self) {
        if self.args.stats_interval <= 0.0
            || self.last_print.elapsed() < Duration::from_secs_f32(self.args.stats_interval)
        {
            return;
        }
        self.last_print = Instant::now();
        let objects = self.host.read().app.sources.len();
        let (samples, p50, p95) = self.frame_stats.interval_percentiles().unwrap_or_default();
        println!(
            "stats t={:.0}s fps={:.1} frame_ms={:.2} osc_pkt_s={:.0} objects={} rss_mb={:.0} cpu_pct={:.1} events={} pointer_moves={} pointer_over={} frame_samples={} frame_interval_p50_ms={:.2} frame_interval_p95_ms={:.2}",
            self.osc_stats.start.elapsed().as_secs_f32(),
            self.frame_stats.fps,
            self.frame_stats.frame_ms,
            self.proc_stats.packets_per_s,
            objects,
            self.proc_stats.rss_mb,
            self.proc_stats.cpu_percent,
            self.input_events,
            self.pointer_moves,
            self.pointer_over,
            samples,
            p50,
            p95,
        );
        self.input_events = 0;
        self.pointer_moves = 0;
    }
}

impl StudioSpike {
    /// Text typed and not committed belongs to the renderer session and the
    /// profile it was typed under: the same field of another profile (same
    /// place, same identity) must not receive it on Enter or blur. Echoes
    /// within a profile leave the typing alone.
    fn discard_drafts_of_another_context(&mut self) -> bool {
        use crate::host::commands::layout_io::DraftContext;
        let host = &self.host;
        if !self.draft_scope.left(
            |typed_in| typed_in.is_current(host),
            || DraftContext::of(host),
        ) {
            return false;
        }
        self.backend_path_edits.discard_context();
        for draft in [
            &mut self.output_path_edit,
            &mut self.speaker_name_edit,
            &mut self.head_address_edit,
            &mut self.sample_rate_edit,
        ] {
            draft.discard();
        }
        self.input_edits.discard();
        // The path the named-pipe switch restores was typed for the profile
        // of before.
        self.audio_pipe_path.clear();
        self.audio_pipe_wanted = false;
        crate::host::commands::speakers::forget_rename(&self.host);
        // A question asked about the profile of before is not answered for
        // this one: it is asked again from the picture shown now. A quit
        // already chosen goes on; one still being asked is held back again.
        self.delay_tool_confirm = None;
        self.placement_reset_confirm = None;
        self.reload_confirm_open = false;
        if self.unsaved_quit == crate::panels::unsaved_quit::UnsavedQuit::Asking {
            self.unsaved_quit = crate::panels::unsaved_quit::UnsavedQuit::Idle;
            self.unsaved_quit_error = None;
        }
        // A drag held by the app (a speaker row, a gizmo, a sheet's target
        // or edge) was of the picture of before: dropped where it was, not
        // completed on the layout shown now.
        self.speaker_drag = None;
        self.gizmo_drag = None;
        self.object_test_drag = None;
        self.source_bounds_grab = None;
        // What a gesture left on screen goes with it: a position held for
        // the editor while the renderer answers, and a room being dragged,
        // whose dimensions are the profile of before's. The form is read
        // again from the model shown now.
        self.speaker_edit_pin = None;
        self.channel_edit_pin = None;
        self.room_editing = false;
        self.room_edit = None;
        // Values dragged and not applied yet, and a list shown reordered
        // while the renderer answers.
        self.latency_target_edit = None;
        self.sync_edits = [None; 2];
        self.speaker_move_pending = None;
        self.forget_gesture = true;
        // A name being typed and a confirmation left open are not the
        // frame's: they keep the owner they were opened under, which may be
        // newer than the frame's (opened after another profile was
        // announced mid-frame), and `profiles_row` ends them with it.
        true
    }

    /// Run `work` if the session and the profile are still the ones `owner`
    /// was taken under: for what is bound to the renderer and profile and
    /// not to a field's value. Returns whether it ran.
    pub(crate) fn commit_for_profile(
        &self,
        owner: &crate::host::commands::layout_io::DraftContext,
        work: impl FnOnce(&crate::host::commands::SharedState),
    ) -> bool {
        crate::host::commands::layout_io::commit_for_profile(&self.host, owner, || work(&self.host))
    }

    /// Commit what a draft field returned: `work` runs only if the session
    /// and the profile are still the ones the text was typed for, checked
    /// by the core at the moment it writes the model and queues the
    /// commands (the frame's own check, in `logic`, is earlier than the
    /// field's Enter). Returns whether it ran.
    pub(crate) fn commit_draft(
        &self,
        work: impl FnOnce(&crate::host::commands::SharedState),
    ) -> bool {
        self.draft_scope
            .context()
            .and_then(|typed_in| typed_in.commit(&self.host, || work(&self.host)))
            .is_some()
    }

    /// Why [`commit_draft`](Self::commit_draft) refused, for a person: the
    /// renderer's answer or values still awaited under the same session and
    /// profile, or a change of either (or a connection being made).
    pub(crate) fn commit_refusal(&self) -> &'static str {
        let same = self
            .draft_scope
            .context()
            .is_some_and(|typed_in| typed_in.is_current(&self.host));
        if same && !crate::host::commands::layout_io::DraftContext::fields_settled(&self.host) {
            "the renderer is busy; try again in a moment"
        } else {
            "the renderer connection or profile is changing"
        }
    }

    /// Whether an action that commits through
    /// [`commit_draft`](Self::commit_draft) can be taken now: what the
    /// fields wait for gates it too, so it is shown disabled rather than
    /// refused once clicked.
    pub(crate) fn commits_settled(&self) -> bool {
        crate::host::commands::layout_io::DraftContext::fields_settled(&self.host)
    }

    /// The frame: the scene, the overlays, and what follows from them.
    fn draw_frame(&mut self, ui: &mut egui::Ui) {
        self.frame_stats.tick();
        ui.input(|i| {
            self.input_events += i.events.len() as u32;
            self.pointer_moves += i
                .events
                .iter()
                .filter(|e| matches!(e, egui::Event::PointerMoved(_)))
                .count() as u32;
            self.pointer_over = i.pointer.has_pointer();
        });
        self.proc_stats
            .sample(self.osc_stats.packets.load(Ordering::Relaxed));

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| self.viewport(ui));
        let ctx = ui.ctx().clone();
        self.overlays(&ctx);
        if self.last_speaker_selection != self.selection.speaker {
            self.last_speaker_selection = self.selection.speaker;
            self.follow_speaker_selection();
        }
        self.declare_overlay_prefs();
        self.declare_object_test_marker();
        self.declare_idle_feed_interest();
        crate::host::diagnostics::refresh_resample(
            &self.host,
            self.resample_plot_open,
            &mut self.resample_series,
        );
        self.check_recompute_ack(&ctx);
        self.declare_gaintable_interest();
        self.persist_prefs();
        self.maybe_print_stats();
    }
}

/// A frame that ends by unwinding still gives the picture back: the
/// listener, which the fields dropped next wait for, is not left waiting
/// for a frame that will not end.
impl Drop for StudioSpike {
    fn drop(&mut self) {
        self.host.release_picture();
    }
}

impl eframe::App for StudioSpike {
    /// Before egui reads the frame's input. From here to the frame's last
    /// draw the listener applies nothing (`frame_hold`): the session, the
    /// profile and the values the input is read against are the ones drawn
    /// and the ones the frame's commands are queued for. What changed
    /// between two frames is seen here: a pointer pressed on the picture
    /// of one session or profile and released on another's is not a click
    /// on whatever took its place (a device, a profile name, a button of
    /// the same place). The press is forgotten with the context it was
    /// made in, and so are the button events that came with the change;
    /// the release then clicks nothing.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // The root window's frames only: they are the ones `logic` and
        // `ui` end.
        if raw_input.viewport_id == egui::ViewportId::ROOT {
            self.frame_hold.begin(&self.host, raw_input.time);
        }
        self.discard_drafts_of_another_context();
        if std::mem::take(&mut self.forget_gesture) {
            crate::ui::text_draft::forget_gesture(ctx, raw_input);
            // And the focus egui gives inside the frame that follows.
            self.forget_focus = true;
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.forget_focus {
            crate::ui::text_draft::forget_focus(ctx);
        }
        self.guard_unsaved_quit(ctx);
        self.poll_file_picker(ctx);
        self.poll_sofa_job();
        if self.layout_transfer.poll(ctx, &self.host) {
            self.speaker_name_edit.discard();
            self.selection.speaker = None;
        }
        // Hidden, eframe draws nothing after this.
        self.frame_hold
            .after_logic(&self.host, ctx.input(|input| input.time));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_frame(ui);
        if self.forget_focus {
            crate::ui::text_draft::forget_focus(ui.ctx());
            // A pass drawn again starts from the same memory.
            self.forget_focus = ui.ctx().will_discard();
        }
        self.frame_hold
            .after_draw(&self.host, ui.ctx().will_discard());
    }

    /// `beforeunload`: a test left playing would outlive the window, so the
    /// renderer is told to stop before this host goes away.
    fn on_exit(&mut self) {
        self.host.release_picture();
        self.services.stop_audio_operations(&self.host);
        if let Some(synthetic) = &mut self.synthetic {
            synthetic.shutdown();
        }
        // Whatever the transport shows: nothing is left playing. (Not by
        // the view's own stop: these are the last words to the renderer,
        // and leave as parting commands.)
        crate::host::commands::app::end_operations_on_exit(&self.host);
        self.services.shutdown();
        self.host.shutdown_jobs();
        self.stop_launched_renderer();
        self.listener.shutdown();
        if let Err(error) = self.host.shutdown_config() {
            log::error!("[osc] final configuration save failed: {error}");
        }
        self.persist_prefs();
        if let Err(error) = self.prefs_writer.shutdown() {
            log::error!("[prefs] final save failed: {error}");
        }
    }
}
