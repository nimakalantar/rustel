//! Live Flok (`flok.cc`) collaborative tabs and Web-Strudel compatibility mode.

use super::*;
use crate::collab::{
    CollabEvent, CollabSession, CollabStatus, diff::minimal_diff, parse_flok_target,
};
use crate::editor::{ByteOffset, Edit, EditOrigin, HistoryMoment, Transaction};
use crate::view::CollabChip;

impl App {
    /// Whether the active scene is enforcing Web-Strudel / Flok compatibility.
    pub(super) fn is_current_web_strudel_compat(&self) -> bool {
        let scene = self.scenes.current();
        self.scene_is_web_strudel_compat(scene)
    }

    /// Whether `scene` is enforcing Web-Strudel / Flok compatibility.
    pub(super) fn scene_is_web_strudel_compat(&self, scene: &super::super::scenes::Scene) -> bool {
        scene.web_strudel_compat || self.collab_sessions.contains_key(&scene.id)
    }

    /// Whether the active scene is attached to a live Flok collab session.
    pub(super) fn is_current_flok_collab(&self) -> bool {
        self.collab_sessions.contains_key(&self.scenes.current().id)
    }

    /// Whether the active `.strudel` scene uses any Rustel-only feature
    /// (causing the top-right dialect pill to display `rustel` instead of `strudel`).
    pub(super) fn current_scene_uses_rustel_dialect(&self) -> bool {
        let scene = self.scenes.current();
        if !scene.is_score() || scene.language() != Language::Strudel {
            return false;
        }
        rustel_runtime::lint::uses_rustel_only_features(&scene.editor.source(), Language::Strudel)
    }

    /// Build the scene-strip badge for a Flok collab tab, if attached.
    pub(super) fn collab_chip_for(&self, id: SceneId) -> Option<CollabChip> {
        let session = self.collab_sessions.get(&id)?;
        Some(CollabChip {
            room: session.target.room.clone(),
            peers: session.status.peer_count(),
            connected: session.status.is_connected(),
        })
    }

    /// Compact header badge for the active scene's Flok session.
    pub(super) fn current_collab_header_label(&self) -> Option<String> {
        let session = self.collab_sessions.get(&self.scenes.current().id)?;
        let room = &session.target.room;
        let label = match &session.status {
            CollabStatus::Connecting => format!("flok:{room} · connecting…"),
            CollabStatus::Connected { peers, .. } => {
                let count = peers.len();
                let noun = if count == 1 { "peer" } else { "peers" };
                format!("flok:{room} · {count} {noun}")
            }
            CollabStatus::Reconnecting { attempt, .. } => {
                format!("flok:{room} · reconnecting ({attempt})…")
            }
            CollabStatus::Disconnected { .. } => format!("flok:{room} · disconnected"),
        };
        Some(label)
    }

    /// Synchronize the open Reference / Autocomplete panel with the active
    /// scene's Web-Strudel compatibility mode.
    pub(super) fn sync_reference_compat(&mut self) {
        let compat = self.is_current_web_strudel_compat();
        if let Some(panel) = self.reference_panel.as_mut()
            && panel.web_strudel_compat != compat
        {
            panel.web_strudel_compat = compat;
            panel.refresh(&self.reference);
        }
    }

    /// Join a Flok (`flok.cc`) collaborative session from a room name or URL.
    pub(super) fn join_flok_collab(&mut self, raw: &str) -> Result<(), String> {
        let target = parse_flok_target(raw).map_err(|err| err.to_string())?;
        let username = flok_username();

        // Attach to the current `.strudel` scene only if it is clean, empty, and
        // not already in a collab session; otherwise open a fresh `.strudel` scene
        // so existing local work is never overwritten.
        let reuse_current = {
            let current = self.scenes.current();
            current.is_score()
                && current.language() == Language::Strudel
                && !current.dirty
                && current.editor.source().trim().is_empty()
                && !self.collab_sessions.contains_key(&current.id)
        };
        if !reuse_current {
            if self.scenes.score_count() >= super::super::scenes::MAX_SCENES {
                return Err(format!(
                    "set already has {} scenes — close one before joining Flok collab",
                    super::super::scenes::MAX_SCENES
                ));
            }
            self.new_scene(false);
            if self.scenes.current().language() != Language::Strudel {
                self.set_scene_language(Language::Strudel);
            }
        }

        let scene_id = self.scenes.current().id;
        let display = target.display.clone();
        let session = CollabSession::connect(target, username)
            .map_err(|err| format!("could not start Flok collab worker: {err}"))?;

        if let Some(scene) = self.scenes.get_mut(scene_id) {
            scene.web_strudel_compat = true;
        }
        self.collab_sessions.insert(scene_id, session);
        self.sync_reference_compat();
        self.lint_pending = true;
        self.last_edit_at = Instant::now();
        self.log
            .push(LogLevel::Info, "flok", format!("joining {display}"));
        self.status = format!("joining Flok {display} (Web-Strudel compat on)");
        self.dirty_frame = true;
        Ok(())
    }

