use std::{
    io,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, mpsc, Arc},
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use zeroize::Zeroizing;

use crate::{
    auth::Provider,
    branches, bridge, clipboard,
    editor::{EditorAction, TriggerKind},
    markdown::{
        DelegationStatus, DocPos, LiveActivity, NoticeLevel, ScrollState, SelectionButton,
        ToolKind, Transcript, TranscriptEntry, TranscriptHitAction,
    },
    mission::{HealthCode, NormalizedEvent, PatchKind},
    palette::PaletteAction,
    panel, specialists,
    tui::{
        diff_modal::DiffModalAction,
        events::{self, AppEvent, ChangedFile},
        render::{FocusBannerHit, RailHit, WelcomeHit},
        tabs::{VaultModalMode, ViewTab},
    },
    update::UpdateState,
    usage, vault, App, RunPhase,
};

const ARM_WINDOW: Duration = Duration::from_secs(2);
pub(crate) const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(10 * 60);
const MAX_SHELL_CONTEXT_SNIPPETS: usize = 4;
const MAX_SHELL_SNIPPET_CHARS: usize = 2000;
const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(crate) fn is_session_not_found_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("no conversation found")
        || lower.contains("session not found")
        || lower.contains("no such session")
        || lower.contains("thread not found")
        || lower.contains("no such thread")
        || lower.contains("conversation not found")
        || (lower.contains("session")
            && (lower.contains("not found")
                || lower.contains("invalid session")
                || lower.contains("does not exist")))
        || (lower.contains("thread") && lower.contains("not found"))
        || (lower.contains("conversation") && lower.contains("not found"))
}

pub(crate) fn format_routing_notice(reason: &str) -> String {
    let trimmed = reason.trim();
    if !(trimmed.starts_with("Override →")
        || trimmed.starts_with("Auto →")
        || trimmed.starts_with("Override "))
    {
        return trimmed.to_owned();
    }
    let unscored = trimmed.contains(" · unscored");
    let mut parts: Vec<String> = trimmed
        .split(" · ")
        .filter(|seg| !matches!(*seg, "unscored" | "speed n/a" | "headroom unknown"))
        .map(str::to_owned)
        .collect();
    for part in &mut parts {
        if unscored || part.contains("→ ") {
            if let Some(stripped) = part.strip_suffix(" provider default") {
                *part = stripped.to_owned();
            }
        }
    }
    parts.join(" · ")
}

fn format_elapsed_tenths(elapsed_ms: u64) -> String {
    format!("{:.1}s", elapsed_ms as f64 / 1000.0)
}

