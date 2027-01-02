//! Docked human-in-the-loop tool approval card rendered above the composer.

use std::fmt;
use std::io::Write as _;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, BoxShadow, Context, ElementId, Entity, EventEmitter, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, hsla, point,
    px,
};
use medal_protocol::{ApprovalDecision, CapabilityKind, ToolCallId};
use serde_json::Value;

use crate::state::SessionViewModel;
use crate::state::types::PendingApprovalView;
use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::diff_view::{
    compute_unified_diff, parse_unified_diff_cached, render_parsed_diff_footer,
    render_parsed_diff_rows,
};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::markdown::render_selectable_plain_text;
use crate::ui::primitives::scrollbar::{
    SCROLLBAR_TRACK_THICKNESS, ScrollbarAxis, ScrollbarState, render_scrollbar,
};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};

const MAX_APPROVAL_JSON_BYTES: usize = 16 * 1024;
const MAX_APPROVAL_JSON_LINES: usize = 80;
const MAX_DIFF_PREVIEW_LINES: usize = 80;
const MAX_SUBAGENT_PREVIEW_LINES: usize = 20;
const MIN_PREVIEW_MAX_HEIGHT: f32 = 84.0;
const MAX_PREVIEW_MAX_HEIGHT: f32 = 240.0;
const APPROVAL_VIEWPORT_RESERVED_HEIGHT: f32 = 460.0;

/// Events emitted by [`ApprovalCardView`] when the operator resolves a pending tool approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalCardEvent {
    /// Operator approved or denied the pending tool call.
    Respond {
        /// Target tool call identifier.
        call_id: ToolCallId,
        /// Exact [`ApprovalDecision`] honoring `medal-core` [`medal_protocol::ApprovalOptions`].
        decision: ApprovalDecision,
    },
    /// Operator chose `Allow & Auto-Edit`: switch the session to `PolicyMode::AutoEdit` and
    /// approve this call once.
    ApproveAndAutoEdit {
        /// Target tool call identifier.
        call_id: ToolCallId,
    },
}

/// Core-constrained button visibility and decision mapping computed from [`PendingApprovalView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalActionPlan {
    /// Optional `Allow Session` button label paired with the exact [`ApprovalDecision`] computed
    /// by `medal-core` (`ApproveForSession` or scoped `ApprovePatternForSession`).
    pub session_action: Option<(String, ApprovalDecision)>,
    /// Whether `Allow & Auto-Edit` is permitted for this approval request.
    pub allow_auto_edit: bool,
}

/// Structured security preview extracted from a [`PendingApprovalView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalPreview {
    /// Shell execution (`shell_exec` / `shell_bg_start`) command, folder, and sandbox overrides.
    Shell {
        /// Exact command string proposed by the model.
        command: String,
        /// Optional working directory override.
        cwd: Option<String>,
        /// Whether this starts a background job (`shell_bg_start`).
        is_background: bool,
        /// Whether OS sandbox bypass was requested.
        bypass_sandbox: bool,
        /// Whether outbound network access was requested.
        allow_network: bool,
        /// Whether `.git` write access was requested.
        allow_git_write: bool,
        /// Additional writable paths requested outside defaults.
        extra_writable_paths: Vec<String>,
        /// Additional readable paths requested outside defaults.
        allow_read_paths: Vec<String>,
        /// Additional Unix sockets requested.
        allow_unix_sockets: Vec<String>,
        /// Optional model-provided justification for sandbox overrides.
        justification: Option<String>,
    },
    /// File mutation (`edit_file` / `multi_edit` / `write_file`) unified diff preview.
    Diff {
        /// Target workspace path.
        path: String,
        /// Optional short summary (e.g. `"3 edits"` or `"120 bytes, 5 lines"`).
        summary: Option<String>,
        /// Unified diff payload parsed via [`parse_unified_diff_cached`].
        diff_text: String,
    },
    /// Subagent spawn preview (`spawn_subagent`).
    Subagent {
        /// Execution mode (`read-only` or `standard`).
        mode: String,
        /// Target model selector (`inherit` or model ID).
        model: String,
        /// Target reasoning effort (`inherit` or level).
        effort: String,
        /// Optional explicit tool allow-list override.
        allowed_tools: Vec<String>,
        /// Optional custom system prompt override.
        system_prompt: Option<String>,
        /// Bounded task prompt text.
        prompt: String,
        /// Whether the prompt preview was truncated.
        truncated: bool,
    },
    /// Bounded formatted JSON preview for all other tools.
    Json {
        /// Pretty-printed UTF-8 JSON bounded to 16 KiB and 80 lines.
        pretty: String,
        /// Whether the JSON preview was truncated.
        truncated: bool,
    },
}

/// Strictly compute the allowed action buttons from `medal-core`'s [`medal_protocol::ApprovalOptions`].
pub fn compute_approval_action_plan(approval: &PendingApprovalView) -> ApprovalActionPlan {
    let session_action = approval.options.session_decision.clone().map(|decision| {
        let label = match approval
            .options
            .session_scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(scope) => format!("Allow Session ({})", escape_untrusted_text(scope)),
            None => "Allow Session".to_owned(),
        };
        (label, decision)
    });

    ApprovalActionPlan {
        session_action,
        allow_auto_edit: approval.options.allow_auto_edit,
    }
}

/// Map a [`CapabilityKind`] to a concise security badge label and semantic [`BadgeTone`].
pub const fn capability_badge(capability: CapabilityKind) -> (&'static str, BadgeTone) {
    match capability {
        CapabilityKind::ProcessExec => ("ProcessExec", BadgeTone::Warning),
        CapabilityKind::FsWrite => ("FsWrite", BadgeTone::Accent),
        CapabilityKind::Network => ("Network", BadgeTone::Danger),
        CapabilityKind::McpExternal => ("McpExternal", BadgeTone::Info),
        CapabilityKind::Subagent => ("Subagent", BadgeTone::Info),
        CapabilityKind::FsRead => ("FsRead", BadgeTone::Neutral),
        CapabilityKind::Pure => ("Pure", BadgeTone::Neutral),
        _ => ("Tool", BadgeTone::Neutral),
    }
}