    /// Leave the active scene's Flok collaborative session.
    pub(super) fn leave_flok_collab(&mut self) {
        let scene_id = self.scenes.current().id;
        let Some(session) = self.collab_sessions.remove(&scene_id) else {
            self.status = "this scene is not in a Flok collab session".into();
            self.dirty_frame = true;
            return;
        };
        let display = session.target.display.clone();
        session.disconnect();
        if let Some(scene) = self.scenes.get_mut(scene_id) {
            scene.web_strudel_compat = false;
        }
        self.sync_reference_compat();
        self.lint_pending = true;
        self.log
            .push(LogLevel::Info, "flok", format!("left {display}"));
        self.status = format!("left Flok {display}");
        self.dirty_frame = true;
    }

    /// Toggle local Web-Strudel compatibility mode on the active `.strudel` scene.
    pub(super) fn toggle_web_strudel_compat(&mut self) {
        let scene_id = self.scenes.current().id;
        if self.collab_sessions.contains_key(&scene_id) {
            self.status = "Web-Strudel compat stays on while in Flok collab".into();
            self.dirty_frame = true;
            return;
        }
        let Some(scene) = self.scenes.get_mut(scene_id) else {
            return;
        };
        if !scene.is_score() || scene.language() != Language::Strudel {
            self.status = "Web-Strudel compat applies to .strudel scenes".into();
            self.dirty_frame = true;
            return;
        }
        scene.web_strudel_compat = !scene.web_strudel_compat;
        let on = scene.web_strudel_compat;
        self.sync_reference_compat();
        self.lint_pending = true;
        self.status = if on {
            "Web-Strudel compat on — Rustel-only calls flagged".into()
        } else {
            "Web-Strudel compat off".into()
        };
        self.dirty_frame = true;
    }

    /// Disconnect any Flok session attached to a scene that is being closed.
    pub(super) fn detach_collab_scene(&mut self, id: SceneId) {
        if let Some(session) = self.collab_sessions.remove(&id) {
            session.disconnect();
        }
    }

    /// Pump outgoing local edits and incoming remote Yjs updates for all active
    /// Flok collaborative sessions. Never blocks the UI or audio threads.
    pub(super) fn pump_collab(&mut self) {
        if self.collab_sessions.is_empty() {
            return;
        }
        let ids: Vec<SceneId> = self.collab_sessions.keys().copied().collect();
        let mut any_remote_edit = false;
        for scene_id in ids {
            // 1. Push any local buffer changes since the last sync tick.
            let local_source = self.scenes.get(scene_id).map(|scene| scene.editor.source());
            let Some(local_source) = local_source else {
                self.detach_collab_scene(scene_id);
                continue;
            };
            let events = {
                let Some(session) = self.collab_sessions.get_mut(&scene_id) else {
                    continue;
                };
                if session.status.is_connected() && local_source != session.last_synced_text {
                    session.send_local_edit(local_source);
                }
                session.poll_events()
            };

            let display = self
                .collab_sessions
                .get(&scene_id)
                .map(|s| s.target.display.clone())
                .unwrap_or_default();

            // 2. Apply incoming status and remote CRDT text updates.
            for event in events {
                match event {
                    CollabEvent::Status(status) => {
                        match &status {
                            CollabStatus::Connected { peers, doc_id } => {
                                let count = peers.len();
                                let noun = if count == 1 { "peer" } else { "peers" };
                                self.log.push(
                                    LogLevel::Info,
                                    "flok",
                                    format!("connected {display} (pane {doc_id}, {count} {noun})"),
                                );
                                if self.scenes.current().id == scene_id {
                                    self.status =
                                        format!("Flok {display} · connected ({count} {noun})");
                                }
                            }
                            CollabStatus::Reconnecting { attempt, reason } => {
                                if *attempt == 1 {
                                    self.log.push(
                                        LogLevel::Warn,
                                        "flok",
                                        format!("reconnecting to {display}: {reason}"),
                                    );
                                }
                                if self.scenes.current().id == scene_id {
                                    self.status = format!("Flok {display} · reconnecting…");
                                }
                            }
                            CollabStatus::Disconnected { reason } => {
                                if let Some(reason) = reason {
                                    self.log.push(
                                        LogLevel::Warn,
                                        "flok",
                                        format!("disconnected from {display}: {reason}"),
                                    );
                                }
                            }
                            CollabStatus::Connecting => {}
                        }
                        self.dirty_frame = true;
                    }
                    CollabEvent::RemoteText { text, .. } => {
                        if self.apply_remote_collab_text(scene_id, &text) {
                            any_remote_edit = true;
                        }
                    }
                }
            }
        }
        if any_remote_edit {
            self.invalidate_maps();
            self.rebuild_slider_spans();
            self.lint_pending = true;
            // Lint incoming remote edits right away so disallowed Rustel-only calls
            // are highlighted immediately without waiting for typing debounce.
            self.submit_lint();
            self.dirty_frame = true;
        }
    }