fn clean_tool_summary(tool_name: &str, summary: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(tool_name) {
        return String::new();
    }
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        if prefix.trim().eq_ignore_ascii_case(tool_name) {
            return rest.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn legacy_line_needs_blank_separator(prev_line: &str, next_line: &str) -> bool {
    let prev_table = prev_line.starts_with('|');
    let next_table = next_line.starts_with('|');
    let next_heading = next_line.starts_with('#');
    let next_fence = next_line.starts_with("```");
    (prev_table != next_table) || next_heading || next_fence
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.right()
        && row >= rect.y
        && row < rect.bottom()
}

fn current_turn_start(entries: &[TranscriptEntry]) -> usize {
    entries
        .iter()
        .rposition(|entry| matches!(entry, TranscriptEntry::UserMessage { .. }))
        .map_or(0, |idx| idx + 1)
}

fn provider_stderr_prefix(name: &str) -> String {
    format!("stderr-{name}-turn-")
}

fn is_open_provider_stderr_id(id: &str, prefix: &str) -> bool {
    id.starts_with(prefix) && !id.ends_with("-done")
}

fn parse_stderr_turn_number(id: &str, prefix: &str) -> Option<usize> {
    let rest = id.strip_prefix(prefix)?;
    let number = rest.strip_suffix("-done").unwrap_or(rest);
    number.parse().ok()
}

fn next_provider_stderr_call_id(entries: &[TranscriptEntry], name: &str) -> String {
    let prefix = provider_stderr_prefix(name);
    let max_existing = entries
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::ToolCallCard { call_id, .. } => {
                parse_stderr_turn_number(call_id, &prefix)
            }
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let user_turns = entries
        .iter()
        .filter(|entry| matches!(entry, TranscriptEntry::UserMessage { .. }))
        .count();
    let next_turn = (max_existing + 1).max(user_turns.max(1));
    format!("{prefix}{next_turn}")
}

fn pop_trailing_turn_error_notice(entries: &mut Vec<TranscriptEntry>) {
    let turn_start = current_turn_start(entries);
    if entries.len() > turn_start
        && matches!(
            entries.last(),
            Some(TranscriptEntry::SystemNotice {
                level: NoticeLevel::Error,
                ..
            })
        )
    {
        entries.pop();
    }
}

fn summarize_permission_command(input: &serde_json::Value) -> String {
    if let Some(cmd) = input.get("command").and_then(|v| v.as_str()) {
        return cmd.to_owned();
    }
    if let Some(cmd) = input.get("cmd").and_then(|v| v.as_str()) {
        return cmd.to_owned();
    }
    if let Some(text) = input.as_str() {
        return text.to_owned();
    }
    let rendered = input.to_string();
    if rendered.len() > 160 {
        format!("{}…", rendered.chars().take(160).collect::<String>())
    } else {
        rendered
    }
}

fn normalize_slashes(path: &str) -> String {
    let forward = path.replace('\\', "/");
    forward.trim_start_matches("./").to_owned()
}

fn strip_root(path: &str, root: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let rest = path.strip_prefix(root)?.strip_prefix('/')?;
    (!rest.is_empty()).then(|| rest.to_owned())
}

pub(crate) fn workspace_relative_path(workspace: &std::path::Path, path: &str) -> String {
    let path = normalize_slashes(path);
    let roots = [Some(workspace.to_path_buf()), workspace.canonicalize().ok()];
    roots
        .iter()
        .flatten()
        .find_map(|root| strip_root(&path, &normalize_slashes(&root.to_string_lossy())))
        .unwrap_or(path)
}

pub(crate) fn merge_turn_changes(turn: &[ChangedFile], git: &[ChangedFile]) -> Vec<ChangedFile> {
    let mut merged: Vec<ChangedFile> = turn
        .iter()
        .map(|change| {
            git.iter()
                .find(|file| file.path == change.path)
                .cloned()
                .unwrap_or_else(|| change.clone())
        })
        .collect();
    for file in git {
        if !merged.iter().any(|change| change.path == file.path) {
            merged.push(file.clone());
        }
    }
    merged
}

impl App {
    pub fn esc_armed_active(&self) -> bool {
        self.esc_armed_at
            .is_some_and(|at| at.elapsed() <= ARM_WINDOW)
    }

    pub fn ctrl_c_armed_active(&self) -> bool {
        self.ctrl_c_armed_at
            .is_some_and(|at| at.elapsed() <= ARM_WINDOW)
    }

    pub fn leader_armed_active(&self) -> bool {
        self.leader_armed_at
            .is_some_and(|at| at.elapsed() <= ARM_WINDOW)
    }

    pub(crate) fn persist_commander_transcript(&self) {
        if let Some(live) = &self.live {
            if let Some(store) = &live.store {
                let _ =
                    store.save_transcript_for_workspace(&live.workspace, &self.transcript.entries);
            }
        }
    }

    pub fn active_live_activity(&self, name: &str) -> Option<LiveActivity> {
        if let Some(live) = &self.live {
            if let Some(pos) = live.run_position(name) {
                let run = &live.runs[pos];
                let elapsed_ms = run.started_at.elapsed().as_millis() as u64;
                let spinner = SPINNER_FRAMES[((elapsed_ms / 100) % 10) as usize];
                let dur = format_elapsed_tenths(elapsed_ms);
                let label = match &run.phase {
                    RunPhase::Working => format!("Working… {dur}"),
                    RunPhase::Thinking => format!("Thinking… {dur}"),
                    RunPhase::Tool {
                        name: tool_name,
                        summary,
                    } => {
                        if summary.is_empty() {
                            format!("Working… {dur} · {tool_name}")
                        } else {
                            format!("Working… {dur} · {tool_name} {summary}")
                        }
                    }
                    RunPhase::Streaming => format!("Streaming response… {dur}"),
                };
                return Some(LiveActivity {
                    spinner,
                    label,
                    elapsed_ms,
                });
            }
        }
        let member_running = self
            .crew
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
            .is_some_and(|m| m.status == specialists::Status::Running);
        if member_running {
            return Some(LiveActivity {
                spinner: SPINNER_FRAMES[0],
                label: "Working… 0.0s".into(),
                elapsed_ms: 0,
            });
        }
        None
    }

    pub fn running_elapsed_secs(&self, name: &str) -> Option<u64> {
        let live = self.live.as_ref()?;
        let pos = live.run_position(name)?;
        Some(live.runs[pos].started_at.elapsed().as_secs())
    }

    pub fn active_transcript(&self) -> &Transcript {
        let name = self.crew[self.selected].name.as_str();
        if name == specialists::COMMANDER {
            &self.transcript
        } else {
            self.specialist_transcripts
                .get(name)
                .unwrap_or(&self.transcript)
        }
    }

    pub(crate) fn transcript_for_mut(&mut self, name: &str) -> &mut Transcript {
        if name == specialists::COMMANDER {
            &mut self.transcript
        } else {
            self.specialist_transcripts
                .entry(name.to_owned())
                .or_default()
        }
    }

    pub(crate) fn active_scroll(&self) -> &ScrollState {
        let name = self.crew[self.selected].name.as_str();
        if name == specialists::COMMANDER {
            &self.scroll
        } else {
            self.specialist_scrolls.get(name).unwrap_or(&self.scroll)
        }
    }

    pub(crate) fn active_scroll_mut(&mut self) -> &mut ScrollState {
        let name = self.crew[self.selected].name.clone();
        if name == specialists::COMMANDER {
            &mut self.scroll
        } else {
            self.specialist_scrolls.entry(name).or_default()
        }
    }

    pub fn workspace_display_name(&self) -> String {
        self.live
            .as_ref()
            .and_then(|live| live.workspace.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "preview".into())
    }

    pub fn top_bar_commander_badge(&self) -> String {
        let Some(live) = &self.live else {
            return "Commander [Preview]".into();
        };
        if live.profiles.is_empty() || self.no_provider_connected() {
            return "Commander [No provider]".into();
        }
        let idx = live.displayed_profile().min(live.profiles.len() - 1);
        let profile = &live.profiles[idx];
        let provider = crate::tui::provider_short_name(profile.provider);
        let pin = live
            .pin_label(idx)
            .map(|label| format!(" · {label}"))
            .unwrap_or_default();
        let status = if live.running(specialists::COMMANDER) {
            " · running"
        } else {
            ""
        };
        format!("Commander [{provider} · {}{pin}{status}]", profile.name())
    }

    pub fn top_bar_github_badge(&self) -> Option<String> {
        if !self.github_status.authenticated {
            return None;
        }
        let login = self.github_status.login.as_deref().unwrap_or("connected");
        Some(format!("gh:@{login}"))
    }

    pub fn top_bar_quota_badge(&self) -> Option<String> {
        let live = self.live.as_ref()?;
        let idx = live.displayed_profile();
        let allowance = live.allowances.get(idx)?;
        if live
            .profiles
            .get(idx)
            .is_some_and(|profile| profile.provider == Provider::Gemini)
            && allowance.latched
        {
            return Some(if allowance.reset_in.is_none() {
                "reset unknown".to_owned()
            } else {
                "latched".to_owned()
            });
        }
        let mut parts = Vec::new();
        if let Some(five) = crate::token_burn::clamp_percent(allowance.five) {
            parts.push(format!("5h {:.0}%", five.floor()));
        }
        if let Some(week) = crate::token_burn::clamp_percent(allowance.week) {
            parts.push(format!("7d {:.0}%", week.floor()));
        }
        if parts.is_empty() {
            return allowance.latched.then(|| {
                if allowance.reset_in.is_none() {
                    "reset unknown".to_owned()
                } else {
                    "latched".to_owned()
                }
            });
        }
        if allowance.stale {
            parts.push("stale".to_owned());
        }
        Some(parts.join(" "))
    }

    pub fn footer_mode_label(&self) -> String {
        let mode = self.settings.commander_permission.flag();
        if self.settings.prod_gate {
            format!("{mode} · ProdGate on")
        } else {
            format!("{mode} · ProdGate off")
        }
    }

    pub fn update_button_visible(&self) -> bool {
        self.update_available.is_some()
            || matches!(
                self.update_state,
                UpdateState::Available { .. } | UpdateState::Downloading { .. }
            )
    }

    pub fn update_button_label(&self, bar_width: u16) -> Option<String> {
        if let UpdateState::Downloading { pct } = &self.update_state {
            return Some(format!("⬇ Updating {pct}%"));
        }
        let version = self
            .update_available
            .clone()
            .or_else(|| self.update_state.available_version().map(str::to_owned))?;
        Some(if bar_width >= 100 {
            format!("⬆ Update v{version} (F6)")
        } else {
            format!("⬆ Update v{version}")
        })
    }

    pub fn connection_summary(&self, provider: Provider) -> (bool, String) {
        let short_method = |raw: &str| -> &'static str {
            match raw.to_ascii_lowercase().as_str() {
                "oauth_token" | "claude.ai" => "oauth",
                "oauth-personal" => "google",
                "oauth-business" => "enterprise",
                "chatgpt" => "chatgpt",
                "api_key" | "gemini-api-key" => "api",
                "bedrock" => "bedrock",
                "vertex" | "vertex-ai" | "agent-platform" => "vertex",
                "foundry" => "foundry",
                _ => "ok",
            }
        };
        if let Some(live) = &self.live {
            if let Some((profile, _)) = live
                .profiles
                .iter()
                .zip(&live.signed_in)
                .find(|(p, signed)| **signed && p.provider == provider)
            {
                let det = live
                    .profile_detections
                    .get(&profile.to_string())
                    .filter(|d| d.logged_in)
                    .or_else(|| {
                        self.auth_detections
                            .iter()
                            .find(|d| d.provider == provider && d.logged_in)
                    });
                let suffix = det
                    .and_then(|d| d.auth_method.as_deref().or(d.tier.as_deref()))
                    .map(|m| format!(" · {}", short_method(m)))
                    .unwrap_or_default();
                return (true, format!("{}{suffix}", profile.name()));
            }
        }
        if let Some(det) = self
            .auth_detections
            .iter()
            .find(|d| d.provider == provider && d.logged_in)
        {
            let detail = det
                .auth_method
                .as_deref()
                .or(det.tier.as_deref())
                .map(short_method)
                .unwrap_or("ok");
            return (true, format!("default · {detail}"));
        }
        (false, "not signed in".into())
    }

    pub fn visible_changes(&self) -> Vec<ChangedFile> {
        if self.selected > 0 {
            if let Some(changes) = &self.crew[self.selected].changes {
                return changes.files.iter().map(ChangedFile::from).collect();
            }
        }
        merge_turn_changes(&self.turn_changes, &self.git_snapshot.files)
    }

    pub(crate) fn automatic_update_check_enabled(&self) -> bool {
        !cfg!(debug_assertions) && self.launch_update_check()
    }

    pub(crate) fn periodic_update_check_due_at(&self, now: Instant) -> bool {
        self.bg_tx.is_some()
            && self.launch_update_check()
            && !self.update_check_in_flight
            && self.update_receiver.is_none()
            && !matches!(
                self.update_state,
                UpdateState::Checking | UpdateState::Downloading { .. }
            )
            && self
                .last_update_check
                .is_some_and(|last| now.saturating_duration_since(last) >= UPDATE_POLL_INTERVAL)
    }

    pub(crate) fn begin_periodic_update_check(
        &mut self,
        now: Instant,
        spawn: impl FnOnce(mpsc::Sender<AppEvent>),
    ) -> bool {
        if !self.periodic_update_check_due_at(now) {
            return false;
        }
        let Some(tx) = self.bg_tx.clone() else {
            return false;
        };
        self.last_update_check = Some(now);
        self.update_check_in_flight = true;
        self.manual_update_check = false;
        if !matches!(self.update_state, UpdateState::Available { .. })
            && self.update_available.is_none()
        {
            self.update_state = UpdateState::Checking;
        }
        spawn(tx);
        true
    }

    pub(crate) fn maybe_poll_periodic_update(&mut self, now: Instant) -> bool {
        if !self.automatic_update_check_enabled() {
            return false;
        }
        self.begin_periodic_update_check(now, events::spawn_update_check)
    }

    pub fn start_background_probes(&mut self) {
        let (tx, rx) = mpsc::channel();
        self.bg_tx = Some(tx.clone());
        self.bg_rx = Some(rx);
        let workspace = self
            .live
            .as_ref()
            .map(|live| live.workspace.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        let profile_root = self
            .live
            .as_ref()
            .and_then(|live| live.profile_root.clone());
        let check_updates = self.automatic_update_check_enabled();
        self.last_update_check = Some(Instant::now());
        if check_updates {
            self.manual_update_check = false;
            self.update_check_in_flight = true;
            if !matches!(self.update_state, UpdateState::Available { .. })
                && self.update_available.is_none()
            {
                self.update_state = UpdateState::Checking;
            }
        }
        events::spawn_startup_probes(workspace, profile_root, check_updates, tx);
    }

    pub(crate) fn trigger_live_update_check(&mut self) {
        self.trigger_live_update_check_with(Instant::now(), events::spawn_update_check);
    }

    pub(crate) fn trigger_live_update_check_with(
        &mut self,
        now: Instant,
        spawn: impl FnOnce(mpsc::Sender<AppEvent>),
    ) {
        if matches!(self.update_state, UpdateState::Downloading { .. }) {
            return;
        }
        self.manual_update_check = true;
        self.last_update_check = Some(now);
        self.update_state = UpdateState::Checking;
        self.notice = "Checking GitHub releases…".into();
        if self.update_check_in_flight && self.bg_tx.is_some() {
            return;
        }
        self.update_check_in_flight = true;
        let tx = if let Some(tx) = &self.bg_tx {
            tx.clone()
        } else {
            let (tx, rx) = mpsc::channel();
            self.bg_tx = Some(tx.clone());
            self.bg_rx = Some(rx);
            tx
        };
        spawn(tx);
    }

    pub fn poll_background_events(&mut self) {
        let mut drained = Vec::new();
        if let Some(rx) = &self.bg_rx {
            while let Ok(ev) = rx.try_recv() {
                drained.push(ev);
            }
        }
        for ev in drained {
            self.apply_background_event(ev);
        }

        let wakes: Vec<bridge::BackgroundResult> = self
            .live
            .as_ref()
            .and_then(|live| live.bridge.as_deref())
            .and_then(bridge::LoopbackBridge::wake_queue)
            .map(bridge::WakeQueue::drain)
            .unwrap_or_default();
        for wake in wakes {
            self.apply_background_event(AppEvent::WorkerWake(wake));
        }

        self.maybe_poll_periodic_update(Instant::now());
    }

    pub(crate) fn apply_background_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::AuthDetected {
                detections,
                profiles,
                profile_detections,
            } => {
                self.auth_detections = detections;
                if let Some(live) = &mut self.live {
                    if !profiles.is_empty() {
                        live.reset_profiles(profiles);
                    }
                    for (label, det) in profile_detections {
                        live.profile_detections.insert(label, det);
                    }
                    for profile in &live.profiles {
                        let label = profile.to_string();
                        if profile.is_system_default() {
                            if let Some(det) = self
                                .auth_detections
                                .iter()
                                .find(|d| d.provider == profile.provider)
                            {
                                live.profile_detections.insert(label, det.clone());
                            }
                        } else {
                            live.profile_detections
                                .entry(label)
                                .or_insert_with(|| profile.detect_passive());
                        }
                    }
                    live.signed_in = live
                        .profiles
                        .iter()
                        .map(|profile| {
                            if let Some(host) = &self.host {
                                host.signed_in(profile)
                            } else {
                                live.profile_detections
                                    .get(&profile.to_string())
                                    .map_or_else(
                                        || profile.detect_passive().logged_in,
                                        |det| det.logged_in,
                                    )
                            }
                        })
                        .collect();
                    let any_ready = live.signed_in.contains(&true)
                        || self.auth_detections.iter().any(|d| d.logged_in);
                    self.show_welcome = !any_ready;
                }
            }
            AppEvent::GitHubDetected(status) => {
                self.github_status = status;
            }
            AppEvent::UpdateChecked(state) => {
                self.update_check_in_flight = false;
                let was_manual = std::mem::take(&mut self.manual_update_check);
                if matches!(self.update_state, UpdateState::Downloading { .. }) {
                    return;
                }
                if !was_manual
                    && matches!(state, UpdateState::Failed(_))
                    && (matches!(self.update_state, UpdateState::Available { .. })
                        || self.update_available.is_some())
                {
                    return;
                }
                if let Some(ver) = state.available_version() {
                    self.update_available = Some(ver.to_owned());
                } else {
                    self.update_available = None;
                }
                if was_manual {
                    self.notice = match &state {
                        UpdateState::UpToDate { current } => format!("Up to date (v{current})"),
                        UpdateState::Available { tag, .. } => {
                            format!("Update {tag} available — press F6 or click Update")
                        }
                        UpdateState::Failed(err) => format!("Update check failed: {err}"),
                        UpdateState::Idle
                        | UpdateState::Checking
                        | UpdateState::Downloading { .. } => String::new(),
                    };
                }
                self.update_state = state;
            }
            AppEvent::GitSnapshotReady(snapshot) => {
                self.git_snapshot = snapshot;
            }
            AppEvent::ShellFinished {
                command,
                stdout,
                stderr,
                exit_code,
                duration_ms,
            } => {
                let ok = exit_code == Some(0);
                let mut combined = String::new();
                if !stdout.trim().is_empty() {
                    combined.push_str(stdout.trim_end());
                }
                if !stderr.trim().is_empty() {
                    if !combined.is_empty() {
                        combined.push('\n');
                    }
                    combined.push_str(stderr.trim_end());
                }
                let call_id = format!("shell-{}", uuid::Uuid::new_v4().simple());
                self.transcript.push(TranscriptEntry::ToolCallCard {
                    call_id,
                    kind: ToolKind::Bash,
                    name: "Shell".into(),
                    summary: command.clone(),
                    output: combined.clone(),
                    ok: Some(ok),
                    exit_code,
                    duration_ms: Some(duration_ms),
                    collapsed: ok,
                });
                let clipped: String = combined.chars().take(MAX_SHELL_SNIPPET_CHARS).collect();
                if let Some(live) = &mut self.live {
                    live.recent_shell_context
                        .push_back(format!("$ {command} (exit {:?})\n{clipped}", exit_code));
                    while live.recent_shell_context.len() > MAX_SHELL_CONTEXT_SNIPPETS {
                        live.recent_shell_context.pop_front();
                    }
                }
                self.notice = if ok {
                    format!("!{command} finished (0)")
                } else {
                    format!("!{command} exited ({:?})", exit_code)
                };
                self.persist_commander_transcript();
            }
            AppEvent::WorkerWake(result) => {
                self.note_worker_wake(&result);
                let status = if result.is_error {
                    DelegationStatus::Failed
                } else {
                    DelegationStatus::Completed
                };
                self.transcript.push(TranscriptEntry::DelegationCard {
                    worker: result.worker_id.clone(),
                    role: result.role.clone(),
                    provider: "mcp".into(),
                    branch: result.branch.clone().unwrap_or_default(),
                    status,
                    summary: result.summary.clone(),
                });
                self.persist_commander_transcript();
                self.notice = format!("Worker {} finished ({})", result.worker_id, result.status);
                if let Some(live) = &self.live {
                    if let Some(store) = &live.store {
                        if let Ok(roster) = store.load_roster() {
                            for member in roster {
                                if specialists::find(&self.crew, &member.name).is_none() {
                                    self.crew.push(member);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn ensure_loopback_bridge(&mut self) -> Option<Arc<bridge::LoopbackBridge>> {
        let env_snapshot = self.build_env_snapshot();
        let ledger_path_opt = self.ledger_path.clone();
        let soul_path = self.settings.effective_soul_path();
        let live = self.live.as_mut()?;
        let root = live.profile_root.clone()?;
        if live.bridge.is_none() {
            let soul = soul_path
                .map(crate::soul::SoulStore::new)
                .or_else(crate::soul::SoulStore::from_env);
            let ask_user = bridge::AskUserBroker::new(false);
            live.ask_user = Some(ask_user.clone());
            let ledger_path = ledger_path_opt
                .unwrap_or_else(|| root.join("agent-command-ledger-v1").join("ledger.json"));
            let ledger_docs_dir = ledger_path
                .parent()
                .map(|parent| parent.join("ledger-docs"))
                .unwrap_or_else(|| root.join("agent-command-ledger-v1").join("ledger-docs"));
            let ui_bridge =
                bridge::UiBridge::interactive(None).with_ledger_paths(ledger_path, ledger_docs_dir);
            if let Some(snapshot) = env_snapshot {
                ui_bridge.set_env_snapshot(snapshot);
            }
            let vault_store = live
                .vault_store
                .clone()
                .unwrap_or_else(|| vault::VaultStore::open(root.clone()));
            let config = bridge::BridgeSessionConfig {
                workspace_root: live.workspace.clone(),
                profile_root: root,
                soul,
                catalog: bridge::ExternalToolCatalog::new(),
                ask_user,
                wake_queue: bridge::WakeQueue::new(),
                shutdown: Arc::new(AtomicBool::new(false)),
            };
            if let Ok(started) =
                bridge::LoopbackBridge::start_session_with_ui(config, ui_bridge, Some(vault_store))
            {
                if live.vault_store.is_none() {
                    live.vault_store = started.vault().cloned();
                }
                if live.memory_store.is_none() {
                    live.memory_store = started.memory().cloned();
                }
                if live.evolution_store.is_none() {
                    live.evolution_store = started.evolution().cloned();
                }
                if live.sim_store.is_none() {
                    live.sim_store = started.sim().cloned();
                }
                live.bridge = Some(Arc::new(started));
            }
        }
        live.bridge.clone()
    }

    pub(crate) fn build_env_snapshot(&self) -> Option<bridge::EnvSnapshot> {
        let live = self.live.as_ref()?;
        let displayed = live.displayed_profile();
        let active = live.profiles.get(displayed);
        let profiles = live
            .profiles
            .iter()
            .enumerate()
            .map(|(idx, profile)| {
                let allowance = live.allowances.get(idx).copied().unwrap_or_default();
                let logged_in = live.signed_in.get(idx).copied().unwrap_or(false);
                bridge::ProfileHeadroom {
                    label: profile.to_string(),
                    provider: crate::tui::provider_short_name(profile.provider).to_owned(),
                    logged_in,
                    five_hour_remaining: crate::token_burn::clamp_percent(allowance.five)
                        .map(|v| v.round() as u8),
                    week_remaining: crate::token_burn::clamp_percent(allowance.week)
                        .map(|v| v.round() as u8),
                    latched: allowance.latched,
                }
            })
            .collect();
        Some(bridge::EnvSnapshot {
            workspace: live.workspace.display().to_string(),
            git_branch: self.git_snapshot.branch.clone(),
            git_dirty_files: self.git_snapshot.files.len(),
            active_provider: active.map(|p| crate::tui::provider_short_name(p.provider).to_owned()),
            active_profile: active.map(|p| p.name().to_owned()),
            permission_mode: Some(self.settings.commander_permission.flag().to_owned()),
            profiles,
            external_servers: Vec::new(),
        })
    }

    pub(crate) fn handle_normalized_event(&mut self, name: &str, event: NormalizedEvent) {
        let is_commander = name == specialists::COMMANDER;
        match event {
            NormalizedEvent::SessionStarted {
                session_id,
                model,
                profile,
            } => {
                if is_commander {
                    if let Some(live) = &mut self.live {
                        let running_label = live
                            .running_profile
                            .and_then(|idx| live.profiles.get(idx))
                            .map(ToString::to_string);
                        live.commander_session_id = Some(session_id);
                        live.commander_session_profile = profile.or(running_label);
                    }
                }
                if let Some(model_name) = model {
                    self.notice = format!("{name} · {model_name}");
                }
            }
            NormalizedEvent::TextDelta(delta) => {
                if let Some(live) = &mut self.live {
                    if let Some(pos) = live.run_position(name) {
                        live.runs[pos].saw_normalized_text = true;
                        live.runs[pos].phase = RunPhase::Streaming;
                    }
                }
                let speaker = self.speaker_label(name);
                self.transcript_for_mut(name)
                    .append_assistant_delta(&speaker, &delta);
            }
            NormalizedEvent::ThinkingDelta(delta) => {
                let elapsed = self
                    .live
                    .as_mut()
                    .and_then(|live| {
                        let pos = live.run_position(name)?;
                        let run = &mut live.runs[pos];
                        run.phase = RunPhase::Thinking;
                        let started = run.thinking_started_at.get_or_insert_with(Instant::now);
                        Some(started.elapsed().as_millis() as u64)
                    })
                    .unwrap_or(0);
                self.transcript_for_mut(name)
                    .append_thinking_delta(&delta, elapsed);
            }
            NormalizedEvent::ToolStart {
                call_id,
                kind,
                name: tool_name,
                summary,
                ..
            } => {
                let cleaned_summary = clean_tool_summary(&tool_name, &summary);
                if let Some(live) = &mut self.live {
                    if let Some(pos) = live.run_position(name) {
                        let run = &mut live.runs[pos];
                        run.phase = RunPhase::Tool {
                            name: tool_name.clone(),
                            summary: cleaned_summary.clone(),
                        };
                        run.tool_started_at
                            .entry(call_id.clone())
                            .or_insert_with(Instant::now);
                    }
                }
                self.transcript_for_mut(name).upsert_tool_call(
                    call_id,
                    crate::tui::map_tool_kind(kind),
                    tool_name,
                    cleaned_summary,
                );
                if is_commander {
                    self.persist_commander_transcript();
                }
            }
            NormalizedEvent::ToolEnd {
                call_id,
                ok,
                output_preview,
                exit_code,
            } => {
                let duration = self.live.as_mut().and_then(|live| {
                    let pos = live.run_position(name)?;
                    let run = &mut live.runs[pos];
                    run.phase = RunPhase::Working;
                    run.tool_started_at
                        .remove(&call_id)
                        .map(|started| started.elapsed().as_millis() as u64)
                });
                let updated = self.transcript_for_mut(name).complete_tool_call(
                    &call_id,
                    output_preview.clone(),
                    ok,
                    exit_code,
                    duration,
                );
                if !updated && !ok && !output_preview.is_empty() {
                    self.transcript_for_mut(name)
                        .push(TranscriptEntry::SystemNotice {
                            level: NoticeLevel::Error,
                            text: output_preview,
                        });
                }
                if is_commander {
                    self.persist_commander_transcript();
                }
            }
            NormalizedEvent::FileChanged { path, kind } => {
                let status = match kind {
                    PatchKind::Add => "A",
                    PatchKind::Update => "M",
                    PatchKind::Delete => "D",
                };
                let path = match &self.live {
                    Some(live) => workspace_relative_path(&live.workspace, &path),
                    None => normalize_slashes(&path),
                };
                if let Some(existing) = self.turn_changes.iter_mut().find(|c| c.path == path) {
                    existing.status = status.into();
                } else {
                    self.turn_changes.push(ChangedFile {
                        status: status.into(),
                        path,
                        added: 0,
                        removed: 0,
                    });
                }
                if let (Some(live), Some(tx)) = (&self.live, &self.bg_tx) {
                    events::spawn_git_refresh(live.workspace.clone(), tx.clone());
                }
            }
            NormalizedEvent::PermissionAsked {
                req_id,
                tool,
                input,
                prod_gate_reason,
            } => {
                let command = summarize_permission_command(&input);
                let gate_decision = if self.settings.prod_gate {
                    crate::prodgate::ProdGate::check(&tool, &input)
                } else {
                    None
                };
                let reason = prod_gate_reason.or_else(|| gate_decision.map(|d| d.reason));
                if let Some(reason) = reason {
                    if let Some(live) = &mut self.live {
                        live.pending_prod_gates
                            .insert(req_id.clone(), name.to_owned());
                    }
                    self.transcript_for_mut(name)
                        .push(TranscriptEntry::ProdGateCard {
                            req_id,
                            tool: tool.clone(),
                            command,
                            reason,
                            resolved: false,
                        });
                    self.notice = format!(
                        "ProdGate approval required for {tool} · click Allow/Deny or reply to steer"
                    );
                } else if let Some(live) = &self.live {
                    if let Some(pos) = live.run_position(name) {
                        let _ = live.runs[pos]
                            .mission
                            .respond_permission(&req_id, true, None);
                    }
                }
            }
            NormalizedEvent::RateLimit { .. } => {
                if let Some(live) = &mut self.live {
                    live.refresh_usage_now();
                }
            }
            NormalizedEvent::UsageDelta { .. } => {}
            NormalizedEvent::StderrLine(line) => {
                if is_commander && is_session_not_found_error(&line) {
                    if let Some(live) = &mut self.live {
                        if let Some(pos) = live.run_position(name) {
                            live.runs[pos].saw_session_not_found = true;
                        }
                    }
                }
                self.append_provider_stderr(name, &line);
            }
            NormalizedEvent::TurnFinished {
                interrupted,
                is_error,
                error_code,
                final_text,
            } => {
                self.transcript_for_mut(name).finish_assistant_stream();
                if interrupted {
                    self.finish_turn_provider_stderr(name, false);
                    self.transcript_for_mut(name)
                        .push(TranscriptEntry::SystemNotice {
                            level: NoticeLevel::Warning,
                            text: "Turn interrupted.".into(),
                        });
                } else if is_error {
                    if is_commander && is_session_not_found_error(&final_text) {
                        if let Some(live) = &mut self.live {
                            if let Some(pos) = live.run_position(name) {
                                live.runs[pos].saw_session_not_found = true;
                            }
                        }
                    }
                    self.finish_turn_provider_stderr(name, true);
                    if error_code == Some(HealthCode::AgentAuth) {
                        self.transcript_for_mut(name)
                            .push(TranscriptEntry::InlineConnectCard {
                                id: format!("auth-{}", uuid::Uuid::new_v4().simple()),
                                title: "Provider authentication required".into(),
                                detail: if final_text.is_empty() {
                                    "Sign in to your CLI provider and retry.".into()
                                } else {
                                    final_text.clone()
                                },
                                provider_or_tool: "provider".into(),
                                resolved: false,
                            });
                    } else if !final_text.is_empty() {
                        let transcript = self.transcript_for_mut(name);
                        let turn_start = current_turn_start(&transcript.entries);
                        let already_shown =
                            transcript.entries[turn_start..]
                                .last()
                                .is_some_and(|entry| {
                                    matches!(
                                        entry,
                                        TranscriptEntry::SystemNotice {
                                            level: NoticeLevel::Error,
                                            text,
                                        } if text == &final_text
                                    )
                                });
                        if !already_shown {
                            transcript.push(TranscriptEntry::SystemNotice {
                                level: NoticeLevel::Error,
                                text: final_text,
                            });
                        }
                    }
                } else {
                    self.finish_turn_provider_stderr(name, false);
                }
                if is_commander {
                    self.persist_commander_transcript();
                }
                if let (Some(live), Some(tx)) = (&self.live, &self.bg_tx) {
                    events::spawn_git_refresh(live.workspace.clone(), tx.clone());
                }
            }
        }
    }

    fn speaker_label(&self, name: &str) -> String {
        if name != specialists::COMMANDER {
            return name.to_owned();
        }
        let Some(live) = &self.live else {
            return specialists::COMMANDER.to_owned();
        };
        if let Some(profile) = live.profiles.get(live.displayed_profile()) {
            format!(
                "Commander · {} ({})",
                crate::tui::provider_short_name(profile.provider),
                profile.name()
            )
        } else {
            specialists::COMMANDER.to_owned()
        }
    }

    pub fn open_command_palette(&mut self) {
        let profiles = self
            .live
            .as_ref()
            .map(|live| live.profiles.as_slice())
            .unwrap_or(&[]);
        let items = crate::tui::build_palette_items(
            &self.crew,
            profiles,
            crate::tui::PaletteState {
                rail_open: self.rail_open,
                left_panel_open: self.left_panel_visible(),
                update_available: self.update_available.as_deref(),
            },
        );
        self.palette.set_items(items);
        self.palette.open();
    }

    pub(crate) fn execute_palette_action(&mut self, id: &str) {
        match id {
            "view.diff" => self.open_diff_viewer(None),
            "view.rail" => {
                self.rail_open = !self.rail_open;
                if !self.rail_open {
                    self.rail_focused = false;
                }
                self.editing = true;
            }
            "view.left" => {
                self.toggle_left_panel();
                self.editing = true;
            }
            "view.tab.chat" => self.set_view_tab(crate::tui::tabs::ViewTab::Chat),
            "view.tab.inbox" => self.set_view_tab(crate::tui::tabs::ViewTab::Inbox),
            "view.tab.ledger" => self.set_view_tab(crate::tui::tabs::ViewTab::Ledger),
            "settings.open" => self.open_settings(),
            "transcript.copy" => self.copy_latest_reply(),
            "update.trigger" => self.request_update(),
            "profile.cycle" => self.select_profile(),
            "mode.cycle" => {
                let next = self.settings.commander_permission.next_commander();
                self.set_commander_mode(next);
            }
            "prodgate.toggle" => {
                self.settings.prod_gate = !self.settings.prod_gate;
                let state = if self.settings.prod_gate { "on" } else { "off" };
                self.notice = format!("ProdGate floor: {state}");
                if let Some(path) = &self.launch.settings_path {
                    let _ = self.settings.save(path);
                }
            }
            "transcript.toggle_expand" => {
                self.toggle_latest_expand();
            }
            "transcript.clear" => {
                self.clear_active_transcript();
            }
            "transcript.select_mode" => {
                self.start_keyboard_selection();
            }
            "transcript.open_link" => {
                self.open_viewport_link();
            }
            "vault.open" => {
                self.open_vault_modal();
            }
            "bot.scorecard" => {
                self.submit_text("/bot scorecard".into());
            }
            "inbox.search" => {
                self.set_view_tab(ViewTab::Inbox);
                self.inbox_searching = true;
                self.editing = false;
            }
            "editor.external" => self.request_external_editor(),
            "git.pr" => self.open_pr(None, false),
            "connect.open" => self.open_connect(panel::Origin::Direct),
            "help.show" => self.show_help_in_transcript(),
            "app.quit" => {
                self.interrupt_all_runs();
                self.quit = true;
            }
            other if other.starts_with("entry:") => {
                if let Some(profile) = other.strip_prefix("entry:") {
                    self.set_entry(profile);
                }
            }
            other if other.starts_with("member:") => {
                if let Ok(idx) = other["member:".len()..].parse::<usize>() {
                    if idx < self.crew.len() {
                        self.select_member_thread(idx);
                    }
                }
            }
            _ => {}
        }
        if self.panel.is_none()
            && !self.diff_modal.is_open()
            && self.vault_modal.is_none()
            && self.inbox_modal.is_none()
            && self.ledger_viewer.is_none()
            && !self.keyboard_select_mode
            && !self.inbox_searching
        {
            self.editing = true;
        }
    }

    pub fn select_member_thread(&mut self, new_index: usize) {
        let clamped = new_index.min(self.crew.len().saturating_sub(1));
        if clamped == self.selected {
            return;
        }
        let from = self.crew[self.selected].name.clone();
        let to = self.crew[clamped].name.clone();
        self.composer.switch_thread(&from, &to);
        self.input = self.composer.text().to_owned();
        self.selected = clamped;
        self.refresh_autocomplete();
    }

    pub fn open_diff_viewer(&mut self, target_name: Option<&str>) {
        if let Some(name) = target_name {
            if let Some(idx) = specialists::find(&self.crew, name) {
                let member = &self.crew[idx];
                if let Some(ws) = &member.workspace {
                    let diff = branches::unified_diff(&ws.path, ws.branch.as_ref())
                        .unwrap_or_else(|e| format!("Diff unavailable: {e}"));
                    self.diff_modal
                        .open(format!("Diff · {}", member.name), diff);
                    return;
                }
            }
            self.notice = format!("No diff available for {name}.");
            return;
        }
        if self.selected > 0 {
            let member = &self.crew[self.selected];
            if let Some(ws) = &member.workspace {
                let diff = branches::unified_diff(&ws.path, ws.branch.as_ref())
                    .unwrap_or_else(|e| format!("Diff unavailable: {e}"));
                self.diff_modal
                    .open(format!("Diff · {}", member.name), diff);
                return;
            }
        }
        let diff = if !self.git_snapshot.unified_diff.is_empty() {
            self.git_snapshot.unified_diff.clone()
        } else if let Some(live) = &self.live {
            branches::unified_diff(&live.workspace, None).unwrap_or_default()
        } else {
            String::new()
        };
        let title = format!("Unified Diff · {}", self.workspace_display_name());
        self.diff_modal.open(title, diff);
    }

    pub fn copy_latest_reply(&mut self) {
        let payload = self
            .active_transcript()
            .latest_assistant_text()
            .map(str::to_owned)
            .or_else(|| {
                let text = self.active_transcript().plain_text();
                (!text.trim().is_empty()).then_some(text)
            });
        let Some(text) = payload else {
            self.notice = "Nothing to copy yet.".into();
            return;
        };
        match clipboard::copy_text(&text) {
            Ok(clipboard::CopyBackend::Osc52Only) => {
                self.notice = "Copied reply to terminal clipboard (OSC 52).".into();
            }
            Ok(_) => {
                self.notice = "Copied reply to clipboard.".into();
            }
            Err(error) => {
                self.notice = format!("Clipboard unavailable: {error}");
            }
        }
    }

    pub fn toggle_latest_expand(&mut self) {
        let name = self.crew[self.selected].name.clone();
        if self
            .transcript_for_mut(&name)
            .toggle_expand_at_or_latest(None)
        {
            self.notice = "Toggled card expansion.".into();
        }
    }

    pub fn clear_active_transcript(&mut self) {
        let name = self.crew[self.selected].name.clone();
        if name == specialists::COMMANDER {
            self.log.clear();
            self.log_times.clear();
            self.transcript.clear();
            self.scroll.jump_to_top();
            if let Some(live) = &mut self.live {
                live.clear_commander_session();
                live.handoff_turns.clear();
            }
            self.persist_commander_transcript();
        } else {
            self.crew[self.selected].history.clear();
            self.transcript_for_mut(&name).clear();
            self.active_scroll_mut().jump_to_top();
        }
        self.notice = "Cleared transcript view.".into();
    }

    pub fn show_help_in_transcript(&mut self) {
        let mut md =
            String::from("### Slash Commands\n\n| Command | Description |\n| --- | --- |\n");
        for entry in specialists::help_entries() {
            let usage = entry.usage.replace('|', "\\|");
            let summary = entry.summary.replace('|', "\\|");
            md.push_str(&format!("| `{usage}` | {summary} |\n"));
        }
        md.push_str(
            "\n### Shortcuts\n\n\
             - `Ctrl+P` / `Ctrl+K` — Fuzzy command palette\n\
             - `Ctrl+B` — Toggle collapsible right rail\n\
             - `F8` / `Ctrl+\\` — Toggle left panel · `Shift+Tab` focus it\n\
             - `Alt+1` / `Alt+2` / `Alt+3` — Chat / Inbox / Ledger tabs\n\
             - `Drag` in chat — Highlight text -> `[Quote]` / `[Copy]` popdown (`q` / `c`)\n\
             - `Ctrl+Shift+S` — Keyboard text selection mode · `Ctrl+O` — Open visible link\n\
             - `Ctrl+V` / `Alt+V` — Paste text or clipboard image as `[Image #N]` chip\n\
             - `Ctrl+E` — Expand or collapse thinking / tool card\n\
             - `Ctrl+Y` — Copy latest reply (host clipboard + OSC 52)\n\
             - `Shift+Enter` / `Alt+Enter` / `Ctrl+J` — Multiline newline\n\
             - `Enter` / `Ctrl+Enter` — Send (or Queue / Steer while running)\n\
             - `Esc×2` — Cancel active turn cleanly\n\
             - `F2` profile · `F3` settings · `F6` update · `!cmd` local shell\n",
        );
        md.push_str(&format!(
            "- `{}` — Edit the prompt draft in `$EDITOR`\n\
             - `/open <path>` — Open a workspace file in `$EDITOR` (or `Enter` on a focused CHANGES row)\n\
             - `/attach <path>` — Attach a local image or text file without the host clipboard\n",
            crate::editor::EXTERNAL_EDITOR_KEYS
        ));
        self.transcript.push(TranscriptEntry::AssistantMarkdown {
            speaker: "Help".into(),
            markdown: md,
            streaming: false,
        });
        self.scroll.jump_to_bottom();
        self.notice = "Command reference shown in transcript.".into();
    }

    pub fn request_external_editor(&mut self) {
        self.external_editor_request = Some(self.composer.text().to_owned());
    }

    pub fn take_external_editor_request(&mut self) -> Option<String> {
        self.external_editor_request.take()
    }

    pub fn apply_external_editor_text(&mut self, text: String) {
        self.composer.set_text(text);
        self.input = self.composer.text().to_owned();
        self.refresh_autocomplete();
        self.notice = "Updated draft from $EDITOR.".into();
    }

    pub fn take_external_file_request(&mut self) -> Option<PathBuf> {
        self.external_file_request.take()
    }

    pub(crate) fn workspace_root(&self) -> PathBuf {
        self.live
            .as_ref()
            .map(|live| live.workspace.clone())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub(crate) fn open_workspace_file(&mut self, raw: &str) {
        let root = self.workspace_root();
        self.queue_open_file(&root, raw);
    }

    fn queue_open_file(&mut self, root: &Path, raw: &str) {
        match resolve_workspace_file(root, raw) {
            Ok(path) => {
                self.notice = format!("Opening {} in $EDITOR…", display_relative(root, &path));
                self.external_file_request = Some(path);
            }
            Err(reason) => self.warn(reason),
        }
    }

    pub fn finish_external_file_edit(&mut self, path: &Path, result: io::Result<bool>) {
        let label = display_relative(&self.changes_root(), path);
        self.notice = match result {
            Ok(true) => format!("Closed {label} in $EDITOR · CHANGES refreshed."),
            Ok(false) => format!("$EDITOR exited with an error for {label} · CHANGES refreshed."),
            Err(error) => format!("Cannot launch $EDITOR for {label}: {error}"),
        };
        self.refresh_changes_after_edit();
    }

    fn refresh_changes_after_edit(&mut self) {
        if self.selected > 0 && self.crew[self.selected].workspace.is_some() {
            self.crew[self.selected].refresh_changes();
        }
        if let Some(tx) = self.bg_tx.clone() {
            events::spawn_git_refresh(self.workspace_root(), tx);
        }
    }

    fn changes_root(&self) -> PathBuf {
        let member = &self.crew[self.selected];
        match (&member.workspace, &member.changes) {
            (Some(workspace), Some(_)) if self.selected > 0 => workspace.path.clone(),
            _ => self.workspace_root(),
        }
    }

    pub(crate) fn focused_change_index(&self) -> Option<usize> {
        let index = self.rail_change_focus?;
        (index < self.visible_changes().len()).then_some(index)
    }

    pub(crate) fn move_rail_focus(&mut self, forward: bool) {
        let change_count = self.visible_changes().len();
        if let Some(index) = self.focused_change_index() {
            self.rail_change_focus = match (forward, index) {
                (true, _) => Some((index + 1).min(change_count - 1)),
                (false, 0) => None,
                (false, _) => Some(index - 1),
            };
            return;
        }
        self.rail_change_focus = None;
        let prev = self.selected;
        self.step_selection(forward);
        if self.selected != prev {
            let target = self.selected;
            self.selected = prev;
            self.select_member_thread(target);
        } else if forward && change_count > 0 {
            self.rail_change_focus = Some(0);
        }
    }

    pub(crate) fn open_change_entry(&mut self, index: usize) {
        let Some(file) = self.visible_changes().into_iter().nth(index) else {
            return;
        };
        let root = self.changes_root();
        self.queue_open_file(&root, &file.path);
    }

    pub(crate) fn attach_path(&mut self, raw: Option<&str>) {
        let Some(raw) = raw.map(unquote_path).filter(|raw| !raw.is_empty()) else {
            self.show_attach_hint();
            return;
        };
        let root = self.workspace_root();
        let path = match resolve_attachment_path(&root, raw) {
            Ok(path) => path,
            Err(reason) => return self.warn(reason),
        };
        let label = display_relative(&root, &path);
        if clipboard::image_mime_for_path(&path).is_some() {
            let state_root = self
                .live
                .as_ref()
                .and_then(|live| live.profile_root.clone());
            match clipboard::stage_image_file(&path, state_root.as_deref()) {
                Ok(saved) => self.attach_saved_image(saved),
                Err(error) => self.warn(format!("Cannot attach image `{label}`: {error}")),
            }
            return;
        }
        match read_text_attachment(&path) {
            Ok(content) => {
                self.rail_focused = false;
                self.left_focused = false;
                self.editing = true;
                let chunk = self.composer.attach_text_file(&label, &content);
                self.input = self.composer.text().to_owned();
                self.refresh_autocomplete();
                self.notice = format!("Attached {label} ({} lines)", chunk.line_count);
            }
            Err(reason) => self.warn(format!("Cannot attach `{label}`: {reason}")),
        }
    }

    fn show_attach_hint(&mut self) {
        let files = crate::tui::workspace_mention_paths(&self.workspace_root());
        let sample = if files.is_empty() {
            "no workspace files found".to_owned()
        } else {
            let shown: Vec<&str> = files.iter().take(8).map(String::as_str).collect();
            let more = files.len().saturating_sub(shown.len());
            let suffix = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            format!("{}{suffix}", shown.join(", "))
        };
        let text = format!(
            "Usage: /attach <path> attaches a local image (png, jpg, jpeg, webp, gif, bmp) or text file to the next message. Alt+V pastes a clipboard image. Workspace files: {sample}"
        );
        self.transcript.push(TranscriptEntry::SystemNotice {
            level: NoticeLevel::Info,
            text,
        });
        self.notice = "Usage: /attach <path> · Alt+V pastes a clipboard image".into();
    }

    fn warn(&mut self, text: String) {
        self.transcript.push(TranscriptEntry::SystemNotice {
            level: NoticeLevel::Warning,
            text: text.clone(),
        });
        self.notice = text;
    }

    pub fn take_relaunch_executable(&mut self) -> Option<PathBuf> {
        self.relaunch_executable.take()
    }

    pub fn interrupt_all_runs(&mut self) {
        let mut cancelled_names = Vec::new();
        if let Some(live) = &mut self.live {
            let cancelled = std::mem::take(&mut live.runs);
            for run in cancelled {
                cancelled_names.push(run.name.clone());
                run.mission.interrupt();
                drop(run);
            }
            live.running_profile = None;
            live.pending_prod_gates.clear();
            live.queue.clear();
        }
        for name in &cancelled_names {
            self.finish_turn_provider_stderr(name, false);
        }
        let had_runs = !cancelled_names.is_empty();
        self.composer.clear_queued();
        self.composer.set_running(false);
        for member in &mut self.crew {
            if member.status == specialists::Status::Running {
                member.status = specialists::Status::Idle;
            }
        }
        if had_runs {
            self.transcript.finish_assistant_stream();
            self.transcript.push(TranscriptEntry::SystemNotice {
                level: NoticeLevel::Warning,
                text: "Turn cancelled.".into(),
            });
            self.persist_commander_transcript();
        }
    }

    pub(crate) fn append_provider_stderr(&mut self, name: &str, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let prefix = provider_stderr_prefix(name);
        let transcript = self.transcript_for_mut(name);
        let turn_start = current_turn_start(&transcript.entries);
        if let Some(TranscriptEntry::ToolCallCard {
            summary, output, ..
        }) = transcript.entries[turn_start..]
            .iter_mut()
            .rev()
            .find(|entry| {
                matches!(
                    entry,
                    TranscriptEntry::ToolCallCard { call_id, .. }
                        if is_open_provider_stderr_id(call_id, &prefix)
                )
            })
        {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(trimmed);
            let count = output.lines().count();
            let noun = if count == 1 { "line" } else { "lines" };
            *summary = format!("{count} {noun} · Ctrl+E to expand");
            return;
        }
        let call_id = next_provider_stderr_call_id(&transcript.entries, name);
        transcript.push(TranscriptEntry::ToolCallCard {
            call_id,
            kind: ToolKind::Other,
            name: "Provider stderr".into(),
            summary: "1 line · Ctrl+E to expand".into(),
            output: trimmed.to_owned(),
            ok: Some(true),
            exit_code: None,
            duration_ms: None,
            collapsed: true,
        });
    }

    fn finish_turn_provider_stderr(&mut self, name: &str, failed: bool) {
        let prefix = provider_stderr_prefix(name);
        let transcript = self.transcript_for_mut(name);
        let turn_start = current_turn_start(&transcript.entries);
        if let Some(TranscriptEntry::ToolCallCard {
            call_id,
            ok,
            collapsed,
            ..
        }) = transcript.entries[turn_start..]
            .iter_mut()
            .rev()
            .find(|entry| {
                matches!(
                    entry,
                    TranscriptEntry::ToolCallCard { call_id, .. }
                        if is_open_provider_stderr_id(call_id, &prefix)
                )
            })
        {
            if failed {
                *ok = Some(false);
                *collapsed = false;
            }
            call_id.push_str("-done");
        }
    }

    pub(crate) fn mark_provider_stderr_failed(&mut self, name: &str) {
        self.finish_turn_provider_stderr(name, true);
        pop_trailing_turn_error_notice(&mut self.transcript_for_mut(name).entries);
    }

    pub fn run_shell_command(&mut self, command: String) {
        let trimmed = command.trim().to_owned();
        if trimmed.is_empty() {
            self.notice = "Enter a shell command after `!`.".into();
            return;
        }
        let workspace = self
            .live
            .as_ref()
            .map(|live| live.workspace.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        if let Some(tx) = &self.bg_tx {
            events::spawn_shell_command(workspace, trimmed.clone(), tx.clone());
            self.notice = format!("Running `!{trimmed}`…");
        } else {
            let (tx, rx) = mpsc::channel();
            self.bg_tx = Some(tx.clone());
            self.bg_rx = Some(rx);
            events::spawn_shell_command(workspace, trimmed.clone(), tx);
            self.notice = format!("Running `!{trimmed}`…");
        }
    }

    pub fn refresh_autocomplete(&mut self) {
        let Some(trigger) = self.composer.active_trigger() else {
            self.autocomplete.close();
            return;
        };
        let candidates = match trigger.kind {
            TriggerKind::Command => crate::tui::build_slash_candidates(),
            TriggerKind::Mention => {
                let workspace = self
                    .live
                    .as_ref()
                    .map(|live| live.workspace.clone())
                    .unwrap_or_else(|| PathBuf::from("."));
                crate::tui::build_mention_candidates(&workspace, &self.crew)
            }
        };
        self.autocomplete.update(&trigger.query, &candidates);
    }

    pub fn paste(&mut self, text: &str) {
        if self.panel.is_some()
            || self.palette.is_open()
            || self.diff_modal.is_open()
            || self.vault_modal.is_some()
            || self.inbox_modal.is_some()
            || self.ledger_viewer.is_some()
        {
            return;
        }
        self.rail_focused = false;
        self.left_focused = false;
        self.editing = true;
        self.composer.handle_paste(text);
        self.input = self.composer.text().to_owned();
        self.refresh_autocomplete();
    }

    pub fn paste_from_clipboard(&mut self) {
        if let Some(modal) = &mut self.vault_modal {
            if modal.mode == VaultModalMode::PromptSecret {
                if let Ok(clipboard::ClipboardContent::Text(text)) = clipboard::read_clipboard() {
                    let clean: String = text
                        .chars()
                        .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
                        .collect();
                    modal.secret_input.push_str(&clean);
                    modal.error = None;
                }
            }
            return;
        }
        if let Some(modal) = &mut self.inbox_modal {
            if let Ok(clipboard::ClipboardContent::Text(text)) = clipboard::read_clipboard() {
                if modal.explain_mode {
                    modal.explain_note.push_str(&text);
                } else {
                    modal.write_in.push_str(&text);
                }
            }
            return;
        }
        if self.panel.is_some()
            || self.palette.is_open()
            || self.diff_modal.is_open()
            || self.ledger_viewer.is_some()
        {
            return;
        }
        let state_root = self
            .live
            .as_ref()
            .and_then(|live| live.profile_root.clone());
        match clipboard::read_clipboard() {
            Ok(clipboard::ClipboardContent::ImagePng(png)) => {
                match clipboard::save_clipboard_png(&png, state_root.as_deref()) {
                    Ok(saved) => self.attach_saved_image(saved),
                    Err(err) => self.notice = format!("Cannot attach clipboard image: {err}"),
                }
            }
            Ok(clipboard::ClipboardContent::ImageFile(path)) => {
                match clipboard::stage_image_file(&path, state_root.as_deref()) {
                    Ok(saved) => self.attach_saved_image(saved),
                    Err(err) => self.notice = format!("Cannot attach image file: {err}"),
                }
            }
            Ok(clipboard::ClipboardContent::Text(text)) => {
                self.paste_text_or_image(&text);
            }
            Ok(clipboard::ClipboardContent::Empty) => {
                self.notice = "Clipboard is empty.".into();
            }
            Err(err) => {
                self.notice = format!("Clipboard read unavailable: {err}");
            }
        }
    }

    pub fn paste_text_or_image(&mut self, text: &str) {
        if let Some(modal) = &mut self.vault_modal {
            if modal.mode == VaultModalMode::PromptSecret {
                let clean: String = text
                    .chars()
                    .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
                    .collect();
                modal.secret_input.push_str(&clean);
                modal.error = None;
            }
            return;
        }
        if let Some(modal) = &mut self.inbox_modal {
            if modal.explain_mode {
                modal.explain_note.push_str(text);
            } else {
                modal.write_in.push_str(text);
            }
            return;
        }
        if self.panel.is_some()
            || self.palette.is_open()
            || self.diff_modal.is_open()
            || self.ledger_viewer.is_some()
        {
            return;
        }
        if let Some(image_path) = clipboard::detect_pasted_image_path(text) {
            let state_root = self
                .live
                .as_ref()
                .and_then(|live| live.profile_root.clone());
            match clipboard::stage_image_file(&image_path, state_root.as_deref()) {
                Ok(saved) => {
                    self.attach_saved_image(saved);
                    return;
                }
                Err(err) => {
                    self.notice = format!("Cannot attach image: {err}");
                    return;
                }
            }
        }
        self.paste(text);
    }

    fn attach_saved_image(&mut self, saved: clipboard::SavedImageAttachment) {
        self.rail_focused = false;
        self.left_focused = false;
        self.editing = true;
        let dims = saved
            .width
            .zip(saved.height)
            .map(|(w, h)| format!(" ({w}×{h})"))
            .unwrap_or_default();
        let att = self
            .composer
            .attach_image(saved.path, saved.mime_type, saved.label);
        self.input = self.composer.text().to_owned();
        self.refresh_autocomplete();
        self.notice = format!("Attached {}{dims}", att.label);
    }

    fn has_blocking_modal(&self) -> bool {
        self.vault_modal.is_some()
            || self.inbox_modal.is_some()
            || self.ledger_viewer.is_some()
            || self.panel.is_some()
            || self.palette.is_open()
            || self.diff_modal.is_open()
    }

    pub fn mouse_down(&mut self, col: u16, row: u16) {
        if self.has_blocking_modal() || self.autocomplete.is_open() {
            self.handle_click_single_canvas(col, row);
            return;
        }
        if self.view_tab == ViewTab::Chat {
            if let Some(button) = self.active_scroll().hit_test_popover(col, row) {
                match button {
                    SelectionButton::Quote => self.quote_active_selection(),
                    SelectionButton::Copy => self.copy_active_selection(),
                }
                return;
            }
            if rect_contains(self.transcript_area, col, row) {
                self.keyboard_select_mode = false;
                self.rail_focused = false;
                self.left_focused = false;
                self.active_scroll_mut().begin_selection(col, row);
                return;
            }
        }
        self.active_scroll_mut().clear_selection();
        self.keyboard_select_mode = false;
        self.handle_click_single_canvas(col, row);
    }

    pub fn mouse_drag(&mut self, col: u16, row: u16) {
        if self.has_blocking_modal() || self.view_tab != ViewTab::Chat {
            return;
        }
        self.active_scroll_mut().update_selection_drag(col, row);
    }

    pub fn mouse_up(&mut self, col: u16, row: u16) {
        if self.has_blocking_modal() || self.view_tab != ViewTab::Chat {
            return;
        }
        let was_dragging = self
            .active_scroll()
            .selection()
            .is_some_and(|sel| sel.dragging);
        if !was_dragging {
            return;
        }
        if self.active_scroll_mut().finish_selection(col, row) {
            self.keyboard_select_mode = false;
            return;
        }
        self.dispatch_transcript_click(col, row);
    }

    fn dispatch_transcript_click(&mut self, x: u16, y: u16) {
        if self.view_tab != ViewTab::Chat {
            return;
        }
        let name = self.crew[self.selected].name.clone();
        let hit_action = if name == specialists::COMMANDER {
            self.scroll.hit_test(x, y).cloned()
        } else {
            self.specialist_scrolls
                .get(&name)
                .and_then(|s| s.hit_test(x, y))
                .cloned()
        };
        if let Some(action) = hit_action {
            self.handle_transcript_hit(&name, action);
        }
    }

    fn quote_active_selection(&mut self) {
        let excerpt = self.active_scroll().extract_selection_text();
        self.active_scroll_mut().clear_selection();
        self.keyboard_select_mode = false;
        let Some(text) = excerpt else {
            return;
        };
        self.composer.insert_quote(&text);
        self.input = self.composer.text().to_owned();
        self.rail_focused = false;
        self.left_focused = false;
        self.editing = true;
        self.refresh_autocomplete();
        self.notice = "Quoted selection into prompt.".into();
    }

    fn copy_active_selection(&mut self) {
        let excerpt = self.active_scroll().extract_selection_text();
        self.active_scroll_mut().clear_selection();
        self.keyboard_select_mode = false;
        self.editing = true;
        let Some(text) = excerpt else {
            return;
        };
        match clipboard::copy_text(&text) {
            Ok(clipboard::CopyBackend::Osc52Only) => {
                self.notice = "Copied selection to terminal clipboard (OSC 52).".into();
            }
            Ok(_) => {
                self.notice = "Copied selection to clipboard.".into();
            }
            Err(error) => {
                self.notice = format!("Clipboard unavailable: {error}");
            }
        }
    }

    fn start_keyboard_selection(&mut self) {
        if self.view_tab != ViewTab::Chat {
            self.set_view_tab(ViewTab::Chat);
        }
        if self.keyboard_select_mode {
            self.keyboard_select_mode = false;
            self.active_scroll_mut().clear_selection();
            self.editing = true;
            self.notice = "Exited selection mode.".into();
            return;
        }
        let total = self.active_scroll().total_lines();
        if total == 0 {
            self.notice = "No transcript lines to select yet.".into();
            return;
        }
        let offset = self.active_scroll().offset();
        let vh = self.active_scroll().viewport_height().max(1);
        let line = offset
            .saturating_add(vh.saturating_sub(2))
            .min(total.saturating_sub(1));
        self.active_scroll_mut().set_selection(
            DocPos { line, col: 0 },
            DocPos { line, col: 1 },
            false,
        );
        self.keyboard_select_mode = true;
        self.rail_focused = false;
        self.left_focused = false;
        self.editing = false;
        self.notice =
            "Select mode: ↑↓←→ extend · Space anchor · Enter actions · q Quote · c Copy · Esc exit"
                .into();
    }

    fn handle_keyboard_selection_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl || alt {
            return false;
        }
        let total = self.active_scroll().total_lines();
        let max_line = total.saturating_sub(1);
        let max_col = self.transcript_area.width.saturating_sub(1) as usize;
        let current = self
            .active_scroll()
            .selection()
            .map(|s| (s.anchor, s.focus))
            .unwrap_or((
                DocPos {
                    line: self.active_scroll().offset().min(max_line),
                    col: 0,
                },
                DocPos {
                    line: self.active_scroll().offset().min(max_line),
                    col: 1,
                },
            ));
        let (mut anchor, mut focus) = current;

        match key.code {
            KeyCode::Esc => {
                self.keyboard_select_mode = false;
                self.active_scroll_mut().clear_selection();
                self.editing = true;
                self.notice.clear();
                return true;
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => {
                self.quote_active_selection();
                return true;
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                self.copy_active_selection();
                return true;
            }
            KeyCode::Enter => {
                self.keyboard_select_mode = false;
                self.active_scroll_mut().set_selection(anchor, focus, true);
                return true;
            }
            KeyCode::Char(' ') => {
                anchor = focus;
                let next_col = focus.col.saturating_add(1).min(max_col.max(1));
                focus.col = next_col;
                self.active_scroll_mut().set_selection(anchor, focus, false);
                return true;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                focus.line = focus.line.saturating_sub(1);
                if focus.line < self.active_scroll().offset() {
                    self.active_scroll_mut().scroll_up(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                focus.line = focus.line.saturating_add(1).min(max_line);
                let bottom_vis = self
                    .active_scroll()
                    .offset()
                    .saturating_add(self.active_scroll().viewport_height().saturating_sub(1));
                if focus.line > bottom_vis {
                    self.active_scroll_mut().scroll_down(1);
                }
            }
            KeyCode::Left | KeyCode::Char('h') => {
                focus.col = focus.col.saturating_sub(1);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                focus.col = focus.col.saturating_add(1).min(max_col.max(1));
            }
            KeyCode::Home => {
                focus.col = 0;
            }
            KeyCode::End => {
                focus.col = max_col.max(1);
            }
            _ => return false,
        }
        if anchor == focus {
            focus.col = focus.col.saturating_add(1);
        }
        self.active_scroll_mut().set_selection(anchor, focus, false);
        true
    }

    fn open_viewport_link(&mut self) {
        let links = self.active_scroll().links_in_viewport();
        let Some((_, target)) = links.last() else {
            self.notice = "No clickable links visible in chat.".into();
            return;
        };
        let target = target.clone();
        self.open_link_target(&target);
    }

    pub(crate) fn open_link_target(&mut self, target: &str) {
        let workspace = self.live.as_ref().map(|live| live.workspace.clone());
        let outcome = clipboard::open_external_or_copy(
            target,
            workspace.as_deref(),
            clipboard::open_with_desktop,
        );
        self.apply_open_outcome(target, outcome);
    }

    pub(crate) fn apply_open_outcome(
        &mut self,
        target: &str,
        outcome: io::Result<clipboard::OpenOutcome>,
    ) {
        match outcome {
            Ok(clipboard::OpenOutcome::Opened(_)) => self.notice = format!("Opened {target}"),
            Ok(clipboard::OpenOutcome::CopiedToTerminal(fallback)) => {
                self.pending_terminal_output.push(fallback.osc52);
                self.transcript.push(TranscriptEntry::SystemNotice {
                    level: NoticeLevel::Info,
                    text: fallback.notice.clone(),
                });
                self.notice = fallback.notice;
            }
            Err(error) => self.notice = format!("Cannot open {target}: {error}"),
        }
    }

    pub fn take_pending_terminal_output(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_terminal_output)
    }

    fn cancel_vault_modal(&mut self) {
        let Some(mut modal) = self.vault_modal.take() else {
            return;
        };
        modal.secret_input.clear();
        if let Some(req_id) = modal.request_id {
            if let Some(ui_bridge) = self
                .live
                .as_ref()
                .and_then(|live| live.bridge.as_deref())
                .and_then(bridge::LoopbackBridge::ui_bridge)
            {
                ui_bridge.resolve_vault_request(
                    &req_id,
                    bridge::VaultRequestOutcome {
                        status: bridge::VaultRequestStatus::Cancelled,
                        name: modal.name,
                        namespace: modal.namespace,
                        sha256_8: None,
                    },
                );
            }
        }
        self.editing = true;
    }

    fn handle_vault_modal_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let Some(mode) = self.vault_modal.as_ref().map(|m| m.mode) else {
            return;
        };
        match mode {
            VaultModalMode::List => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.cancel_vault_modal();
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(modal) = &mut self.vault_modal {
                        modal.selected = modal.selected.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(modal) = &mut self.vault_modal {
                        let max_idx = modal.entries.len().saturating_sub(1);
                        modal.selected = modal.selected.saturating_add(1).min(max_idx);
                    }
                }
                KeyCode::Enter => {
                    if let Some(modal) = &mut self.vault_modal {
                        if let Some(entry) = modal.entries.get(modal.selected).cloned() {
                            modal.mode = VaultModalMode::PromptSecret;
                            modal.request_id = None;
                            modal.name = entry.name;
                            modal.namespace = entry.namespace;
                            modal.description = entry.description;
                            modal.secret_input.clear();
                            modal.error = None;
                        } else {
                            self.notice = "Run `/vault set NAME` to add a secret.".into();
                        }
                    }
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    let target = self
                        .vault_modal
                        .as_ref()
                        .and_then(|m| m.entries.get(m.selected))
                        .map(|e| (e.name.clone(), e.namespace.clone()));
                    if let Some((name, namespace)) = target {
                        let store = self.live.as_ref().and_then(|live| live.vault_store.clone());
                        if let Some(store) = store {
                            match store.delete(&name, Some(&namespace)) {
                                Ok(true) => {
                                    let refreshed = store.list(None).unwrap_or_default();
                                    if let Some(modal) = &mut self.vault_modal {
                                        modal.entries = refreshed;
                                        modal.selected = modal
                                            .selected
                                            .min(modal.entries.len().saturating_sub(1));
                                    }
                                    self.notice = format!("Deleted secret {namespace}/{name}.");
                                }
                                Ok(false) => {
                                    self.notice = format!("Secret {namespace}/{name} not found.");
                                }
                                Err(err) => {
                                    self.notice = format!("Vault delete failed: {err}");
                                }
                            }
                        }
                    }
                }
                _ => {}
            },
            VaultModalMode::PromptSecret => {
                if (ctrl && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')))
                    || (alt && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')))
                {
                    self.paste_from_clipboard();
                    return;
                }
                match key.code {
                    KeyCode::Esc => {
                        self.cancel_vault_modal();
                        self.notice = "Cancelled vault secret prompt.".into();
                    }
                    KeyCode::Backspace | KeyCode::Delete => {
                        if let Some(modal) = &mut self.vault_modal {
                            modal.secret_input.pop();
                            modal.error = None;
                        }
                    }
                    KeyCode::Enter => {
                        let Some(modal_snapshot) = self.vault_modal.as_ref().map(|m| {
                            (
                                m.request_id.clone(),
                                m.name.clone(),
                                m.namespace.clone(),
                                m.description.clone(),
                                Zeroizing::new(m.secret_input.clone()),
                            )
                        }) else {
                            return;
                        };
                        let (request_id, name, namespace, description, secret_val) = modal_snapshot;
                        if secret_val.is_empty() {
                            if let Some(modal) = &mut self.vault_modal {
                                modal.error = Some("Secret value cannot be empty.".into());
                            }
                            return;
                        }
                        let store = self
                            .live
                            .as_ref()
                            .and_then(|live| live.vault_store.clone())
                            .or_else(|| {
                                self.live
                                    .as_ref()
                                    .and_then(|live| live.profile_root.clone())
                                    .map(vault::VaultStore::open)
                            });
                        let Some(store) = store else {
                            if let Some(modal) = &mut self.vault_modal {
                                modal.error =
                                    Some("Vault store unavailable in preview mode.".into());
                            }
                            return;
                        };
                        match store.set(
                            &name,
                            secret_val,
                            Some(&namespace),
                            (!description.trim().is_empty()).then_some(description.as_str()),
                        ) {
                            Ok(meta) => {
                                if let Some(mut closed) = self.vault_modal.take() {
                                    closed.secret_input.clear();
                                }
                                if let Some(req_id) = request_id {
                                    if let Some(ui_bridge) = self
                                        .live
                                        .as_ref()
                                        .and_then(|live| live.bridge.as_deref())
                                        .and_then(bridge::LoopbackBridge::ui_bridge)
                                    {
                                        ui_bridge.resolve_vault_request(
                                            &req_id,
                                            bridge::VaultRequestOutcome {
                                                status: bridge::VaultRequestStatus::Saved,
                                                name: meta.name.clone(),
                                                namespace: meta.namespace.clone(),
                                                sha256_8: Some(meta.sha256_8.clone()),
                                            },
                                        );
                                    }
                                }
                                self.editing = true;
                                self.notice = format!(
                                    "Saved secret {}/{} (sha256:{}).",
                                    meta.namespace, meta.name, meta.sha256_8
                                );
                            }
                            Err(err) => {
                                if let Some(modal) = &mut self.vault_modal {
                                    modal.error = Some(err.to_string());
                                }
                            }
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        if let Some(modal) = &mut self.vault_modal {
                            modal.secret_input.push(c);
                            modal.error = None;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn scroll_mouse(&mut self, col: u16, row: u16, delta: isize) {
        if let Some(modal) = &mut self.vault_modal {
            if modal.mode == VaultModalMode::List && !modal.entries.is_empty() {
                let max_idx = modal.entries.len().saturating_sub(1);
                if delta < 0 {
                    modal.selected = modal.selected.saturating_sub(delta.unsigned_abs());
                } else if delta > 0 {
                    modal.selected = modal.selected.saturating_add(delta as usize).min(max_idx);
                }
            }
            return;
        }
        if let Some(modal) = &mut self.inbox_modal {
            if delta < 0 {
                modal.scroll = modal.scroll.saturating_sub(delta.unsigned_abs() as u16);
            } else if delta > 0 {
                modal.scroll = modal.scroll.saturating_add(delta as u16);
            }
            return;
        }
        if let Some(viewer) = &mut self.ledger_viewer {
            if delta < 0 {
                viewer.scroll = viewer.scroll.saturating_sub(delta.unsigned_abs() as u16);
            } else if delta > 0 {
                viewer.scroll = viewer.scroll.saturating_add(delta as u16);
            }
            return;
        }
        if self.panel.is_some() {
            self.panel_scroll(delta);
            return;
        }
        if self.palette.is_open() {
            self.palette.handle_scroll(delta);
            return;
        }
        if self.diff_modal.is_open() {
            self.diff_modal.handle_scroll(delta);
            return;
        }
        if rect_contains(self.transcript_area, col, row) {
            let scroll = self.active_scroll_mut();
            if delta < 0 {
                scroll.scroll_up(delta.unsigned_abs());
            } else if delta > 0 {
                scroll.scroll_down(delta as usize);
            }
        }
    }

    pub(crate) fn handle_key_single_canvas(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if ctrl && key.code == KeyCode::Char('q') {
            self.interrupt_all_runs();
            self.quit = true;
            return;
        }
        if ctrl && key.code == KeyCode::Char('c') {
            if self.vault_modal.is_some() {
                self.cancel_vault_modal();
                return;
            }
            if self.inbox_modal.is_some() {
                let _ = self.save_inbox_draft();
                self.inbox_modal = None;
                self.editing = self.view_tab == ViewTab::Chat;
                return;
            }
            if self.ledger_viewer.is_some() {
                self.close_ledger_document();
                self.editing = self.view_tab == ViewTab::Chat;
                return;
            }
            if self.panel.is_some() {
                self.panel = None;
                self.editing = true;
                return;
            }
            if self.palette.is_open() {
                self.palette.close();
                self.editing = true;
                return;
            }
            if self.diff_modal.is_open() {
                self.diff_modal.close();
                self.editing = true;
                return;
            }
            if self.view_tab == ViewTab::Chat && self.active_scroll().has_selection() {
                self.copy_active_selection();
                return;
            }
            if !self.composer.is_empty() && !self.ctrl_c_armed_active() {
                self.composer.clear();
                self.input.clear();
                self.autocomplete.close();
                self.ctrl_c_armed_at = Some(Instant::now());
                self.notice = "Input cleared · press Ctrl+C again to quit".into();
                return;
            }
            self.interrupt_all_runs();
            self.quit = true;
            return;
        }

        if self.vault_modal.is_some() {
            self.handle_vault_modal_key(key);
            return;
        }

        if self.inbox_modal.is_some() {
            if (ctrl || alt) && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
                self.paste_from_clipboard();
            } else {
                let _ = self.handle_inbox_modal_key(key);
            }
            return;
        }

        if self.ledger_viewer.is_some() && self.handle_ledger_viewer_key(key) {
            return;
        }

        if self.panel.is_some() {
            self.panel_key(key);
            return;
        }

        if self.palette.is_open() {
            match self.palette.handle_key(key) {
                PaletteAction::Executed(id) => self.execute_palette_action(&id),
                PaletteAction::Closed => self.editing = true,
                PaletteAction::None => {}
            }
            return;
        }

        if self.diff_modal.is_open() {
            match self.diff_modal.handle_key(key) {
                DiffModalAction::CopyDiff => {
                    let text = self.diff_modal.diff_text().to_owned();
                    match clipboard::copy_text(&text) {
                        Ok(clipboard::CopyBackend::Osc52Only) => {
                            self.notice = "Copied diff to terminal clipboard (OSC 52).".into();
                        }
                        Ok(_) => self.notice = "Copied diff to clipboard.".into(),
                        Err(err) => self.notice = format!("Clipboard unavailable: {err}"),
                    }
                }
                DiffModalAction::Closed => self.editing = true,
                DiffModalAction::None => {}
            }
            return;
        }

        if self.view_tab == ViewTab::Chat && self.active_scroll().popover_open() {
            match key.code {
                KeyCode::Char('q') | KeyCode::Char('Q') if !ctrl && !alt => {
                    self.quote_active_selection();
                    return;
                }
                KeyCode::Char('c') | KeyCode::Char('C') if !ctrl && !alt => {
                    self.copy_active_selection();
                    return;
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                    self.active_scroll_mut().toggle_popover_button();
                    return;
                }
                KeyCode::Enter => {
                    let focused = self
                        .active_scroll()
                        .selection()
                        .map(|s| s.focused_button)
                        .unwrap_or(SelectionButton::Quote);
                    match focused {
                        SelectionButton::Quote => self.quote_active_selection(),
                        SelectionButton::Copy => self.copy_active_selection(),
                    }
                    return;
                }
                KeyCode::Esc => {
                    self.active_scroll_mut().clear_selection();
                    self.keyboard_select_mode = false;
                    self.editing = true;
                    return;
                }
                _ => {
                    self.active_scroll_mut().clear_selection();
                    self.keyboard_select_mode = false;
                }
            }
        }

        if self.keyboard_select_mode
            && self.view_tab == ViewTab::Chat
            && self.handle_keyboard_selection_key(key)
        {
            return;
        }

        if self.handle_view_key(key) {
            return;
        }

        if self.leader_armed_active() {
            self.leader_armed_at = None;
            match key.code {
                KeyCode::Char('e') => return self.request_external_editor(),
                KeyCode::Char('d') => return self.open_diff_viewer(None),
                KeyCode::Char('b') => {
                    self.rail_open = !self.rail_open;
                    return;
                }
                KeyCode::Char('c') => return self.clear_active_transcript(),
                KeyCode::Char('m') => return self.select_profile(),
                _ => {}
            }
        }

        if alt && !ctrl && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
            self.paste_from_clipboard();
            return;
        }

        if ctrl && !alt {
            match key.code {
                KeyCode::Char('S') | KeyCode::Char('s') if shift => {
                    self.start_keyboard_selection();
                    return;
                }
                KeyCode::Char('o') | KeyCode::Char('O') => {
                    self.open_viewport_link();
                    return;
                }
                KeyCode::Char('v') | KeyCode::Char('V') => {
                    self.paste_from_clipboard();
                    return;
                }
                KeyCode::Char('p') => {
                    self.open_command_palette();
                    return;
                }
                KeyCode::Char('k') if self.composer.is_empty() => {
                    self.open_command_palette();
                    return;
                }
                KeyCode::Char('b') => {
                    self.rail_open = !self.rail_open;
                    if !self.rail_open {
                        self.rail_focused = false;
                    }
                    return;
                }
                KeyCode::Char('y') => {
                    self.copy_latest_reply();
                    return;
                }
                KeyCode::Char('x') => {
                    self.leader_armed_at = Some(Instant::now());
                    self.notice = format!(
                        "Leader Ctrl+X: e $EDITOR · d diff · b rail · m profile · {}",
                        crate::editor::OPEN_FILE_HINT
                    );
                    return;
                }
                KeyCode::Char('l') => {
                    self.clear_active_transcript();
                    return;
                }
                KeyCode::Char('d') => {
                    self.active_scroll_mut().half_page_down();
                    return;
                }
                KeyCode::Char('u') if self.composer.is_empty() => {
                    self.active_scroll_mut().half_page_up();
                    return;
                }
                KeyCode::Char('e')
                    if self.composer.is_empty()
                        || self.composer.cursor() == self.composer.text().len() =>
                {
                    self.toggle_latest_expand();
                    return;
                }
                KeyCode::Char('n') => {
                    self.rail_focused = false;
                    self.editing = true;
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::F(2) => return self.select_profile(),
            KeyCode::F(3) => return self.open_settings(),
            KeyCode::F(4) => return self.abandon_continuation(),
            KeyCode::F(6) => return self.request_update(),
            KeyCode::F(7) => return self.toggle_settled_drawer(),
            KeyCode::PageUp => {
                self.active_scroll_mut().page_up();
                return;
            }
            KeyCode::PageDown => {
                self.active_scroll_mut().page_down();
                return;
            }
            KeyCode::Esc => {
                if self.active_scroll().has_selection() {
                    self.active_scroll_mut().clear_selection();
                    self.keyboard_select_mode = false;
                    return;
                }
                if self.autocomplete.is_open() {
                    self.autocomplete.close();
                    return;
                }
                if self.rail_focused {
                    self.rail_focused = false;
                    self.editing = true;
                    return;
                }
                if self.mission_running() {
                    if self.esc_armed_active() {
                        self.esc_armed_at = None;
                        self.interrupt_all_runs();
                        self.notice = "Cancelled active mission.".into();
                    } else {
                        self.esc_armed_at = Some(Instant::now());
                        self.notice = "Press Esc again to cancel active turn.".into();
                    }
                    return;
                }
                if self.selected > 0 {
                    self.select_member_thread(0);
                    return;
                }
                self.notice.clear();
                return;
            }
            KeyCode::Tab => {
                if self.autocomplete.is_open() {
                    if self.autocomplete.apply_to(&mut self.composer) {
                        self.input = self.composer.text().to_owned();
                        self.refresh_autocomplete();
                    }
                    return;
                }
                if self.rail_open {
                    self.rail_focused = !self.rail_focused;
                    self.editing = !self.rail_focused;
                    return;
                }
            }
            _ => {}
        }

        if self.rail_focused {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.move_rail_focus(false);
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.move_rail_focus(true);
                    return;
                }
                KeyCode::Home => {
                    self.rail_change_focus = None;
                    self.select_member_thread(0);
                    return;
                }
                KeyCode::Enter => {
                    if let Some(index) = self.focused_change_index() {
                        self.open_change_entry(index);
                        return;
                    }
                    self.rail_focused = false;
                    self.editing = true;
                    return;
                }
                KeyCode::Char('d') => {
                    self.open_diff_viewer(None);
                    return;
                }
                KeyCode::Char('p') => {
                    self.open_pr(None, false);
                    return;
                }
                _ => {
                    self.rail_focused = false;
                    self.rail_change_focus = None;
                    self.editing = true;
                }
            }
        }

        if self.autocomplete.is_open() {
            match key.code {
                KeyCode::Up => {
                    self.autocomplete.move_up();
                    return;
                }
                KeyCode::Down => {
                    self.autocomplete.move_down();
                    return;
                }
                KeyCode::Enter
                    if key.modifiers.is_empty()
                        && self.autocomplete.inserts_mention_on_enter(&self.composer) =>
                {
                    if self.autocomplete.apply_to(&mut self.composer) {
                        self.input = self.composer.text().to_owned();
                        self.refresh_autocomplete();
                    }
                    return;
                }
                _ => {}
            }
        }

        self.editing = true;
        self.esc_armed_at = None;
        self.ctrl_c_armed_at = None;

        match self.composer.handle_key(key) {
            EditorAction::Submit { text, steer } => {
                self.autocomplete.close();
                self.input.clear();
                self.handle_composer_submit(text, steer);
            }
            EditorAction::OpenExternalEditor => {
                self.request_external_editor();
            }
            EditorAction::RecallQueued(_) => {
                self.input = self.composer.text().to_owned();
                self.refresh_autocomplete();
                self.notice = "Recalled queued message for editing.".into();
            }
            EditorAction::Changed => {
                self.input = self.composer.text().to_owned();
                self.refresh_autocomplete();
            }
            EditorAction::CursorMoved => self.refresh_autocomplete(),
            EditorAction::None => {}
        }
    }

    pub(crate) fn handle_composer_submit(&mut self, text: String, steer: bool) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        self.show_welcome = false;

        if !trimmed.starts_with('/') {
            if let Some((req_id, run_name)) = self.live.as_mut().and_then(|live| {
                let key = live.pending_prod_gates.keys().next()?.clone();
                let val = live.pending_prod_gates.remove(&key)?;
                Some((key, val))
            }) {
                if let Some(live) = &self.live {
                    if let Some(pos) = live.run_position(&run_name) {
                        let _ = live.runs[pos].mission.respond_permission(
                            &req_id,
                            false,
                            Some(trimmed),
                        );
                    }
                }
                self.transcript_for_mut(&run_name)
                    .resolve_prod_gate(&req_id);
                self.transcript_for_mut(&run_name)
                    .push_user(format!("[Steer decline] {trimmed}"), None);
                self.notice = "Declined ProdGate action with steering feedback.".into();
                return;
            }
        }

        if let Some(shell_cmd) = trimmed.strip_prefix('!') {
            self.run_shell_command(shell_cmd.to_owned());
            return;
        }

        if self.selected == 0
            && self.is_running(specialists::COMMANDER)
            && !trimmed.starts_with('/')
        {
            if steer {
                self.composer.push_queued(trimmed.to_owned());
                if let Some(live) = &self.live {
                    if let Some(pos) = live.run_position(specialists::COMMANDER) {
                        live.runs[pos].mission.interrupt();
                    }
                }
                self.notice = "Steering Commander with updated instruction…".into();
            } else {
                self.composer.push_queued(trimmed.to_owned());
                self.notice = "Queued follow-up (Alt+↑ to recall).".into();
            }
            return;
        }

        self.submit_text(trimmed.to_owned());
    }

    pub(crate) fn handle_click_single_canvas(&mut self, x: u16, y: u16) {
        if self.vault_modal.is_some() {
            let full_w = self.last_frame_width.max(80);
            let modal_rect = crate::tui::render::vault_modal_rect(Rect::new(0, 0, full_w, 40));
            if modal_rect.width > 0 && (x < modal_rect.x || x >= modal_rect.right()) {
                self.cancel_vault_modal();
            }
            return;
        }
        if self.inbox_modal.is_some() || self.ledger_viewer.is_some() {
            if let Some((_, hit)) = self
                .left_hits
                .iter()
                .find(|(rect, _)| rect_contains(*rect, x, y))
                .copied()
            {
                self.handle_tab_hit(hit);
            }
            return;
        }
        if self.panel.is_some() {
            self.panel_click(x, y);
            return;
        }
        if self.palette.is_open() {
            match self.palette.handle_click(x, y) {
                PaletteAction::Executed(id) => self.execute_palette_action(&id),
                PaletteAction::Closed => self.editing = true,
                PaletteAction::None => {}
            }
            return;
        }
        if self.diff_modal.is_open() {
            if self.diff_modal.handle_click(x, y) == DiffModalAction::Closed {
                self.editing = true;
            }
            return;
        }
        if self.autocomplete.is_open() && self.autocomplete.handle_click(x, y, &mut self.composer) {
            self.input = self.composer.text().to_owned();
            self.refresh_autocomplete();
            return;
        }
        if self.view_tab == ViewTab::Chat {
            if let Some(button) = self.active_scroll().hit_test_popover(x, y) {
                match button {
                    SelectionButton::Quote => self.quote_active_selection(),
                    SelectionButton::Copy => self.copy_active_selection(),
                }
                return;
            }
        }

        let point = Position::new(x, y);
        if self.settings_area.contains(point) {
            self.open_settings();
            return;
        }
        if self.palette_area.contains(point) {
            self.open_command_palette();
            return;
        }
        if self.update_area.contains(point) {
            self.request_update();
            return;
        }
        if self
            .live
            .as_ref()
            .is_some_and(|live| live.abandon_area.contains(point))
        {
            self.abandon_continuation();
            return;
        }
        if self.profile_area.contains(point) {
            self.select_profile();
            return;
        }
        if let Some((_, hit)) = self
            .focus_banner_hits
            .iter()
            .find(|(rect, _)| rect_contains(*rect, x, y))
            .copied()
        {
            match hit {
                FocusBannerHit::OpenDiff => self.open_diff_viewer(None),
                FocusBannerHit::OpenPr => self.open_pr(None, false),
                FocusBannerHit::BackToCommander => self.select_member_thread(0),
            }
            return;
        }
        if let Some((_, hit)) = self
            .welcome_hits
            .iter()
            .find(|(rect, _)| rect_contains(*rect, x, y))
            .copied()
        {
            match hit {
                WelcomeHit::OpenConnect => self.open_connect(panel::Origin::Direct),
                WelcomeHit::OpenSettings => self.open_settings(),
                WelcomeHit::DismissWelcome => self.show_welcome = false,
            }
            return;
        }
        if let Some((_, hit)) = self
            .left_hits
            .iter()
            .find(|(rect, _)| rect_contains(*rect, x, y))
            .copied()
        {
            self.handle_tab_hit(hit);
            return;
        }
        if let Some((_, hit)) = self
            .rail_hits
            .iter()
            .find(|(rect, _)| rect_contains(*rect, x, y))
            .copied()
        {
            match hit {
                RailHit::ToggleRail => {
                    self.rail_open = !self.rail_open;
                    self.rail_focused = false;
                    self.editing = true;
                }
                RailHit::SelectMember(idx) => {
                    self.select_member_thread(idx);
                    self.rail_focused = false;
                    self.editing = true;
                }
                RailHit::ToggleSettled => self.toggle_settled_drawer(),
                RailHit::OpenDiff => self.open_diff_viewer(None),
                RailHit::OpenPr => self.open_pr(None, false),
                RailHit::OpenSettings => self.open_settings(),
                RailHit::OpenConnect(provider) => {
                    match self.live.as_ref().and_then(|live| {
                        live.profiles
                            .iter()
                            .position(|profile| profile.provider == provider)
                    }) {
                        Some(index) => self.open_subscription(index, false),
                        None => self.open_settings(),
                    }
                }
            }
            return;
        }
        if self.input_area.contains(point) {
            self.rail_focused = false;
            self.editing = true;
            return;
        }

        self.dispatch_transcript_click(x, y);
    }

    fn handle_transcript_hit(&mut self, thread_name: &str, action: TranscriptHitAction) {
        match action {
            TranscriptHitAction::ToggleExpand { entry_index } => {
                self.transcript_for_mut(thread_name)
                    .toggle_expand_at_or_latest(Some(entry_index));
            }
            TranscriptHitAction::Connect {
                card_id,
                provider_or_tool,
            } => {
                self.transcript_for_mut(thread_name)
                    .resolve_connect_card(&card_id);
                if provider_or_tool.eq_ignore_ascii_case("github") {
                    self.notice = "Run `gh auth login` or open Settings (F3).".into();
                }
                self.open_connect(panel::Origin::Direct);
            }
            TranscriptHitAction::DismissConnect { card_id } => {
                self.transcript_for_mut(thread_name)
                    .resolve_connect_card(&card_id);
                self.notice = "Dismissed connection prompt.".into();
            }
            TranscriptHitAction::AllowProdGate { req_id } => {
                self.resolve_prod_gate(&req_id, thread_name, true);
            }
            TranscriptHitAction::DenyProdGate { req_id } => {
                self.resolve_prod_gate(&req_id, thread_name, false);
            }
            TranscriptHitAction::SelectDelegation { worker } => {
                if let Some(idx) = specialists::find(&self.crew, &worker) {
                    self.select_member_thread(idx);
                }
            }
            TranscriptHitAction::OpenLink { target } => self.open_link_target(&target),
        }
    }

    pub(crate) fn append_transcript_assistant_chunk(
        &mut self,
        thread_name: &str,
        speaker: &str,
        chunk: &str,
    ) {
        let transcript = self.transcript_for_mut(thread_name);
        if let Some(TranscriptEntry::AssistantMarkdown {
            speaker: current_speaker,
            markdown,
            ..
        }) = transcript.entries.last_mut()
        {
            if current_speaker == speaker {
                if !markdown.is_empty() && !markdown.ends_with('\n') {
                    markdown.push('\n');
                }
                markdown.push_str(chunk);
                return;
            }
        }
        transcript.push(TranscriptEntry::AssistantMarkdown {
            speaker: speaker.to_owned(),
            markdown: chunk.to_owned(),
            streaming: false,
        });
    }

    pub(crate) fn push_transcript_log_entry(
        &mut self,
        thread_name: &str,
        text: &str,
        at: Option<String>,
    ) {
        let (source, body) = text.split_once("  ").unwrap_or(("SYSTEM", text));
        let clean = body.trim();
        match source {
            "YOU" | "TASK" => {
                self.transcript_for_mut(thread_name)
                    .push(TranscriptEntry::UserMessage {
                        text: clean.to_owned(),
                        timestamp: at,
                        attachments: Vec::new(),
                    });
            }
            "SYSTEM" | "SNOOZED" => {
                let notice = format_routing_notice(clean);
                self.transcript_for_mut(thread_name)
                    .push(TranscriptEntry::SystemNotice {
                        level: if notice.contains("failed") || notice.contains("ERROR") {
                            NoticeLevel::Error
                        } else {
                            NoticeLevel::Info
                        },
                        text: notice,
                    });
            }
            other => {
                let transcript = self.transcript_for_mut(thread_name);
                if let Some(TranscriptEntry::AssistantMarkdown {
                    speaker,
                    markdown,
                    streaming: false,
                }) = transcript.entries.last_mut()
                {
                    if speaker == other {
                        if !markdown.is_empty() {
                            let prev_line = markdown.lines().last().unwrap_or("");
                            if legacy_line_needs_blank_separator(prev_line, clean) {
                                markdown.push_str("\n\n");
                            } else {
                                markdown.push('\n');
                            }
                        }
                        markdown.push_str(clean);
                        return;
                    }
                }
                transcript.push(TranscriptEntry::AssistantMarkdown {
                    speaker: other.to_owned(),
                    markdown: clean.to_owned(),
                    streaming: false,
                });
            }
        }
    }

    pub(crate) fn build_commander_prompt_text(&self, unit: &str) -> String {
        let Some(live) = &self.live else {
            return specialists::commander_prompt(
                self.log.iter().map(String::as_str),
                &self.crew,
                unit,
            );
        };
        let soul_text = live
            .soul_store
            .as_ref()
            .and_then(|store| store.read().ok())
            .unwrap_or_default();
        let gh_ctx = crate::github::gh_prompt_context(&self.github_status);
        let workers = specialists::roster_summary(&self.crew);
        let mut active_tools = vec![
            "spawn_worker",
            "message_worker",
            "read_worker",
            "list_workers",
            "interrupt_worker",
            "ask_user",
            "remember",
            "search_memory",
            "env_status",
            "inbox_list",
            "inbox_post",
            "inbox_submit_decision",
            "inbox_update_decision",
            "inbox_dismiss",
            "ledger_list",
            "ledger_record",
            "ledger_update",
            "ledger_read_doc",
            "ledger_append_doc",
            "ui_post_table",
            "ui_post_card",
        ];
        if live.vault_store.is_some() || live.bridge.as_deref().is_some_and(|b| b.vault().is_some())
        {
            active_tools.extend(["vault_list", "vault_check", "vault_request", "vault_delete"]);
        }
        if live.memory_store.is_some()
            || live.bridge.as_deref().is_some_and(|b| b.memory().is_some())
        {
            active_tools.extend([
                "memory_search",
                "memory_write",
                "memory_supersede",
                "memory_delete",
            ]);
        }
        if live.evolution_store.is_some()
            || live
                .bridge
                .as_deref()
                .is_some_and(|b| b.evolution().is_some())
        {
            active_tools.extend([
                "bot_scorecard",
                "bot_forge",
                "bot_record_feedback",
                "bot_evolve",
                "bot_decommission",
            ]);
        }
        if live.sim_store.is_some() || live.bridge.as_deref().is_some_and(|b| b.sim().is_some()) {
            active_tools.extend(crate::mcp::SIM_TOOLS);
        }
        if self.github_status.authenticated {
            active_tools.extend(["github_pr_*", "github_issue_*"]);
        }
        let tools_summary = active_tools.join(", ");
        let system = crate::soul::commander_system_prompt(
            &soul_text,
            &live.workspace,
            gh_ctx.as_deref(),
            Some(&workers),
            Some(&tools_summary),
        );
        let mut sections = vec![system];
        if !live.recent_shell_context.is_empty() {
            let shell_block = live
                .recent_shell_context
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n");
            sections.push(format!("Recent local shell output:\n{shell_block}"));
        }
        sections.push(format!("Operator: {unit}"));
        sections.join("\n\n")
    }

    pub(crate) fn refresh_usage_and_sync(&mut self) {
        if let Some(live) = &mut self.live {
            live.refresh_usage();
        }
        let running = self.is_running(specialists::COMMANDER);
        self.composer.set_running(running);
        if let Some(live) = &self.live {
            let idx = live.displayed_profile();
            if let Some(allowance) = live.allowances.get(idx) {
                let _ = (allowance.five, allowance.week, usage::now());
            }
        }
    }
}

pub(crate) const MAX_TEXT_ATTACHMENT_BYTES: u64 = 256 * 1024;

fn unquote_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(trimmed)
}

fn candidate_path(root: &Path, raw: &str) -> PathBuf {
    let raw = unquote_path(raw);
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

pub(crate) fn resolve_attachment_path(root: &Path, raw: &str) -> Result<PathBuf, String> {
    let candidate = candidate_path(root, raw);
    let path = std::fs::canonicalize(&candidate)
        .map_err(|error| format!("Cannot attach `{}`: {error}", unquote_path(raw)))?;
    if !path.is_file() {
        return Err(format!(
            "Cannot attach `{}`: not a regular file",
            unquote_path(raw)
        ));
    }
    Ok(path)
}

pub(crate) fn resolve_workspace_file(root: &Path, raw: &str) -> Result<PathBuf, String> {
    let shown = unquote_path(raw);
    if shown.is_empty() {
        return Err(specialists::OPEN_USAGE.into());
    }
    let workspace = std::fs::canonicalize(root)
        .map_err(|error| format!("Cannot open `{shown}`: workspace unavailable ({error})"))?;
    let path = std::fs::canonicalize(candidate_path(root, raw))
        .map_err(|_| format!("Cannot open `{shown}`: file not found in workspace"))?;
    if !path.starts_with(&workspace) {
        return Err(format!(
            "Cannot open `{shown}`: path is outside the workspace"
        ));
    }
    if !path.is_file() {
        return Err(format!("Cannot open `{shown}`: not a regular file"));
    }
    Ok(path)
}

fn display_relative(root: &Path, path: &Path) -> String {
    let relative = std::fs::canonicalize(root)
        .ok()
        .and_then(|root| path.strip_prefix(root).ok().map(Path::to_path_buf));
    match relative {
        Some(relative) if !relative.as_os_str().is_empty() => relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        _ => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
    }
}

pub(crate) fn read_text_attachment(path: &Path) -> Result<String, String> {
    let size = std::fs::metadata(path)
        .map_err(|error| error.to_string())?
        .len();
    if size > MAX_TEXT_ATTACHMENT_BYTES {
        return Err(format!(
            "file is {} KiB; the text attachment limit is {} KiB",
            size.div_ceil(1024),
            MAX_TEXT_ATTACHMENT_BYTES / 1024
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if bytes.contains(&0) {
        return Err("binary files cannot be attached as text".into());
    }
    String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8 text".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn change(status: &str, path: &str, added: u64, removed: u64) -> ChangedFile {
        ChangedFile {
            status: status.into(),
            path: path.into(),
            added,
            removed,
        }
    }

    #[test]
    fn workspace_relative_path_strips_the_workspace_and_normalizes_slashes() {
        let workspace = std::path::Path::new("/var/lib/openbot/ws");
        assert_eq!(
            workspace_relative_path(workspace, "/var/lib/openbot/ws/app.py"),
            "app.py"
        );
        assert_eq!(
            workspace_relative_path(workspace, "/var/lib/openbot/ws/src\\λ.rs"),
            "src/λ.rs"
        );
        assert_eq!(
            workspace_relative_path(workspace, "./test_app.py"),
            "test_app.py"
        );
        assert_eq!(
            workspace_relative_path(workspace, "/var/lib/openbot/wsx/app.py"),
            "/var/lib/openbot/wsx/app.py"
        );
        assert_eq!(
            workspace_relative_path(
                std::path::Path::new("C:\\work\\repo"),
                "C:\\work\\repo\\app.py"
            ),
            "app.py"
        );
    }

    #[test]
    fn change_row_paths_keep_the_file_name_when_truncated() {
        use crate::tui::render::truncate_path_width;
        assert_eq!(truncate_path_width("app.py", 10), "app.py");
        assert_eq!(
            truncate_path_width("src/tui/λ_render.rs", 12),
            "…λ_render.rs"
        );
        assert_eq!(truncate_path_width("abc", 1), "…");
    }

    #[test]
    fn merge_turn_changes_prefers_git_counts_and_never_duplicates_paths() {
        let turn = [
            change("A", "app.py", 0, 0),
            change("A", "test_app.py", 0, 0),
        ];
        let git = [
            change("M", "app.py", 4, 0),
            change("A", "test_app.py", 41, 0),
            change("M", "README", 1, 1),
        ];
        assert_eq!(
            merge_turn_changes(&turn, &git),
            [
                change("M", "app.py", 4, 0),
                change("A", "test_app.py", 41, 0),
                change("M", "README", 1, 1),
            ]
        );
        assert_eq!(merge_turn_changes(&[], &git), git);
        assert_eq!(merge_turn_changes(&turn, &[]), turn);
    }

    #[cfg(unix)]
    fn rail_text(app: &mut App) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[cfg(unix)]
    #[test]
    fn file_changed_events_store_relative_paths_and_refresh_live_counts() {
        use crate::specialists::tests::{git_repository, Scratch};
        use std::fs;
        let scratch = Scratch::new("changes-rail");
        let repository = scratch.0.join("ws");
        git_repository(&repository);
        crate::branches::tests::configure_identity(&repository);
        fs::write(repository.join("app.py"), "print('a')\n").unwrap();
        crate::branches::git(&repository, &["add", "app.py"]).unwrap();
        crate::branches::git(&repository, &["commit", "-qm", "App"]).unwrap();
        let appended: String = (0..4).map(|n| format!("print({n})\n")).collect();
        fs::write(repository.join("app.py"), format!("print('a')\n{appended}")).unwrap();
        let tests: String = (0..41).map(|n| format!("assert {n}\n")).collect();
        fs::write(repository.join("test_app.py"), tests).unwrap();

        let mut app = app_with_background_channel(None);
        app.live = Some(crate::Live::new(repository.clone(), Vec::new(), None));
        for (path, kind) in [
            ("app.py", PatchKind::Update),
            ("test_app.py", PatchKind::Add),
        ] {
            app.handle_normalized_event(
                specialists::COMMANDER,
                NormalizedEvent::FileChanged {
                    path: repository.join(path).to_string_lossy().into_owned(),
                    kind,
                },
            );
        }
        let paths: Vec<&str> = app.turn_changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["app.py", "test_app.py"]);

        let deadline = Instant::now() + Duration::from_secs(20);
        while app.git_snapshot.files.len() < 2 && Instant::now() < deadline {
            if let Some(Ok(event)) = app
                .bg_rx
                .as_ref()
                .map(|rx| rx.recv_timeout(Duration::from_millis(200)))
            {
                app.apply_background_event(event);
            }
        }
        assert_eq!(
            app.visible_changes(),
            [
                change("M", "app.py", 4, 0),
                change("A", "test_app.py", 41, 0)
            ]
        );
        let screen = rail_text(&mut app);
        let words = screen.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("CHANGES (2)"), "{screen}");
        assert!(words.contains("M app.py +4 -0"), "{screen}");
        assert!(words.contains("A test_app.py +41 -0"), "{screen}");
        assert!(!words.contains("+0 -0"), "{screen}");
        assert!(!screen.contains(&*repository.to_string_lossy()), "{screen}");
        assert!(app
            .git_snapshot
            .unified_diff
            .contains("diff --git a/test_app.py b/test_app.py"));
    }

    fn app_with_background_channel(last_check: Option<Instant>) -> App {
        let (tx, rx) = mpsc::channel();
        App {
            bg_tx: Some(tx),
            bg_rx: Some(rx),
            last_update_check: last_check,
            ..App::default()
        }
    }

    #[test]
    fn periodic_update_poll_due_only_after_interval_with_background_channel() {
        assert_eq!(UPDATE_POLL_INTERVAL, Duration::from_secs(10 * 60));

        let t0 = Instant::now();
        let before_due = t0 + UPDATE_POLL_INTERVAL - Duration::from_secs(1);
        let at_due = t0 + UPDATE_POLL_INTERVAL;

        let mut without_bg = App {
            last_update_check: Some(t0),
            ..App::default()
        };
        assert!(!without_bg.periodic_update_check_due_at(at_due));
        assert!(!without_bg
            .begin_periodic_update_check(at_due, |_| { panic!("must not spawn without bg_tx") }));

        let mut uninitialized_timer = app_with_background_channel(None);
        assert!(!uninitialized_timer.periodic_update_check_due_at(at_due));
        assert!(
            !uninitialized_timer.begin_periodic_update_check(at_due, |_| {
                panic!("must not spawn without last_update_check")
            })
        );

        let mut app = app_with_background_channel(Some(t0));
        app.notice = "Commander replied.".into();
        assert!(!app.periodic_update_check_due_at(t0));
        assert!(!app.periodic_update_check_due_at(before_due));
        assert!(!app.begin_periodic_update_check(before_due, |_| {
            panic!("must not spawn before interval elapses")
        }));

        assert!(app.periodic_update_check_due_at(at_due));
        let mut spawned = 0usize;
        let started = app.begin_periodic_update_check(at_due, |tx| {
            spawned += 1;
            tx.send(AppEvent::UpdateChecked(UpdateState::UpToDate {
                current: crate::update::CURRENT.to_owned(),
            }))
            .unwrap();
        });
        assert!(started);
        assert_eq!(spawned, 1);
        assert!(app.update_check_in_flight);
        assert!(!app.manual_update_check);
        assert_eq!(app.last_update_check, Some(at_due));
        assert_eq!(app.update_state, UpdateState::Checking);
        assert_eq!(app.notice, "Commander replied.");
        assert!(!app.periodic_update_check_due_at(at_due + UPDATE_POLL_INTERVAL));

        app.poll_background_events();
        assert!(!app.update_check_in_flight);
        assert_eq!(
            app.update_state,
            UpdateState::UpToDate {
                current: crate::update::CURRENT.to_owned()
            }
        );
        assert_eq!(app.notice, "Commander replied.");
        assert!(!app
            .periodic_update_check_due_at(at_due + UPDATE_POLL_INTERVAL - Duration::from_secs(1)));
        assert!(app.periodic_update_check_due_at(at_due + UPDATE_POLL_INTERVAL));
    }

    #[test]
    fn periodic_update_poll_respects_settings_env_and_debug_opt_outs() {
        let t0 = Instant::now();
        let at_due = t0 + UPDATE_POLL_INTERVAL;

        let mut app = app_with_background_channel(Some(t0));
        assert!(app.launch_update_check());
        assert_eq!(
            app.automatic_update_check_enabled(),
            !cfg!(debug_assertions)
        );
        if cfg!(debug_assertions) {
            assert!(!app.maybe_poll_periodic_update(at_due));
            assert!(!app.update_check_in_flight);
        }

        app.settings.check_for_updates = false;
        assert!(!app.launch_update_check());
        assert!(!app.automatic_update_check_enabled());
        assert!(!app.periodic_update_check_due_at(at_due));
        assert!(!app.begin_periodic_update_check(at_due, |_| {
            panic!("must not spawn when check_for_updates is false")
        }));

        app.settings.check_for_updates = true;
        app.launch.no_update_check = Some(OsString::from("1"));
        assert!(!app.launch_update_check());
        assert!(!app.automatic_update_check_enabled());
        assert!(!app.periodic_update_check_due_at(at_due));
        assert!(!app.begin_periodic_update_check(at_due, |_| {
            panic!("must not spawn when AGENT_COMMAND_NO_UPDATE_CHECK=1")
        }));
    }

    #[test]
    fn periodic_update_poll_guards_in_flight_checking_downloading_and_legacy_receiver() {
        let t0 = Instant::now();
        let at_due = t0 + UPDATE_POLL_INTERVAL;

        let mut in_flight = app_with_background_channel(Some(t0));
        in_flight.update_check_in_flight = true;
        assert!(!in_flight.periodic_update_check_due_at(at_due));
        assert!(!in_flight
            .begin_periodic_update_check(at_due, |_| { panic!("must not spawn while in flight") }));

        let mut checking = app_with_background_channel(Some(t0));
        checking.update_state = UpdateState::Checking;
        assert!(!checking.periodic_update_check_due_at(at_due));
        assert!(!checking
            .begin_periodic_update_check(at_due, |_| { panic!("must not spawn while Checking") }));

        let mut downloading = app_with_background_channel(Some(t0));
        downloading.update_state = UpdateState::Downloading { pct: 40 };
        assert!(!downloading.periodic_update_check_due_at(at_due));
        assert!(!downloading.begin_periodic_update_check(at_due, |_| {
            panic!("must not spawn while Downloading")
        }));

        let mut legacy = app_with_background_channel(Some(t0));
        let (_sender, receiver) = mpsc::channel();
        legacy.watch_updates(Some(receiver));
        legacy.update_state = UpdateState::Idle;
        assert!(!legacy.periodic_update_check_due_at(at_due));
        assert!(!legacy.begin_periodic_update_check(at_due, |_| {
            panic!("must not spawn while legacy update_receiver is active")
        }));
    }

    #[test]
    fn manual_update_check_resets_periodic_timer_and_prevents_overlap() {
        let t0 = Instant::now();
        let manual_at = t0 + Duration::from_secs(9 * 60);
        let retry_at = manual_at + Duration::from_secs(1);

        let mut app = app_with_background_channel(Some(t0));
        let mut spawns = 0usize;
        app.trigger_live_update_check_with(manual_at, |tx| {
            spawns += 1;
            tx.send(AppEvent::UpdateChecked(UpdateState::UpToDate {
                current: crate::update::CURRENT.to_owned(),
            }))
            .unwrap();
        });
        assert_eq!(spawns, 1);
        assert!(app.manual_update_check);
        assert!(app.update_check_in_flight);
        assert_eq!(app.last_update_check, Some(manual_at));
        assert_eq!(app.update_state, UpdateState::Checking);
        assert_eq!(app.notice, "Checking GitHub releases…");

        app.trigger_live_update_check_with(retry_at, |_| {
            spawns += 1;
        });
        assert_eq!(spawns, 1);
        assert_eq!(app.last_update_check, Some(retry_at));

        app.poll_background_events();
        assert!(!app.update_check_in_flight);
        assert!(!app.manual_update_check);
        assert_eq!(
            app.notice,
            format!("Up to date (v{})", crate::update::CURRENT)
        );
        assert!(!app.periodic_update_check_due_at(t0 + UPDATE_POLL_INTERVAL));
        assert!(!app.periodic_update_check_due_at(
            retry_at + UPDATE_POLL_INTERVAL - Duration::from_secs(1)
        ));
        assert!(app.periodic_update_check_due_at(retry_at + UPDATE_POLL_INTERVAL));

        app.update_state = UpdateState::Downloading { pct: 25 };
        app.notice = "Downloading update…".into();
        app.trigger_live_update_check_with(retry_at + UPDATE_POLL_INTERVAL, |_| {
            spawns += 1;
        });
        assert_eq!(spawns, 1);
        assert_eq!(app.update_state, UpdateState::Downloading { pct: 25 });
        assert_eq!(app.notice, "Downloading update…");
    }

    #[test]
    fn silent_periodic_available_updates_button_without_flicker_or_notice_clobber() {
        let t0 = Instant::now();
        let t1 = t0 + UPDATE_POLL_INTERVAL;
        let t2 = t1 + UPDATE_POLL_INTERVAL;

        let mut app = app_with_background_channel(Some(t0));
        app.update_state = UpdateState::UpToDate {
            current: crate::update::CURRENT.to_owned(),
        };
        app.notice = "Commander replied.".into();

        assert!(!app.update_button_visible());
        assert_eq!(app.update_button_label(120), None);

        let started = app.begin_periodic_update_check(t1, |tx| {
            tx.send(AppEvent::UpdateChecked(UpdateState::Available {
                tag: "v0.9.0".into(),
                current: crate::update::CURRENT.to_owned(),
            }))
            .unwrap();
        });
        assert!(started);
        assert_eq!(app.notice, "Commander replied.");

        app.poll_background_events();
        assert!(!app.update_check_in_flight);
        assert_eq!(app.update_available.as_deref(), Some("0.9.0"));
        assert!(app.update_button_visible());
        assert_eq!(
            app.update_button_label(80).as_deref(),
            Some("⬆ Update v0.9.0")
        );
        assert_eq!(
            app.update_button_label(120).as_deref(),
            Some("⬆ Update v0.9.0 (F6)")
        );
        assert_eq!(app.notice, "Commander replied.");

        let recheck_started = app.begin_periodic_update_check(t2, |tx| {
            tx.send(AppEvent::UpdateChecked(UpdateState::Available {
                tag: "v0.10.0".into(),
                current: crate::update::CURRENT.to_owned(),
            }))
            .unwrap();
        });
        assert!(recheck_started);
        assert!(app.update_check_in_flight);
        assert_eq!(
            app.update_state,
            UpdateState::Available {
                tag: "v0.9.0".into(),
                current: crate::update::CURRENT.to_owned(),
            }
        );
        assert!(app.update_button_visible());
        assert_eq!(
            app.update_button_label(120).as_deref(),
            Some("⬆ Update v0.9.0 (F6)")
        );
        assert_eq!(app.notice, "Commander replied.");

        app.poll_background_events();
        assert!(!app.update_check_in_flight);
        assert_eq!(app.update_available.as_deref(), Some("0.10.0"));
        assert!(app.update_button_visible());
        assert_eq!(
            app.update_button_label(120).as_deref(),
            Some("⬆ Update v0.10.0 (F6)")
        );
        assert_eq!(app.notice, "Commander replied.");
    }

    #[test]
    fn silent_failed_check_preserves_existing_available_and_notice() {
        let mut app = App {
            update_available: Some("0.9.0".into()),
            update_state: UpdateState::Available {
                tag: "v0.9.0".into(),
                current: crate::update::CURRENT.to_owned(),
            },
            update_check_in_flight: true,
            manual_update_check: false,
            notice: "Keep existing notice".into(),
            ..App::default()
        };

        app.apply_background_event(AppEvent::UpdateChecked(UpdateState::Failed(
            "temporarily offline".into(),
        )));

        assert!(!app.update_check_in_flight);
        assert_eq!(app.update_available.as_deref(), Some("0.9.0"));
        assert_eq!(
            app.update_state,
            UpdateState::Available {
                tag: "v0.9.0".into(),
                current: crate::update::CURRENT.to_owned(),
            }
        );
        assert!(app.update_button_visible());
        assert_eq!(
            app.update_button_label(120).as_deref(),
            Some("⬆ Update v0.9.0 (F6)")
        );
        assert_eq!(app.notice, "Keep existing notice");

        let mut no_prior = App {
            update_state: UpdateState::Checking,
            update_check_in_flight: true,
            manual_update_check: false,
            notice: "Keep existing notice".into(),
            ..App::default()
        };
        no_prior.apply_background_event(AppEvent::UpdateChecked(UpdateState::Failed(
            "offline".into(),
        )));
        assert!(!no_prior.update_check_in_flight);
        assert!(no_prior.update_available.is_none());
        assert_eq!(no_prior.update_state, UpdateState::Failed("offline".into()));
        assert!(!no_prior.update_button_visible());
        assert_eq!(no_prior.notice, "Keep existing notice");
    }

    #[test]
    fn late_update_checked_and_legacy_poll_never_clobber_downloading() {
        for late_state in [
            UpdateState::UpToDate {
                current: crate::update::CURRENT.to_owned(),
            },
            UpdateState::Available {
                tag: "v0.9.1".into(),
                current: crate::update::CURRENT.to_owned(),
            },
            UpdateState::Failed("network reset".into()),
        ] {
            let mut app = App {
                update_available: Some("0.9.0".into()),
                update_state: UpdateState::Downloading { pct: 60 },
                update_check_in_flight: true,
                manual_update_check: true,
                notice: "Updating…".into(),
                ..App::default()
            };
            app.apply_background_event(AppEvent::UpdateChecked(late_state));
            assert!(!app.update_check_in_flight);
            assert!(!app.manual_update_check);
            assert_eq!(app.update_state, UpdateState::Downloading { pct: 60 });
            assert_eq!(app.update_available.as_deref(), Some("0.9.0"));
            assert_eq!(
                app.update_button_label(120).as_deref(),
                Some("⬇ Updating 60%")
            );
            assert_eq!(app.notice, "Updating…");
        }

        let mut app = App {
            update_available: Some("0.9.0".into()),
            update_state: UpdateState::Downloading { pct: 60 },
            ..App::default()
        };
        let (sender, receiver) = mpsc::channel();
        app.watch_updates(Some(receiver));
        sender.send("9.9.9".into()).unwrap();
        app.poll_update();
        assert_eq!(app.update_state, UpdateState::Downloading { pct: 60 });
        assert_eq!(app.update_available.as_deref(), Some("0.9.0"));
        assert!(app.update_receiver.is_none());

        let mut in_flight_app = App {
            update_state: UpdateState::Checking,
            update_check_in_flight: true,
            ..App::default()
        };
        let (sender, receiver) = mpsc::channel::<String>();
        in_flight_app.watch_updates(Some(receiver));
        drop(sender);
        in_flight_app.poll_update();
        assert_eq!(in_flight_app.update_state, UpdateState::Checking);
        assert!(in_flight_app.update_receiver.is_none());
    }

    #[test]
    fn provider_stderr_cards_are_scoped_per_turn_and_never_glue_across_turns() {
        let mut app = App::default();
        app.transcript.push(TranscriptEntry::ToolCallCard {
            call_id: "stderr-Commander".into(),
            kind: ToolKind::Other,
            name: "Provider stderr".into(),
            summary: "1 line · Ctrl+E to expand".into(),
            output: "legacy prior session stderr".into(),
            ok: Some(true),
            exit_code: None,
            duration_ms: None,
            collapsed: true,
        });

        app.transcript.push_user("first turn", None);
        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::StderrLine("18:06 claude warning".into()),
        );
        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: false,
                error_code: None,
                final_text: String::new(),
            },
        );

        app.transcript.push_user("second turn", None);
        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::StderrLine("19:15 gemini warning".into()),
        );
        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::StderrLine("19:15 gemini fatal".into()),
        );
        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: true,
                error_code: Some(HealthCode::AgentFailed),
                final_text: "gemini failed".into(),
            },
        );

        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::StderrLine("third turn without user prompt".into()),
        );
        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: false,
                error_code: None,
                final_text: String::new(),
            },
        );

        app.transcript.push_user("fourth turn with no stderr", None);
        app.handle_normalized_event(
            specialists::COMMANDER,
            NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: true,
                error_code: Some(HealthCode::AgentFailed),
                final_text: "spawn failed".into(),
            },
        );

        let cards: Vec<(&str, &str, Option<bool>, bool)> = app
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::ToolCallCard {
                    call_id,
                    name,
                    output,
                    ok,
                    collapsed,
                    ..
                } if name == "Provider stderr" => {
                    Some((call_id.as_str(), output.as_str(), *ok, *collapsed))
                }
                _ => None,
            })
            .collect();

        assert_eq!(cards.len(), 4);
        assert_eq!(
            cards[0],
            (
                "stderr-Commander",
                "legacy prior session stderr",
                Some(true),
                true
            )
        );
        assert_eq!(
            cards[1],
            (
                "stderr-Commander-turn-1-done",
                "18:06 claude warning",
                Some(true),
                true
            )
        );
        assert_eq!(
            cards[2],
            (
                "stderr-Commander-turn-2-done",
                "19:15 gemini warning\n19:15 gemini fatal",
                Some(false),
                false
            )
        );
        assert_eq!(
            cards[3],
            (
                "stderr-Commander-turn-3-done",
                "third turn without user prompt",
                Some(true),
                true
            )
        );
    }

    #[test]
    fn failed_commander_turn_emits_single_error_notice_across_turn_finished_and_event_finished() {
        let workspace = std::env::temp_dir().join(format!(
            "agent-command-stderr-dedup-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&workspace).unwrap();

        let (mut mission, event_tx) = crate::mission::Mission::held();
        let (norm_tx, norm_rx) = mpsc::channel();
        mission.normalized = norm_rx;
        let mut live = crate::Live::new(workspace.clone(), Vec::new(), None);
        live.runs
            .push(crate::Run::new(specialists::COMMANDER, mission, false));

        let mut app = App {
            live: Some(live),
            ..App::default()
        };
        app.transcript.push_user("run task", None);

        let detail = "Provider exited with exit code: 1: client unsupported";
        norm_tx
            .send(NormalizedEvent::StderrLine("client unsupported".into()))
            .unwrap();
        norm_tx
            .send(NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: true,
                error_code: Some(HealthCode::AgentFailed),
                final_text: detail.into(),
            })
            .unwrap();
        event_tx
            .send(crate::mission::Event::Finished(Err(std::io::Error::other(
                detail,
            ))))
            .unwrap();

        app.poll_mission();

        let error_notices: Vec<&str> = app
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::SystemNotice {
                    level: NoticeLevel::Error,
                    text,
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(error_notices, vec![format!("Commander: {detail}")]);

        let stderr_cards: Vec<(&str, Option<bool>, bool)> = app
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::ToolCallCard {
                    call_id,
                    name,
                    ok,
                    collapsed,
                    ..
                } if name == "Provider stderr" => Some((call_id.as_str(), *ok, *collapsed)),
                _ => None,
            })
            .collect();
        assert_eq!(
            stderr_cards,
            vec![("stderr-Commander-turn-1-done", Some(false), false)]
        );

        let (mut ok_mission, ok_event_tx) = crate::mission::Mission::held();
        let (ok_norm_tx, ok_norm_rx) = mpsc::channel();
        ok_mission.normalized = ok_norm_rx;
        app.live.as_mut().unwrap().runs.push(crate::Run::new(
            specialists::COMMANDER,
            ok_mission,
            false,
        ));
        app.transcript.push_user("exit zero error", None);
        ok_norm_tx
            .send(NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: true,
                error_code: Some(HealthCode::AgentFailed),
                final_text: "API error on exit 0".into(),
            })
            .unwrap();
        ok_event_tx
            .send(crate::mission::Event::Finished(Ok(())))
            .unwrap();
        app.poll_mission();

        let error_notices_after_ok: Vec<&str> = app
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::SystemNotice {
                    level: NoticeLevel::Error,
                    text,
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            error_notices_after_ok,
            vec![
                format!("Commander: {detail}"),
                "API error on exit 0".to_owned()
            ]
        );

        let (mut auth_mission, auth_event_tx) = crate::mission::Mission::held();
        let (auth_norm_tx, auth_norm_rx) = mpsc::channel();
        auth_mission.normalized = auth_norm_rx;
        app.live.as_mut().unwrap().runs.push(crate::Run::new(
            specialists::COMMANDER,
            auth_mission,
            false,
        ));
        app.transcript.push_user("auth failure turn", None);
        auth_norm_tx
            .send(NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: true,
                error_code: Some(HealthCode::AgentAuth),
                final_text: "reauth required".into(),
            })
            .unwrap();
        auth_event_tx
            .send(crate::mission::Event::Finished(Err(std::io::Error::other(
                "reauth required",
            ))))
            .unwrap();
        app.poll_mission();

        let connect_cards = app
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, TranscriptEntry::InlineConnectCard { .. }))
            .count();
        assert_eq!(connect_cards, 1);

        app.handle_normalized_event(
            "builder",
            NormalizedEvent::TurnFinished {
                interrupted: false,
                is_error: true,
                error_code: Some(HealthCode::AgentFailed),
                final_text: "specialist error".into(),
            },
        );
        let specialist_errors: Vec<&str> = app
            .transcript_for_mut("builder")
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::SystemNotice {
                    level: NoticeLevel::Error,
                    text,
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(specialist_errors, vec!["specialist error"]);

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn connection_summary_maps_antigravity_auth_methods_and_mention_label_is_agy() {
        for (method, expected) in [
            ("oauth-personal", "default · google"),
            ("oauth-business", "default · enterprise"),
            ("agent-platform", "default · vertex"),
            ("gemini-api-key", "default · api"),
        ] {
            let app = App {
                auth_detections: vec![crate::auth::AuthDetection {
                    provider: Provider::Gemini,
                    logged_in: true,
                    auth_method: Some(method.into()),
                    account: None,
                    tier: None,
                    api_provider: None,
                    config_dir: None,
                    warning: None,
                }],
                ..App::default()
            };
            assert_eq!(
                app.connection_summary(Provider::Gemini),
                (true, expected.to_owned()),
                "{method}"
            );
        }

        let mentions = crate::tui::build_mention_candidates(std::path::Path::new("."), &[]);
        let gemini_mention = mentions
            .iter()
            .find(|item| item.value == "gemini")
            .expect("@gemini mention");
        assert_eq!(gemini_mention.detail, "Route turn to Gemini (agy)");

        let profile = crate::auth::Profile::system_default(
            std::env::temp_dir().join("ac-nan-badge"),
            Provider::Gemini,
        );
        let mut live = crate::Live::new(std::env::temp_dir(), vec![profile], None);
        live.allowances = vec![usage::Allowance {
            five: Some(f64::NAN),
            week: Some(f64::INFINITY),
            reset_in: None,
            latched: false,
            stale: false,
        }];
        let app = App {
            live: Some(live),
            ..App::default()
        };
        assert_eq!(app.top_bar_quota_badge(), None);
        assert!(is_session_not_found_error(
            "warning: conversation \"184b62a6\" not found"
        ));
    }

    #[test]
    fn mouse_drag_selection_and_popover_quote_copy_and_keyboard_parity_work() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = App {
            show_welcome: false,
            ..App::default()
        };
        app.transcript.push_user("Show status", None);
        app.transcript.push(TranscriptEntry::AssistantMarkdown {
            speaker: "Commander".into(),
            markdown: "Highlight this exact sentence for quoting.".into(),
            streaming: false,
        });

        let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buf = terminal.backend().buffer().clone();

        let target_row = (0..28u16)
            .find(|&y| {
                let row: String = (0..100u16).map(|x| buf[(x, y)].symbol()).collect();
                row.contains("Highlight this exact")
            })
            .expect("assistant row visible");
        let start_col = (0..90u16)
            .find(|&x| {
                let slice: String = (0..5u16)
                    .map(|d| buf[(x + d, target_row)].symbol())
                    .collect();
                slice == "exact"
            })
            .expect("exact col");
        let end_col = start_col + "exact sentence".len() as u16 - 1;

        app.mouse_down(start_col, target_row);
        app.mouse_drag(end_col, target_row);
        app.mouse_up(end_col, target_row);
        assert!(app.scroll.popover_open());
        assert_eq!(
            app.scroll.extract_selection_text().as_deref(),
            Some("exact sentence")
        );

        terminal.draw(|f| app.draw(f)).unwrap();
        let quote_rect = app.scroll.popover_rects().quote;
        assert!(quote_rect.width > 0);

        app.open_command_palette();
        terminal.draw(|f| app.draw(f)).unwrap();
        assert_eq!(app.scroll.popover_rects().container.width, 0);
        app.palette.close();
        terminal.draw(|f| app.draw(f)).unwrap();
        let quote_rect = app.scroll.popover_rects().quote;
        assert!(quote_rect.width > 0);

        app.mouse_down(quote_rect.x + 1, quote_rect.y);
        assert!(!app.scroll.popover_open());
        assert!(app.editing);
        assert!(app.composer.text().contains("> exact sentence"));

        app.composer.clear();
        app.input.clear();
        app.handle_key_single_canvas(KeyEvent::new(
            KeyCode::Char('S'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert!(app.keyboard_select_mode);
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.keyboard_select_mode);
        assert!(!app.scroll.has_selection());
    }

    #[test]
    fn paste_text_or_image_attaches_image_chip_and_renders_composer_badge() {
        use ratatui::{backend::TestBackend, Terminal};

        let dir =
            std::env::temp_dir().join(format!("ac-wave2c-img-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let state_root = dir.join("state");
        let img_path = dir.join("shot.png");
        let png = clipboard::encode_rgba_to_png(2, 2, &[0x44; 16]).unwrap();
        std::fs::write(&img_path, png).unwrap();

        let mut live = crate::Live::new(dir.clone(), Vec::new(), None);
        live.profile_root = Some(state_root);
        let mut app = App {
            live: Some(live),
            ..App::default()
        };
        app.paste_text_or_image(&img_path.to_string_lossy());
        assert_eq!(app.composer.images().len(), 1, "notice: {}", app.notice);
        assert!(app.composer.text().contains("[Image #1 · shot.png]"));

        for (w, h) in [(80, 24), (120, 40)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            let buf = terminal.backend().buffer();
            let text: String = (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("[Image #1 · shot.png]"), "{w}x{h}:\n{text}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_modal_masks_secret_input_and_saves_without_leaking_plaintext() {
        use ratatui::{backend::TestBackend, Terminal};

        let root =
            std::env::temp_dir().join(format!("ac-wave2c-vault-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let state_root = root.join("state");
        let store = vault::VaultStore::open(state_root.clone());
        let mut live = crate::Live::new(root.clone(), Vec::new(), None);
        live.profile_root = Some(state_root);
        live.vault_store = Some(store.clone());

        let mut app = App {
            live: Some(live),
            vault_modal: Some(crate::tui::tabs::VaultModalState {
                mode: VaultModalMode::PromptSecret,
                entries: Vec::new(),
                selected: 0,
                request_id: None,
                name: "API_TOKEN".into(),
                namespace: "global".into(),
                description: "Test secret".into(),
                secret_input: String::new(),
                error: None,
            }),
            ..App::default()
        };

        let raw_secret = "super-secret-value-9911";
        for ch in raw_secret.chars() {
            app.handle_key_single_canvas(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        for (w, h) in [(80, 24), (120, 40)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            let buf = terminal.backend().buffer();
            let rendered: String = (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(rendered.contains("Vault · Store Secret"), "{rendered}");
            assert!(rendered.contains("••••"), "{rendered}");
            assert!(
                !rendered.contains(raw_secret),
                "raw secret leaked into TUI buffer!"
            );
        }

        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.vault_modal.is_none(),
            "vault error: {:?}",
            app.vault_modal.as_ref().and_then(|m| m.error.as_deref())
        );
        assert!(!app.notice.contains(raw_secret));
        assert!(app.notice.contains("API_TOKEN"));
        assert!(app.notice.contains("sha256:"));
        let metas = store.list(None).unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].name, "API_TOKEN");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn right_rail_shows_bot_badges_and_graphic_slots_paint_before_skipping() {
        use crate::tui::graphics::InlineProtocol;
        use ratatui::{backend::TestBackend, buffer::CellDiffOption, Terminal};

        let root =
            std::env::temp_dir().join(format!("ac-wave2c-sixel-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let profile = crate::auth::Profile::system_default(root.clone(), Provider::Claude);
        let mut live = crate::Live::new(root.clone(), vec![profile], None);
        live.allowances = vec![usage::Allowance {
            five: Some(64.0),
            week: Some(40.0),
            reset_in: Some(3600),
            latched: false,
            stale: false,
        }];
        live.signed_in = vec![true];

        let mut app = App {
            live: Some(live),
            rail_open: true,
            ..App::default()
        };
        app.graphics.sixel = true;
        app.graphics.cell_px_measured = true;
        app.crew
            .push(specialists::Member::new("scout", "Research", None, None));
        app.crew.push(specialists::Member::new(
            "retired-bot",
            "Legacy",
            None,
            None,
        ));
        app.bot_badges.insert("scout".into(), "PROB".into());
        app.decommissioned_bots.insert("retired-bot".into());

        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buf = terminal.backend().buffer();
        let rail: String = (0..40u16)
            .map(|y| {
                (106..140u16)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rail.contains("scout"), "{rail}");
        assert!(rail.contains("[PROB]"), "{rail}");
        assert!(!rail.contains("retired-bot"), "{rail}");

        assert!(
            !app.pending_graphic_rings.is_empty(),
            "expected Sixel ring slot in left usage deck"
        );
        let slot = app.pending_graphic_rings[0].rect;
        assert!(slot.bottom() < 40);
        let surface = app.ui_palette.surface;
        let slot_cells = |buf: &ratatui::buffer::Buffer| -> Vec<(String, ratatui::style::Color, CellDiffOption)> {
            (slot.y..slot.bottom())
                .flat_map(|y| (slot.x..slot.right()).map(move |x| (x, y)))
                .map(|pos| {
                    let cell = &buf[pos];
                    (cell.symbol().to_owned(), cell.bg, cell.diff_option)
                })
                .collect()
        };
        let painted = |cells: &[(String, ratatui::style::Color, CellDiffOption)]| {
            cells.iter().all(|(symbol, bg, diff)| {
                symbol == " " && *bg == surface && *diff == CellDiffOption::None
            })
        };

        let mut frame_buffer = terminal.draw(|f| app.draw(f)).unwrap().buffer.clone();
        assert!(
            painted(&slot_cells(&frame_buffer)),
            "first frame paints surface"
        );
        let update = app.inline_ring_cache.diff_and_encode(
            &app.pending_graphic_rings,
            InlineProtocol::Sixel,
            app.graphics.cell_px,
        );
        assert_eq!(update.sequences.len(), 1);

        frame_buffer = terminal.draw(|f| app.draw(f)).unwrap().buffer.clone();
        assert!(
            slot_cells(&frame_buffer)
                .iter()
                .all(|(_, _, diff)| *diff == CellDiffOption::Skip),
            "steady-state frame skips displayed slot"
        );
        assert!(app
            .inline_ring_cache
            .diff_and_encode(
                &app.pending_graphic_rings,
                InlineProtocol::Sixel,
                app.graphics.cell_px,
            )
            .is_empty());

        app.inline_ring_cache.clear();
        frame_buffer = terminal.draw(|f| app.draw(f)).unwrap().buffer.clone();
        assert!(
            painted(&slot_cells(&frame_buffer)),
            "redraw repaints surface"
        );
        app.inline_ring_cache.diff_and_encode(
            &app.pending_graphic_rings,
            InlineProtocol::Sixel,
            app.graphics.cell_px,
        );

        app.open_settings();
        frame_buffer = terminal.draw(|f| app.draw(f)).unwrap().buffer.clone();
        assert!(
            app.pending_graphic_rings.is_empty(),
            "panel overlay must occlude graphic ring slots"
        );
        assert!(slot_cells(&frame_buffer)
            .iter()
            .all(|(_, _, diff)| *diff == CellDiffOption::None));
        app.inline_ring_cache
            .diff_and_encode(&[], InlineProtocol::Sixel, app.graphics.cell_px);

        app.panel = None;
        frame_buffer = terminal.draw(|f| app.draw(f)).unwrap().buffer.clone();
        assert!(
            painted(&slot_cells(&frame_buffer)),
            "uncovered slot repaints"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_loopback_bridge_skips_eager_claude_temp_config_creation() {
        fn has_claude_mcp_temp_file(dir: &std::path::Path) -> bool {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return false;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if has_claude_mcp_temp_file(&path) {
                        return true;
                    }
                } else if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("agent-command-mcp-claude-")
                {
                    return true;
                }
            }
            false
        }

        let root = std::env::temp_dir().join(format!(
            "ac-bridge-no-eager-mcp-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let workspace = root.join("work");
        let profile_root = root.join("profiles");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&profile_root).unwrap();
        let profile = crate::auth::Profile::system_default(profile_root.clone(), Provider::Codex);
        let mut live = crate::Live::new(workspace, vec![profile], None);
        live.profile_root = Some(profile_root.clone());
        let mut app = App {
            live: Some(live),
            ..App::default()
        };

        let first = app
            .ensure_loopback_bridge()
            .expect("loopback bridge starts");
        let second = app
            .ensure_loopback_bridge()
            .expect("loopback bridge reuses existing instance");
        assert_eq!(first.url(), second.url());
        assert!(!has_claude_mcp_temp_file(&profile_root));

        first.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ac-fu1-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rendered_text(app: &mut App, w: u16, h: u16) -> String {
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buf = terminal.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn typing_mention_opens_file_popup_and_tab_inserts_path() {
        let dir = temp_workspace("mention");
        std::fs::write(dir.join("app.py"), "print('hi')\n").unwrap();
        let mut app = App {
            live: Some(crate::Live::new(dir.clone(), Vec::new(), None)),
            ..App::default()
        };
        for ch in "Inspect @app".chars() {
            app.handle_key_single_canvas(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(app.autocomplete.is_open());
        assert_eq!(
            app.autocomplete
                .selected_item()
                .map(|item| item.value.as_str()),
            Some("app.py")
        );
        let screen = rendered_text(&mut app, 100, 30);
        assert!(screen.contains("@app.py"), "{screen}");
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.composer.text(), "Inspect @app.py ");
        assert!(!app.autocomplete.is_open());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mention_popup_follows_cursor_moves_and_enter_inserts_or_submits() {
        let dir = temp_workspace("mention-enter");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::write(dir.join("src/app.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("node_modules/pkg/app.js"), "x").unwrap();
        let mut app = App {
            live: Some(crate::Live::new(dir.clone(), Vec::new(), None)),
            ..App::default()
        };
        for ch in "see @src/ap now".chars() {
            app.handle_key_single_canvas(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(!app.autocomplete.is_open());
        for _ in 0.." now".len() {
            app.handle_key_single_canvas(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        assert!(app.autocomplete.is_open());
        let values: Vec<&str> = app
            .autocomplete
            .items()
            .iter()
            .map(|i| i.value.as_str())
            .collect();
        assert!(values.contains(&"src/app.rs"), "{values:?}");
        assert!(
            !values.iter().any(|v| v.contains("node_modules")),
            "{values:?}"
        );
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.composer.text(), "see @src/app.rs  now");
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.composer.clear();
        for ch in "@cla".chars() {
            app.handle_key_single_canvas(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(app.autocomplete.is_open());
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.autocomplete.is_open());
        assert_eq!(app.composer.text(), "@cla");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attach_command_adds_png_and_text_chips_and_reports_missing_paths() {
        let dir = temp_workspace("attach");
        let png = clipboard::encode_rgba_to_png(2, 2, &[0x22; 16]).unwrap();
        std::fs::write(dir.join("shot.png"), png).unwrap();
        std::fs::write(dir.join("app.py"), "print('hello')\nprint('bye')\n").unwrap();
        let mut live = crate::Live::new(dir.clone(), Vec::new(), None);
        live.profile_root = Some(dir.join("state"));
        let mut app = App {
            live: Some(live),
            ..App::default()
        };

        app.submit_text("/attach shot.png".into());
        assert_eq!(app.composer.images().len(), 1, "{}", app.notice);
        assert!(app.composer.text().contains("[Image #1 · shot.png]"));

        app.submit_text("/attach app.py".into());
        assert!(
            app.notice.contains("Attached app.py (2 lines)"),
            "{}",
            app.notice
        );
        assert_eq!(app.composer.file_attachments().count(), 1);
        assert!(app.composer.text().contains("[File #1 · app.py (2 lines)]"));
        let screen = rendered_text(&mut app, 120, 30);
        assert!(screen.contains("[Image #1 · shot.png]"), "{screen}");
        assert!(screen.contains("[File #1 · app.py"), "{screen}");

        app.composer.insert_str("explain");
        let submission = app.composer.take_submission_with_images().unwrap();
        assert_eq!(submission.images.len(), 1);
        assert!(submission.text.contains("Attached file `app.py`"));
        assert!(submission.text.contains("print('hello')"));
        assert!(!submission.text.contains("[File #1"));

        app.submit_text("/attach missing.txt".into());
        assert!(
            app.notice.contains("Cannot attach `missing.txt`"),
            "{}",
            app.notice
        );
        assert!(app.composer.is_empty());

        app.submit_text("/attach".into());
        assert!(app.notice.contains("/attach <path>"));
        assert!(app.notice.contains("Alt+V"));
        let hint = app.transcript.entries.iter().any(|entry| {
            matches!(entry, TranscriptEntry::SystemNotice { text, .. } if text.contains("app.py") && text.contains("Usage: /attach"))
        });
        assert!(hint);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn text_attachment_rejects_binary_and_oversized_files() {
        let dir = temp_workspace("attach-guard");
        std::fs::write(dir.join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
        let big = "x".repeat(MAX_TEXT_ATTACHMENT_BYTES as usize + 1);
        std::fs::write(dir.join("big.log"), big).unwrap();
        assert!(read_text_attachment(&dir.join("blob.bin"))
            .unwrap_err()
            .contains("binary"));
        assert!(read_text_attachment(&dir.join("big.log"))
            .unwrap_err()
            .contains("limit"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_ctrl_o_copies_url_with_osc52_and_explains_missing_opener() {
        let mut app = App::default();
        let url = "https://example.com/very/long/path?query=1";
        let outcome = clipboard::open_external_or_copy(url, None, |_| {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No such file or directory (os error 2)",
            ))
        });
        app.apply_open_outcome(url, outcome);
        let written = app.take_pending_terminal_output();
        assert_eq!(written.len(), 1);
        let encoded = clipboard::base64_encode(url.as_bytes());
        assert!(
            written[0].contains(&format!("]52;c;{encoded}")),
            "{:?}",
            written[0]
        );
        assert!(
            app.notice.contains("No desktop opener available"),
            "{}",
            app.notice
        );
        assert!(app.notice.contains("OSC 52"));
        assert!(app.notice.ends_with(url));
        assert!(app.transcript.entries.iter().any(|entry| {
            matches!(entry, TranscriptEntry::SystemNotice { text, .. } if text.contains(url))
        }));
        assert!(app.take_pending_terminal_output().is_empty());
    }

    #[test]
    fn open_command_and_enter_on_changes_queue_workspace_file_for_editor() {
        let dir = temp_workspace("open");
        std::fs::write(dir.join("app.py"), "print(1)\n").unwrap();
        let outside = temp_workspace("open-outside");
        std::fs::write(outside.join("secret.txt"), "x").unwrap();
        let mut app = App {
            live: Some(crate::Live::new(dir.clone(), Vec::new(), None)),
            ..App::default()
        };
        let expected = std::fs::canonicalize(dir.join("app.py")).unwrap();

        app.submit_text("/open app.py".into());
        assert_eq!(app.take_external_file_request(), Some(expected.clone()));
        assert!(app.take_external_editor_request().is_none());
        assert!(
            app.notice.contains("Opening app.py in $EDITOR"),
            "{}",
            app.notice
        );

        app.submit_text("/open missing.py".into());
        assert!(app.take_external_file_request().is_none());
        assert!(app.notice.contains("file not found"), "{}", app.notice);

        let escape = outside.join("secret.txt").to_string_lossy().into_owned();
        app.submit_text(format!("/open {escape}"));
        assert!(app.take_external_file_request().is_none());
        assert!(
            app.notice.contains("outside the workspace"),
            "{}",
            app.notice
        );

        app.submit_text("/open".into());
        assert!(app.notice.contains("Usage: /open PATH"), "{}", app.notice);

        app.turn_changes = vec![ChangedFile {
            status: "M".into(),
            path: "app.py".into(),
            added: 1,
            removed: 0,
        }];
        app.rail_open = true;
        app.rail_focused = true;
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.focused_change_index(), Some(0));
        let screen = rendered_text(&mut app, 140, 40);
        assert!(screen.contains("CHANGES (1)"), "{screen}");
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.take_external_file_request(), Some(expected.clone()));
        assert!(app.composer.is_empty());
        assert!(app.take_external_editor_request().is_none());

        app.finish_external_file_edit(&expected, Ok(true));
        assert!(
            app.notice.contains("Closed app.py in $EDITOR"),
            "{}",
            app.notice
        );
        assert!(app.notice.contains("CHANGES refreshed"));

        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.focused_change_index(), None);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn editor_hints_match_across_composer_palette_help_and_leader() {
        let hint = crate::editor::EXTERNAL_EDITOR_HINT;
        assert!(hint.starts_with(crate::editor::EXTERNAL_EDITOR_KEYS));
        assert_eq!(hint, "Ctrl+G / Ctrl+X e: $EDITOR");

        let mut app = App::default();
        let screen = rendered_text(&mut app, 160, 30);
        assert!(screen.contains(hint), "{screen}");

        let items = crate::tui::build_palette_items(
            &app.crew,
            &[],
            crate::tui::PaletteState {
                rail_open: true,
                left_panel_open: false,
                update_available: None,
            },
        );
        let editor_item = items
            .iter()
            .find(|item| item.id == "editor.external")
            .unwrap();
        assert_eq!(editor_item.shortcut, crate::editor::EXTERNAL_EDITOR_KEYS);
        assert!(editor_item.detail.contains(crate::editor::OPEN_FILE_HINT));

        app.show_help_in_transcript();
        let help = app
            .transcript
            .entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                TranscriptEntry::AssistantMarkdown { markdown, .. } => Some(markdown.clone()),
                _ => None,
            });
        let help = help.unwrap();
        assert!(help.contains(crate::editor::EXTERNAL_EDITOR_KEYS));
        assert!(help.contains("/open <path>"));
        assert!(help.contains("/attach PATH"));

        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(app.notice.contains(crate::editor::OPEN_FILE_HINT));
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(app.take_external_editor_request().is_some());
        app.handle_key_single_canvas(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.take_external_editor_request().is_some());
    }

    #[test]
    fn slash_autocomplete_lists_attach_and_open() {
        let values: Vec<String> = crate::tui::build_slash_candidates()
            .into_iter()
            .map(|item| item.value)
            .collect();
        assert!(values.contains(&"/attach".to_owned()));
        assert!(values.contains(&"/open".to_owned()));
    }
}
