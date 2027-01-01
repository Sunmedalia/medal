//! 模态浮窗（审批、模型/会话/回退选择器、快捷菜单、设置/鉴权/提问）按键与粘贴处理。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use medal_core::RewindPoint;
use medal_protocol::{ApprovalDecision, PolicyMode};

use crate::composer::SingleLineInput;
use crate::overlay_question::UserQuestionOverlayState;
use crate::popup::{
    ActiveOverlay, ApprovalOverlayState, ModelPickerState, PickerState, QuickSelectOverlayState,
    SessionOption, SessionPickerState,
};

use super::TuiState;
use super::events::TuiAction;

impl TuiState {
    fn handle_user_question_overlay_key(
        &mut self,
        mut q: UserQuestionOverlayState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        let maybe_reply = q.handle_key(key);
        if !q.is_empty() {
            self.overlay = Some(ActiveOverlay::UserQuestion(q));
        }
        match maybe_reply {
            Some((call_id, response)) => {
                vec![TuiAction::AnswerUserQuestion { call_id, response }]
            }
            None => Vec::new(),
        }
    }

    pub(super) fn open_model_picker(&mut self) {
        let mut picker = ModelPickerState::new(self.models.clone());
        picker.select_active(&self.session.provider_id, &self.session.model_id);
        self.open_overlay(ActiveOverlay::ModelPicker(picker));
    }

    pub(super) fn open_session_picker(&mut self, sessions: Vec<SessionOption>) {
        self.sessions.clone_from(&sessions);
        let picker = SessionPickerState::new(sessions, self.config.workspace_path.clone());
        self.open_overlay(ActiveOverlay::SessionPicker(picker));
    }

    pub(super) fn open_rewind_picker(&mut self, mut points: Vec<RewindPoint>, width: u16) {
        if points.is_empty() {
            self.push_notice("no user turns in active branch to rewind", false, width);
            return;
        }
        points.reverse();
        let picker = PickerState::new("Rewind Conversation", points, false);
        self.open_overlay(ActiveOverlay::RewindPicker(picker));
    }

    pub(super) fn handle_cycle_policy_mode(&mut self, width: u16) -> Vec<TuiAction> {
        if self.config.read_only {
            self.push_notice("cannot change mode under --sandbox read-only", true, width);
            return Vec::new();
        }
        let next = if self.session.policy_mode == PolicyMode::Standard {
            PolicyMode::AutoEdit
        } else if self.session.policy_mode == PolicyMode::AutoEdit {
            PolicyMode::Plan
        } else {
            PolicyMode::Standard
        };
        vec![TuiAction::SetPolicyMode(next)]
    }