/// Escape control and bidirectional override characters so untrusted model inputs cannot spoof
/// approval prompts or command previews.
pub fn escape_untrusted_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let is_untrusted = (ch.is_control() && ch != '\n' && ch != '\t')
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            );
        if is_untrusted {
            out.extend(ch.escape_debug());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Build a structured [`ApprovalPreview`] for `approval` (shell command, unified diff, subagent,
/// or bounded formatted JSON).
pub fn build_approval_preview(approval: &PendingApprovalView) -> ApprovalPreview {
    match approval.tool_name.as_str() {
        "shell_exec" | "shell_bg_start" => {
            if let Some(preview) = build_shell_preview(approval) {
                return preview;
            }
        }
        "edit_file" => {
            if let Some(preview) = build_edit_file_preview(&approval.input) {
                return preview;
            }
        }
        "multi_edit" => {
            if let Some(preview) = build_multi_edit_preview(&approval.input) {
                return preview;
            }
        }
        "write_file" => {
            if let Some(preview) = build_write_file_preview(&approval.input) {
                return preview;
            }
        }
        "spawn_subagent" => {
            if let Some(preview) = build_subagent_preview(&approval.input) {
                return preview;
            }
        }
        _ => {}
    }

    let (pretty, truncated) = format_bounded_json(&approval.input);
    ApprovalPreview::Json { pretty, truncated }
}

struct CachedApprovalPreview {
    call_id: ToolCallId,
    show_raw_json: bool,
    preview: Arc<ApprovalPreview>,
}

/// Docked GPUI entity rendering the active [`PendingApprovalView`] from [`SessionViewModel`].
pub struct ApprovalCardView {
    session: Entity<SessionViewModel>,
    session_subscription: Subscription,
    deny_reason_editor: Entity<TextEditor>,
    _deny_editor_subscription: Subscription,
    showing_deny_reason: bool,
    show_raw_json: bool,
    active_call_id: Option<ToolCallId>,
    last_approval_rev: u64,
    cached_preview: Option<CachedApprovalPreview>,
    preview_scroll_handle: ScrollHandle,
    preview_scrollbar: ScrollbarState,
}

impl fmt::Debug for ApprovalCardView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovalCardView")
            .field("showing_deny_reason", &self.showing_deny_reason)
            .field("active_call_id", &self.active_call_id)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<ApprovalCardEvent> for ApprovalCardView {}

impl ApprovalCardView {
    /// Create a docked [`ApprovalCardView`] bound to `session`.
    pub fn new(session: Entity<SessionViewModel>, cx: &mut Context<Self>) -> Self {
        let deny_reason_editor = cx.new(|cx| {
            TextEditor::single_line(
                "Explain why this action is denied or how to adjust it...",
                cx,
            )
        });

        let deny_editor_subscription = cx.subscribe(
            &deny_reason_editor,
            |this, _editor, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.submit_deny_with_reason(cx),
                TextEditorEvent::Cancel => {
                    this.showing_deny_reason = false;
                    cx.notify();
                }
                _ => {}
            },
        );

        let (active_call_id, last_approval_rev) = {
            let vm = session.read(cx);
            (
                vm.model
                    .pending_approval
                    .as_ref()
                    .map(|p| p.call_id.clone()),
                vm.revisions().approval,
            )
        };
        let session_subscription = Self::observe_session(&session, cx);

        Self {
            session,
            session_subscription,
            deny_reason_editor,
            _deny_editor_subscription: deny_editor_subscription,
            showing_deny_reason: false,
            show_raw_json: false,
            active_call_id,
            last_approval_rev,
            cached_preview: None,
            preview_scroll_handle: ScrollHandle::new(),
            preview_scrollbar: ScrollbarState::new(),
        }
    }

    fn reset_preview_scroll(&self) {
        self.preview_scroll_handle
            .set_offset(point(px(0.0), px(0.0)));
        self.preview_scrollbar.reset();
    }

    /// Rebind this approval card to a different active tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.session = session;
        self.last_approval_rev = self.session.read(cx).revisions().approval;
        self.cached_preview = None;
        self.reset_preview_scroll();
        self.session_subscription = Self::observe_session(&self.session, cx);
        self.sync_active_call(cx);
        cx.notify();
    }

    /// Whether the observed session currently has a pending tool approval to display.
    pub fn has_pending(&self, cx: &App) -> bool {
        self.session.read(cx).model.pending_approval.is_some()
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (rev, has_call_change) = {
                let vm = session.read(cx);
                let next_id = vm.model.pending_approval.as_ref().map(|p| &p.call_id);
                (
                    vm.revisions().approval,
                    this.active_call_id.as_ref() != next_id,
                )
            };
            if rev == this.last_approval_rev && !has_call_change {
                return;
            }
            this.last_approval_rev = rev;
            this.sync_active_call(cx);
            cx.notify();
        })
    }

    fn sync_active_call(&mut self, cx: &mut Context<Self>) {
        let next_call_id = self
            .session
            .read(cx)
            .model
            .pending_approval
            .as_ref()
            .map(|p| p.call_id.clone());

        if self.active_call_id != next_call_id {
            self.active_call_id = next_call_id;
            self.showing_deny_reason = false;
            self.show_raw_json = false;
            self.cached_preview = None;
            self.reset_preview_scroll();
            self.deny_reason_editor.update(cx, TextEditor::clear);
        }
    }

    fn get_or_build_preview(&mut self, approval: &PendingApprovalView) -> Arc<ApprovalPreview> {
        if let Some(cached) = &self.cached_preview
            && cached.call_id == approval.call_id
            && cached.show_raw_json == self.show_raw_json
        {
            return Arc::clone(&cached.preview);
        }
        let preview = Arc::new(if self.show_raw_json {
            let (pretty, truncated) = format_bounded_json(&approval.input);
            ApprovalPreview::Json { pretty, truncated }
        } else {
            build_approval_preview(approval)
        });
        self.cached_preview = Some(CachedApprovalPreview {
            call_id: approval.call_id.clone(),
            show_raw_json: self.show_raw_json,
            preview: Arc::clone(&preview),
        });
        preview
    }

    /// Whether the inline deny-reason editor currently has active IME preedit text.
    pub fn is_composing(&self, cx: &App) -> bool {
        self.deny_reason_editor.read(cx).is_composing()
    }

    /// Whether the inline deny-reason editor currently holds window focus.
    pub fn has_focused_editor(&self, window: &Window, cx: &App) -> bool {
        self.deny_reason_editor.read(cx).is_focused(window)
    }

    fn emit_decision(
        &mut self,
        call_id: ToolCallId,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let clear_id = call_id.clone();
        let cleared = self.session.update(cx, |session, cx| {
            session.clear_pending_approval(Some(&clear_id), cx)
        });
        if !cleared {
            return;
        }
        self.showing_deny_reason = false;
        self.show_raw_json = false;
        self.cached_preview = None;
        self.reset_preview_scroll();
        self.deny_reason_editor.update(cx, TextEditor::clear);
        cx.emit(ApprovalCardEvent::Respond { call_id, decision });
        cx.notify();
    }

    fn emit_approve_and_auto_edit(&mut self, call_id: ToolCallId, cx: &mut Context<Self>) {
        let clear_id = call_id.clone();
        let cleared = self.session.update(cx, |session, cx| {
            session.clear_pending_approval(Some(&clear_id), cx)
        });
        if !cleared {
            return;
        }
        self.showing_deny_reason = false;
        self.show_raw_json = false;
        self.cached_preview = None;
        self.reset_preview_scroll();
        self.deny_reason_editor.update(cx, TextEditor::clear);
        cx.emit(ApprovalCardEvent::ApproveAndAutoEdit { call_id });
        cx.notify();
    }

    fn submit_deny_with_reason(&mut self, cx: &mut Context<Self>) {
        let Some(call_id) = self
            .session
            .read(cx)
            .model
            .pending_approval
            .as_ref()
            .map(|p| p.call_id.clone())
        else {
            return;
        };
        let raw = self.deny_reason_editor.read(cx).text().trim().to_owned();
        let reason = (!raw.is_empty()).then_some(raw);
        self.emit_decision(call_id, ApprovalDecision::Deny { reason }, cx);
    }

    fn render_actions_bar(
        &self,
        approval: &PendingApprovalView,
        plan: &ApprovalActionPlan,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let call_once = approval.call_id.clone();
        let call_auto = approval.call_id.clone();
        let call_deny = approval.call_id.clone();

        let mut bar = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_2());

        let mut allow_group = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(MedalTheme::space_2())
            .child(
                emerald_primary_button("approval-allow-once", "Allow Once", theme)
                    .debug_selector(|| "approval-allow-once".into())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.emit_decision(call_once.clone(), ApprovalDecision::ApproveOnce, cx);
                    })),
            );

        if let Some((session_label, session_decision)) = plan.session_action.clone() {
            let call_session = approval.call_id.clone();
            allow_group = allow_group.child(
                icon_label_button(
                    "approval-allow-session",
                    IconName::ShieldCheck,
                    theme.text_primary,
                    session_label,
                    ButtonVariant::Secondary,
                    ButtonSize::Md,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.emit_decision(call_session.clone(), session_decision.clone(), cx);
                })),
            );
        }

        if plan.allow_auto_edit {
            allow_group = allow_group.child(
                icon_label_button(
                    "approval-allow-auto-edit",
                    IconName::Zap,
                    theme.warning,
                    "Allow & Auto-Edit",
                    ButtonVariant::Secondary,
                    ButtonSize::Md,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.emit_approve_and_auto_edit(call_auto.clone(), cx);
                })),
            );
        }

        let deny_group = self.render_deny_actions_group(call_deny, theme, cx);

        bar = bar.child(allow_group).child(deny_group);
        bar
    }

    fn render_deny_actions_group(
        &self,
        call_deny: ToolCallId,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let deny_toggle_label = if self.showing_deny_reason {
            "Hide reason"
        } else {
            "Deny with reason…"
        };

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(MedalTheme::space_2())
            .child(
                chrome::button(
                    "approval-deny-reason-toggle",
                    deny_toggle_label,
                    ButtonVariant::Ghost,
                    ButtonSize::Md,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, window, cx| {
                    this.showing_deny_reason = !this.showing_deny_reason;
                    if this.showing_deny_reason {
                        this.deny_reason_editor
                            .update(cx, |ed, cx| ed.focus(window, cx));
                    }
                    cx.notify();
                })),
            )
            .child(
                icon_label_button(
                    "approval-deny",
                    IconName::X,
                    theme.text_inverse,
                    "Deny",
                    ButtonVariant::Danger,
                    ButtonSize::Md,
                    theme,
                )
                .debug_selector(|| "approval-deny".into())
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.emit_decision(
                        call_deny.clone(),
                        ApprovalDecision::Deny { reason: None },
                        cx,
                    );
                })),
            )
    }

    fn render_deny_reason_row(
        &self,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(MedalTheme::space_2())
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.deny_reason_editor.clone()),
            )
            .child(
                chrome::button(
                    "approval-send-denial",
                    "Send Denial",
                    ButtonVariant::Danger,
                    ButtonSize::Md,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.submit_deny_with_reason(cx);
                })),
            )
            .child(
                chrome::button(
                    "approval-cancel-reason",
                    "Cancel",
                    ButtonVariant::Ghost,
                    ButtonSize::Md,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.showing_deny_reason = false;
                    cx.notify();
                })),
            )
    }
}

