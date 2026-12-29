//! `llxprt-chat` composition root: parse launch arguments, validate
//! the registry, probe the worker, then run the terminal loop with
//! one worker process per turn.

mod app;

use app::{parse_args, App, Probes, TerminalRequest};
use llxprt_chat::bridge;
use llxprt_chat::chat::plugins::{build_app_state, chat_registry};
use llxprt_chat::chat::reducer::{handle_event, Action};
use llxprt_chat::status::{builtin, Monitor, Scope};
use llxprt_chat::terminal::{Polled, RealTerminal, TerminalError};
use llxprt_chat::ui::keys::InputEvent;
use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

type Failure = Box<dyn std::error::Error>;

/// Exit status when the terminal went away.
const CLOSED_EXIT: u8 = 3;
/// How often worker events and status are picked up while idle.
const TICK: Duration = Duration::from_millis(16);

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match run(&argv) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            // The terminal holding stderr may be the thing that failed.
            let _ = writeln!(std::io::stderr(), "llxprt-chat: {e}");
            let closed = matches!(e.downcast_ref(), Some(TerminalError::Closed));
            ExitCode::from(if closed { CLOSED_EXIT } else { 2 })
        }
    }
}

fn run(argv: &[String]) -> Result<u8, Failure> {
    app::initialize_language();
    let launch = parse_args(argv)?;
    let mut registry = chat_registry().map_err(|e| -> Failure { e.into() })?;
    if let Ok(layout) = std::env::var("LLXPRT_CHAT_LAYOUT") {
        registry.panels.configure(serde_json::from_str(&layout)?)?;
    }
    let mut state = build_app_state(&registry, launch.profile.clone());
    // Negotiate before entering raw mode: a bad worker must leave an
    // ordinary shell, and the UI must not pretend connectivity.
    let capabilities = bridge::capabilities(&launch.worker).map_err(|e| -> Failure { e.into() })?;
    state.chat.tools_supported = supported_tools(&capabilities);
    if launch.yolo
        && !state
            .chat
            .tools_supported
            .contains(&bridge::ToolsPolicy::Yolo)
    {
        return Err(
            "--yolo requires a worker that advertises tools_policies including yolo".into(),
        );
    }
    let monitor = Monitor::new(builtin(launch.worker.clone()))?;
    let workspace = Scope {
        cwd: launch.cwd.canonicalize()?,
        localoauth: launch.localoauth,
        ..Scope::default()
    };
    let hyperlinks = launch.hyperlinks;
    let open_projects = launch.project.is_some();
    let mut app = App::new(launch, registry, state, Probes::new(monitor, workspace));
    app.open_launch_session()?;
    if open_projects || std::env::var_os("LLXPRT_CHAT_LAYOUT").is_some() {
        let effects = app.reduce(Action::Projects);
        app.handle_effects(effects);
    }
    let mut term = RealTerminal::open(hyperlinks)?;
    app.open_status();
    let result = event_loop(&mut term, &mut app);
    app.shutdown();
    let closed = term.close();
    let code = result?;
    closed?;
    Ok(code)
}

fn event_loop(term: &mut RealTerminal, app: &mut App) -> Result<u8, Failure> {
    let mut frame_no = 0;
    loop {
        app.drain_bridge();
        app.refresh_status();
        for request in app.take_terminal_requests() {
            match request {
                TerminalRequest::Write(bytes) => term.send(&bytes)?,
                TerminalRequest::SafePaste => term.begin_safe_paste(),
                TerminalRequest::Suspend => term.suspend()?,
                TerminalRequest::Redraw => term.redraw(),
            }
        }
        term.set_mouse(app.state.chat.mouse_capture)?;
        app.state.chat.collecting = term.collecting();
        let (width, height) = term.size()?;
        frame_no += 1;
        let grid =
            llxprt_chat::screen::render(&mut app.state, &app.registry, width, height, frame_no);
        term.draw(&grid)?;
        match term.poll(TICK)? {
            Polled::Terminate(signal) => return Ok(u8::try_from(128 + signal).unwrap_or(u8::MAX)),
            Polled::Event(InputEvent::Key(key)) => {
                let at_composer =
                    app.state.chat.running.is_none() && app.state.chat.panel_stack.is_empty();
                let effects = handle_event(&mut app.state, &app.registry, InputEvent::Key(key));
                if key.is_ctrl('c') && at_composer {
                    if confirm_quit(app) {
                        return Ok(0);
                    }
                    continue;
                }
                app.state.chat.quit_pending = false;
                app.handle_effects(effects);
            }
            Polled::Event(event) => {
                app.state.chat.quit_pending = false;
                let effects = handle_event(&mut app.state, &app.registry, event);
                app.handle_effects(effects);
            }
            Polled::Idle => {}
        }
    }
}

fn supported_tools(capabilities: &serde_json::Value) -> Vec<bridge::ToolsPolicy> {
    use bridge::ToolsPolicy;
    let mut modes = vec![ToolsPolicy::None];
    if let Some(items) = capabilities
        .get("tools_policies")
        .and_then(serde_json::Value::as_array)
    {
        for (name, mode) in [("native", ToolsPolicy::Native), ("yolo", ToolsPolicy::Yolo)] {
            if items.iter().any(|value| value == name) {
                modes.push(mode);
            }
        }
    }
    modes
}

/// The first Ctrl+C with unsent work arms the quit; any other key disarms it.
fn confirm_quit(app: &mut App) -> bool {
    let unsent = !app.state.chat.editor.text.trim().is_empty()
        || !app.state.chat.queue.is_empty()
        || app.state.chat.chats.iter().any(|(id, c)| {
            Some(id) != app.state.chat.session_id.as_ref()
                && (!c.queue.is_empty() || !c.editor.text.is_empty())
        });
    if unsent && !app.state.chat.quit_pending {
        app.state.chat.quit_pending = true;
        app.reduce(Action::SetError(
            "unsent draft or queued items; press Ctrl+C again to quit".to_string(),
        ));
        return false;
    }
    true
}
