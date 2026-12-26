//! Extension interface for downstream/site-specific builds.
//!
//! The public binary installs [`DefaultExtension`], which keeps every hook a
//! no-op. A downstream crate can depend on this library, implement
//! [`Extension`], and call [`crate::main`] (or install via [`install`]) to add
//! probe, CLI, rendering and UI behaviour without forking the generic core.
//! Generic code calls the hooks through [`get`].

use std::any::Any;
use std::collections::HashSet;
use std::fmt;
use std::str::SplitWhitespace;
use std::sync::{Arc, OnceLock};

use ratatui::layout::Rect;
use ratatui::Frame;
use serde_json::{Map, Value};

use crate::agent_ui::WorkspaceTab;
use crate::app::{App, Msg};
use crate::cli::Config;
use crate::keys::Hint;
use crate::local::LocalConfig;
use crate::model::{Gpu, Host, ProbeStatus, Roles, View};
use crate::probe::{ExtraDomain, ExtraRecord, Outcome, SshOpts};
use crate::render::{CardKey, StyledLine};

/// Type-erased, cheap-to-clone extension payload used on public model/config
/// structures (`Host`, `Config`, `LocalConfig`, `ProbeStatus`).
#[derive(Clone)]
pub struct ExtData(Arc<dyn Any + Send + Sync>);

impl Default for ExtData {
    fn default() -> Self {
        Self(Arc::new(()))
    }
}

impl fmt::Debug for ExtData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExtData")
    }
}

impl ExtData {
    pub fn new<T: Any + Send + Sync>(value: T) -> Self {
        Self(Arc::new(value))
    }

    pub fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }

    /// Mutable access; clones the inner value if shared so cloned hosts or
    /// configs never alias mutable extension state.
    pub fn get_mut<T: Any + Send + Sync + Clone>(&mut self) -> Option<&mut T> {
        if Arc::strong_count(&self.0) > 1 || self.0.downcast_ref::<T>().is_none() {
            let cur = self.0.downcast_ref::<T>().cloned()?;
            self.0 = Arc::new(cur);
        }
        Arc::get_mut(&mut self.0)?.downcast_mut::<T>()
    }

    /// Mutable access that initialises `T::default()` when absent.
    pub fn get_mut_or_default<T: Any + Send + Sync + Clone + Default>(&mut self) -> &mut T {
        let fresh = self
            .0
            .downcast_ref::<T>()
            .filter(|_| Arc::strong_count(&self.0) == 1)
            .is_none();
        if fresh {
            let cur = self.0.downcast_ref::<T>().cloned().unwrap_or_default();
            self.0 = Arc::new(cur);
        }
        Arc::get_mut(&mut self.0)
            .and_then(|v| v.downcast_mut::<T>())
            .expect("ext payload initialised")
    }

    pub fn is_empty(&self) -> bool {
        self.0.is::<()>()
    }
}

/// A TUI handoff requested by an extension (for example a site-specific
/// remote terminal); the generic watch loop runs it in the framed PTY modal.
#[derive(Clone, Debug)]
pub struct ExtTuiRequest {
    pub title: &'static str,
    pub alias: String,
    pub program: String,
    pub args: Vec<String>,
    /// Re-arm the inspected workspace's direct probe after the modal closes.
    pub refresh_workspace: bool,
}