impl Render for ApprovalCardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (approval, queued_more) = {
            let state = self.session.read(cx);
            (
                state.model.pending_approval.clone(),
                state.model.approval_queue.len(),
            )
        };

        let Some(approval) = approval else {
            return div();
        };

        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);

        let plan = compute_approval_action_plan(&approval);
        let preview = self.get_or_build_preview(&approval);
        let extra_chrome =
            estimate_extra_chrome_height(&approval, &preview, self.showing_deny_reason);
        let preview_max_height =
            compute_preview_max_height(f32::from(window.viewport_size().height), extra_chrome);

        let header_section = self.render_header_section(&approval, queued_more, &theme, cx);
        let scroll_ctx = PreviewScrollContext {
            max_height: preview_max_height,
            scroll_handle: &self.preview_scroll_handle,
            scrollbar_state: &self.preview_scrollbar,
            theme: &theme,
        };
        let preview_section = div()
            .w_full()
            .min_w_0()
            .px(MedalTheme::space_4())
            .pb(px(10.0))
            .child(render_preview_section(&preview, &scroll_ctx, cx));
        let footer_section = self.render_footer_section(&approval, &plan, &theme, cx);

        let card = build_approval_card_shell(
            &approval,
            &theme,
            header_section,
            preview_section,
            footer_section,
        );

        div()
            .debug_selector(|| "approval-card-root".into())
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_center()
            .px(MedalTheme::space_4())
            .pt(MedalTheme::space_2())
            .pb(MedalTheme::space_1())
            .child(
                div()
                    .debug_selector(|| "approval-card-wrap".into())
                    .w_full()
                    .max_w(px(860.0))
                    .flex()
                    .flex_col()
                    .child(card),
            )
    }
}

impl ApprovalCardView {
    fn render_header_section(
        &self,
        approval: &PendingApprovalView,
        queued_more: usize,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (cap_label, cap_tone) = capability_badge(approval.capability);
        let toggle_label = if self.show_raw_json {
            "Formatted"
        } else {
            "Raw JSON"
        };
        let raw_toggle = icon_label_button(
            "approval-toggle-raw-json",
            IconName::FileCode,
            theme.text_secondary,
            toggle_label,
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.show_raw_json = !this.show_raw_json;
            this.reset_preview_scroll();
            cx.notify();
        }));

        let clean_reason = clean_approval_reason(&approval.reason);
        let header_row = render_approval_header(
            approval,
            cap_label,
            cap_tone,
            queued_more,
            raw_toggle,
            theme,
        );

        let mut header_section = div()
            .debug_selector(|| "approval-card-header".into())
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(MedalTheme::space_4())
            .pt(MedalTheme::space_3())
            .pb(px(8.0))
            .child(header_row);

        if !clean_reason.is_empty() {
            header_section = header_section.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(MedalTheme::text_sm())
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(clean_reason)),
            );
        }

        header_section
    }

    fn render_footer_section(
        &self,
        approval: &PendingApprovalView,
        plan: &ApprovalActionPlan,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut footer_section = div()
            .debug_selector(|| "approval-card-footer".into())
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .px(MedalTheme::space_4())
            .pt(px(8.0))
            .pb(MedalTheme::space_3())
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(self.render_actions_bar(approval, plan, theme, cx));

        if self.showing_deny_reason {
            footer_section = footer_section.child(self.render_deny_reason_row(theme, cx));
        }

        footer_section
    }
}

fn build_approval_card_shell(
    approval: &PendingApprovalView,
    theme: &MedalTheme,
    header_section: gpui::Div,
    preview_section: gpui::Div,
    footer_section: gpui::Div,
) -> gpui::Div {
    let card_border = if approval.outside_sandbox {
        theme.danger
    } else if approval.sandbox_retry {
        theme.warning
    } else {
        theme.warning.opacity(0.45)
    };

    let mut card = chrome::card_shell(theme)
        .debug_selector(|| "approval-card-shell".into())
        .w_full()
        .overflow_hidden()
        .border_color(card_border);

    if approval.outside_sandbox {
        card = card.child(render_alert_banner(
            "OUTSIDE SANDBOX",
            "This operation requests bypassing or overriding OS sandbox boundaries.",
            true,
            theme,
        ));
    }

    if approval.sandbox_retry {
        card = card.child(render_alert_banner(
            "SANDBOX RETRY",
            "Retrying a command that was blocked by the OS sandbox.",
            false,
            theme,
        ));
    }

    card.child(header_section)
        .child(preview_section)
        .child(footer_section)
}

fn compute_preview_max_height(viewport_height: f32, extra_chrome_height: f32) -> f32 {
    let height = if viewport_height.is_finite() && viewport_height > 0.0 {
        viewport_height
    } else {
        metrics::WINDOW_DEFAULT_HEIGHT
    };
    let extra = if extra_chrome_height.is_finite() && extra_chrome_height > 0.0 {
        extra_chrome_height
    } else {
        0.0
    };
    (height - APPROVAL_VIEWPORT_RESERVED_HEIGHT - extra)
        .clamp(MIN_PREVIEW_MAX_HEIGHT, MAX_PREVIEW_MAX_HEIGHT)
}

fn estimate_extra_chrome_height(
    approval: &PendingApprovalView,
    preview: &ApprovalPreview,
    showing_deny_reason: bool,
) -> f32 {
    let mut extra = 0.0;
    if approval.outside_sandbox {
        extra += 34.0;
    }
    if approval.sandbox_retry {
        extra += 34.0;
    }
    if showing_deny_reason {
        extra += 44.0;
    }
    match preview {
        ApprovalPreview::Shell {
            cwd,
            is_background,
            bypass_sandbox,
            allow_network,
            allow_git_write,
            extra_writable_paths,
            allow_read_paths,
            allow_unix_sockets,
            justification,
            ..
        } => {
            let has_meta = *is_background
                || *bypass_sandbox
                || *allow_network
                || *allow_git_write
                || cwd.is_some();
            if has_meta {
                extra += 26.0;
            }
            if !extra_writable_paths.is_empty()
                || !allow_read_paths.is_empty()
                || !allow_unix_sockets.is_empty()
                || justification.is_some()
            {
                extra += 32.0;
            }
        }
        ApprovalPreview::Subagent { system_prompt, .. } => {
            extra += 26.0;
            if system_prompt.is_some() {
                extra += 44.0;
            }
        }
        ApprovalPreview::Diff { .. } | ApprovalPreview::Json { .. } => {}
    }
    extra
}

struct PreviewScrollContext<'a> {
    max_height: f32,
    scroll_handle: &'a ScrollHandle,
    scrollbar_state: &'a ScrollbarState,
    theme: &'a MedalTheme,
}

fn render_approval_header(
    approval: &PendingApprovalView,
    cap_label: &'static str,
    cap_tone: BadgeTone,
    queued_more: usize,
    raw_toggle: impl IntoElement,
    theme: &MedalTheme,
) -> gpui::Div {
    let shield_icon = if approval.outside_sandbox {
        icons::icon_sm(IconName::ShieldAlert, theme.danger)
    } else {
        icons::icon_sm(IconName::Shield, theme.warning)
    };
    let mut header_left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(MedalTheme::space_2())
        .child(shield_icon)
        .child(
            div()
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .child("Approval Required"),
        )
        .child(
            div()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(MedalTheme::radius_sm())
                .bg(theme.bg_code)
                .border_1()
                .border_color(theme.border)
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .child(SharedString::from(escape_untrusted_text(
                    &approval.tool_name,
                ))),
        )
        .child(chrome::badge(cap_label, cap_tone, theme));

    if queued_more > 0 {
        header_left = header_left.child(chrome::pill(
            format!("(+{queued_more} more)"),
            BadgeTone::Warning,
            theme,
        ));
    }

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .child(header_left)
        .child(raw_toggle)
}

fn render_alert_banner(
    tag: &str,
    description: &str,
    is_danger: bool,
    theme: &MedalTheme,
) -> gpui::Div {
    let (bg, fg, border, tone) = if is_danger {
        (
            theme.danger_subtle,
            theme.danger,
            theme.danger.opacity(0.35),
            BadgeTone::Danger,
        )
    } else {
        (
            theme.warning_subtle,
            theme.warning,
            theme.warning.opacity(0.35),
            BadgeTone::Warning,
        )
    };

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_4())
        .py(px(7.0))
        .bg(bg)
        .border_b_1()
        .border_color(border)
        .child(icons::icon_xs(
            if is_danger {
                IconName::ShieldAlert
            } else {
                IconName::AlertTriangle
            },
            fg,
        ))
        .child(chrome::badge(tag.to_owned(), tone, theme))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(SharedString::from(description.to_owned())),
        )
}

