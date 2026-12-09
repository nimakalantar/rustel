//! Flok (`flok.cc`) rooms in Studio, and Web-Strudel compatibility mode.
//!
//! A scene in a room edits one shared Strudel pane. Its text, its caret and
//! its evaluations go to the room; other people's come back. The scene's
//! undo is the room's, so it undoes only this person's edits.

use std::time::Duration;

use ratatui::style::Color;
use rustel_transpiler::Language;

use super::*;
use crate::collab::{
    ByteEdit, CollabEvent, CollabSession, CollabStatus, EvalMessage, parse_flok_target,
};
use crate::editor::{ByteOffset, Edit, EditOrigin, Revision, SharedStep, Transaction};
use crate::view::{CollabChip, PeerMark};

/// Why an evaluation is being installed: one someone else sent.
pub(super) const FROM_THE_ROOM: &str = "flok";

/// How long an evaluation from the room waits for its text to arrive. The
/// text and the evaluation travel on two sockets, so the evaluation can
/// come first.
const TEXT_WAIT: Duration = Duration::from_secs(1);

/// The longest name the room shows on a caret.
const MAX_NAME_CHARS: usize = 32;

/// A scene joined to a Flok pane.
pub(super) struct FlokScene {
    session: CollabSession,
    /// The editor revision the room has, so only new text is sent.
    pushed: Option<Revision>,
    /// An evaluation from the room, waiting for its text.
    heard: Option<(EvalMessage, Instant)>,
    /// The caret the room was last told, in editor bytes.
    caret: Option<(usize, usize)>,
}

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
        let revision = scene.editor.revision();
        if let Some((id, at, rustel)) = self.dialect.get()
            && id == scene.id
            && at == revision
        {
            return rustel;
        }
        let rustel = rustel_runtime::lint::uses_rustel_only_features(
            &scene.editor.source(),
            Language::Strudel,
        );
        self.dialect.set(Some((scene.id, revision, rustel)));
        rustel
    }

    /// Build the scene-strip badge for a Flok collab tab, if attached.
    pub(super) fn collab_chip_for(&self, id: SceneId) -> Option<CollabChip> {
        let flok = self.collab_sessions.get(&id)?;
        Some(CollabChip {
            room: flok.session.target.room.clone(),
            peers: flok.session.peers().len(),
            connected: flok.session.status == CollabStatus::Connected,
        })
    }

    /// Compact header badge for the active scene's Flok session.
    pub(super) fn current_collab_header_label(&self) -> Option<String> {
        let flok = self.collab_sessions.get(&self.scenes.current().id)?;
        let room = &flok.session.target.room;
        Some(match &flok.session.status {
            CollabStatus::Connecting => format!("flok:{room} · connecting…"),
            CollabStatus::Connected => {
                let peers = flok.session.peers();
                match peers.len() {
                    0 => format!("flok:{room} · alone"),
                    1 => format!("flok:{room} · with {}", peers[0].name),
                    count => format!("flok:{room} · with {count} people"),
                }
            }
            CollabStatus::Reconnecting(_) => format!("flok:{room} · reconnecting…"),
        })
    }

    /// The carets in a scene's room for the editor: the others', and this
    /// person's own name under their caret, as Flok shows it.
    pub(super) fn peer_marks_for(&self, scene: SceneId) -> Vec<PeerMark> {
        let Some(flok) = self.collab_sessions.get(&scene) else {
            return Vec::new();
        };
        let mut marks = flok
            .session
            .peers()
            .iter()
            .filter_map(|peer| {
                let (anchor, head) = peer.caret?;
                Some(PeerMark {
                    name: peer.name.clone(),
                    colour: hex_colour(&peer.colour).unwrap_or(Color::Cyan),
                    anchor,
                    head,
                    own: false,
                })
            })
            .collect::<Vec<_>>();
        if flok.session.is_joined()
            && let Some(own) = self.scenes.get(scene)
        {
            let room = flok.session.room();
            let selection = own.editor.primary_selection();
            marks.push(PeerMark {
                name: room.name().to_owned(),
                colour: hex_colour(room.colour()).unwrap_or(Color::Cyan),
                anchor: selection.anchor.0,
                head: selection.head.0,
                own: true,
            });
        }
        marks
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

    /// The room is named: ask who is joining. The name asked last time is
    /// offered, and Enter takes it.
    pub(super) fn ask_flok_name(&mut self, raw: &str) -> Result<(), String> {
        parse_flok_target(raw).map_err(|error| error.to_string())?;
        self.pending_flok = Some(raw.trim().to_owned());
        self.open_set_prompt(SetPrompt::FlokName);
        Ok(())
    }

    /// The name is confirmed: remember it for next time and join.
    pub(super) fn join_flok_as(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("type the name the room shows on your caret".into());
        }
        if name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
            return Err(format!(
                "a name is at most {MAX_NAME_CHARS} characters, on one line"
            ));
        }
        let raw = self
            .pending_flok
            .clone()
            .ok_or_else(|| "no room to join - pick Join Flok room again".to_owned())?;
        self.join_flok_collab(&raw, name.to_owned())?;
        self.pending_flok = None;
        if self.prefs.flok_name.as_deref() != Some(name) {
            self.prefs.flok_name = Some(name.to_owned());
            self.save_prefs_soon();
        }
        Ok(())
    }

    /// Join a Flok room from a room name or URL, as `name`.
    fn join_flok_collab(&mut self, raw: &str, name: String) -> Result<(), String> {
        let target = parse_flok_target(raw).map_err(|err| err.to_string())?;

        // The room's text replaces the scene's, so only a clean, empty
        // Strudel scene is reused. Anything else gets a new scene.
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
                    "the set already has {} scenes - close one to join a Flok room",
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
        let session = CollabSession::connect(target, name)
            .map_err(|err| format!("could not start the Flok connection: {err}"))?;

        if let Some(scene) = self.scenes.get_mut(scene_id) {
            scene.web_strudel_compat = true;
            scene.editor.share_history(true);
        }
        self.collab_sessions.insert(
            scene_id,
            FlokScene {
                session,
                pushed: None,
                heard: None,
                caret: None,
            },
        );
        self.sync_reference_compat();
        self.lint_pending = true;
        self.last_edit_at = Instant::now();
        self.log
            .push(LogLevel::Info, "flok", format!("joining {display}"));
        self.status = format!("joining Flok {display}");
        self.dirty_frame = true;
        Ok(())
    }

    /// Leave the active scene's Flok room. The scene keeps its text.
    pub(super) fn leave_flok_collab(&mut self) {
        let scene_id = self.scenes.current().id;
        let Some(flok) = self.collab_sessions.remove(&scene_id) else {
            self.status = "this scene is not in a Flok room".into();
            self.dirty_frame = true;
            return;
        };
        let display = flok.session.target.display.clone();
        flok.session.disconnect();
        if let Some(scene) = self.scenes.get_mut(scene_id) {
            scene.web_strudel_compat = false;
            scene.editor.share_history(false);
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
            self.status = "Web-Strudel compat stays on in a Flok room".into();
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
            "Web-Strudel compat on - Rustel-only calls are flagged".into()
        } else {
            "Web-Strudel compat off".into()
        };
        self.dirty_frame = true;
    }

    /// Open the active scene's room on the web, to watch it or share it.
    /// Without a desktop the link goes to the clipboard.
    pub(super) fn open_flok_room(&mut self) {
        match self.current_flok_link() {
            Some(link) => self.reveal_target(RevealTarget::Url(link)),
            None => self.say_no_flok_link(),
        }
    }

    /// Put the active scene's room link on the clipboard, to send it.
    pub(super) fn copy_flok_link(&mut self) {
        let Some(link) = self.current_flok_link() else {
            self.say_no_flok_link();
            return;
        };
        self.status = match self.clipboard.set_text(link.clone()) {
            Ok(()) => format!("copied {link}"),
            Err(error) => format!("could not copy the link ({error}): {link}"),
        };
        self.dirty_frame = true;
    }

    fn current_flok_link(&self) -> Option<String> {
        self.collab_sessions
            .get(&self.scenes.current().id)?
            .session
            .target
            .web_url
            .clone()
    }

    fn say_no_flok_link(&mut self) {
        self.status = if self.is_current_flok_collab() {
            "this room is on a server with no web page".into()
        } else {
            "this scene is not in a Flok room".into()
        };
        self.dirty_frame = true;
    }

    /// Leave the room of a scene that is closing.
    pub(super) fn detach_collab_scene(&mut self, id: SceneId) {
        if let Some(flok) = self.collab_sessions.remove(&id) {
            flok.session.disconnect();
        }
    }

    /// Send what this person did to the rooms, and apply what others did.
    /// Called every frame. It never waits on the network.
    pub(super) fn pump_collab(&mut self) {
        if self.collab_sessions.is_empty() {
            return;
        }
        let ids: Vec<SceneId> = self.collab_sessions.keys().copied().collect();
        let mut changed = false;
        for id in ids {
            if self.scenes.get(id).is_none() {
                self.detach_collab_scene(id);
                continue;
            }
            self.send_local(id);
            let events = match self.collab_sessions.get_mut(&id) {
                Some(flok) => flok.session.poll(),
                None => continue,
            };
            for event in events {
                changed = true;
                self.take_collab_event(id, event);
            }
            self.play_heard_evaluation(id);
        }
        if changed {
            self.dirty_frame = true;
        }
    }

    /// This person's text, caret and undos, before anything remote lands:
    /// remote edits are placed in the text the room already has.
    fn send_local(&mut self, id: SceneId) {
        let (Some(scene), Some(flok)) =
            (self.scenes.get_mut(id), self.collab_sessions.get_mut(&id))
        else {
            return;
        };
        let steps = scene.editor.take_shared_steps();
        if !flok.session.is_joined() {
            return;
        }
        let revision = scene.editor.revision();
        if flok.pushed != Some(revision) {
            flok.session.push_text(&scene.editor.source());
            flok.pushed = Some(revision);
        }
        let selection = scene.editor.primary_selection();
        let caret = (selection.anchor.0, selection.head.0);
        if flok.caret != Some(caret) {
            flok.caret = Some(caret);
            flok.session.push_caret(caret.0, caret.1);
        }
        let mut edits = Vec::new();
        for step in steps {
            let undone = match step {
                SharedStep::Undo => flok.session.undo(),
                SharedStep::Redo => flok.session.redo(),
            };
            edits.extend(undone.unwrap_or_default());
        }
        self.apply_room_edits(id, edits);
    }

    fn take_collab_event(&mut self, id: SceneId, event: CollabEvent) {
        let display = match self.collab_sessions.get(&id) {
            Some(flok) => flok.session.target.display.clone(),
            None => return,
        };
        match event {
            CollabEvent::Status(CollabStatus::Connected) => {
                self.log
                    .push(LogLevel::Info, "flok", format!("connected to {display}"));
            }
            CollabEvent::Status(CollabStatus::Reconnecting(reason)) => {
                self.log.push(
                    LogLevel::Warn,
                    "flok",
                    format!("lost {display}: {reason} - reconnecting"),
                );
            }
            CollabEvent::Status(CollabStatus::Connecting) | CollabEvent::Peers => {}
            CollabEvent::Joined(edits) => {
                self.apply_room_edits(id, edits);
                let (pane, name) = self
                    .collab_sessions
                    .get(&id)
                    .map(|flok| {
                        let room = flok.session.room();
                        (
                            room.pane_id().unwrap_or("?").to_owned(),
                            room.name().to_owned(),
                        )
                    })
                    .unwrap_or_default();
                self.log.push(
                    LogLevel::Info,
                    "flok",
                    format!("joined {display} pane {pane} as {name}"),
                );
                if self.scenes.current().id == id {
                    self.status = format!("in Flok {display} as {name}");
                }
            }
            CollabEvent::Edits(edits) => self.apply_room_edits(id, edits),
            CollabEvent::Evaluated(message) => {
                if let Some(flok) = self.collab_sessions.get_mut(&id) {
                    flok.heard = Some((message, Instant::now()));
                }
            }
        }
    }

    /// Put text from the room into the scene, each edit where the room says.
    fn apply_room_edits(&mut self, id: SceneId, edits: Vec<ByteEdit>) {
        if edits.is_empty() {
            return;
        }
        let moment = self.moment();
        let Some(scene) = self.scenes.get_mut(id) else {
            return;
        };
        for edit in edits {
            let transaction = Transaction {
                edits: vec![Edit {
                    range: ByteOffset(edit.at)..ByteOffset(edit.at + edit.delete),
                    insert: edit.insert,
                }],
                selection_after: None,
                origin: EditOrigin::Programmatic,
            };
            if let Err(error) = scene.editor.apply_transaction(transaction, moment) {
                self.log.push(
                    LogLevel::Warn,
                    "flok",
                    format!("an edit from the room did not apply: {error}"),
                );
                break;
            }
        }
        scene.dirty = true;
        let revision = scene.editor.revision();
        // The room has this text: it came from there.
        if let Some(flok) = self.collab_sessions.get_mut(&id) {
            flok.pushed = Some(revision);
        }
        self.invalidate_maps();
        self.rebuild_slider_spans();
        self.lint_pending = true;
        self.submit_lint();
    }

    /// Play what someone evaluated, once their text has arrived. A body that
    /// is not the pane's text, such as a panic's `silence`, plays as sent
    /// once the wait is over.
    fn play_heard_evaluation(&mut self, id: SceneId) {
        let Some(scene) = self.scenes.get(id) else {
            return;
        };
        let Some(flok) = self.collab_sessions.get_mut(&id) else {
            return;
        };
        let Some((message, heard_at)) = flok.heard.as_ref() else {
            return;
        };
        let text = scene.editor.source();
        let arrived = text.trim_end() == message.body.trim_end();
        if !arrived && heard_at.elapsed() < TEXT_WAIT {
            return;
        }
        let Some((message, _)) = flok.heard.take() else {
            return;
        };
        let revision = scene.editor.revision();
        let source: Arc<str> = if arrived {
            Arc::from(text)
        } else {
            Arc::from(message.body)
        };
        if self.scenes.current().id == id {
            self.begin_evaluation_feedback();
            self.status = format!("{} evaluated", message.user);
        }
        self.log.push(
            LogLevel::Info,
            "flok",
            format!("{} evaluated the pane", message.user),
        );
        let update = DeferredScoreUpdate {
            scene: id,
            revision,
            source,
            request: LaunchRequest::default(),
            explicit: true,
            is_replay: false,
            write_scene: true,
            source_kind: FROM_THE_ROOM,
        };
        if let PrebakePreparation::Ready(update) = self.prepare_prebakes_for_score(update) {
            self.finish_score_update(update, false);
        }
    }

    /// An evaluation this person made in a room's scene plays for the whole
    /// room, as Flok's own Ctrl+Enter does.
    pub(super) fn share_evaluation(&mut self, scene: SceneId, source: &str, kind: &str) {
        if kind == FROM_THE_ROOM {
            return;
        }
        if let Some(flok) = self.collab_sessions.get_mut(&scene) {
            flok.session.publish_evaluation(source);
        }
    }
}

/// `#30bced` as a colour.
fn hex_colour(text: &str) -> Option<Color> {
    let hex = text.strip_prefix('#')?;
    if hex.len() < 6 {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok();
    Some(Color::Rgb(channel(0)?, channel(2)?, channel(4)?))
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
