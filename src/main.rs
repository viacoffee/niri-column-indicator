use std::{
    collections::HashMap,
    io::{self, Write},
    thread,
    time::Duration,
};

use clap::{Parser, ValueEnum};
use niri_ipc::{socket::Socket, Event, Request, Response, Window as IpcWindow};

#[derive(Clone, Copy, ValueEnum)]
enum Layout {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    Json,
    Plain,
}

#[derive(Parser)]
struct Config {
    #[arg(long, value_enum, default_value_t = Layout::Horizontal)]
    layout: Layout,

    #[arg(long, default_value = "○")]
    inactive: String,

    #[arg(long, default_value = "●")]
    active: String,

    #[arg(long)]
    separator: Option<String>,

    #[arg(long)]
    hide_single: bool,

    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    output: OutputFormat,
}

impl Config {
    fn separator(&self) -> &str {
        self.separator.as_deref().unwrap_or(match self.layout {
            Layout::Horizontal => " ",
            Layout::Vertical => "\n",
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Window {
    workspace: Option<u64>,
    floating: bool,
    position: Option<(usize, usize)>,
}

impl From<&IpcWindow> for Window {
    fn from(window: &IpcWindow) -> Self {
        Self {
            workspace: window.workspace_id,
            floating: window.is_floating,
            position: window.layout.pos_in_scrolling_layout,
        }
    }
}

#[derive(Default)]
struct State {
    windows: HashMap<u64, Window>,
    focused_window: Option<u64>,
    focused_workspace: Option<u64>,
    have_windows: bool,
}

impl State {
    /// Applies `event` and returns `false` only if no stored field changed.
    /// The main loop skips rendering after `false`, so a missed change is never printed.
    /// A window snapshot always returns `true`.
    fn apply(&mut self, event: Event) -> bool {
        match event {
            Event::WindowsChanged { windows } => {
                self.windows.clear();
                self.focused_window = None;
                self.have_windows = true;
                for window in &windows {
                    self.upsert_window(window);
                }
                true
            }
            Event::WindowOpenedOrChanged { window } => self.upsert_window(&window),
            Event::WindowClosed { id } => {
                let removed = self.windows.remove(&id).is_some();
                let focused = self.focused_window.filter(|&focused| focused != id);
                set(&mut self.focused_window, focused) || removed
            }
            Event::WindowFocusChanged { id } => set(&mut self.focused_window, id),
            Event::WindowLayoutsChanged { changes } => {
                let mut changed = false;
                for (id, layout) in changes {
                    if let Some(window) = self.windows.get_mut(&id) {
                        changed |= set(&mut window.position, layout.pos_in_scrolling_layout);
                    }
                }
                changed
            }
            Event::WorkspacesChanged { workspaces } => {
                let focused = workspaces
                    .iter()
                    .find(|workspace| workspace.is_focused)
                    .map(|workspace| workspace.id);
                set(&mut self.focused_workspace, focused)
            }
            Event::WorkspaceActivated { id, focused: true } => {
                set(&mut self.focused_workspace, Some(id))
            }
            _ => false,
        }
    }

    fn upsert_window(&mut self, window: &IpcWindow) -> bool {
        let focused = if window.is_focused {
            Some(window.id)
        } else {
            self.focused_window.filter(|&id| id != window.id)
        };
        let current = Window::from(window);
        let window_changed = self.windows.insert(window.id, current) != Some(current);
        set(&mut self.focused_window, focused) || window_changed
    }

    /// The window's column, if it is tiled on the focused workspace.
    fn visible_column(&self, window: &Window) -> Option<usize> {
        let (column, _) = window.position?;
        let on_focused_workspace = self
            .focused_workspace
            .is_some_and(|id| window.workspace == Some(id));
        (on_focused_workspace && !window.floating).then_some(column)
    }
}

fn set<T: PartialEq>(slot: &mut T, value: T) -> bool {
    let changed = *slot != value;
    *slot = value;
    changed
}

fn render(config: &Config, state: &State) -> String {
    let mut columns = Vec::with_capacity(state.windows.len());
    columns.extend(
        state
            .windows
            .values()
            .filter_map(|window| state.visible_column(window)),
    );
    columns.sort_unstable();
    columns.dedup();
    if config.hide_single && columns.len() <= 1 {
        return String::new();
    }

    let active = state
        .focused_window
        .and_then(|id| state.windows.get(&id))
        .and_then(|window| state.visible_column(window));
    let separator = config.separator();
    let indicator_len = config.active.len().max(config.inactive.len());
    let mut text = String::with_capacity(columns.len() * (indicator_len + separator.len()));
    for (index, &column) in columns.iter().enumerate() {
        if index > 0 {
            text.push_str(separator);
        }
        text.push_str(if Some(column) == active {
            &config.active
        } else {
            &config.inactive
        });
    }
    text
}

fn write(config: &Config, text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    match config.output {
        OutputFormat::Json => writeln!(
            stdout,
            "{{\"text\":{}}}",
            serde_json::to_string(text).map_err(io::Error::other)?
        )?,
        OutputFormat::Plain => writeln!(stdout, "{text}")?,
    }
    stdout.flush()
}

const RECONNECT_DELAY: Duration = Duration::from_secs(1);

fn connect_event_stream() -> Option<Socket> {
    let mut socket = Socket::connect().ok()?;
    matches!(
        socket.send(Request::EventStream).ok()?,
        Ok(Response::Handled)
    )
    .then_some(socket)
}

fn main() {
    let config = Config::parse();
    let mut shown = None;

    loop {
        if let Some(socket) = connect_event_stream() {
            let mut state = State::default();
            let mut read_event = socket.read_events();
            while let Ok(event) = read_event() {
                if !state.apply(event) || !state.have_windows {
                    continue;
                }
                let text = render(&config, &state);
                if shown.as_ref() != Some(&text) {
                    if write(&config, &text).is_err() {
                        return;
                    }
                    shown = Some(text);
                }
            }
        }
        thread::sleep(RECONNECT_DELAY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            layout: Layout::Horizontal,
            inactive: "o".into(),
            active: "x".into(),
            separator: None,
            hide_single: false,
            output: OutputFormat::Json,
        }
    }

    fn window(id: u64, workspace: u64, column: usize, focused: bool) -> IpcWindow {
        IpcWindow {
            id,
            title: None,
            app_id: None,
            pid: None,
            workspace_id: Some(workspace),
            is_focused: focused,
            is_floating: false,
            is_urgent: false,
            layout: niri_ipc::WindowLayout {
                pos_in_scrolling_layout: Some((column, 1)),
                tile_size: (0.0, 0.0),
                window_size: (0, 0),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    fn state(windows: Vec<IpcWindow>) -> State {
        let mut state = State::default();
        state.apply(Event::WorkspaceActivated {
            id: 1,
            focused: true,
        });
        state.apply(Event::WindowsChanged { windows });
        state
    }

    #[test]
    fn renders_one_sorted_indicator_per_column() {
        let state = state(vec![
            window(1, 1, 3, false),
            window(2, 1, 1, false),
            window(3, 1, 3, true),
            window(4, 2, 2, false),
        ]);
        assert_eq!(render(&config(), &state), "o x");
    }

    #[test]
    fn ignores_floating_and_unpositioned_windows() {
        let mut floating = window(2, 1, 2, false);
        floating.is_floating = true;
        let mut unpositioned = window(3, 1, 3, false);
        unpositioned.layout.pos_in_scrolling_layout = None;
        let state = state(vec![window(1, 1, 1, true), floating, unpositioned]);
        assert_eq!(render(&config(), &state), "x");
    }

    #[test]
    fn uses_a_custom_separator() {
        let config = Config {
            separator: Some(" | ".into()),
            ..config()
        };
        let state = state(vec![window(1, 1, 1, true), window(2, 1, 2, false)]);
        assert_eq!(render(&config, &state), "x | o");
    }

    #[test]
    fn uses_a_newline_separator_for_vertical_layout() {
        let config = Config {
            layout: Layout::Vertical,
            ..config()
        };
        let state = state(vec![window(1, 1, 1, true), window(2, 1, 2, false)]);
        assert_eq!(render(&config, &state), "x\no");
    }

    #[test]
    fn hides_only_a_single_column_when_configured() {
        let config = Config {
            hide_single: true,
            ..config()
        };
        let one = state(vec![window(1, 1, 1, true)]);
        assert_eq!(render(&config, &one), "");
        let two = state(vec![window(1, 1, 1, true), window(2, 1, 2, false)]);
        assert_eq!(render(&config, &two), "x o");
    }

    #[test]
    fn reports_whether_an_event_changed_the_state() {
        let mut state = state(vec![window(1, 1, 1, true)]);
        let mut retitled = window(1, 1, 1, true);
        retitled.title = Some("new title".into());
        assert!(!state.apply(Event::WindowOpenedOrChanged { window: retitled }));
        assert!(state.apply(Event::WindowOpenedOrChanged {
            window: window(1, 1, 2, true),
        }));
        assert!(!state.apply(Event::WindowFocusChanged { id: Some(1) }));
        assert!(state.apply(Event::WindowFocusChanged { id: None }));

        let layout = |column| window(1, 1, column, false).layout;
        assert!(!state.apply(Event::WindowLayoutsChanged {
            changes: vec![(1, layout(2)), (9, layout(1))],
        }));
        assert!(state.apply(Event::WindowLayoutsChanged {
            changes: vec![(1, layout(3))],
        }));

        let workspaces = |focused| {
            [1, 2]
                .map(|id| niri_ipc::Workspace {
                    id,
                    idx: id as u8,
                    name: None,
                    output: None,
                    is_urgent: false,
                    is_active: id == focused,
                    is_focused: id == focused,
                    active_window_id: None,
                })
                .to_vec()
        };
        assert!(!state.apply(Event::WorkspacesChanged {
            workspaces: workspaces(1),
        }));
        assert!(state.apply(Event::WorkspacesChanged {
            workspaces: workspaces(2),
        }));

        assert!(!state.apply(Event::WindowClosed { id: 9 }));
        assert!(state.apply(Event::WindowClosed { id: 1 }));
    }

    #[test]
    fn window_update_clears_focus_when_the_focused_window_loses_focus() {
        let mut state = state(vec![window(1, 1, 1, true)]);
        assert_eq!(render(&config(), &state), "x");

        assert!(state.apply(Event::WindowOpenedOrChanged {
            window: window(1, 1, 1, false),
        }));
        assert_eq!(render(&config(), &state), "o");
    }

    #[test]
    fn unfocused_window_update_preserves_another_windows_focus() {
        let mut state = state(vec![window(1, 1, 1, true), window(2, 1, 2, false)]);

        assert!(!state.apply(Event::WindowOpenedOrChanged {
            window: window(2, 1, 2, false),
        }));
        assert_eq!(render(&config(), &state), "x o");

        assert!(state.apply(Event::WindowOpenedOrChanged {
            window: window(2, 1, 2, true),
        }));
        assert_eq!(render(&config(), &state), "o x");
    }
}