    fn apply_remote_collab_text(&mut self, scene_id: SceneId, remote_text: &str) -> bool {
        let moment = HistoryMoment(self.started.elapsed().as_millis() as u64);
        let Some(scene) = self.scenes.get_mut(scene_id) else {
            return false;
        };
        let current = scene.editor.source();
        let Some(diff) = minimal_diff(&current, remote_text) else {
            return false;
        };
        let tx = Transaction {
            edits: vec![Edit {
                range: ByteOffset(diff.start_byte)..ByteOffset(diff.start_byte + diff.delete_bytes),
                insert: diff.insert.to_owned(),
            }],
            selection_after: None,
            origin: EditOrigin::Programmatic,
        };
        if scene.editor.apply_transaction(tx, moment).is_ok() {
            scene.dirty = true;
            true
        } else {
            false
        }
    }
}

fn flok_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rustel".to_owned())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use ratatui::widgets::Widget;

    use crate::app::tests::support::app_over;
    use crate::editor::{ByteOffset, Edit, EditOrigin, HistoryMoment, Transaction};
    use crate::reference::{Reference, ReferencePanel, ReferenceView};
    use crate::theme::Theme;

    fn replace_current_source(app: &mut crate::app::App, source: &str) {
        let len = app.scenes.current().editor.source().len();
        let tx = Transaction {
            edits: vec![Edit {
                range: ByteOffset(0)..ByteOffset(len),
                insert: source.to_owned(),
            }],
            selection_after: None,
            origin: EditOrigin::Programmatic,
        };
        app.scenes
            .current_mut()
            .editor
            .apply_transaction(tx, HistoryMoment(1))
            .expect("replace source");
    }

    fn buffer_text(buffer: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer.cell((x, y)).expect("cell").symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn top_right_dialect_flips_between_strudel_and_rustel_and_keeps_register_as_strudel() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut app = app_over(dir.path());

        // 1. Pure web-Strudel score shows `· strudel`.
        replace_current_source(&mut app, r#"$: note("c3 e3 g3").s("sawtooth").lpf(1200)"#);
        assert!(!app.current_scene_uses_rustel_dialect());
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).expect("test terminal");
        let started = Instant::now();
        terminal
            .draw(|frame| app.paint_into(frame, started).expect("paint frame"))
            .expect("draw frame");
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("· strudel"),
            "expected `· strudel` in header:\n{text}"
        );

        // 2. Score using `register(...)` and calling its custom helper STILL shows `· strudel`.
        replace_current_source(
            &mut app,
            "register('warm', (x, pat) => pat.lpf(x))\n$: note(\"c3\").s(\"sawtooth\").warm(800)",
        );
        assert!(!app.current_scene_uses_rustel_dialect());

        // 3. Score calling a Rustel-only feature (`loadCSound` / `vsti` / `limit`) flips to `· rustel`.
        replace_current_source(&mut app, r#"$: note("c3 e3").vsti("Surge XT")"#);
        assert!(app.current_scene_uses_rustel_dialect());
        terminal
            .draw(|frame| app.paint_into(frame, started).expect("paint frame"))
            .expect("draw frame");
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("· rustel"),
            "expected `· rustel` in header:\n{text}"
        );
    }

    #[test]
    fn web_strudel_compat_refuses_rustel_only_scores_and_allows_pure_strudel() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut app = app_over(dir.path());
        app.toggle_web_strudel_compat();
        assert!(app.is_current_web_strudel_compat());

        let pure = std::sync::Arc::<str>::from(
            "register('myGain', (g, pat) => pat.gain(g))\n$: s(\"bd sd\").myGain(0.5)",
        );
        let rev = app.scenes.current().editor.revision();
        assert!(
            !app.refuse_unclean(rev, &pure),
            "pure web-Strudel with register() should not be refused"
        );

        let rustel_only = std::sync::Arc::<str>::from(r#"loadCSound("instr 1\nendin")"#);
        assert!(
            app.refuse_unclean(rev, &rustel_only),
            "Rustel-only loadCSound must be refused in Web-Strudel compat mode"
        );
        assert!(
            app.status.contains("Rustel-only"),
            "refusal status should explain Rustel-only incompatibility: {}",
            app.status
        );
    }

    #[test]
    fn reference_and_autocomplete_dim_and_strikethrough_rustel_only_entries_in_compat_mode() {
        let reference = Reference::load(|_| true);
        let theme = Theme::built_in_default();
        let area = Rect::new(0, 0, 72, 20);

        // 1. In Web-Strudel compat mode: `loadCSound` is dimmed + crossed out with `[Rustel only]`.
        let mut compat_panel = ReferencePanel::browse_for(&reference, "loadCSound");
        compat_panel.web_strudel_compat = true;
        compat_panel.refresh(&reference);

        let mut compat_buf = Buffer::empty(area);
        ReferenceView::test_default(&reference, &compat_panel, &theme)
            .render(area, &mut compat_buf);
        let text = buffer_text(&compat_buf);
        assert!(
            text.contains("[Rustel only]"),
            "expected [Rustel only] tag in compat reference view:\n{text}"
        );

        // Locate the list row drawing `loadCSound` (skipping the `search:` row) and assert DIM + CROSSED_OUT.
        let mut found_crossed_out = false;
        for y in 3..area.height {
            let row: String = (0..area.width)
                .map(|x| compat_buf.cell((x, y)).expect("cell").symbol())
                .collect();
            if let Some(col) = row.find("loadCSound") {
                let cell = compat_buf.cell((col as u16, y)).expect("name cell");
                assert!(
                    cell.modifier.contains(Modifier::CROSSED_OUT),
                    "loadCSound should be CROSSED_OUT in compat mode"
                );
                assert!(
                    cell.modifier.contains(Modifier::DIM),
                    "loadCSound should be DIM in compat mode"
                );
                assert_eq!(cell.fg, theme.muted);
                found_crossed_out = true;
                break;
            }
        }
        assert!(found_crossed_out, "did not find loadCSound row in:\n{text}");

        // 2. Standard web-Strudel entries (`lpf`) are NOT crossed out in compat mode,
        //    and rank ahead of Rustel-only entries (like `limit`) when querying `"l"`.
        let mut sorted_panel = ReferencePanel::browse_for(&reference, "l");
        sorted_panel.web_strudel_compat = true;
        sorted_panel.refresh(&reference);
        let first_rustel = sorted_panel
            .results
            .iter()
            .position(|&idx| reference.entry(idx).is_some_and(|e| e.is_rustel_only()));
        let last_compat_before_extended = sorted_panel
            .results
            .iter()
            .take(first_rustel.unwrap_or(sorted_panel.results.len()))
            .all(|&idx| reference.entry(idx).is_some_and(|e| !e.is_rustel_only()));
        assert!(
            last_compat_before_extended,
            "web-Strudel entries must rank ahead of Rustel-only entries"
        );

        // 3. In normal Rustel mode (`web_strudel_compat == false`), `loadCSound` is NOT crossed out.
        let normal_panel = ReferencePanel::browse_for(&reference, "loadCSound");
        let mut normal_buf = Buffer::empty(area);
        ReferenceView::test_default(&reference, &normal_panel, &theme)
            .render(area, &mut normal_buf);
        let normal_text = buffer_text(&normal_buf);
        assert!(
            !normal_text.contains("[Rustel only]"),
            "normal Rustel mode should not show [Rustel only]:\n{normal_text}"
        );
        for y in 3..area.height {
            let row: String = (0..area.width)
                .map(|x| normal_buf.cell((x, y)).expect("cell").symbol())
                .collect();
            if let Some(col) = row.find("loadCSound") {
                let cell = normal_buf.cell((col as u16, y)).expect("name cell");
                assert!(
                    !cell.modifier.contains(Modifier::CROSSED_OUT),
                    "loadCSound must not be crossed out in normal Rustel mode"
                );
                break;
            }
        }
    }
}
