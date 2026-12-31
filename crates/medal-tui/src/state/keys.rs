//! 键盘事件路由、全局快捷键、输入框编辑与补全/提交逻辑。

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::composer::ComposerState;
use crate::fullscreen::FullscreenExpandOutcome;
use crate::overlay_auth::AuthProbeStatus;
use crate::popup::{ActiveOverlay, AutocompleteKind};
use crate::transcript::TranscriptEntry;

use super::events::{TuiAction, requires_idle_runtime};
use super::{DOUBLE_CTRL_C_TICKS, DOUBLE_ESC_TICKS, TuiState};

impl TuiState {
    /// 处理终端按键事件并产出待执行的 [`TuiAction`] 列表。
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        terminal_width: u16,
        _terminal_height: u16,
    ) -> Vec<TuiAction> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        if let Some(global) = self.handle_global_shortcut(key, terminal_width) {
            return global;
        }
        if self.overlay.is_some() {
            let actions = self.handle_overlay_key(key, terminal_width);
            if (self.is_busy() || self.compacting) && actions.iter().any(requires_idle_runtime) {
                let msg = "Wait for the current task to finish before applying changes";
                match &mut self.overlay {
                    Some(ActiveOverlay::Auth(auth)) => {
                        auth.status_notice = Some(msg.to_owned());
                        auth.probe_status = AuthProbeStatus::Err(msg.to_owned());
                    }
                    Some(ActiveOverlay::Settings(settings)) => {
                        settings.status_msg = Some((msg.to_owned(), true));
                    }
                    Some(ActiveOverlay::Doctor(doctor)) => {
                        doctor.status_msg = Some((msg.to_owned(), true));
                    }
                    _ => self.push_notice(msg, true, terminal_width),
                }
                return Vec::new();
            }
            return actions;
        }
        if self.composer.is_reverse_searching() {
            self.composer.handle_reverse_search_key(key);
            self.refresh_autocomplete();
            return Vec::new();
        }
        self.handle_composer_key(key, terminal_width)
    }

    fn handle_global_shortcut(&mut self, key: KeyEvent, width: u16) -> Option<Vec<TuiAction>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.is_fullscreen()
            && self.overlay.is_none()
            && matches!(key.code, KeyCode::Char('c' | 'C'))
            && ((ctrl && (shift || key.code == KeyCode::Char('C')))
                || key.modifiers.contains(KeyModifiers::SUPER)
                || (key.modifiers.contains(KeyModifiers::ALT) && !ctrl))
        {
            if let Some(text) = self.fullscreen.extract_selected_text(&self.theme) {
                self.fullscreen.clear_selection();
                return Some(self.trigger_copy(text));
            }
            if let Some(reply) = self
                .transcript
                .entries()
                .iter()
                .rev()
                .find_map(|e| match e {
                    TranscriptEntry::AssistantMarkdown { markdown } if !markdown.is_empty() => {
                        Some(markdown.clone())
                    }
                    _ => None,
                })
            {
                self.copy_toast = Some((
                    "Copied last reply".to_owned(),
                    self.tick_count.saturating_add(25),
                ));
                return Some(vec![TuiAction::CopyToClipboard(reply)]);
            }
            return Some(Vec::new());
        }
        if ctrl && key.code == KeyCode::Char('t') {
            self.fullscreen.clear_selection();
            self.show_live_thinking = !self.show_live_thinking;
            let state_word = if self.show_live_thinking {
                "expanded"
            } else {
                "collapsed"
            };
            self.push_notice(format!("thinking preview {state_word}"), false, width);
            return Some(Vec::new());
        }
        if key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && shift) {
            return Some(self.handle_cycle_policy_mode(width));
        }
        if ctrl && key.code == KeyCode::Char('l') {
            return Some(vec![TuiAction::RedrawScreen]);
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    fn handle_composer_key(&mut self, key: KeyEvent, width: u16) -> Vec<TuiAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if ctrl && key.code == KeyCode::Char('c') {
            return self.handle_ctrl_c();
        }
        if ctrl && key.code == KeyCode::Char('d') && !self.is_busy() && self.composer.is_empty() {
            return vec![TuiAction::Quit];
        }
        if ctrl && key.code == KeyCode::Char('p') && !self.is_busy() && !self.compacting {
            self.open_model_picker();
            return Vec::new();
        }
        if ctrl && key.code == KeyCode::Char('o') {
            self.open_latest_tool_inspector();
            return Vec::new();
        }
        if ctrl && key.code == KeyCode::Char('r') {
            self.fullscreen.clear_selection();
            self.composer.start_reverse_search();
            self.autocomplete.clear();
            return Vec::new();
        }
        if ctrl && key.code == KeyCode::Char('g') {
            return vec![TuiAction::OpenExternalEditor {
                initial_text: self.composer.expanded_text(),
            }];
        }
        if ctrl && key.code == KeyCode::Char('y') {
            if let Some(reply) = self.last_assistant_reply() {
                self.copy_toast = Some((
                    "Copied last reply".to_owned(),
                    self.tick_count.saturating_add(25),
                ));
                return vec![TuiAction::CopyToClipboard(reply)];
            }
            self.push_notice("no assistant reply to copy", false, width);
            return Vec::new();
        }
        self.ctrl_c_arm_until_tick = None;

        if key.code == KeyCode::Esc {
            return self.handle_esc_key();
        }
        self.esc_arm_until_tick = None;

        if self.autocomplete.visible {
            match key.code {
                KeyCode::Up => {
                    self.autocomplete.select_prev();
                    self.autocomplete.navigated = true;
                    return Vec::new();
                }
                KeyCode::Down => {
                    self.autocomplete.select_next();
                    self.autocomplete.navigated = true;
                    return Vec::new();
                }
                KeyCode::Tab => {
                    self.accept_autocomplete();
                    return Vec::new();
                }
                KeyCode::Enter if !shift && !alt => {
                    if let Some(acts) = self.handle_autocomplete_enter(width) {
                        return acts;
                    }
                }
                _ => {}
            }
        }
        if self.is_fullscreen() {
            match key.code {
                KeyCode::PageUp => {
                    self.fullscreen.page_up();
                    return Vec::new();
                }
                KeyCode::PageDown => {
                    self.fullscreen.page_down();
                    return Vec::new();
                }
                KeyCode::Up if alt && !ctrl => {
                    self.fullscreen.scroll_up(1);
                    return Vec::new();
                }
                KeyCode::Down if alt && !ctrl => {
                    self.fullscreen.scroll_down(1);
                    return Vec::new();
                }
                KeyCode::Home if alt && !ctrl => {
                    self.fullscreen.jump_top();
                    return Vec::new();
                }
                KeyCode::End if alt && !ctrl => {
                    self.fullscreen.jump_bottom();
                    return Vec::new();
                }
                KeyCode::Char('e' | 'E') if alt && !ctrl => {
                    if self.fullscreen.toggle_visible_expandable_with_config(
                        &self.transcript,
                        &self.expand_config,
                    ) == FullscreenExpandOutcome::ToggleLiveThinking
                    {
                        self.show_live_thinking = !self.show_live_thinking;
                    }
                    return Vec::new();
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Enter {
            return self.handle_enter_key(alt, shift, width);
        }

        let inner_w = ComposerState::inner_width_for(width);
        if self.composer.handle_edit_key(key, inner_w) {
            self.fullscreen.clear_selection();
            self.refresh_autocomplete();
        }
        Vec::new()
    }

    fn handle_autocomplete_enter(&mut self, width: u16) -> Option<Vec<TuiAction>> {
        let (start, end) = self.autocomplete.replace_range;
        let text = self.composer.text();
        match self.autocomplete.kind {
            AutocompleteKind::SlashCommand => {
                if !self.autocomplete.navigated {
                    if end < text.len() {
                        return Some(self.submit_composer_input(width));
                    }
                    let trimmed = text.trim();
                    if let Some(after) = trimmed.strip_prefix('/')
                        && !after.contains(char::is_whitespace)
                    {
                        let needle = after.to_ascii_lowercase();
                        let exact = self
                            .commands
                            .iter()
                            .any(|c| c.name == needle || c.aliases.iter().any(|a| a == &needle));
                        if exact {
                            return Some(self.submit_composer_input(width));
                        }
                    }
                }
                let item = self.autocomplete.current().cloned()?;
                self.accept_autocomplete();
                if item.append_space {
                    Some(Vec::new())
                } else {
                    Some(self.submit_composer_input(width))
                }
            }
            AutocompleteKind::SlashArg => {
                if !self.autocomplete.navigated
                    || text.get(start..end).is_none()
                    || end < text.len()
                {
                    return Some(self.submit_composer_input(width));
                }
                let item = self.autocomplete.current().cloned()?;
                self.accept_autocomplete();
                if item.continues_input {
                    Some(Vec::new())
                } else {
                    Some(self.submit_composer_input(width))
                }
            }
            AutocompleteKind::AtFile => {
                if self.autocomplete.navigated {
                    self.accept_autocomplete();
                    Some(Vec::new())
                } else {
                    None
                }
            }
            AutocompleteKind::None => None,
        }
    }

    fn handle_ctrl_c(&mut self) -> Vec<TuiAction> {
        self.esc_arm_until_tick = None;
        if self.is_fullscreen()
            && !self.is_busy()
            && !self.compacting
            && let Some(text) = self.fullscreen.extract_selected_text(&self.theme)
        {
            self.fullscreen.clear_selection();
            self.ctrl_c_arm_until_tick = None;
            return self.trigger_copy(text);
        }
        if self.is_busy() || self.compacting {
            self.ctrl_c_arm_until_tick = None;
            return vec![TuiAction::Cancel];
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.autocomplete.clear();
            self.ctrl_c_arm_until_tick = None;
            return Vec::new();
        }
        if self.ctrl_c_armed() {
            return vec![TuiAction::Quit];
        }
        self.ctrl_c_arm_until_tick = Some(self.tick_count.saturating_add(DOUBLE_CTRL_C_TICKS));
        Vec::new()
    }

    fn handle_esc_key(&mut self) -> Vec<TuiAction> {
        if self.autocomplete.visible {
            self.autocomplete.clear();
            return Vec::new();
        }
        if self.is_fullscreen() && self.fullscreen.close_prompt_rail() {
            self.esc_arm_until_tick = None;
            return Vec::new();
        }
        if self.is_fullscreen()
            && !self.is_busy()
            && !self.compacting
            && self.fullscreen.clear_selection()
        {
            self.esc_arm_until_tick = None;
            return Vec::new();
        }
        if self.is_busy() || self.compacting {
            self.esc_arm_until_tick = None;
            return vec![TuiAction::Cancel];
        }
        if self.composer.is_empty() {
            if self.esc_armed() {
                self.esc_arm_until_tick = None;
                return vec![TuiAction::ExecuteSlash {
                    name: "rewind".to_owned(),
                    args: String::new(),
                }];
            }
            self.esc_arm_until_tick = Some(self.tick_count.saturating_add(DOUBLE_ESC_TICKS));
        }
        Vec::new()
    }

    fn handle_enter_key(&mut self, alt: bool, shift: bool, width: u16) -> Vec<TuiAction> {
        if self.composer.has_odd_trailing_backslashes_at_cursor() && !shift && !alt {
            self.composer.backspace();
            self.composer.insert_newline();
            self.refresh_autocomplete();
            return Vec::new();
        }
        if self.composer.text().trim_start().starts_with('/') {
            if shift || (alt && !self.is_busy()) {
                self.composer.insert_newline();
                self.refresh_autocomplete();
                return Vec::new();
            }
            return self.submit_composer_input(width);
        }
        if alt && self.is_busy() {
            let queued = self.composer.take_submission();
            self.autocomplete.clear();
            if !queued.is_empty() {
                self.fullscreen.clear_selection();
                self.composer.push_history(&queued);
                self.follow_up_queue.push_back(queued);
            }
            return Vec::new();
        }
        if shift || alt {
            self.composer.insert_newline();
            self.refresh_autocomplete();
            return Vec::new();
        }
        self.submit_composer_input(width)
    }

    fn accept_autocomplete(&mut self) {
        let Some(item) = self.autocomplete.current().cloned() else {
            return;
        };
        let (start, end) = self.autocomplete.replace_range;
        let replacement = if item.append_space {
            format!("{} ", item.replacement)
        } else {
            item.replacement
        };
        self.composer.replace_range(start, end, &replacement);
        self.autocomplete.navigated = false;
        self.refresh_autocomplete();
    }

    /// 根据当前输入框文本与光标位置重新计算自动补全候选（外部更新输入框文本后应调用）。
    pub fn refresh_autocomplete(&mut self) {
        self.autocomplete.navigated = false;
        if self.composer.is_reverse_searching() {
            self.autocomplete.clear();
            return;
        }
        self.autocomplete.recompute(
            self.composer.text(),
            self.composer.cursor(),
            &self.commands,
            &self.models,
            &self.sessions,
            &self.providers,
            &self.files,
        );
    }

    fn submit_composer_input(&mut self, width: u16) -> Vec<TuiAction> {
        self.fullscreen.clear_selection();
        let submitted = self.composer.take_submission();
        self.autocomplete.clear();
        if submitted.is_empty() {
            if !self.session.provider_ready && !self.is_busy() && !self.compacting {
                return vec![TuiAction::OpenAuthForProvider(None)];
            }
            return Vec::new();
        }
        self.composer.push_history(&submitted);

        let slash_rest = submitted.strip_prefix('/').or_else(|| {
            (!submitted.contains('\n'))
                .then(|| submitted.trim_start().strip_prefix('/'))
                .flatten()
        });
        if let Some(after_slash) = slash_rest {
            let mut parts = after_slash.splitn(2, char::is_whitespace);
            let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let args = parts
                .next()
                .map_or_else(String::new, |s| s.trim().to_owned());
            return vec![TuiAction::ExecuteSlash { name, args }];
        }

        if self.compacting {
            self.push_notice(
                "wait for compaction to finish or press Esc to cancel",
                false,
                width,
            );
            return Vec::new();
        }

        if self.is_busy() {
            self.steer_sent_count = self.steer_sent_count.saturating_add(1);
            return vec![TuiAction::Steer(submitted)];
        }

        let bang_rest = submitted.strip_prefix('!').or_else(|| {
            (!submitted.contains('\n'))
                .then(|| submitted.trim_start().strip_prefix('!'))
                .flatten()
        });
        if let Some(cmd) = bang_rest {
            return vec![TuiAction::RunLocalShell(cmd.trim().to_owned())];
        }

        vec![TuiAction::SubmitPrompt(submitted)]
    }

    fn last_assistant_reply(&self) -> Option<String> {
        self.transcript.entries().iter().rev().find_map(|entry| {
            if let TranscriptEntry::AssistantMarkdown { markdown } = entry
                && !markdown.trim().is_empty()
            {
                Some(markdown.clone())
            } else {
                None
            }
        })
    }
}
