pub mod app_ops;
pub mod diff_modal;
pub mod events;
pub mod graphics;
pub mod left_panel;
pub mod render;
pub mod tabs;

use std::{fs, path::Path};

use ratatui::{buffer::Buffer, style::Color};

use crate::{
    auth::{self, Provider},
    editor::AutocompleteItem,
    markdown, mission,
    palette::PaletteItem,
    specialists::{self, Member},
};

pub fn map_tool_kind(kind: mission::ToolKind) -> markdown::ToolKind {
    match kind {
        mission::ToolKind::Read => markdown::ToolKind::Read,
        mission::ToolKind::Search => markdown::ToolKind::Grep,
        mission::ToolKind::Edit => markdown::ToolKind::Edit,
        mission::ToolKind::Write => markdown::ToolKind::Write,
        mission::ToolKind::Shell => markdown::ToolKind::Bash,
        mission::ToolKind::Mcp => markdown::ToolKind::Mcp,
        mission::ToolKind::Subagent => markdown::ToolKind::Delegate,
        mission::ToolKind::Web | mission::ToolKind::Todo | mission::ToolKind::Generic => {
            markdown::ToolKind::Other
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PaletteState<'a> {
    pub rail_open: bool,
    pub left_panel_open: bool,
    pub update_available: Option<&'a str>,
}

fn view_palette_items(left_panel_open: bool) -> Vec<PaletteItem> {
    let mut items = vec![PaletteItem {
        id: "view.left".into(),
        category: "View".into(),
        label: if left_panel_open {
            "Hide Left Panel".into()
        } else {
            "Show Left Panel".into()
        },
        detail: "Toggle tabs, usage rings, and workspace panel".into(),
        shortcut: "F8".into(),
        suggested: true,
    }];
    for (tab, shortcut) in [
        (tabs::ViewTab::Chat, "Alt+1"),
        (tabs::ViewTab::Inbox, "Alt+2"),
        (tabs::ViewTab::Ledger, "Alt+3"),
    ] {
        items.push(PaletteItem {
            id: format!("view.tab.{}", tab.label().to_ascii_lowercase()),
            category: "View".into(),
            label: format!("Switch to {}", tab.label()),
            detail: match tab {
                tabs::ViewTab::Chat => "Conversation with Commander and specialists",
                tabs::ViewTab::Inbox => "Approvals, failures, and finished work needing you",
                tabs::ViewTab::Ledger => "Tracked missions, spawns, goals, and reviews",
            }
            .into(),
            shortcut: shortcut.into(),
            suggested: false,
        });
    }
    items
}

pub fn build_palette_items(
    crew: &[Member],
    profiles: &[auth::Profile],
    state: PaletteState<'_>,
) -> Vec<PaletteItem> {
    let PaletteState {
        rail_open,
        left_panel_open,
        update_available,
    } = state;
    let mut items = vec![
        PaletteItem {
            id: "view.diff".into(),
            category: "Git".into(),
            label: "Open Unified Diff Viewer".into(),
            detail: "Inspect turn-scoped and working tree diff".into(),
            shortcut: "d".into(),
            suggested: true,
        },
        PaletteItem {
            id: "view.rail".into(),
            category: "View".into(),
            label: if rail_open {
                "Hide Right Rail".into()
            } else {
                "Show Right Rail".into()
            },
            detail: "Toggle Workers, Changes, and Connections rail".into(),
            shortcut: "Ctrl+B".into(),
            suggested: true,
        },
        PaletteItem {
            id: "settings.open".into(),
            category: "Accounts".into(),
            label: "Open Settings & Accounts".into(),
            detail: "Manage auto-adopted CLIs, isolated profiles, and ProdGate".into(),
            shortcut: "F3".into(),
            suggested: true,
        },
        PaletteItem {
            id: "transcript.copy".into(),
            category: "Transcript".into(),
            label: "Copy Latest Reply".into(),
            detail: "Copy via native clipboard + OSC 52".into(),
            shortcut: "Ctrl+Y".into(),
            suggested: true,
        },
        PaletteItem {
            id: "transcript.select_mode".into(),
            category: "Transcript".into(),
            label: "Toggle Keyboard Selection Mode".into(),
            detail: "Select, quote, or copy text across prose, code, and tables".into(),
            shortcut: "Ctrl+Shift+S".into(),
            suggested: false,
        },
        PaletteItem {
            id: "transcript.open_link".into(),
            category: "Transcript".into(),
            label: "Open Link in Transcript".into(),
            detail: "Open latest visible URL or workspace file link".into(),
            shortcut: "Ctrl+O".into(),
            suggested: false,
        },
        PaletteItem {
            id: "vault.open".into(),
            category: "Security".into(),
            label: "Open Credential Vault".into(),
            detail: "Inspect encrypted secret metadata or store credentials safely".into(),
            shortcut: "/vault".into(),
            suggested: true,
        },
        PaletteItem {
            id: "bot.scorecard".into(),
            category: "Workers".into(),
            label: "Show Bot Evolution Scorecard".into(),
            detail: "Inspect Wilson scorecards, probation, and forge status".into(),
            shortcut: "/bot scorecard".into(),
            suggested: false,
        },
        PaletteItem {
            id: "inbox.search".into(),
            category: "View".into(),
            label: "Search Decision Inbox".into(),
            detail: "Switch to Inbox and focus live decision search".into(),
            shortcut: "/".into(),
            suggested: false,
        },
        PaletteItem {
            id: "update.trigger".into(),
            category: "System".into(),
            label: match update_available {
                Some(ver) => format!("Install Update v{ver}"),
                None => "Check for Updates".into(),
            },
            detail: "Check latest GitHub release or self-update in place".into(),
            shortcut: "F6".into(),
            suggested: update_available.is_some(),
        },
        PaletteItem {
            id: "profile.cycle".into(),
            category: "Models".into(),
            label: "Cycle Commander Profile".into(),
            detail: "Switch between Auto routing and signed-in profiles".into(),
            shortcut: "F2".into(),
            suggested: false,
        },
        PaletteItem {
            id: "mode.cycle".into(),
            category: "Permissions".into(),
            label: "Cycle Commander Permission Mode".into(),
            detail: "WorkspaceAuto / AutoAcceptEdits / Supervised / ReadOnly".into(),
            shortcut: "/mode".into(),
            suggested: false,
        },
        PaletteItem {
            id: "prodgate.toggle".into(),
            category: "Permissions".into(),
            label: "Toggle ProdGate Floor".into(),
            detail: "Gate destructive prod/infra/force-push commands".into(),
            shortcut: "".into(),
            suggested: false,
        },
        PaletteItem {
            id: "transcript.toggle_expand".into(),
            category: "Transcript".into(),
            label: "Toggle Expand Thinking / Tool Card".into(),
            detail: "Expand or collapse the latest reasoning or tool card".into(),
            shortcut: "Ctrl+E".into(),
            suggested: false,
        },
        PaletteItem {
            id: "transcript.clear".into(),
            category: "Transcript".into(),
            label: "Clear Transcript View".into(),
            detail: "Reset visible conversation buffer".into(),
            shortcut: "Ctrl+L".into(),
            suggested: false,
        },
        PaletteItem {
            id: "editor.external".into(),
            category: "Composer".into(),
            label: "Edit Prompt in $EDITOR".into(),
            detail: format!(
                "Open current draft in external editor · {}",
                crate::editor::OPEN_FILE_HINT
            ),
            shortcut: crate::editor::EXTERNAL_EDITOR_KEYS.into(),
            suggested: false,
        },
        PaletteItem {
            id: "git.pr".into(),
            category: "Git".into(),
            label: "Commit / Push / Open PR".into(),
            detail: "Publish selected specialist branch".into(),
            shortcut: "p".into(),
            suggested: false,
        },
        PaletteItem {
            id: "connect.open".into(),
            category: "Accounts".into(),
            label: "Add Isolated / Enterprise Account".into(),
            detail: "Connect additional Claude, Codex, or Gemini account".into(),
            shortcut: "/connect".into(),
            suggested: false,
        },
        PaletteItem {
            id: "help.show".into(),
            category: "Help".into(),
            label: "Show Slash Command Reference".into(),
            detail: "Insert /help reference into transcript".into(),
            shortcut: "/help".into(),
            suggested: false,
        },
        PaletteItem {
            id: "app.quit".into(),
            category: "System".into(),
            label: "Quit Agent Command".into(),
            detail: "Cleanly interrupt active workers and exit".into(),
            shortcut: "Ctrl+Q".into(),
            suggested: false,
        },
    ];

    items.splice(2..2, view_palette_items(left_panel_open));

    for profile in profiles {
        items.push(PaletteItem {
            id: format!("entry:{profile}"),
            category: "Models".into(),
            label: format!("Use {profile}"),
            detail: if profile.is_system_default() {
                "Auto-adopted machine login".into()
            } else {
                "Isolated profile".into()
            },
            shortcut: "".into(),
            suggested: false,
        });
    }

    for (idx, member) in crew.iter().enumerate() {
        items.push(PaletteItem {
            id: format!("member:{idx}"),
            category: "Workers".into(),
            label: format!("Focus {}", member.name),
            detail: format!("{} · {}", member.role, member.status.caption()),
            shortcut: "".into(),
            suggested: false,
        });
    }

    items
}

pub fn build_slash_candidates() -> Vec<AutocompleteItem> {
    specialists::help_entries()
        .iter()
        .map(|entry| {
            let cmd = entry
                .usage
                .split_whitespace()
                .next()
                .unwrap_or(entry.usage)
                .to_owned();
            AutocompleteItem {
                value: cmd,
                label: entry.usage.to_owned(),
                detail: entry.summary.to_owned(),
                kind: "cmd",
            }
        })
        .collect()
}

pub fn build_mention_candidates(workspace: &Path, crew: &[Member]) -> Vec<AutocompleteItem> {
    let mut items = vec![
        AutocompleteItem {
            value: "claude".into(),
            label: "@claude".into(),
            detail: "Route turn to Claude Code".into(),
            kind: "model",
        },
        AutocompleteItem {
            value: "codex".into(),
            label: "@codex".into(),
            detail: "Route turn to Codex CLI".into(),
            kind: "model",
        },
        AutocompleteItem {
            value: "gemini".into(),
            label: "@gemini".into(),
            detail: "Route turn to Gemini (agy)".into(),
            kind: "model",
        },
        AutocompleteItem {
            value: "opus".into(),
            label: "@opus".into(),
            detail: "Target Claude Opus tier".into(),
            kind: "model",
        },
    ];

    for member in crew.iter().skip(1) {
        items.push(AutocompleteItem {
            value: member.name.clone(),
            label: format!("@{}", member.name),
            detail: format!("Specialist ({})", member.role),
            kind: "worker",
        });
    }

    for path in workspace_mention_paths(workspace) {
        items.push(AutocompleteItem {
            label: format!("@{path}"),
            value: path,
            detail: "Workspace file".into(),
            kind: "file",
        });
    }

    items
}

const MENTION_FILE_LIMIT: usize = 500;
const MENTION_DIR_LIMIT: usize = 400;
const MENTION_SKIPPED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

#[derive(Default)]
struct RootIgnore {
    names: Vec<String>,
    suffixes: Vec<String>,
}

impl RootIgnore {
    fn load(workspace: &Path) -> Self {
        let mut ignore = Self::default();
        let Ok(text) = fs::read_to_string(workspace.join(".gitignore")) else {
            return ignore;
        };
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let pattern = line.trim_start_matches('/').trim_end_matches('/');
            if let Some(suffix) = pattern.strip_prefix('*') {
                if !suffix.is_empty() && !suffix.contains(['*', '?', '[', '/']) {
                    ignore.suffixes.push(suffix.to_owned());
                }
            } else if !pattern.is_empty() && !pattern.contains(['*', '?', '[', '/']) {
                ignore.names.push(pattern.to_owned());
            }
        }
        ignore
    }

    fn skips(&self, name: &str) -> bool {
        name.starts_with('.')
            || MENTION_SKIPPED_DIRS.contains(&name)
            || self.names.iter().any(|ignored| ignored == name)
            || self
                .suffixes
                .iter()
                .any(|suffix| name.ends_with(suffix.as_str()))
    }
}

pub fn workspace_mention_paths(workspace: &Path) -> Vec<String> {
    let ignore = RootIgnore::load(workspace);
    let mut files = Vec::new();
    let mut pending = std::collections::VecDeque::from([workspace.to_path_buf()]);
    let mut visited_dirs = 0usize;
    while let Some(dir) = pending.pop_front() {
        if visited_dirs >= MENTION_DIR_LIMIT || files.len() >= MENTION_FILE_LIMIT {
            break;
        }
        visited_dirs += 1;
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<fs::DirEntry> = entries.flatten().collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if ignore.skips(&name) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                pending.push_back(entry.path());
            } else if file_type.is_file() && files.len() < MENTION_FILE_LIMIT {
                if let Ok(relative) = entry.path().strip_prefix(workspace) {
                    files.push(slash_path(relative));
                }
            }
        }
    }
    files
}