pub trait Extension: Send + Sync + 'static {
    fn name(&self) -> &'static str {
        "default"
    }

    // ------------------------------------------------------------ probe/model

    /// Extra record tag emitted by this extension's probe script (for example
    /// `R`). Lines with that tag are collected into [`Outcome`] extension
    /// records for [`Extension::parse_probe`].
    fn probe_extra_tags(&self) -> &'static [&'static str] {
        &[]
    }

    /// Extra POSIX-shell fragment appended after the generic probe script.
    fn probe_script(&self) -> &'static str {
        ""
    }

    /// Extra environment assignments for the remote probe command. Values are
    /// shell-quoted by the generic probe.
    fn probe_env(&self, _alias: &str, _opts: &SshOpts) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Called after the generic parser; decode extension records, mutate
    /// `outcome.gpus`/`procs`, and attach extension payloads.
    #[allow(clippy::too_many_arguments)]
    fn parse_probe(
        &self,
        _opts: Option<&SshOpts>,
        _extra_records: &[ExtraRecord],
        _extra_domains: &[ExtraDomain],
        _complete: bool,
        _outcome: &mut Outcome,
    ) {
    }

    /// Adjust extension domain state once clean-exit/requested flags are known.
    fn finalize_probe(
        &self,
        _opts: &SshOpts,
        _disk: bool,
        _probe: &mut ProbeStatus,
        _clean_exit: bool,
    ) {
    }

    /// Called after `probe::run` finishes parsing, for both clean and partial
    /// results (for example to annotate a configured window).
    fn post_probe(&self, _opts: &SshOpts, _alias: &str, _outcome: &mut Outcome) {}

    /// Copy extension data from a probe outcome into the host snapshot.
    fn apply_probe(&self, _host: &mut Host, _outcome: &Outcome) {}

    /// Whether a probe snapshot is complete, including extension domains.
    fn probe_complete(&self, probe: &ProbeStatus) -> bool {
        probe.standard_complete()
    }

    /// Column label for the optional secondary usable-capacity column (for
    /// example a site-provided label). `None` keeps the generic single FREE
    /// column.
    fn secondary_capacity_label(&self) -> Option<&'static str> {
        None
    }

    /// Context label under the workspace GPU stat card.
    fn workspace_capacity_label(&self, _host: &Host) -> Option<&'static str> {
        None
    }

    // ------------------------------------------------------------ CLI/config

    /// Handle an extra binary alias (for example a custom command name).
    fn parse_prog(&self, _prog: &str, _cfg: &mut Config, _view_explicit: &mut bool) -> bool {
        false
    }

    /// Handle one CLI argument before the generic parser. Return `Ok(true)`
    /// when consumed, `Ok(false)` to let the generic parser handle it.
    fn parse_cli_arg(
        &self,
        _arg: &str,
        _cfg: &mut Config,
        _view_explicit: &mut bool,
    ) -> Result<bool, String> {
        Ok(false)
    }

    /// Extra CLI help text appended to the generic help output.
    fn extra_help(&self, _cfg: &Config) -> String {
        String::new()
    }

    /// Handle an extension directive in the local config file.
    fn parse_local_directive(
        &self,
        _key: &str,
        _values: &mut SplitWhitespace<'_>,
        _out: &mut LocalConfig,
    ) -> bool {
        false
    }

    /// Whether the live watch loop is allowed in this configuration.
    fn watch_allowed(&self, _cfg: &Config) -> bool {
        true
    }

    /// Whether the active view skips disk probing.
    fn view_skips_disk(&self, _view: View) -> bool {
        false
    }

    /// Whether a view displays proxy/net state. Custom views default to not
    /// showing it unless an extension overrides this.
    fn view_shows_proxy(&self, view: View) -> bool {
        matches!(view, View::All | View::Gpu | View::Net | View::Agent)
    }

    /// Fill extension request state on options before probing. `workspace` is
    /// true for an on-demand workspace probe.
    fn prepare_probe_opts(&self, _cfg: &Config, _opts: &mut SshOpts, _workspace: bool) {}

    // --------------------------------------------------------------- JSON

    fn summary_json(&self, _hosts: &[Host]) -> Map<String, Value> {
        Map::new()
    }

    fn probe_json(&self, _probe: &ProbeStatus) -> Map<String, Value> {
        Map::new()
    }

    fn gpu_json(&self, _host: &Host, _gpu: &Gpu) -> Map<String, Value> {
        Map::new()
    }

    fn host_json(&self, _host: &Host) -> Map<String, Value> {
        Map::new()
    }

    // -------------------------------------------------------------- render

    /// Render a custom view or override a generic view. Returning `Some` takes
    /// over the whole body.
    #[allow(clippy::too_many_arguments)]
    fn render_view(
        &self,
        _view: View,
        _hosts: &[Host],
        _cfg: &Config,
        _roles: &Roles,
        _width: usize,
        _sort_free: bool,
        _stable: &HashSet<CardKey>,
        _total_mib: i64,
    ) -> Option<Vec<StyledLine>> {
        None
    }

    /// Extra section in the workspace overview: `(heading, lines)`.
    fn workspace_overview(
        &self,
        _app: &App<'_>,
        _host: &Host,
        _width: usize,
    ) -> Option<(String, Vec<StyledLine>)> {
        None
    }

    /// Extra action hints for a workspace tab (included in footer and help).
    fn workspace_action_hints(&self, _app: &App<'_>, _tab: WorkspaceTab) -> Vec<Hint> {
        Vec::new()
    }

    /// Extra help rows for a workspace tab.
    fn workspace_help(&self, _app: &App<'_>, _tab: WorkspaceTab) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Extra help rows for a top-level view.
    fn view_help(&self, _view: View) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Override the footer text (for extension modals or custom views).
    fn footer_text(&self, _app: &App<'_>) -> Option<String> {
        None
    }

    // ----------------------------------------------------------------- UI

    /// Create the extension's per-app UI state. `cfg` is available so initial
    /// state can follow the active configuration (for example an initial
    /// target derived from `--need`).
    fn init_app_state(&self, _cfg: &Config) -> Box<dyn Any + Send + Sync> {
        Box::new(())
    }

    fn on_workspace_open(&self, _app: &mut App<'_>) {}

    fn on_workspace_close(&self, _app: &mut App<'_>) {}

    /// A modal owned by the extension is on screen.
    fn modal_active(&self, _app: &App<'_>) -> bool {
        false
    }

    /// A text field owned by the extension is accepting typed characters.
    fn text_input_active(&self, _app: &App<'_>) -> bool {
        false
    }

    /// The extension modal must block background refresh keys.
    fn modal_locked(&self, _app: &App<'_>) -> bool {
        false
    }

    /// Fingerprint component so scrolling resets when extension modal state
    /// changes.
    fn modal_fingerprint(&self, _app: &App<'_>) -> String {
        String::new()
    }

    /// Handle keys while an extension modal is active. Return true to quit.
    fn handle_key(
        &self,
        _app: &mut App<'_>,
        _key: crossterm::event::KeyEvent,
        _ctrl: bool,
        _tx: &std::sync::mpsc::Sender<Msg>,
    ) -> bool {
        false
    }

    /// Handle workspace keys not claimed by the active generic tab.
    fn workspace_key(
        &self,
        _app: &mut App<'_>,
        _key: crossterm::event::KeyEvent,
        _ctrl: bool,
        _tx: &std::sync::mpsc::Sender<Msg>,
        _idx: usize,
        _tab: WorkspaceTab,
    ) -> bool {
        false
    }

    /// Draw the extension modal (use `app.draw_modal_lines` for scroll/copy).
    fn draw(&self, _f: &mut Frame, _app: &mut App<'_>, _area: Rect) {}

    /// Receive an `Msg::Ext` payload sent by extension work.
    fn on_msg(
        &self,
        _app: &mut App<'_>,
        _payload: Box<dyn Any + Send + Sync>,
        _tx: &std::sync::mpsc::Sender<Msg>,
    ) {
    }

    /// Take a pending framed-TUI handoff request, if any.
    fn take_tui_request(&self, _app: &mut App<'_>) -> Option<ExtTuiRequest> {
        None
    }
}

/// No-op extension used by the public binary and public unit tests.
#[derive(Debug, Default)]
pub struct DefaultExtension;

impl Extension for DefaultExtension {}

static EXTENSION: OnceLock<&'static dyn Extension> = OnceLock::new();

/// Install the process-wide extension. Must be called once before parsing CLI
/// arguments or probing; repeated calls keep the first installed value.
pub fn install(extension: &'static dyn Extension) {
    let _ = EXTENSION.set(extension);
}

/// The active extension, or [`DefaultExtension`] when none was installed.
pub fn get() -> &'static dyn Extension {
    EXTENSION.get().copied().unwrap_or(&DefaultExtension)
}