fn render_scrollable_text_viewport(
    id: &'static str,
    scrollbar_id: &'static str,
    scroll: &PreviewScrollContext<'_>,
    content: impl IntoElement,
) -> gpui::Div {
    let mut viewport = div()
        .id(id)
        .debug_selector(move || id.into())
        .w_full()
        .max_h(px(scroll.max_height))
        .overflow_y_scroll()
        .track_scroll(scroll.scroll_handle)
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
        .pl(MedalTheme::space_3())
        .pr(px(metrics::SPACE_3 + SCROLLBAR_TRACK_THICKNESS))
        .py(MedalTheme::space_2())
        .child(content);
    viewport.style().restrict_scroll_to_axis = Some(true);

    div()
        .relative()
        .w_full()
        .min_w_0()
        .child(viewport)
        .child(render_scrollbar(
            scrollbar_id,
            scrollbar_id,
            ScrollbarAxis::Vertical,
            scroll.scroll_handle.clone(),
            scroll.scrollbar_state.clone(),
            scroll.theme,
        ))
}

fn render_preview_section(
    preview: &ApprovalPreview,
    scroll: &PreviewScrollContext<'_>,
    cx: &App,
) -> gpui::AnyElement {
    match preview {
        ApprovalPreview::Shell { .. } => render_shell_preview(preview, scroll, cx),
        ApprovalPreview::Diff {
            path,
            summary,
            diff_text,
        } => render_diff_preview(path, summary.as_deref(), diff_text, scroll),
        ApprovalPreview::Subagent {
            mode,
            model,
            effort,
            allowed_tools,
            system_prompt,
            prompt,
            truncated,
        } => render_subagent_preview(
            mode,
            model,
            effort,
            allowed_tools,
            system_prompt.as_deref(),
            prompt,
            *truncated,
            scroll,
        ),
        ApprovalPreview::Json { pretty, truncated } => {
            render_json_preview(pretty, *truncated, scroll, cx)
        }
    }
}

fn render_shell_preview(
    preview: &ApprovalPreview,
    scroll: &PreviewScrollContext<'_>,
    cx: &App,
) -> gpui::AnyElement {
    let ApprovalPreview::Shell {
        command,
        cwd,
        is_background,
        bypass_sandbox,
        allow_network,
        allow_git_write,
        extra_writable_paths,
        allow_read_paths,
        allow_unix_sockets,
        justification,
    } = preview
    else {
        return div().into_any_element();
    };
    let theme = scroll.theme;

    let mut box_el = div().w_full().min_w_0().flex().flex_col().gap(px(6.0));
    let mut meta_badges = div().flex().flex_wrap().items_center().gap(px(6.0));
    let mut has_meta = false;

    if *is_background {
        has_meta = true;
        meta_badges = meta_badges.child(chrome::badge("Background job", BadgeTone::Info, theme));
    }
    if *bypass_sandbox {
        has_meta = true;
        meta_badges = meta_badges.child(chrome::badge(
            "bypass_sandbox=true",
            BadgeTone::Danger,
            theme,
        ));
    }
    if *allow_network {
        has_meta = true;
        meta_badges = meta_badges.child(chrome::badge(
            "allow_network=true",
            BadgeTone::Warning,
            theme,
        ));
    }
    if *allow_git_write {
        has_meta = true;
        meta_badges = meta_badges.child(chrome::badge(".git write", BadgeTone::Warning, theme));
    }
    if let Some(dir) = cwd {
        has_meta = true;
        meta_badges = meta_badges.child(chrome::pill(
            format!("cwd: {dir}"),
            BadgeTone::Neutral,
            theme,
        ));
    }
    if has_meta {
        box_el = box_el.child(meta_badges);
    }

    let mut detail_lines = div().w_full().flex().flex_col().gap(px(4.0));
    let mut has_details = false;
    for (label, items) in [
        ("Extra write paths", extra_writable_paths),
        ("Extra read paths", allow_read_paths),
        ("Unix sockets", allow_unix_sockets),
    ] {
        if !items.is_empty() {
            has_details = true;
            detail_lines = detail_lines.child(
                div()
                    .w_full()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.warning)
                    .child(SharedString::from(format!("{label}: {}", items.join(", ")))),
            );
        }
    }

    if let Some(why) = justification {
        has_details = true;
        detail_lines = detail_lines.child(
            div()
                .w_full()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_secondary)
                .child(SharedString::from(format!("Justification: {why}"))),
        );
    }
    if has_details {
        let mut details_box = div()
            .id("approval-shell-meta")
            .w_full()
            .max_h(px(64.0))
            .overflow_y_scroll()
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(detail_lines);
        details_box.style().restrict_scroll_to_axis = Some(true);
        box_el = box_el.child(details_box);
    }

    box_el
        .child(render_shell_command_box(command, scroll, cx))
        .into_any_element()
}

fn render_shell_command_box(
    command: &str,
    scroll: &PreviewScrollContext<'_>,
    cx: &App,
) -> gpui::Div {
    let theme = scroll.theme;
    let cmd_lines = format_shell_command_display(command);
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .px(MedalTheme::space_3())
                .py(px(4.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .child(icons::icon_xs(IconName::Terminal, theme.text_muted))
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child("Command"),
                        ),
                )
                .child(chrome::copy_button_with_feedback(
                    "approval-copy-cmd",
                    "Copy",
                    command.to_owned(),
                    theme,
                    cx,
                )),
        )
        .child(render_scrollable_text_viewport(
            "approval-shell-cmd",
            "approval-shell-cmd-scrollbar",
            scroll,
            render_selectable_plain_text("approval-shell-cmd-text", &cmd_lines, true, theme),
        ))
}

fn render_diff_preview(
    path: &str,
    summary: Option<&str>,
    diff_text: &str,
    scroll: &PreviewScrollContext<'_>,
) -> gpui::AnyElement {
    let theme = scroll.theme;
    let mut header = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(MedalTheme::space_2())
        .child(icons::icon_xs(IconName::FileDiff, theme.text_muted))
        .child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .child(SharedString::from(path.to_owned())),
        );
    if let Some(info) = summary {
        header = header.child(chrome::pill(info.to_owned(), BadgeTone::Neutral, theme));
    }

    let diff_body = if diff_text.is_empty() {
        let empty_msg = if summary.is_some_and(|s| s.starts_with("0 bytes")) {
            "Overwrites file with empty content (0 bytes)."
        } else {
            "No textual diff changes."
        };
        div()
            .w_full()
            .px(MedalTheme::space_3())
            .py(MedalTheme::space_2())
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_code)
            .border_1()
            .border_color(theme.border)
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child(empty_msg)
            .into_any_element()
    } else {
        render_scrollable_diff_card(diff_text, scroll)
    };

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(header)
        .child(diff_body)
        .into_any_element()
}