fn slash_path(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn provider_short_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
        Provider::Gemini => "Gemini",
    }
}

pub fn render_compact_svg(buffer: &Buffer, bg_hex: &str) -> String {
    let w = buffer.area.width;
    let h = buffer.area.height;
    let px_w = u32::from(w) * 9;
    let px_h = u32::from(h) * 18;
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {px_w} {px_h}\"><rect width=\"100%\" height=\"100%\" fill=\"{bg_hex}\"/>"
    );
    let css_color = |c: Color, fallback: &str| match c {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        _ => fallback.to_owned(),
    };

    for y in 0..h {
        let mut x = 0u16;
        while x < w {
            let bg = css_color(buffer[(x, y)].bg, bg_hex);
            let start_x = x;
            while x < w && css_color(buffer[(x, y)].bg, bg_hex) == bg {
                x += 1;
            }
            if bg != bg_hex {
                svg.push_str(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"18\" fill=\"{bg}\"/>",
                    u32::from(start_x) * 9,
                    u32::from(y) * 18,
                    u32::from(x - start_x) * 9,
                ));
            }
        }
    }

    for y in 0..h {
        let mut x = 0u16;
        while x < w {
            let cell = &buffer[(x, y)];
            if cell.symbol().trim().is_empty() {
                x += 1;
                continue;
            }
            let fg = css_color(cell.fg, "#e6e8ec");
            let bold = cell.modifier.contains(ratatui::style::Modifier::BOLD);
            let start_x = x;
            let mut run = String::new();
            while x < w {
                let c = &buffer[(x, y)];
                let c_fg = css_color(c.fg, "#e6e8ec");
                let c_bold = c.modifier.contains(ratatui::style::Modifier::BOLD);
                if c_fg != fg || c_bold != bold {
                    break;
                }
                let sym = c.symbol();
                if sym.is_empty() {
                    x += 1;
                    continue;
                }
                run.push_str(sym);
                x += 1;
            }
            let trimmed_end = run.trim_end();
            if !trimmed_end.is_empty() {
                let escaped = trimmed_end
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                let weight = if bold { "bold" } else { "normal" };
                svg.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" font-family=\"monospace\" font-weight=\"{weight}\" font-size=\"14\" xml:space=\"preserve\" fill=\"{fg}\">{escaped}</text>",
                    u32::from(start_x) * 9,
                    u32::from(y) * 18 + 14,
                ));
            }
        }
    }
    svg.push_str("</svg>");
    svg
}
