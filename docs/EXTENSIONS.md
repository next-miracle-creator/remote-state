# Extending remote-state

The public crate is both the `remote-state` binary and a reusable library. The
binary is intentionally thin:

```rust
fn main() {
    remote_state::main(&remote_state::ext::DefaultExtension);
}
```

A downstream crate can depend on `remote-state`, implement
`remote_state::ext::Extension`, and call `remote_state::main(&MY_EXTENSION)`
(or call `remote_state::ext::install(&MY_EXTENSION)` before
`remote_state::app::main_entry()`). Generic code reaches the installed
extension through `remote_state::ext::get()`; `DefaultExtension` keeps every
hook a no-op so the public build stays generic.

This lets a site build add its own read-only probe facts, views, columns, JSON
fields and interactive workspace flows without forking the core. Site-specific
configuration, help text and integrations remain in the downstream crate.

## Minimal downstream crate

```toml
[package]
name = "my-remote-state"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "remote-state"
path = "src/main.rs"

[dependencies]
remote-state = { path = "../remote-state" }
```

```rust
use remote_state::ext::Extension;
use remote_state::probe::{ExtraRecord, Outcome};

struct MyExtension;

impl Extension for MyExtension {
    fn name(&self) -> &'static str {
        "my-site"
    }

    fn probe_extra_tags(&self) -> &'static [&'static str] {
        &["X"]
    }

    fn probe_script(&self) -> &'static str {
        r#"if [ -n "$RS_SITE" ]; then
    printf 'X\tmy-record\n'
fi
"#
    }

    fn probe_env(&self, _alias: &str, _opts: &remote_state::probe::SshOpts) -> Vec<(String, String)> {
        vec![("RS_SITE".into(), "1".into())]
    }

    fn parse_probe(
        &self,
        _opts: Option<&remote_state::probe::SshOpts>,
        records: &[ExtraRecord],
        _domains: &[remote_state::probe::ExtraDomain],
        _complete: bool,
        _outcome: &mut Outcome,
    ) {
        let _ = records;
    }
}

fn main() {
    remote_state::main(&MyExtension);
}
```

The extension is process-wide and installed once (`OnceLock`). Call
`remote_state::main` or `install` before argument parsing or probing.

## State and data flow

- **Opaque payloads.** `ExtData` is a cheap-to-clone, type-erased `Arc` payload
  available on `Host`, `Config`, `LocalConfig`, `ProbeStatus` and `Outcome`.
  Use `ExtData::new`, `get`, `get_mut` and `get_mut_or_default` with your own
  cloneable types.
- **Probe hooks.** `probe_env` runs before SSH; `probe_script` is appended to
  the generic POSIX probe; lines with a tag from `probe_extra_tags` arrive as
  `ExtraRecord` values in `parse_probe`; `finalize_probe` can adjust extension
  domain state; `post_probe` runs after parsing; `apply_probe` copies payloads
  into `Host`; `probe_complete` decides whether the snapshot is complete.
- **Model overrides.** An extension may enrich `Outcome::gpus` and `procs`, and
  set generic capacity fields on `Gpu`: `usable_mib`, `capacity_mib`,
  `reserved_mib`, `usable_now_mib`, `allocation_required`, `min_job_mib`,
  `max_job_mib`. Fit and availability math read those fields, so site rules
  compose with the generic ranker.
- **CLI and local config.** `parse_prog` handles custom binary names;
  `parse_cli_arg` consumes extension flags and custom, explicit views
  (`View::Custom("...")`) and sets `view_explicit`; `extra_help` appends help;
  `parse_local_directive` parses extension directives in the local display
  config; `watch_allowed`, `view_skips_disk`, `view_shows_proxy` and
  `prepare_probe_opts` adjust the watch loop and probe scope.
- **JSON.** `summary_json`, `probe_json`, `gpu_json` and `host_json` append
  fields to the schema-versioned JSON document.
- **Rendering.** `render_view` can render a custom view or override a generic
  one; `secondary_capacity_label` names the optional second capacity column;
  `workspace_capacity_label` labels the workspace GPU stat card;
  `workspace_overview` adds a section to the host workspace. Public render
  helpers such as `remote_state`'s `StyledLine`, `Seg`, `Tone` and layout
  utilities are exported for extension renderers.
- **Interactive UI.** `init_app_state(&cfg)` creates per-app state stored in
  `App::ext` (read it with `App::ext_state` / `ext_state_mut`). Extension
  modals use `modal_active`, `text_input_active`, `modal_locked`,
  `modal_fingerprint`, `handle_key` and `draw`; draw through
  `App::draw_modal_lines` for scrolling and copy support. Workspace hooks are
  `on_workspace_open`, `on_workspace_close`, `workspace_key`,
  `workspace_action_hints` and `workspace_help`. Background workers send
  `Msg::Ext(Box<dyn Any + Send + Sync>)` and receive it in `on_msg`.
  `take_tui_request` returns an `ExtTuiRequest` for a framed remote PTY
  handoff; the generic watch loop owns running and closing it.

## Conventions

- Treat probe output and remote text as untrusted: strip control characters
  and never place secrets in SSH argv; pass them over stdin and redact them.
- Keep extension state in `ExtData` / `App::ext`; avoid adding site logic to
  generic modules.
- Public tests and docs should use neutral placeholders (`alpha`, `gpu-a`,
  `/data`, `192.0.2.10`).
- Add unit tests in the downstream crate for parsing, planning and rendering;
  the generic test suite covers the hook routing and default no-op path.