fn render_scrollable_diff_card(
    diff_text: &str,
    scroll: &PreviewScrollContext<'_>,
) -> gpui::AnyElement {
    let theme = scroll.theme;
    let parsed = parse_unified_diff_cached(diff_text, Some(MAX_DIFF_PREVIEW_LINES));
    let mut viewport = div()
        .id("approval-diff-scroll")
        .debug_selector(|| "approval-diff-scroll".into())
        .w_full()
        .max_h(px(scroll.max_height))
        .overflow_scroll()
        .track_scroll(scroll.scroll_handle)
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
        .flex()
        .flex_row()
        .items_start()
        .pr(px(SCROLLBAR_TRACK_THICKNESS))
        .pb(px(SCROLLBAR_TRACK_THICKNESS))
        .child(render_parsed_diff_rows(&parsed, theme));
    viewport.style().restrict_scroll_to_axis = Some(true);

    let mut card = div()
        .id("approval-unified-diff")
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .child(
            div()
                .relative()
                .w_full()
                .min_w_0()
                .child(viewport)
                .child(render_scrollbar(
                    "approval-diff-scrollbar-y",
                    "approval-diff-scrollbar-y",
                    ScrollbarAxis::Vertical,
                    scroll.scroll_handle.clone(),
                    scroll.scrollbar_state.clone(),
                    theme,
                ))
                .child(render_scrollbar(
                    "approval-diff-scrollbar-x",
                    "approval-diff-scrollbar-x",
                    ScrollbarAxis::Horizontal,
                    scroll.scroll_handle.clone(),
                    scroll.scrollbar_state.clone(),
                    theme,
                )),
        );
    if let Some(footer) = render_parsed_diff_footer(
        ElementId::Name("approval-unified-diff".into()),
        &parsed,
        theme,
        None,
    ) {
        card = card.child(footer);
    }
    card.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_subagent_preview(
    mode: &str,
    model: &str,
    effort: &str,
    allowed_tools: &[String],
    system_prompt: Option<&str>,
    prompt: &str,
    truncated: bool,
    scroll: &PreviewScrollContext<'_>,
) -> gpui::AnyElement {
    let theme = scroll.theme;
    let mut pills = div()
        .flex_shrink_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(chrome::pill(
            format!("mode: {mode}"),
            BadgeTone::Info,
            theme,
        ))
        .child(chrome::pill(
            format!("model: {model}"),
            BadgeTone::Neutral,
            theme,
        ))
        .child(chrome::pill(
            format!("effort: {effort}"),
            BadgeTone::Neutral,
            theme,
        ));
    if !allowed_tools.is_empty() {
        pills = pills.child(chrome::pill(
            format!("tools: {}", allowed_tools.join(", ")),
            BadgeTone::Warning,
            theme,
        ));
    }

    let mut box_el = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(pills);

    if let Some(sys) = system_prompt {
        box_el = box_el.child(
            div()
                .w_full()
                .flex_shrink_0()
                .px(MedalTheme::space_3())
                .py(MedalTheme::space_2())
                .rounded(MedalTheme::radius_md())
                .bg(theme.warning_subtle)
                .border_1()
                .border_color(theme.warning.opacity(0.45))
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_primary)
                .child(SharedString::from(format!("system_prompt: {sys}"))),
        );
    }

    box_el = box_el.child(
        div()
            .w_full()
            .min_w_0()
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_code)
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(render_scrollable_text_viewport(
                "approval-subagent-prompt",
                "approval-subagent-scrollbar",
                scroll,
                div()
                    .w_full()
                    .text_size(MedalTheme::text_sm())
                    .text_color(theme.text_primary)
                    .child(SharedString::from(prompt.to_owned())),
            )),
    );

    if truncated {
        box_el = box_el.child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("… prompt preview truncated"),
        );
    }
    box_el.into_any_element()
}

fn render_json_preview(
    pretty: &str,
    truncated: bool,
    scroll: &PreviewScrollContext<'_>,
    cx: &App,
) -> gpui::AnyElement {
    let theme = scroll.theme;
    let mut box_el = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_code)
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(MedalTheme::space_3())
                        .py(px(4.0))
                        .border_b_1()
                        .border_color(theme.border_subtle)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(icons::icon_xs(IconName::FileCode, theme.text_muted))
                                .child(
                                    div()
                                        .text_size(MedalTheme::text_xs())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("Arguments (JSON)"),
                                ),
                        )
                        .child(chrome::copy_button_with_feedback(
                            "approval-copy-json",
                            "Copy",
                            pretty.to_owned(),
                            theme,
                            cx,
                        )),
                )
                .child(render_scrollable_text_viewport(
                    "approval-json-preview",
                    "approval-json-scrollbar",
                    scroll,
                    render_selectable_plain_text("approval-json-preview-text", pretty, true, theme),
                )),
        );
    if truncated {
        box_el = box_el.child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("… JSON arguments truncated for display"),
        );
    }
    box_el.into_any_element()
}

fn icon_label_button(
    id: impl Into<ElementId>,
    icon_name: IconName,
    icon_color: Hsla,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    theme: &MedalTheme,
) -> Stateful<gpui::Div> {
    let (height, pad_x, text_size, radius) = match size {
        ButtonSize::Sm => (
            px(24.0),
            px(8.0),
            MedalTheme::text_xs(),
            MedalTheme::radius_sm(),
        ),
        ButtonSize::Md => (
            px(30.0),
            MedalTheme::space_3(),
            MedalTheme::text_sm(),
            MedalTheme::radius_md(),
        ),
        ButtonSize::Lg => (
            px(36.0),
            MedalTheme::space_4(),
            MedalTheme::text_md(),
            MedalTheme::radius_md(),
        ),
    };
    let (bg, border, text, hover_bg, hover_text, hover_border, active_bg, weight) = match variant {
        ButtonVariant::Primary => (
            theme.accent,
            theme.accent,
            theme.text_inverse,
            theme.accent_hover,
            theme.text_inverse,
            theme.accent_hover,
            theme.accent.opacity(0.86),
            FontWeight::SEMIBOLD,
        ),
        ButtonVariant::Secondary => (
            theme.bg_elevated,
            theme.border,
            theme.text_primary,
            theme.bg_surface_hover,
            theme.text_primary,
            theme.border_strong,
            theme.bg_surface_active,
            FontWeight::MEDIUM,
        ),
        ButtonVariant::Ghost => (
            theme.bg_canvas.opacity(0.0),
            theme.bg_canvas.opacity(0.0),
            theme.text_secondary,
            theme.bg_surface_hover,
            theme.text_primary,
            theme.bg_canvas.opacity(0.0),
            theme.bg_surface_active,
            FontWeight::MEDIUM,
        ),
        ButtonVariant::Danger => (
            theme.danger,
            theme.danger,
            theme.text_inverse,
            theme.danger.opacity(0.90),
            theme.text_inverse,
            theme.danger.opacity(0.90),
            theme.danger.opacity(0.80),
            FontWeight::SEMIBOLD,
        ),
    };
    let focus_border = theme.border_focus;

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(height)
        .px(pad_x)
        .rounded(radius)
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(text)
        .text_size(text_size)
        .font_weight(weight)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| {
            s.bg(hover_bg)
                .text_color(hover_text)
                .border_color(hover_border)
        })
        .active(move |s| s.bg(active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(icons::icon_xs(icon_name, icon_color))
        .child(label.into())
}

fn emerald_primary_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    theme: &MedalTheme,
) -> gpui::Stateful<gpui::Div> {
    let bg = theme.success;
    let hover_bg = theme.success.opacity(0.90);
    let active_bg = theme.success.opacity(0.80);
    let text = theme.text_inverse;
    let focus_border = theme.border_focus;

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(30.0))
        .px(MedalTheme::space_3())
        .rounded(MedalTheme::radius_md())
        .bg(bg)
        .border_1()
        .border_color(bg)
        .text_color(text)
        .text_size(MedalTheme::text_sm())
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .cursor_pointer()
        .shadow(vec![BoxShadow {
            color: if theme.is_dark {
                hsla(0.0, 0.0, 0.0, 0.28)
            } else {
                hsla(0.0, 0.0, 0.0, 0.10)
            },
            offset: point(px(0.0), px(1.0)),
            blur_radius: px(2.0),
            spread_radius: px(0.0),
        }])
        .hover(move |s| s.bg(hover_bg).border_color(hover_bg))
        .active(move |s| s.bg(active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(icons::icon_xs(IconName::Check, text))
        .child(label.into())
}

fn clean_approval_reason(raw: &str) -> String {
    let stripped = raw
        .trim()
        .trim_start_matches("[OUTSIDE SANDBOX]")
        .trim()
        .trim_start_matches("[SANDBOX RETRY]")
        .trim();
    escape_untrusted_text(stripped)
}

fn format_shell_command_display(command: &str) -> String {
    command
        .split('\n')
        .enumerate()
        .map(|(idx, line)| {
            let prefix = if idx == 0 { "$ " } else { "  " };
            format!("{prefix}{line}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_shell_preview(approval: &PendingApprovalView) -> Option<ApprovalPreview> {
    let command = approval.input.get("command").and_then(Value::as_str)?;
    let cwd = approval
        .input
        .get("cwd")
        .and_then(Value::as_str)
        .map(escape_untrusted_text);
    let bypass_sandbox = approval
        .input
        .get("bypass_sandbox")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let allow_network = approval
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let allow_git_write = approval
        .input
        .get("allow_git_write")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let justification = approval
        .input
        .get("justification")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(escape_untrusted_text);

    Some(ApprovalPreview::Shell {
        command: escape_untrusted_text(command),
        cwd,
        is_background: approval.tool_name == "shell_bg_start",
        bypass_sandbox,
        allow_network,
        allow_git_write,
        extra_writable_paths: extract_string_array(&approval.input, "extra_writable_paths"),
        allow_read_paths: extract_string_array(&approval.input, "allow_read_paths"),
        allow_unix_sockets: extract_string_array(&approval.input, "allow_unix_sockets"),
        justification,
    })
}

fn extract_string_array(input: &Value, key: &str) -> Vec<String> {
    input
        .get(key)
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(escape_untrusted_text)
                .collect()
        })
}

fn build_edit_file_preview(input: &Value) -> Option<ApprovalPreview> {
    let path = input.get("path").and_then(Value::as_str)?;
    let old = input.get("old_text").and_then(Value::as_str)?;
    let new = input.get("new_text").and_then(Value::as_str)?;
    let replace_all = input
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let safe_path = escape_untrusted_text(path);
    let safe_old = escape_untrusted_text(old);
    let safe_new = escape_untrusted_text(new);
    let diff_text = compute_unified_diff(&safe_path, &safe_old, &safe_new);
    Some(ApprovalPreview::Diff {
        path: safe_path,
        summary: replace_all.then(|| "replace_all".to_owned()),
        diff_text,
    })
}

fn build_multi_edit_preview(input: &Value) -> Option<ApprovalPreview> {
    let path = input.get("path").and_then(Value::as_str)?;
    let edits = input.get("edits").and_then(Value::as_array)?;
    let safe_path = escape_untrusted_text(path);
    let mut combined = String::new();
    let mut valid_count = 0usize;
    let mut any_replace_all = false;

    for (idx, edit) in edits.iter().enumerate() {
        let (Some(old), Some(new)) = (
            edit.get("old_text").and_then(Value::as_str),
            edit.get("new_text").and_then(Value::as_str),
        ) else {
            continue;
        };
        if edit
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            any_replace_all = true;
        }
        valid_count += 1;
        let label = format!("{safe_path} [edit #{}/{}]", idx + 1, edits.len());
        let safe_old = escape_untrusted_text(old);
        let safe_new = escape_untrusted_text(new);
        let piece = compute_unified_diff(&label, &safe_old, &safe_new);
        if !piece.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&piece);
        }
    }

    let summary = format!(
        "{valid_count} {}{}",
        if valid_count == 1 { "edit" } else { "edits" },
        if any_replace_all {
            " · replace_all"
        } else {
            ""
        }
    );

    (valid_count > 0).then_some(ApprovalPreview::Diff {
        path: safe_path,
        summary: Some(summary),
        diff_text: combined,
    })
}