    pub(super) fn handle_overlay_key(&mut self, key: KeyEvent, width: u16) -> Vec<TuiAction> {
        let Some(overlay) = self.overlay.take() else {
            return Vec::new();
        };
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return match overlay {
                ActiveOverlay::Approval(_) | ActiveOverlay::UserQuestion(_) => {
                    vec![TuiAction::Cancel]
                }
                _ => Vec::new(),
            };
        }
        match overlay {
            ActiveOverlay::Approval(app) => self.handle_approval_overlay_key(app, key, width),
            ActiveOverlay::UserQuestion(q) => self.handle_user_question_overlay_key(q, key),
            ActiveOverlay::ModelPicker(mp) => self.handle_model_picker_key(mp, key),
            ActiveOverlay::ApproverPicker(p) => self.handle_approver_picker(p, key),
            ActiveOverlay::SessionPicker(sp) => self.handle_session_picker_key(sp, key),
            ActiveOverlay::RewindPicker(picker) => {
                self.handle_rewind_picker_key(picker, key, width)
            }
            ActiveOverlay::Auth(mut auth) => {
                let (keep, acts) = auth.handle_key(key);
                if keep {
                    self.overlay = Some(ActiveOverlay::Auth(auth));
                }
                acts
            }
            ActiveOverlay::Settings(mut settings) => {
                let (keep, acts) = settings.handle_key(key);
                for act in &acts {
                    if let TuiAction::UpdateSetting { key: k, value: v } = act
                        && k == "show_live_thinking"
                    {
                        self.fullscreen.clear_selection();
                        self.show_live_thinking = v == "true";
                    }
                }
                let leaves_settings = acts.iter().any(|a| {
                    matches!(
                        a,
                        TuiAction::OpenAuthForProvider(_)
                            | TuiAction::OpenStatusBar
                            | TuiAction::OpenDoctor
                            | TuiAction::ExecuteSlash { .. }
                    )
                });
                if keep && !leaves_settings {
                    self.overlay = Some(ActiveOverlay::Settings(settings));
                }
                acts
            }
            ActiveOverlay::StatusBar(mut sb) => {
                let (keep, acts) = sb.handle_key(key);
                self.status_bar = sb.config.clone();
                if keep {
                    self.overlay = Some(ActiveOverlay::StatusBar(sb));
                }
                acts
            }
            ActiveOverlay::Doctor(mut doctor) => {
                let (keep, acts) = doctor.handle_key(key);
                let leaves_doctor = acts.iter().any(|a| {
                    matches!(
                        a,
                        TuiAction::RunDoctorRepair { repair_id }
                            if repair_id.starts_with("configure_credentials:")
                    )
                });
                if keep && !leaves_doctor {
                    self.overlay = Some(ActiveOverlay::Doctor(doctor));
                }
                acts
            }
            ActiveOverlay::ToolInspector(insp) => self.handle_tool_inspector_key(insp, key),
            ActiveOverlay::QuickSelect(q) => self.handle_quick_select_key(q, key, width),
            ActiveOverlay::Help { mut scroll } => {
                let no_ctrl_alt = !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')
                        if !matches!(key.code, KeyCode::Char(_)) || no_ctrl_alt =>
                    {
                        return Vec::new();
                    }
                    KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || no_ctrl_alt => {
                        scroll = scroll.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j')
                        if key.code == KeyCode::Down || no_ctrl_alt =>
                    {
                        scroll = scroll.saturating_add(1);
                    }
                    _ => {}
                }
                self.overlay = Some(ActiveOverlay::Help { scroll });
                Vec::new()
            }
        }
    }

    fn handle_tool_inspector_key(
        &mut self,
        mut insp: crate::overlay_inspector::ToolInspectorOverlayState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        insp.transcript_generation = self.transcript_generation;
        let (keep, acts) = insp.handle_key(key, &self.transcript);
        if let Some((ref msg, false)) = insp.status_msg
            && acts
                .iter()
                .any(|a| matches!(a, TuiAction::CopyToClipboard(_)))
        {
            self.copy_toast = Some((msg.clone(), self.tick_count.saturating_add(25)));
        }
        if keep {
            self.overlay = Some(ActiveOverlay::ToolInspector(insp));
        }
        acts
    }

    fn handle_quick_select_key(
        &mut self,
        mut q: QuickSelectOverlayState,
        key: KeyEvent,
        width: u16,
    ) -> Vec<TuiAction> {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if key.code == KeyCode::Esc || no_ctrl_alt => {
                Vec::new()
            }
            KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || no_ctrl_alt => {
                if !q.items.is_empty() {
                    q.selected = q.selected.checked_sub(1).unwrap_or(q.items.len() - 1);
                }
                self.overlay = Some(ActiveOverlay::QuickSelect(q));
                Vec::new()
            }
            KeyCode::Down | KeyCode::Char('j') if key.code == KeyCode::Down || no_ctrl_alt => {
                if !q.items.is_empty() {
                    q.selected = (q.selected + 1) % q.items.len();
                }
                self.overlay = Some(ActiveOverlay::QuickSelect(q));
                Vec::new()
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let Some(item) = q.items.get(q.selected).cloned() else {
                    return Vec::new();
                };
                if q.command_name == "rewind" && item.value.is_empty() {
                    return Vec::new();
                }
                if item.locked {
                    self.push_notice(
                        format!("{} is locked: {}", item.label, item.description),
                        true,
                        width,
                    );
                    self.overlay = Some(ActiveOverlay::QuickSelect(q));
                    return Vec::new();
                }
                vec![TuiAction::ExecuteSlash {
                    name: q.command_name,
                    args: item.value,
                }]
            }
            _ => {
                self.overlay = Some(ActiveOverlay::QuickSelect(q));
                Vec::new()
            }
        }
    }

    fn handle_approval_reason_key(
        &mut self,
        mut app: ApprovalOverlayState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        match key.code {
            KeyCode::Esc => {
                app.editing_reason = false;
                app.reason_input.clear();
                app.reason_cursor = 0;
                self.overlay = Some(ActiveOverlay::Approval(app));
            }
            KeyCode::Enter => {
                let reason = app.reason_input.trim().to_owned();
                let call_id = app.pop_front().map(|r| r.call_id);
                if !app.queue.is_empty() {
                    self.overlay = Some(ActiveOverlay::Approval(app));
                }
                if let Some(cid) = call_id {
                    return vec![TuiAction::ApprovalResponse {
                        call_id: cid,
                        decision: ApprovalDecision::Deny {
                            reason: (!reason.is_empty()).then_some(reason),
                        },
                        switch_to_auto_edit: false,
                    }];
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                app.page_preview(key.code == KeyCode::PageDown);
                self.overlay = Some(ActiveOverlay::Approval(app));
            }
            _ => {
                let _ =
                    SingleLineInput::edit_key(&mut app.reason_input, &mut app.reason_cursor, key);
                self.overlay = Some(ActiveOverlay::Approval(app));
            }
        }
        Vec::new()
    }

    fn handle_approval_overlay_key(
        &mut self,
        mut app: ApprovalOverlayState,
        key: KeyEvent,
        width: u16,
    ) -> Vec<TuiAction> {
        if app.editing_reason {
            return self.handle_approval_reason_key(app, key);
        }

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let hotkeys_locked = self.tick_count < app.hotkeys_armed_after_tick;
        let choice = match key.code {
            KeyCode::PageUp | KeyCode::PageDown => {
                app.page_preview(key.code == KeyCode::PageDown);
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Char('y' | 'Y') if no_ctrl_alt && !hotkeys_locked => Some(0usize),
            KeyCode::Char('s' | 'S') if no_ctrl_alt && !hotkeys_locked => Some(1usize),
            KeyCode::Char('e' | 'E') if no_ctrl_alt && !hotkeys_locked => Some(2usize),
            KeyCode::Char('n' | 'N') | KeyCode::Esc if key.code == KeyCode::Esc || no_ctrl_alt => {
                Some(3usize)
            }
            KeyCode::Char('r' | 'R') if no_ctrl_alt => {
                app.editing_reason = true;
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Left | KeyCode::Up => {
                app.selected = app.selected.checked_sub(1).unwrap_or(3);
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                app.selected = (app.selected + 1) % 4;
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
            KeyCode::Enter if !hotkeys_locked => Some(app.selected),
            _ => {
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            }
        };

        let Some(choice_idx) = choice else {
            return Vec::new();
        };
        self.apply_approval_choice(app, choice_idx, width)
    }

    pub(super) fn apply_approval_choice(
        &mut self,
        mut app: ApprovalOverlayState,
        choice_idx: usize,
        width: u16,
    ) -> Vec<TuiAction> {
        let auto_edit_blocked = choice_idx == 2
            && (self.config.read_only
                || app
                    .queue
                    .front()
                    .is_some_and(|req| !req.allows_auto_edit(self.config.read_only)));
        if auto_edit_blocked {
            self.push_notice("auto-edit disabled under --sandbox read-only", true, width);
            self.overlay = Some(ActiveOverlay::Approval(app));
            return Vec::new();
        }
        let session_decision = if choice_idx == 1 {
            let Some(dec) = app
                .queue
                .front()
                .and_then(|req| req.session_approval_decision().cloned())
            else {
                self.push_notice(
                    "session approval unavailable for this tool call; use [y] Once",
                    true,
                    width,
                );
                self.overlay = Some(ActiveOverlay::Approval(app));
                return Vec::new();
            };
            Some(dec)
        } else {
            None
        };
        let req = app.pop_front();
        if !app.queue.is_empty() {
            self.overlay = Some(ActiveOverlay::Approval(app));
        }
        let Some(pending) = req else {
            return Vec::new();
        };
        let (decision, switch_to_auto_edit) = match choice_idx {
            0 => (ApprovalDecision::ApproveOnce, false),
            1 => (
                session_decision.unwrap_or(ApprovalDecision::ApproveForSession),
                false,
            ),
            2 => (ApprovalDecision::ApproveOnce, true),
            _ => (
                ApprovalDecision::Deny {
                    reason: Some("denied by user in TUI prompt".to_owned()),
                },
                false,
            ),
        };
        vec![TuiAction::ApprovalResponse {
            call_id: pending.call_id,
            decision,
            switch_to_auto_edit,
        }]
    }

    fn handle_approver_picker(
        &mut self,
        mut picker: PickerState<crate::popup::QuickSelectItem>,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Up => picker.select_prev(),
            KeyCode::Down => picker.select_next(),
            KeyCode::Enter => {
                if let Some(item) = picker.selected_item().filter(|item| !item.locked) {
                    return vec![TuiAction::ExecuteSlash {
                        name: "approver".into(),
                        args: item.value.clone(),
                    }];
                }
            }
            _ => {
                if SingleLineInput::edit_key(&mut picker.filter, &mut picker.filter_cursor, key) {
                    picker.refilter(|item| Some(format!("{} {}", item.description, item.label)));
                }
            }
        }
        self.overlay = Some(ActiveOverlay::ApproverPicker(picker));
        Vec::new()
    }

    fn handle_model_picker_key(
        &mut self,
        mut mp: ModelPickerState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Tab if mp.discovered.take().is_some() => {
                "Switch Model".clone_into(&mut mp.picker.title);
                mp.ready_only = true;
                mp.refilter();
            }
            KeyCode::Char('k') if ctrl => {
                let pid = mp.picker.selected_item().map(|m| m.provider_id.clone());
                return vec![TuiAction::OpenAuthForProvider(pid)];
            }
            KeyCode::F(5) => {
                self.overlay = Some(ActiveOverlay::ModelPicker(mp));
                return vec![TuiAction::SyncModelsCatalog];
            }
            KeyCode::Up => mp.picker.select_prev(),
            KeyCode::Down => mp.picker.select_next(),
            KeyCode::Enter => {
                if let Some(m) = mp.picker.selected_item() {
                    return vec![TuiAction::SwitchModel(format!(
                        "{}/{}",
                        m.provider_id, m.model_id
                    ))];
                }
                if !mp.has_any_ready() && mp.picker.filter.trim().is_empty() {
                    return vec![TuiAction::OpenAuthForProvider(None)];
                }
                return Vec::new();
            }
            _ => {
                let prev = mp.picker.filter.clone();
                if SingleLineInput::edit_key(
                    &mut mp.picker.filter,
                    &mut mp.picker.filter_cursor,
                    key,
                ) && mp.picker.filter != prev
                {
                    mp.refilter();
                }
            }
        }
        self.overlay = Some(ActiveOverlay::ModelPicker(mp));
        Vec::new()
    }

    fn handle_session_picker_key(
        &mut self,
        mut sp: SessionPickerState,
        key: KeyEvent,
    ) -> Vec<TuiAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if let Some((sid, mut draft)) = sp.renaming.take() {
            match key.code {
                KeyCode::Esc => {
                    sp.renaming_cursor = 0;
                }
                KeyCode::Enter => {
                    let title = draft.trim().to_owned();
                    sp.renaming_cursor = 0;
                    self.overlay = Some(ActiveOverlay::SessionPicker(sp));
                    if !title.is_empty() {
                        return vec![TuiAction::RenameSession {
                            session_id: sid,
                            title,
                        }];
                    }
                    return Vec::new();
                }
                _ => {
                    let _ = SingleLineInput::edit_key(&mut draft, &mut sp.renaming_cursor, key);
                    sp.renaming = Some((sid, draft));
                }
            }
            self.overlay = Some(ActiveOverlay::SessionPicker(sp));
            return Vec::new();
        }

        if let Some(target_sid) = sp.confirm_delete.take() {
            if matches!(key.code, KeyCode::Char('y' | 'Y')) && !ctrl && !alt {
                self.overlay = Some(ActiveOverlay::SessionPicker(sp));
                return vec![TuiAction::DeleteSession(target_sid)];
            }
            self.overlay = Some(ActiveOverlay::SessionPicker(sp));
            return Vec::new();
        }

        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Tab => {
                sp.picker.show_all = !sp.picker.show_all;
                sp.refilter();
            }
            KeyCode::Char('r') if ctrl => {
                if let Some(s) = sp.picker.selected_item() {
                    let init = s.title.clone().unwrap_or_default();
                    sp.renaming_cursor = init.len();
                    sp.renaming = Some((s.id, init));
                    sp.status_msg = None;
                }
            }
            KeyCode::Char('e') if ctrl => {
                if let Some(s) = sp.picker.selected_item() {
                    let sid = s.id;
                    self.overlay = Some(ActiveOverlay::SessionPicker(sp));
                    return vec![TuiAction::ExportSession(sid)];
                }
            }
            KeyCode::Char('x') if ctrl => {
                if let Some(s) = sp.picker.selected_item() {
                    if s.is_current {
                        sp.status_msg = Some(("Cannot delete active session".to_owned(), true));
                    } else {
                        sp.confirm_delete = Some(s.id);
                    }
                }
            }
            KeyCode::Up => sp.picker.select_prev(),
            KeyCode::Down => sp.picker.select_next(),
            KeyCode::Enter => {
                return sp
                    .picker
                    .selected_item()
                    .map(|s| vec![TuiAction::SwitchSession(s.id)])
                    .unwrap_or_default();
            }
            _ => {
                let prev = sp.picker.filter.clone();
                if SingleLineInput::edit_key(
                    &mut sp.picker.filter,
                    &mut sp.picker.filter_cursor,
                    key,
                ) && sp.picker.filter != prev
                {
                    sp.refilter();
                }
            }
        }
        self.overlay = Some(ActiveOverlay::SessionPicker(sp));
        Vec::new()
    }

    fn handle_rewind_picker_key(
        &mut self,
        mut picker: PickerState<RewindPoint>,
        key: KeyEvent,
        width: u16,
    ) -> Vec<TuiAction> {
        match key.code {
            KeyCode::Esc => return Vec::new(),
            KeyCode::Up => picker.select_prev(),
            KeyCode::Down => picker.select_next(),
            KeyCode::Tab => {
                if let Some(rp) = picker.selected_item() {
                    return vec![TuiAction::ExecuteSlash {
                        name: "changes".into(),
                        args: format!(":list {}", rp.turn_index),
                    }];
                }
            }
            KeyCode::Enter => {
                if let Some(rp) = picker.selected_item() {
                    if let Some(parent_id) = rp.parent_entry_id {
                        let restored_input =
                            (!rp.raw_input.trim().is_empty()).then(|| rp.raw_input.clone());
                        return vec![TuiAction::ForkToEntry {
                            entry_id: parent_id,
                            restored_input,
                        }];
                    }
                    self.push_notice(
                        "cannot rewind past session root; use /new to start fresh",
                        false,
                        width,
                    );
                }
                return Vec::new();
            }
            _ => {
                let prev = picker.filter.clone();
                if SingleLineInput::edit_key(&mut picker.filter, &mut picker.filter_cursor, key)
                    && picker.filter != prev
                {
                    picker.refilter(|r| Some(format!("{} {}", r.turn_index, r.preview)));
                }
            }
        }
        self.overlay = Some(ActiveOverlay::RewindPicker(picker));
        Vec::new()
    }
}

