use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

use error_stack::{report, ResultExt};
use serde_derive::{Deserialize, Serialize};

use crate::{
    configs::{PaneSpec, PaneSplit, SessionSpec, WindowSpec},
    error::{Result, TmsError},
    tmux::Tmux,
};

const FIELD_SEP: &str = "\x1f";

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionState {
    pub sessions: Vec<SessionSpec>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SaveSummary {
    pub path: PathBuf,
    pub session_count: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RestoreSummary {
    pub created: Vec<String>,
    pub skipped: Vec<String>,
}

pub fn save_current_sessions(tmux: &Tmux) -> Result<SaveSummary> {
    let state = SessionState {
        sessions: capture_sessions(tmux)?,
    };
    let path = state_file_path()?;
    save_state(&state, &path)?;

    Ok(SaveSummary {
        path,
        session_count: state.sessions.len(),
    })
}

pub fn restore_saved_sessions(tmux: &Tmux) -> Result<RestoreSummary> {
    let path = state_file_path()?;
    let state = load_state(&path)?;
    restore_session_specs(&state.sessions, tmux, true)
}

pub fn restore_session_specs(
    sessions: &[SessionSpec],
    tmux: &Tmux,
    switch_to_first_created: bool,
) -> Result<RestoreSummary> {
    let mut summary = RestoreSummary::default();

    for session in sessions {
        let session_name = required_session_name(session)?;

        if tmux.session_exists(session_name) {
            summary.skipped.push(session_name.to_string());
            continue;
        }

        create_session(session, tmux)?;
        summary.created.push(session_name.to_string());
    }

    if switch_to_first_created {
        if let Some(session_name) = summary.created.first() {
            tmux.switch_to_session(session_name);
        }
    }

    Ok(summary)
}

pub fn state_file_path() -> Result<PathBuf> {
    match env::var("TMS_STATE_FILE") {
        Ok(path) => return Ok(PathBuf::from(path)),
        Err(env::VarError::NotUnicode(_)) => {
            return Err(report!(TmsError::ConfigError))
                .attach_printable("Invalid non-unicode value for TMS_STATE_FILE env variable");
        }
        Err(env::VarError::NotPresent) => {}
    }

    if let Some(state_dir) = dirs::state_dir() {
        return Ok(state_dir.join("tms/sessions.toml"));
    }

    dirs::home_dir()
        .map(|home| home.join(".local/state/tms/sessions.toml"))
        .ok_or(TmsError::ConfigError)
        .attach_printable("Could not determine a state directory")
}

fn save_state(state: &SessionState, path: &Path) -> Result<()> {
    let toml = toml::to_string_pretty(state).change_context(TmsError::ConfigError)?;
    let parent = path
        .parent()
        .ok_or(TmsError::IoError)
        .attach_printable("Unable to determine parent directory for tms state file")?;

    fs::create_dir_all(parent).change_context(TmsError::IoError)?;
    let mut file = fs::File::create(path).change_context(TmsError::IoError)?;
    file.write_all(toml.as_bytes())
        .change_context(TmsError::IoError)
}

fn load_state(path: &Path) -> Result<SessionState> {
    let contents = fs::read_to_string(path)
        .change_context(TmsError::IoError)
        .attach_printable(format!("Could not read tms state file {}", path.display()))?;

    toml::from_str(&contents)
        .change_context(TmsError::ConfigError)
        .attach_printable(format!("Could not parse tms state file {}", path.display()))
}

fn capture_sessions(tmux: &Tmux) -> Result<Vec<SessionSpec>> {
    let sessions = tmux.try_list_sessions(&format!(
        "#{{session_id}}{FIELD_SEP}#{{session_name}}{FIELD_SEP}#{{session_path}}"
    ))?;

    sessions
        .lines()
        .map(|line| {
            let fields = split_fields(line, 3)?;
            let session_id = fields[0];
            let name = fields[1].to_string();
            let session_path = empty_to_none(fields[2]);
            let windows = capture_windows(tmux, session_id)?;

            Ok(SessionSpec {
                name: Some(name),
                path: session_path,
                windows: Some(windows),
            })
        })
        .collect()
}

fn capture_windows(tmux: &Tmux, session_target: &str) -> Result<Vec<WindowSpec>> {
    let windows = tmux.try_list_windows(
        &format!(
            "#{{window_id}}{FIELD_SEP}#{{window_index}}{FIELD_SEP}#{{window_name}}{FIELD_SEP}#{{window_layout}}"
        ),
        Some(session_target),
    )?;

    let mut windows = windows
        .lines()
        .map(|line| {
            let fields = split_fields(line, 4)?;
            let index = fields[1]
                .parse::<usize>()
                .map_err(|_| TmsError::TmuxError)
                .attach_printable("Could not parse tmux window index")?;
            let panes = capture_panes(tmux, fields[0])?;
            let path = panes.first().and_then(|pane| pane.path.clone());

            Ok((
                index,
                WindowSpec {
                    name: Some(fields[2].to_string()),
                    path,
                    panes: Some(panes),
                    command: None,
                    tmux_layout: empty_to_none(fields[3]),
                },
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    windows.sort_by_key(|(index, _)| *index);
    Ok(windows.into_iter().map(|(_, window)| window).collect())
}

fn capture_panes(tmux: &Tmux, window_target: &str) -> Result<Vec<PaneSpec>> {
    let panes = tmux.try_list_panes(
        &format!("#{{pane_index}}{FIELD_SEP}#{{pane_current_path}}"),
        Some(window_target),
    )?;

    let mut panes = panes
        .lines()
        .map(|line| {
            let fields = split_fields(line, 2)?;
            let index = fields[0]
                .parse::<usize>()
                .map_err(|_| TmsError::TmuxError)
                .attach_printable("Could not parse tmux pane index")?;

            Ok((
                index,
                PaneSpec {
                    path: empty_to_none(fields[1]),
                    command: None,
                    split: None,
                    size: None,
                },
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    panes.sort_by_key(|(index, _)| *index);
    Ok(panes.into_iter().map(|(_, pane)| pane).collect())
}

fn create_session(session: &SessionSpec, tmux: &Tmux) -> Result<()> {
    let session_name = required_session_name(session)?;
    let windows = session.windows.as_deref().unwrap_or_default();

    if let Some((first_window, remaining_windows)) = windows.split_first() {
        let first_window_path = initial_window_path(session, first_window);
        let expanded_path = expand_path(first_window_path)?;
        let window_id = tmux.new_session_window_id(
            session_name,
            expanded_path.as_deref(),
            first_window.name.as_deref(),
        );

        create_window_panes(first_window, &window_id, tmux)?;

        for window in remaining_windows {
            let window_path = initial_window_path(session, window);
            let expanded_path = expand_path(window_path)?;
            let window_id = tmux.new_window_id(
                window.name.as_deref(),
                expanded_path.as_deref(),
                Some(session_name),
            );

            create_window_panes(window, &window_id, tmux)?;
        }
    } else {
        let expanded_path = expand_path(session.path.as_deref())?;
        tmux.new_session_window_id(session_name, expanded_path.as_deref(), None);
    }

    Ok(())
}

fn create_window_panes(window: &WindowSpec, window_target: &str, tmux: &Tmux) -> Result<()> {
    let panes = effective_panes(window);
    if panes.is_empty() {
        return Ok(());
    }

    let mut pane_ids = vec![tmux.display_message_target("#{pane_id}", window_target)];

    for pane in panes.iter().skip(1) {
        let expanded_path = expand_path(pane.path.as_deref().or(window.path.as_deref()))?;
        let horizontal = !matches!(pane.split, Some(PaneSplit::Vertical));
        let target = pane_ids.last().map(String::as_str).unwrap_or(window_target);
        let pane_id = tmux.split_window(target, horizontal, pane.size, expanded_path.as_deref());
        pane_ids.push(pane_id);
    }

    if let Some(layout) = &window.tmux_layout {
        tmux.select_layout(window_target, layout);
    }

    for (pane, pane_id) in panes.iter().zip(pane_ids.iter()) {
        if let Some(command) = &pane.command {
            tmux.send_keys(command, Some(pane_id));
        }
    }

    if let Some(first_pane) = pane_ids.first() {
        tmux.select_pane(first_pane);
    }

    Ok(())
}

fn effective_panes(window: &WindowSpec) -> Vec<PaneSpec> {
    let mut panes = window.panes.clone().unwrap_or_default();

    if panes.is_empty() {
        panes.push(PaneSpec {
            path: window.path.clone(),
            command: window.command.clone(),
            split: None,
            size: None,
        });
    } else {
        if panes[0].path.is_none() {
            panes[0].path = window.path.clone();
        }
        if panes[0].command.is_none() {
            panes[0].command = window.command.clone();
        }
    }

    panes
}

fn initial_window_path<'a>(session: &'a SessionSpec, window: &'a WindowSpec) -> Option<&'a str> {
    window
        .panes
        .as_deref()
        .and_then(|panes| panes.first())
        .and_then(|pane| pane.path.as_deref())
        .or(window.path.as_deref())
        .or(session.path.as_deref())
}

fn required_session_name(session: &SessionSpec) -> Result<&str> {
    session
        .name
        .as_deref()
        .filter(|name| !name.is_empty())
        .ok_or(TmsError::ConfigError)
        .attach_printable("Session specs must include a non-empty name")
}

fn expand_path(path: Option<&str>) -> Result<Option<String>> {
    path.map(|path| {
        shellexpand::full(path)
            .map(|expanded| expanded.to_string())
            .change_context(TmsError::IoError)
    })
    .transpose()
}

fn split_fields(line: &str, expected_fields: usize) -> Result<Vec<&str>> {
    let fields = line.split(FIELD_SEP).collect::<Vec<_>>();
    (fields.len() >= expected_fields)
        .then_some(fields)
        .ok_or(TmsError::TmuxError)
        .attach_printable("Unexpected tmux output format")
}

fn empty_to_none(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_command_becomes_first_pane_command() {
        let window = WindowSpec {
            name: Some("editor".into()),
            path: Some("~/project".into()),
            panes: None,
            command: Some("nvim".into()),
            tmux_layout: None,
        };

        let panes = effective_panes(&window);

        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].path.as_deref(), Some("~/project"));
        assert_eq!(panes[0].command.as_deref(), Some("nvim"));
    }

    #[test]
    fn pane_overrides_window_defaults() {
        let window = WindowSpec {
            name: Some("server".into()),
            path: Some("~/project".into()),
            panes: Some(vec![
                PaneSpec {
                    path: None,
                    command: None,
                    split: None,
                    size: None,
                },
                PaneSpec {
                    path: Some("~/other".into()),
                    command: Some("cargo test".into()),
                    split: Some(PaneSplit::Vertical),
                    size: Some(40),
                },
            ]),
            command: Some("cargo run".into()),
            tmux_layout: None,
        };

        let panes = effective_panes(&window);

        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].path.as_deref(), Some("~/project"));
        assert_eq!(panes[0].command.as_deref(), Some("cargo run"));
        assert_eq!(panes[1].path.as_deref(), Some("~/other"));
        assert_eq!(panes[1].command.as_deref(), Some("cargo test"));
    }

    #[test]
    fn session_state_round_trips() {
        let state = SessionState {
            sessions: vec![SessionSpec {
                name: Some("work".into()),
                path: Some("~/work".into()),
                windows: Some(vec![WindowSpec {
                    name: Some("code".into()),
                    path: Some("~/work".into()),
                    panes: Some(vec![PaneSpec {
                        path: Some("~/work".into()),
                        command: Some("nvim".into()),
                        split: None,
                        size: None,
                    }]),
                    command: None,
                    tmux_layout: Some("layout".into()),
                }]),
            }],
        };

        let toml = toml::to_string_pretty(&state).unwrap();
        let actual: SessionState = toml::from_str(&toml).unwrap();

        assert_eq!(actual, state);
    }
}