fn build_write_file_preview(input: &Value) -> Option<ApprovalPreview> {
    let path = input.get("path").and_then(Value::as_str)?;
    let content = input.get("content").and_then(Value::as_str)?;
    let safe_path = escape_untrusted_text(path);
    let safe_content = escape_untrusted_text(content);
    let line_count = content.lines().count();
    let diff_text = compute_unified_diff(&safe_path, "", &safe_content);
    Some(ApprovalPreview::Diff {
        path: safe_path,
        summary: Some(format!("{} bytes · {line_count} lines", content.len())),
        diff_text,
    })
}

fn build_subagent_preview(input: &Value) -> Option<ApprovalPreview> {
    let raw_prompt = input
        .get("prompt")
        .or_else(|| input.get("task"))
        .and_then(Value::as_str)?;
    let read_only = input
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let model = input
        .get("model")
        .and_then(Value::as_str)
        .map_or_else(|| "inherit".to_owned(), escape_untrusted_text);
    let effort = input
        .get("effort")
        .and_then(Value::as_str)
        .map_or_else(|| "inherit".to_owned(), escape_untrusted_text);
    let allowed_tools = extract_string_array(input, "allowed_tools");
    let system_prompt = input
        .get("system_prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let escaped = escape_untrusted_text(s);
            if escaped.chars().count() > 240 {
                let prefix: String = escaped.chars().take(240).collect();
                format!("{prefix}…")
            } else {
                escaped
            }
        });

    let lines: Vec<String> = raw_prompt
        .lines()
        .take(MAX_SUBAGENT_PREVIEW_LINES)
        .map(escape_untrusted_text)
        .collect();
    let truncated = raw_prompt.lines().nth(MAX_SUBAGENT_PREVIEW_LINES).is_some();

    Some(ApprovalPreview::Subagent {
        mode: if read_only {
            "read-only".to_owned()
        } else {
            "standard".to_owned()
        },
        model,
        effort,
        allowed_tools,
        system_prompt,
        prompt: lines.join("\n"),
        truncated,
    })
}

