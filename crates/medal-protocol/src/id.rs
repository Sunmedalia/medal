//! 强类型标识符（Newtype 模式），在编译期杜绝 `SessionId`、`EntryId`、`TurnId`、`ToolCallId` 混传。
//!
//! # 设计要点
//! - **内部 ID 用 `UUIDv7`**：`SessionId`、`EntryId`、`TurnId` 由系统内部生成，采用带时间戳前缀的
//!   `UUIDv7`，天然具备全局唯一性与时间单调序，便于日志排查和索引局部性。
//! - **外部调用 ID 用 `String`**：`ToolCallId` 由上游 LLM 厂商签发（如 Anthropic `toolu_...`、
//!   OpenAI `call_...`），格式不受我们控制，因此单独用非空 `String` Newtype 包装，不强绑 `Uuid`。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// 从字符串解析强类型标识符失败时返回的结构化错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid {kind} identifier '{value}': {reason}")]
pub struct IdParseError {
    /// 标识符逻辑类别（例如 `session`、`entry`、`turn`、`tool_call`）。
    pub kind: &'static str,
    /// 原始非法输入值。
    pub value: String,
    /// 人类可读的解析失败原因。
    pub reason: String,
}

// 设计意图：用声明式宏为同类 UUIDv7 强类型 ID 消除样板代码，同时保留各自独立的 Rust 类型身份。
macro_rules! define_uuid_id {
    ($(#[$meta:meta])* $name:ident, $kind:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)] // 序列化为纯字符串，不引入多余包装对象
        pub struct $name(Uuid);

        impl $name {
            /// 生成一个新的时间有序 `UUIDv7` 标识符。
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// 包装一个已有的 [`Uuid`]。
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// 按显示时的带连字符 UUID 匹配前缀，忽略 ASCII 大小写。
            #[must_use]
            pub fn matches_prefix(self, prefix: &str) -> bool {
                self.0.hyphenated().encode_lower(&mut [0; 36])
                    .get(..prefix.len())
                    .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
            }

            /// 获取底层 [`Uuid`] 值。
            pub const fn as_uuid(self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = IdParseError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s).map(Self).map_err(|err| IdParseError {
                    kind: $kind,
                    value: s.to_owned(),
                    reason: err.to_string(),
                })
            }
        }
    };
}

define_uuid_id!(ApprovalId, "approval");

define_uuid_id!(
    /// 单个 Agent 会话的全局唯一标识。
    SessionId,
    "session"
);

define_uuid_id!(
    /// 会话事件 DAG 中单个不可变 [`crate::SessionEntry`] 节点的唯一标识。
    EntryId,
    "entry"
);

define_uuid_id!(
    /// 会话内单次用户交互轮次（Turn）的唯一标识。
    TurnId,
    "turn"
);

/// 由 LLM 厂商分配的不透明工具调用关联 ID（如 `toolu_...` 或 `call_...`）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct ToolCallId(String);

impl Serialize for ToolCallId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl ToolCallId {
    /// 构造一个 [`ToolCallId`]，拒绝全空白字符串，守住边界不变量。
    pub fn new(id: impl Into<String>) -> Result<Self, IdParseError> {
        let raw = id.into();
        if raw.trim().is_empty() {
            return Err(IdParseError {
                kind: "tool_call",
                value: raw,
                reason: "identifier must not be empty".to_owned(),
            });
        }
        Ok(Self(raw))
    }

    /// 借用底层字符串切片。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ToolCallId {
    type Error = IdParseError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<ToolCallId> for String {
    fn from(value: ToolCallId) -> Self {
        value.0
    }
}

impl fmt::Display for ToolCallId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ToolCallId {
    type Err = IdParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_ids_round_trip_string_and_json() {
        let session_id = SessionId::new();
        let parsed: SessionId = session_id.to_string().parse().unwrap();
        assert_eq!(session_id, parsed);

        let json = serde_json::to_string(&session_id).unwrap();
        let decoded: SessionId = serde_json::from_str(&json).unwrap();
        assert_eq!(session_id, decoded);

        let entry_a = EntryId::new();
        let entry_b = EntryId::new();
        assert_ne!(entry_a, entry_b);
        assert!(entry_a <= entry_b || entry_b <= entry_a);
    }

    #[test]
    fn invalid_uuid_returns_structured_error() {
        let err = "not-a-uuid".parse::<TurnId>().unwrap_err();
        assert_eq!(err.kind, "turn");
        assert_eq!(err.value, "not-a-uuid");
    }

    #[test]
    fn tool_call_id_rejects_blank_values() {
        assert!(ToolCallId::new("   ").is_err());
        assert!(serde_json::from_str::<ToolCallId>("\"\"").is_err());
        assert!(serde_json::from_str::<ToolCallId>("\"   \"").is_err());
        let id = ToolCallId::new("toolu_01ABC").unwrap();
        assert_eq!(id.as_str(), "toolu_01ABC");
        assert_eq!(id.to_string(), "toolu_01ABC");
        let encoded = serde_json::to_string(&id).unwrap();
        assert_eq!(encoded, "\"toolu_01ABC\"");
        let decoded: ToolCallId = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, id);
    }
}
