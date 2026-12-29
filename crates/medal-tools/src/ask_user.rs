//! `ask_user` 工具：在存在真实歧义或高影响决策时向交互式终端用户发起结构化澄清提问。

use std::fmt::Write as _;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety, UserQuestionOption, UserQuestionRequest};
use schemars::JsonSchema;
use serde::Deserialize;

const MAX_OPTIONS: usize = 12;
const ASK_USER_TIMEOUT_SECS: u64 = 3_600;

/// Single selectable option presented by `ask_user`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AskUserOptionArg {
    /// Concise choice label shown to the user and returned when selected.
    pub label: String,
    /// Optional brief explanation of trade-offs or behavior.
    #[serde(default)]
    pub description: Option<String>,
}

/// Strongly-typed arguments for `ask_user`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskUserArgs {
    /// Clear, concise question for the user.
    pub question: String,
    /// Optional structured choices presented as a selectable menu (recommended when choices are clear).
    #[serde(default)]
    pub options: Vec<AskUserOptionArg>,
    /// Whether the user may select multiple options (default: false).
    #[serde(default)]
    pub multi_select: Option<bool>,
    /// Whether the user may also enter a custom freeform text answer (default: true).
    #[serde(default)]
    pub allow_freeform: Option<bool>,
}

/// 面向人类用户的交互式澄清提问工具（`ask_user`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct AskUserTool;

#[async_trait]
impl TypedTool for AskUserTool {
    type Args = AskUserArgs;

    fn name(&self) -> &'static str {
        "ask_user"
    }

    fn description(&self) -> &'static str {
        "Ask the user a concise clarification or design-decision question with optional selectable choices. Use only for genuine ambiguity or high-impact decisions that cannot be resolved from the codebase."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::Pure
    }

    fn max_timeout(&self) -> Option<Duration> {
        // 人类思考回答时间远长于常规工具超时，同时仍即时响应 Ctrl-C / Esc 取消令牌。
        Some(Duration::from_secs(ASK_USER_TIMEOUT_SECS))
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let question = args.question.trim().to_owned();
        if question.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "question must not be empty".to_owned(),
            });
        }
        if args.options.len() > MAX_OPTIONS {
            return Err(ToolError::InvalidInput {
                message: format!(
                    "ask_user accepts at most {MAX_OPTIONS} options (got {})",
                    args.options.len()
                ),
            });
        }

        let mut options = Vec::with_capacity(args.options.len());
        for opt in args.options {
            let label = opt.label.trim().to_owned();
            if label.is_empty() {
                return Err(ToolError::InvalidInput {
                    message: "option label must not be empty".to_owned(),
                });
            }
            let description = opt
                .description
                .map(|d| d.trim().to_owned())
                .filter(|d| !d.is_empty());
            options.push(UserQuestionOption { label, description });
        }

        let allow_freeform = args.allow_freeform.unwrap_or(true);
        if options.is_empty() && !allow_freeform {
            return Err(ToolError::InvalidInput {
                message: "allow_freeform cannot be false when options is empty".to_owned(),
            });
        }

        let Some(handle) = ctx.user_question else {
            return Ok(ToolOutput::error(
                "ask_user is unavailable in non-interactive/headless mode; proceed with reasonable defaults and clearly note any assumptions.",
            ));
        };

        let request = UserQuestionRequest {
            question,
            options,
            multi_select: args.multi_select.unwrap_or(false),
            allow_freeform,
        };

        let response = handle.ask(request, &ctx.cancel).await?;
        if response.cancelled {
            return Ok(ToolOutput::text(
                "User dismissed/skipped the question. Proceed with sensible defaults or ask later if still blocked.",
            ));
        }

        let mut formatted = String::new();
        if !response.selected_options.is_empty() {
            let _ = writeln!(
                formatted,
                "Selected: {}",
                response.selected_options.join(", ")
            );
        }
        if let Some(text) = response
            .freeform_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = writeln!(formatted, "Answer: {text}");
        }
        if formatted.is_empty() {
            formatted.push_str("User submitted an empty response.");
        }
        Ok(ToolOutput::text(formatted.trim_end()))
    }
}