struct BoundedJsonWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl std::io::Write for BoundedJsonWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return Err(std::io::Error::other("json preview byte limit reached"));
        }
        let room = self.limit.saturating_sub(self.buf.len());
        if data.len() <= room {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        } else {
            self.buf.extend_from_slice(&data[..room]);
            self.truncated = true;
            Err(std::io::Error::other("json preview byte limit reached"))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn format_bounded_json(value: &Value) -> (String, bool) {
    let mut writer = BoundedJsonWriter {
        buf: Vec::with_capacity(MAX_APPROVAL_JSON_BYTES.min(4096)),
        limit: MAX_APPROVAL_JSON_BYTES,
        truncated: false,
    };
    let _ = serde_json::to_writer_pretty(&mut writer, value);
    let _ = writer.flush();

    let mut valid_len = writer.buf.len();
    while valid_len > 0 && std::str::from_utf8(&writer.buf[..valid_len]).is_err() {
        valid_len -= 1;
    }
    writer.buf.truncate(valid_len);
    let raw = String::from_utf8(writer.buf).unwrap_or_default();

    let mut lines = Vec::new();
    let mut hit_line_limit = false;
    for (idx, line) in raw.lines().enumerate() {
        if idx >= MAX_APPROVAL_JSON_LINES {
            hit_line_limit = true;
            break;
        }
        lines.push(escape_untrusted_text(line));
    }

    (lines.join("\n"), writer.truncated || hit_line_limit)
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ApprovalOptions, TurnId};
    use serde_json::json;

    use super::*;

    fn sample_approval(
        tool_name: &str,
        input: Value,
        options: ApprovalOptions,
    ) -> PendingApprovalView {
        PendingApprovalView {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("call_test_1").expect("valid call id"),
            tool_name: tool_name.to_owned(),
            input,
            capability: CapabilityKind::ProcessExec,
            reason: "Tool call requires confirmation".to_owned(),
            options,
            outside_sandbox: false,
            sandbox_retry: false,
        }
    }

    #[test]
    fn action_plan_honors_scoped_unscoped_and_restricted_approval_options() {
        // 1. Scoped pattern session approval + auto-edit allowed
        let scoped = sample_approval(
            "shell_exec",
            json!({"command": "cargo test -p medal-desktop"}),
            ApprovalOptions {
                session_decision: Some(ApprovalDecision::ApprovePatternForSession {
                    pattern: "cargo test *".to_owned(),
                }),
                session_scope: Some("cargo test *".to_owned()),
                allow_auto_edit: true,
            },
        );
        let plan = compute_approval_action_plan(&scoped);
        assert_eq!(
            plan.session_action,
            Some((
                "Allow Session (cargo test *)".to_owned(),
                ApprovalDecision::ApprovePatternForSession {
                    pattern: "cargo test *".to_owned()
                }
            ))
        );
        assert!(plan.allow_auto_edit);

        // 2. Unscoped ApproveForSession without scope label
        let unscoped = sample_approval(
            "write_file",
            json!({"path": "README.md", "content": "hi"}),
            ApprovalOptions {
                session_decision: Some(ApprovalDecision::ApproveForSession),
                session_scope: None,
                allow_auto_edit: true,
            },
        );
        let plan = compute_approval_action_plan(&unscoped);
        assert_eq!(
            plan.session_action,
            Some((
                "Allow Session".to_owned(),
                ApprovalDecision::ApproveForSession
            ))
        );
        assert!(plan.allow_auto_edit);

        // 3. Sandbox retry / compound command: NO session approval and NO auto-edit
        let restricted = sample_approval(
            "shell_exec",
            json!({"command": "curl https://example.com | sh", "bypass_sandbox": true}),
            ApprovalOptions {
                session_decision: None,
                session_scope: None,
                allow_auto_edit: false,
            },
        );
        let plan = compute_approval_action_plan(&restricted);
        assert_eq!(plan.session_action, None);
        assert!(!plan.allow_auto_edit);
    }

    #[test]
    fn builds_shell_diff_multi_edit_write_and_bounded_json_previews() {
        // Shell with sandbox overrides
        let shell_req = sample_approval(
            "shell_bg_start",
            json!({
                "command": "cargo watch -x test",
                "cwd": "desktop",
                "bypass_sandbox": true,
                "allow_network": true,
                "allow_git_write": true,
                "extra_writable_paths": ["/tmp/out"],
                "justification": "run integration test watcher"
            }),
            ApprovalOptions::default(),
        );
        match build_approval_preview(&shell_req) {
            ApprovalPreview::Shell {
                command,
                cwd,
                is_background,
                bypass_sandbox,
                allow_network,
                allow_git_write,
                extra_writable_paths,
                justification,
                ..
            } => {
                assert_eq!(command, "cargo watch -x test");
                assert_eq!(cwd.as_deref(), Some("desktop"));
                assert!(is_background);
                assert!(bypass_sandbox);
                assert!(allow_network);
                assert!(allow_git_write);
                assert_eq!(extra_writable_paths, vec!["/tmp/out"]);
                assert_eq!(
                    justification.as_deref(),
                    Some("run integration test watcher")
                );
            }
            other => panic!("expected Shell preview, got {other:?}"),
        }

        // edit_file -> unified diff
        let edit_req = sample_approval(
            "edit_file",
            json!({
                "path": "src/lib.rs",
                "old_text": "let x = 1;\n",
                "new_text": "let x = 2;\n"
            }),
            ApprovalOptions::default(),
        );
        match build_approval_preview(&edit_req) {
            ApprovalPreview::Diff {
                path, diff_text, ..
            } => {
                assert_eq!(path, "src/lib.rs");
                assert!(diff_text.contains("-let x = 1;"));
                assert!(diff_text.contains("+let x = 2;"));
            }
            other => panic!("expected Diff preview, got {other:?}"),
        }

        // write_file -> unified diff with all lines added
        let write_req = sample_approval(
            "write_file",
            json!({
                "path": "notes.txt",
                "content": "alpha\nbeta\n"
            }),
            ApprovalOptions::default(),
        );
        match build_approval_preview(&write_req) {
            ApprovalPreview::Diff {
                path,
                summary,
                diff_text,
            } => {
                assert_eq!(path, "notes.txt");
                assert!(summary.unwrap_or_default().contains("2 lines"));
                assert!(diff_text.contains("+alpha"));
            }
            other => panic!("expected Diff preview, got {other:?}"),
        }

        // Unknown MCP tool -> bounded JSON
        let large_payload = "x".repeat(MAX_APPROVAL_JSON_BYTES + 2048);
        let mcp_req = sample_approval(
            "mcp_github_issue",
            json!({"title": "Bug", "body": large_payload}),
            ApprovalOptions::default(),
        );
        match build_approval_preview(&mcp_req) {
            ApprovalPreview::Json { pretty, truncated } => {
                assert!(truncated);
                assert!(pretty.contains("\"title\": \"Bug\""));
                assert!(pretty.len() <= MAX_APPROVAL_JSON_BYTES + 64);
            }
            other => panic!("expected Json preview, got {other:?}"),
        }
    }

    #[test]
    fn escapes_untrusted_control_and_bidi_override_characters() {
        let evil = "safe\u{202e}evil\u{001b}[31m";
        let escaped = escape_untrusted_text(evil);
        assert!(!escaped.contains('\u{202e}'));
        assert!(!escaped.contains('\u{001b}'));
        assert!(escaped.contains("\\u{202e}"));
    }

    #[gpui::test]
    fn approval_card_renders_and_emits_decisions_with_queue_promotion(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;

        use crate::state::types::TabId;

        let events: Rc<RefCell<Vec<ApprovalCardEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = events.clone();
        let session_slot: Rc<RefCell<Option<Entity<SessionViewModel>>>> =
            Rc::new(RefCell::new(None));
        let session_slot_clone = session_slot.clone();

        let (card, vcx) = cx.add_window_view(|_window, cx| {
            let session = cx.new(|_cx| {
                let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/ws"));
                let mut first = sample_approval(
                    "edit_file",
                    json!({"path": "src/main.rs", "old_text": "a\n", "new_text": "b\n"}),
                    ApprovalOptions {
                        session_decision: Some(ApprovalDecision::ApproveForSession),
                        session_scope: None,
                        allow_auto_edit: true,
                    },
                );
                first.outside_sandbox = true;
                let mut second = sample_approval(
                    "shell_exec",
                    json!({"command": "cargo test"}),
                    ApprovalOptions {
                        session_decision: None,
                        session_scope: None,
                        allow_auto_edit: false,
                    },
                );
                second.call_id = ToolCallId::new("call_test_2").expect("call 2");
                second.sandbox_retry = true;
                vm.model.pending_approval = Some(first);
                vm.model.approval_queue.push_back(second);
                vm
            });
            *session_slot_clone.borrow_mut() = Some(session.clone());
            let view = ApprovalCardView::new(session, cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &ApprovalCardEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            view
        });
        vcx.run_until_parked();

        let session = session_slot.borrow().clone().expect("session");
        card.read_with(vcx, |view, cx| assert!(view.has_pending(cx)));

        // Emit Allow & Auto-Edit on first item -> promotes second item
        card.update(vcx, |view, cx| {
            view.emit_approve_and_auto_edit(ToolCallId::new("call_test_1").expect("id"), cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            &[ApprovalCardEvent::ApproveAndAutoEdit {
                call_id: ToolCallId::new("call_test_1").expect("id"),
            }]
        );
        session.read_with(vcx, |s, _| {
            assert_eq!(
                s.model
                    .pending_approval
                    .as_ref()
                    .map(|p| p.call_id.as_str()),
                Some("call_test_2")
            );
        });

        // Deny second item with custom reason -> queue empties
        card.update(vcx, |view, cx| {
            view.deny_reason_editor
                .update(cx, |ed, cx| ed.set_text("use unit test instead", cx));
            view.submit_deny_with_reason(cx);
        });
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().last(),
            Some(ApprovalCardEvent::Respond {
                call_id,
                decision: ApprovalDecision::Deny { reason: Some(reason) }
            }) if call_id.as_str() == "call_test_2" && reason == "use unit test instead"
        ));
        card.read_with(vcx, |view, cx| assert!(!view.has_pending(cx)));
    }

    #[gpui::test]
    fn approval_card_caches_preview_and_ignores_unrelated_stream_notifications(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::{Cell, RefCell};
        use std::path::PathBuf;
        use std::rc::Rc;

        use medal_protocol::{AgentEvent, TurnId};

        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::TabId;

        let notify_count = Rc::new(Cell::new(0usize));
        let notify_count_clone = notify_count.clone();
        let session_slot: Rc<RefCell<Option<Entity<SessionViewModel>>>> =
            Rc::new(RefCell::new(None));
        let session_slot_clone = session_slot.clone();

        let (card, vcx) = cx.add_window_view(|_window, cx| {
            let session = cx.new(|_cx| {
                let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/ws"));
                vm.model.pending_approval = Some(sample_approval(
                    "edit_file",
                    json!({"path": "src/lib.rs", "old_text": "old\n", "new_text": "new\n"}),
                    ApprovalOptions::default(),
                ));
                vm
            });
            *session_slot_clone.borrow_mut() = Some(session.clone());
            let view = ApprovalCardView::new(session, cx);
            let entity = cx.entity();
            cx.observe(&entity, move |_this, _card, _cx| {
                notify_count_clone.set(notify_count_clone.get() + 1);
            })
            .detach();
            view
        });
        vcx.run_until_parked();

        // Cache was populated during initial render with a Diff preview.
        let initial_ptr = card.read_with(vcx, |view, _cx| {
            let cached = view.cached_preview.as_ref().expect("preview cached");
            assert!(matches!(*cached.preview, ApprovalPreview::Diff { .. }));
            Arc::as_ptr(&cached.preview)
        });

        // Re-rendering without changing call_id or show_raw_json reuses the exact cached Arc.
        card.update(vcx, |view, cx| {
            view.showing_deny_reason = true;
            cx.notify();
        });
        vcx.run_until_parked();
        let reused_ptr = card.read_with(vcx, |view, _cx| {
            Arc::as_ptr(&view.cached_preview.as_ref().expect("still cached").preview)
        });
        assert_eq!(
            initial_ptr, reused_ptr,
            "ApprovalPreview must be reused across re-renders for the same (call_id, show_raw_json)"
        );

        // Toggling show_raw_json invalidates and rebuilds as Json preview.
        card.update(vcx, |view, cx| {
            view.show_raw_json = true;
            cx.notify();
        });
        vcx.run_until_parked();
        card.read_with(vcx, |view, _cx| {
            let cached = view.cached_preview.as_ref().expect("raw json cached");
            assert!(cached.show_raw_json);
            assert!(matches!(*cached.preview, ApprovalPreview::Json { .. }));
        });

        // Unrelated StreamBatch notifications on SessionViewModel must NOT notify ApprovalCardView.
        notify_count.set(0);
        let session = session_slot.borrow().clone().expect("session");
        let turn_id = TurnId::new();
        session.update(vcx, |vm, cx| {
            vm.apply_event(BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }), cx);
            vm.apply_event(
                BridgeEvent::StreamBatch {
                    turn_id,
                    text_delta: "delta chunk".to_owned(),
                    thinking_delta: String::new(),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        assert_eq!(
            notify_count.get(),
            0,
            "ApprovalCardView must ignore unrelated streaming updates"
        );
    }

    #[test]
    fn preview_max_height_scales_cleanly_across_window_heights() {
        assert!((compute_preview_max_height(860.0, 0.0) - MAX_PREVIEW_MAX_HEIGHT).abs() < 0.01);
        assert!((compute_preview_max_height(600.0, 0.0) - 140.0).abs() < 0.01);
        assert!((compute_preview_max_height(600.0, 78.0) - MIN_PREVIEW_MAX_HEIGHT).abs() < 0.01);
        assert!((compute_preview_max_height(480.0, 0.0) - MIN_PREVIEW_MAX_HEIGHT).abs() < 0.01);
        assert!((compute_preview_max_height(f32::NAN, 0.0) - MAX_PREVIEW_MAX_HEIGHT).abs() < 0.01);
    }

    struct ApprovalCenterHarness {
        approval_card: Entity<ApprovalCardView>,
        width: f32,
        height: f32,
    }

    impl Render for ApprovalCenterHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(self.width))
                .h(px(self.height))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(div().flex_1().min_h_0().w_full().overflow_hidden())
                .child(self.approval_card.clone())
                .child(
                    div()
                        .debug_selector(|| "fake-composer".into())
                        .w_full()
                        .h(px(120.0))
                        .flex_shrink_0(),
                )
        }
    }

    fn assert_card_header_and_actions_fully_visible(vcx: &mut gpui::VisualTestContext) {
        let shell = vcx.debug_bounds("approval-card-shell").expect("card shell");
        let header = vcx.debug_bounds("approval-card-header").expect("header");
        let allow = vcx.debug_bounds("approval-allow-once").expect("allow btn");
        let deny = vcx.debug_bounds("approval-deny").expect("deny btn");
        let composer = vcx.debug_bounds("fake-composer").expect("composer");

        assert!(
            header.top() >= shell.top(),
            "header clipped at top: header={header:?} shell={shell:?}"
        );
        assert!(
            allow.bottom() <= shell.bottom(),
            "allow button clipped at bottom: allow={allow:?} shell={shell:?}"
        );
        assert!(
            deny.bottom() <= shell.bottom(),
            "deny button clipped at bottom: deny={deny:?} shell={shell:?}"
        );
        assert!(
            shell.bottom() <= composer.top(),
            "approval card overlaps composer: shell={shell:?} composer={composer:?}"
        );
    }

    fn make_long_shell_session(cx: &mut App) -> Entity<SessionViewModel> {
        use std::path::PathBuf;

        use crate::state::types::TabId;

        let long_cmd = (1..=30)
            .map(|i| {
                format!(
                    "echo \"step {i}: inspecting crates/*/src desktop/crates/*/src --flag-{i}\""
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        cx.new(|_cx| {
            let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/ws"));
            let mut first = sample_approval(
                "shell_exec",
                json!({"command": long_cmd}),
                ApprovalOptions {
                    session_decision: None,
                    session_scope: None,
                    allow_auto_edit: true,
                },
            );
            first.outside_sandbox = true;
            let mut second = sample_approval(
                "shell_exec",
                json!({"command": "echo short"}),
                ApprovalOptions::default(),
            );
            second.call_id = ToolCallId::new("call_test_next").expect("next call");
            vm.model.pending_approval = Some(first);
            vm.model.approval_queue.push_back(second);
            vm
        })
    }

    #[gpui::test]
    fn long_shell_command_keeps_header_and_actions_visible_and_scrolls_command_box(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui::{Modifiers, MouseButton, ScrollDelta, ScrollWheelEvent, TouchPhase};

        let card_slot: Rc<RefCell<Option<Entity<ApprovalCardView>>>> = Rc::new(RefCell::new(None));
        let card_slot_clone = card_slot.clone();

        let (harness, vcx) = cx.add_window_view(|_window, cx| {
            let session = make_long_shell_session(cx);
            let approval_card = cx.new(|cx| ApprovalCardView::new(session, cx));
            *card_slot_clone.borrow_mut() = Some(approval_card.clone());
            ApprovalCenterHarness {
                approval_card,
                width: 960.0,
                height: 600.0,
            }
        });
        vcx.run_until_parked();
        assert_card_header_and_actions_fully_visible(vcx);

        let card = card_slot.borrow().clone().expect("card");
        let max_y = card.read_with(vcx, |view, _| {
            view.preview_scroll_handle.max_offset().height
        });
        assert!(max_y > px(40.0), "expected overflow, got {max_y:?}");

        let cmd_bounds = vcx.debug_bounds("approval-shell-cmd").expect("cmd box");
        let header_before = vcx.debug_bounds("approval-card-header").expect("header");
        let allow_before = vcx.debug_bounds("approval-allow-once").expect("allow");

        vcx.simulate_event(ScrollWheelEvent {
            position: cmd_bounds.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-90.0))),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
        });
        vcx.run_until_parked();

        let after_wheel_y = card.read_with(vcx, |view, _| view.preview_scroll_handle.offset().y);
        assert!(after_wheel_y < px(0.0), "got {after_wheel_y:?}");
        assert_eq!(
            vcx.debug_bounds("approval-card-header"),
            Some(header_before)
        );
        assert_eq!(vcx.debug_bounds("approval-allow-once"), Some(allow_before));
        assert_card_header_and_actions_fully_visible(vcx);

        let sb_bounds = vcx
            .debug_bounds("approval-shell-cmd-scrollbar")
            .expect("command vertical scrollbar");
        let drag_start = point(sb_bounds.center().x, sb_bounds.top() + px(12.0));
        let drag_end = point(sb_bounds.center().x, sb_bounds.bottom() - px(4.0));
        vcx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_move(drag_end, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();

        let after_drag_y = card.read_with(vcx, |view, _| view.preview_scroll_handle.offset().y);
        assert!(
            after_drag_y < after_wheel_y,
            "before={after_wheel_y:?}, after={after_drag_y:?}"
        );

        card.update(vcx, |view, cx| {
            view.showing_deny_reason = true;
            cx.notify();
        });
        vcx.run_until_parked();
        assert_card_header_and_actions_fully_visible(vcx);

        card.update(vcx, |view, cx| {
            view.emit_decision(
                ToolCallId::new("call_test_1").expect("id"),
                ApprovalDecision::ApproveOnce,
                cx,
            );
        });
        vcx.run_until_parked();
        assert_eq!(
            card.read_with(vcx, |view, _| view.preview_scroll_handle.offset()),
            point(px(0.0), px(0.0))
        );
        drop(harness);
    }

    #[gpui::test]
    fn long_diff_approval_scrolls_both_axes_and_keeps_actions_pinned(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;

        use crate::state::types::TabId;

        let card_slot: Rc<RefCell<Option<Entity<ApprovalCardView>>>> = Rc::new(RefCell::new(None));
        let card_slot_clone = card_slot.clone();
        let long_content = (1..=60)
            .map(|i| {
                format!(
                    "pub const LONG_LINE_{i:02}: &str = \"{}\";",
                    "segment_value_".repeat(12)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let (_harness, vcx) = cx.add_window_view(|_window, cx| {
            let session = cx.new(|_cx| {
                let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/ws"));
                vm.model.pending_approval = Some(sample_approval(
                    "write_file",
                    json!({"path": "src/generated.rs", "content": long_content}),
                    ApprovalOptions::default(),
                ));
                vm
            });
            let approval_card = cx.new(|cx| ApprovalCardView::new(session, cx));
            *card_slot_clone.borrow_mut() = Some(approval_card.clone());
            ApprovalCenterHarness {
                approval_card,
                width: 900.0,
                height: 600.0,
            }
        });
        vcx.run_until_parked();

        assert_card_header_and_actions_fully_visible(vcx);
        let card = card_slot.borrow().clone().expect("card");
        let max_offset = card.read_with(vcx, |view, _| view.preview_scroll_handle.max_offset());
        assert!(
            max_offset.height > px(40.0),
            "long diff preview must scroll vertically, got {max_offset:?}"
        );
        assert!(
            max_offset.width > px(40.0),
            "wide diff preview must scroll horizontally, got {max_offset:?}"
        );
    }
}