pub(super) fn handle_overlay_paste(
    overlay: &mut ActiveOverlay,
    raw: &str,
    _ws: &str,
    transcript: &crate::transcript::TranscriptLog,
) {
    match overlay {
        ActiveOverlay::Approval(app) => {
            if app.editing_reason {
                SingleLineInput::paste_into(&mut app.reason_input, &mut app.reason_cursor, raw);
            }
        }
        ActiveOverlay::UserQuestion(q) => {
            if q.editing_freeform {
                let mut cur = q.freeform_input.len();
                SingleLineInput::paste_into(&mut q.freeform_input, &mut cur, raw);
            }
        }
        ActiveOverlay::ModelPicker(mp) => {
            SingleLineInput::paste_into(&mut mp.picker.filter, &mut mp.picker.filter_cursor, raw);
            mp.refilter();
        }
        ActiveOverlay::SessionPicker(sp) => {
            if let Some((_, ref mut draft)) = sp.renaming {
                SingleLineInput::paste_into(draft, &mut sp.renaming_cursor, raw);
            } else {
                SingleLineInput::paste_into(
                    &mut sp.picker.filter,
                    &mut sp.picker.filter_cursor,
                    raw,
                );
                sp.refilter();
            }
        }
        ActiveOverlay::ApproverPicker(p) => {
            SingleLineInput::paste_into(&mut p.filter, &mut p.filter_cursor, raw);
            p.refilter(|item| Some(format!("{} {}", item.description, item.label)));
        }
        ActiveOverlay::RewindPicker(p) => {
            SingleLineInput::paste_into(&mut p.filter, &mut p.filter_cursor, raw);
            p.refilter(|r| Some(format!("{} {}", r.turn_index, r.preview)));
        }
        ActiveOverlay::Auth(auth) => auth.handle_paste(raw),
        ActiveOverlay::Settings(settings) => settings.handle_paste(raw),
        ActiveOverlay::ToolInspector(insp) => insp.handle_paste(raw, transcript),
        ActiveOverlay::StatusBar(_)
        | ActiveOverlay::Doctor(_)
        | ActiveOverlay::QuickSelect(_)
        | ActiveOverlay::Help { .. } => {}
    }
}
