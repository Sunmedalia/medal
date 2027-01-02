//! 厂商无关的标准对话 IR（Canonical IR）：消息、内容块、Token 计费与停止原因。
//!
//! # 设计要点
//! - 各家 LLM 厂商（Anthropic Messages / OpenAI Chat / Responses）线协议差异很大，
//!   本模块定义统一标准结构，由上层 `medal-provider` 负责双向转换，避免厂商细节渗透进内核。
//! - 显式在 [`ContentBlock::Thinking`] 中保留 `signature` 与 `redacted` 字段，确保多轮工具调用时
//!   能够无损回传 Anthropic 等厂商要求的推理加密签名。

use std::fmt;

use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::ToolCallId;

pub(crate) mod tagged {
    use std::borrow::Cow;
    use std::fmt;

    use serde::Deserialize;
    use serde::de::{
        self, DeserializeSeed, Deserializer, IntoDeserializer, MapAccess, SeqAccess, Visitor,
    };

    struct KeyStr<'de>(Cow<'de, str>);

    impl<'de> Deserialize<'de> for KeyStr<'de> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct KeyVisitor;

            impl<'de> Visitor<'de> for KeyVisitor {
                type Value = KeyStr<'de>;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a field name")
                }

                fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                    Ok(KeyStr(Cow::Borrowed(v)))
                }

                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(KeyStr(Cow::Owned(v.to_owned())))
                }

                fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(KeyStr(Cow::Owned(v)))
                }
            }

            deserializer.deserialize_identifier(KeyVisitor)
        }
    }

    /// 仅在 tag 键未排在首字段时启用的保序缓冲内容，保留嵌套对象中的所有重复键，
    /// 避免 `serde_json::Value`（`BTreeMap`）在回退路径静默覆盖重复字段。
    enum BufferedContent {
        Bool(bool),
        I64(i64),
        U64(u64),
        F64(f64),
        Char(char),
        String(String),
        Bytes(Vec<u8>),
        None,
        Some(Box<Self>),
        Unit,
        Seq(Vec<Self>),
        Map(Vec<(Self, Self)>),
    }

    impl BufferedContent {
        fn unexpected(&self) -> de::Unexpected<'_> {
            match self {
                Self::Bool(v) => de::Unexpected::Bool(*v),
                Self::I64(v) => de::Unexpected::Signed(*v),
                Self::U64(v) => de::Unexpected::Unsigned(*v),
                Self::F64(v) => de::Unexpected::Float(*v),
                Self::Char(v) => de::Unexpected::Char(*v),
                Self::String(v) => de::Unexpected::Str(v),
                Self::Bytes(v) => de::Unexpected::Bytes(v),
                Self::None | Self::Unit => de::Unexpected::Unit,
                Self::Some(_) => de::Unexpected::Option,
                Self::Seq(_) => de::Unexpected::Seq,
                Self::Map(_) => de::Unexpected::Map,
            }
        }
    }

    impl<'de> Deserialize<'de> for BufferedContent {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct BufferedVisitor;

            impl<'de> Visitor<'de> for BufferedVisitor {
                type Value = BufferedContent;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("any valid serde value")
                }

                fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                    Ok(BufferedContent::Bool(v))
                }

                fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(BufferedContent::I64(v))
                }

                fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(BufferedContent::U64(v))
                }

                fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                    Ok(BufferedContent::F64(v))
                }

                fn visit_char<E: de::Error>(self, v: char) -> Result<Self::Value, E> {
                    Ok(BufferedContent::Char(v))
                }

                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(BufferedContent::String(v.to_owned()))
                }

                fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(BufferedContent::String(v))
                }

                fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                    Ok(BufferedContent::Bytes(v.to_vec()))
                }

                fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                    Ok(BufferedContent::Bytes(v))
                }

                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(BufferedContent::Unit)
                }

                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(BufferedContent::None)
                }

                fn visit_some<D: Deserializer<'de>>(
                    self,
                    deserializer: D,
                ) -> Result<Self::Value, D::Error> {
                    BufferedContent::deserialize(deserializer)
                        .map(|inner| BufferedContent::Some(Box::new(inner)))
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(64));
                    while let Some(item) = seq.next_element()? {
                        items.push(item);
                    }
                    Ok(BufferedContent::Seq(items))
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0).min(64));
                    while let Some(entry) = map.next_entry()? {
                        entries.push(entry);
                    }
                    Ok(BufferedContent::Map(entries))
                }
            }

            deserializer.deserialize_any(BufferedVisitor)
        }
    }

    struct BufferedSeqAccess {
        iter: std::vec::IntoIter<BufferedContent>,
    }

    impl<'de> SeqAccess<'de> for BufferedSeqAccess {
        type Error = de::value::Error;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, Self::Error> {
            self.iter
                .next()
                .map(|elem| seed.deserialize(elem))
                .transpose()
        }

        fn size_hint(&self) -> Option<usize> {
            Some(self.iter.len())
        }
    }

    struct BufferedMapAccess {
        iter: std::vec::IntoIter<(BufferedContent, BufferedContent)>,
        pending_value: Option<BufferedContent>,
    }

    impl<'de> MapAccess<'de> for BufferedMapAccess {
        type Error = de::value::Error;

        fn next_key_seed<K: DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> Result<Option<K::Value>, Self::Error> {
            let Some((key, value)) = self.iter.next() else {
                return Ok(None);
            };
            self.pending_value = Some(value);
            seed.deserialize(key).map(Some)
        }

        fn next_value_seed<V: DeserializeSeed<'de>>(
            &mut self,
            seed: V,
        ) -> Result<V::Value, Self::Error> {
            let value = self
                .pending_value
                .take()
                .ok_or_else(|| de::Error::custom("value is missing for buffered map entry"))?;
            seed.deserialize(value)
        }

        fn size_hint(&self) -> Option<usize> {
            Some(self.iter.len())
        }
    }

    struct BufferedEnumAccess {
        tag: BufferedContent,
        value: BufferedContent,
    }

    impl<'de> de::EnumAccess<'de> for BufferedEnumAccess {
        type Error = de::value::Error;
        type Variant = BufferedVariantAccess;

        fn variant_seed<V: DeserializeSeed<'de>>(
            self,
            seed: V,
        ) -> Result<(V::Value, Self::Variant), Self::Error> {
            let variant = seed.deserialize(self.tag)?;
            Ok((variant, BufferedVariantAccess(self.value)))
        }
    }

    struct BufferedVariantAccess(BufferedContent);

    impl<'de> de::VariantAccess<'de> for BufferedVariantAccess {
        type Error = de::value::Error;

        fn unit_variant(self) -> Result<(), Self::Error> {
            match self.0 {
                BufferedContent::Unit | BufferedContent::None => Ok(()),
                other => Err(de::Error::invalid_type(other.unexpected(), &"unit variant")),
            }
        }

        fn newtype_variant_seed<T: DeserializeSeed<'de>>(
            self,
            seed: T,
        ) -> Result<T::Value, Self::Error> {
            seed.deserialize(self.0)
        }

        fn tuple_variant<V: Visitor<'de>>(
            self,
            _len: usize,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0.deserialize_seq(visitor)
        }

        fn struct_variant<V: Visitor<'de>>(
            self,
            _fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0.deserialize_map(visitor)
        }
    }

    impl<'de> Deserializer<'de> for BufferedContent {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            match self {
                Self::Bool(v) => visitor.visit_bool(v),
                Self::I64(v) => visitor.visit_i64(v),
                Self::U64(v) => visitor.visit_u64(v),
                Self::F64(v) => visitor.visit_f64(v),
                Self::Char(v) => visitor.visit_char(v),
                Self::String(v) => visitor.visit_string(v),
                Self::Bytes(v) => visitor.visit_byte_buf(v),
                Self::None | Self::Unit => visitor.visit_unit(),
                Self::Some(v) => visitor.visit_some(*v),
                Self::Seq(v) => visitor.visit_seq(BufferedSeqAccess {
                    iter: v.into_iter(),
                }),
                Self::Map(v) => visitor.visit_map(BufferedMapAccess {
                    iter: v.into_iter(),
                    pending_value: None,
                }),
            }
        }

        fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            match self {
                Self::None | Self::Unit => visitor.visit_none(),
                Self::Some(v) => visitor.visit_some(*v),
                other => visitor.visit_some(other),
            }
        }

        fn deserialize_newtype_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            visitor.visit_newtype_struct(self)
        }

        fn deserialize_unit_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            match self {
                Self::Unit | Self::None => visitor.visit_unit(),
                other => other.deserialize_any(visitor),
            }
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self,
            _name: &'static str,
            _variants: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            match self {
                Self::String(s) => visitor.visit_enum(s.into_deserializer()),
                Self::Map(mut entries) => {
                    if entries.len() != 1 {
                        return Err(de::Error::invalid_length(
                            entries.len(),
                            &"a map with a single enum variant entry",
                        ));
                    }
                    let (tag, value) = entries.remove(0);
                    visitor.visit_enum(BufferedEnumAccess { tag, value })
                }
                other => Err(de::Error::invalid_type(
                    other.unexpected(),
                    &"string or map",
                )),
            }
        }

        fn deserialize_ignored_any<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            visitor.visit_unit()
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf unit seq tuple tuple_struct map struct identifier
        }
    }

    struct ChainedMapAccess<A> {
        buffered: std::vec::IntoIter<(String, BufferedContent)>,
        pending_value: Option<BufferedContent>,
        rest: A,
    }

    impl<A> ChainedMapAccess<A> {
        fn new(buffered: Vec<(String, BufferedContent)>, rest: A) -> Self {
            Self {
                buffered: buffered.into_iter(),
                pending_value: None,
                rest,
            }
        }
    }

    impl<'de, A> MapAccess<'de> for ChainedMapAccess<A>
    where
        A: MapAccess<'de>,
    {
        type Error = A::Error;

        fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
        where
            K: DeserializeSeed<'de>,
        {
            if let Some((key, value)) = self.buffered.next() {
                self.pending_value = Some(value);
                seed.deserialize(IntoDeserializer::<A::Error>::into_deserializer(key))
                    .map(Some)
            } else {
                self.rest.next_key_seed(seed)
            }
        }

        fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
        where
            V: DeserializeSeed<'de>,
        {
            if let Some(value) = self.pending_value.take() {
                seed.deserialize(value).map_err(de::Error::custom)
            } else {
                self.rest.next_value_seed(seed)
            }
        }
    }

    pub(crate) trait TaggedVariant<'de>: Sized {
        type Tag: Deserialize<'de>;

        fn deserialize_variant<A: MapAccess<'de>>(
            tag: Self::Tag,
            map: &mut A,
        ) -> Result<Self, A::Error>;
    }

    pub(crate) fn deserialize_tagged_map<'de, A, T>(
        mut map: A,
        tag_key: &'static str,
    ) -> Result<T, A::Error>
    where
        A: MapAccess<'de>,
        T: TaggedVariant<'de>,
    {
        let Some(first_key) = map.next_key::<KeyStr<'de>>()? else {
            return Err(de::Error::missing_field(tag_key));
        };
        if first_key.0.as_ref() == tag_key {
            let tag = map.next_value::<T::Tag>()?;
            return T::deserialize_variant(tag, &mut map);
        }
        let first_val = map.next_value::<BufferedContent>()?;
        let mut buffered = vec![(first_key.0.into_owned(), first_val)];
        while let Some(key) = map.next_key::<KeyStr<'de>>()? {
            if key.0.as_ref() == tag_key {
                let tag = map.next_value::<T::Tag>()?;
                let mut chained = ChainedMapAccess::new(buffered, map);
                return T::deserialize_variant(tag, &mut chained);
            }
            let val = map.next_value::<BufferedContent>()?;
            buffered.push((key.0.into_owned(), val));
        }
        Err(de::Error::missing_field(tag_key))
    }
}

/// 投影到模型请求中的对话角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// 系统提示词角色。
    System,
    /// 终端用户或系统注入的合成上下文消息（例如压缩摘要）。
    User,
    /// 模型生成的助手回复。
    Assistant,
    /// 回传给模型的工具执行结果。
    Tool,
}

/// 多模态媒体数据来源：支持内联 Base64、外置内容寻址 Blob 引用（防 JSONL 膨胀）与远端 URL。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "source_type", rename_all = "snake_case")]
pub enum MediaSource {
    /// 内联标准 Base64 编码字节数据（适合小图或即时传输）。
    Base64 {
        /// 标准 Base64 字符串（不含 `data:...;base64,` 前缀）。
        data: String,
    },
    /// 外置内容寻址 Blob 引用，避免将数 MB 图片/PDF 重复写入 JSONL 会话日志。
    BlobRef {
        /// 内容哈希标识（通常为 SHA-256 十六进制串）。
        blob_id: String,
        /// 原始未编码字节长度（用于上下文 Token 估算与 UI 展示）。
        byte_len: usize,
        /// 可选本地落盘文件路径，供 Provider 适配器按需读取还原字节。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// 远端 HTTP(S) 媒体地址。
    Url {
        /// 完整 URL 字符串。
        url: String,
    },
}

impl MediaSource {
    /// 估算原始未编码字节长度（用于 Token 估算与界面尺寸展示）。
    pub fn approx_byte_len(&self) -> usize {
        match self {
            Self::Base64 { data } => (data.len() / 4).saturating_mul(3),
            Self::BlobRef { byte_len, .. } => *byte_len,
            Self::Url { url } => url.len(),
        }
    }
}

/// 工具结果中的结构化输出片段。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolOutputBlock {
    /// 普通 UTF-8 文本输出。
    Text {
        /// 工具输出正文。
        text: String,
    },
    /// 图片输出块（例如 `read_file` 读取截图或 `.ipynb` 单元格图表）。
    Image {
        /// MIME 类型（如 `"image/png"`、`"image/jpeg"`、`"image/webp"`、`"image/gif"`）。
        media_type: String,
        /// 图片字节来源（内联 Base64 或外置 Blob 引用）。
        source: MediaSource,
        /// 可选替代描述文本（用于纯文本降级与终端预览）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt_text: Option<String>,
    },
    /// 结构化文档/资源输出块（例如 PDF、Jupyter Notebook 等富媒体资源）。
    Resource {
        /// 资源标识或工作区相对路径。
        uri: String,
        /// MIME 类型（如 `"application/pdf"`、`"application/x-ipynb+json"`）。
        media_type: String,
        /// 可选资源标题。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// 可选结构化提取文本（供不支持原生二进制文档的模型消费）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// 可选原始二进制文档载荷（内联 Base64 或外置 Blob 引用）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<MediaSource>,
    },
    /// 当原始输出超过上下文安全上限并被截断/落盘时插入的提示块，防止单次大输出撑爆上下文窗口。
    TruncatedNotice {
        /// 工具产生的原始总字节数。
        original_bytes: usize,
        /// 保留在上下文中的字节数。
        kept_bytes: usize,
        /// 若完整输出已落盘到临时文件，记录其路径供模型按需分段读取。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spill_path: Option<String>,
    },
}

impl ToolOutputBlock {
    /// 构造纯文本工具输出块的快捷方法。
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// 构造内联 Base64 图片工具输出块的快捷方法。
    pub fn image_base64(
        media_type: impl Into<String>,
        data: impl Into<String>,
        alt_text: Option<String>,
    ) -> Self {
        Self::Image {
            media_type: media_type.into(),
            source: MediaSource::Base64 { data: data.into() },
            alt_text,
        }
    }

    /// 构造结构化资源输出块的快捷方法。
    pub fn resource(
        uri: impl Into<String>,
        media_type: impl Into<String>,
        title: Option<String>,
        text: Option<String>,
        source: Option<MediaSource>,
    ) -> Self {
        Self::Resource {
            uri: uri.into(),
            media_type: media_type.into(),
            title,
            text,
            source,
        }
    }
}

/// 标准内容块枚举，统一表达文本、多模态图片/文档、带签名推理思考、工具调用与工具结果。
///
/// 采用 `#[non_exhaustive]` 预留未来扩展，避免破坏下游外部库匹配。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// 纯文本内容。
    Text {
        /// UTF-8 文本正文。
        text: String,
    },
    /// 图片内容块（支持用户 `@screenshot.png`、剪贴板粘贴或工具多模态注入）。
    Image {
        /// MIME 类型（如 `"image/png"`、`"image/jpeg"`、`"image/webp"`、`"image/gif"`）。
        media_type: String,
        /// 图片数据来源（Base64 / 外置 `BlobRef` / URL）。
        source: MediaSource,
        /// 可选视觉解析细节档位（如 `"low"` / `"high"` / `"auto"`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// 文档内容块（如 PDF、结构化 Notebook 或富媒体附件）。
    Document {
        /// MIME 类型（如 `"application/pdf"`）。
        media_type: String,
        /// 文档数据来源（Base64 / 外置 `BlobRef` / URL）。
        source: MediaSource,
        /// 可选文档标题或文件名。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// 可选提取出的纯文本内容（供仅支持文本的模型降级消费）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extracted_text: Option<String>,
    },
    /// 模型推理 / 思考块，完整保留厂商加密签名以便后续轮次合法回传。
    Thinking {
        /// 可读思考内容（当 `redacted` 为 `true` 时可能为空）。
        text: String,
        /// 厂商下发的思考签名（如 Anthropic Extended Thinking 的 `signature`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// 厂商是否对思考正文进行了脱敏隐藏。
        #[serde(default)]
        redacted: bool,
    },
    /// 模型请求调用已注册的工具。
    ToolUse {
        /// 厂商分配的工具调用关联 ID。
        id: ToolCallId,
        /// 目标工具名称。
        name: String,
        /// 结构化 JSON 参数。
        input: Value,
    },
    /// 与先前 [`ContentBlock::ToolUse`] 一一对应的工具执行结果。
    ToolResult {
        /// 关联来源 [`ContentBlock::ToolUse`] 的调用 ID。
        tool_use_id: ToolCallId,
        /// 工具或拦截管线产出的结构化输出块。
        content: Vec<ToolOutputBlock>,
        /// 是否表示模型可自纠错的错误结果（如参数错误、文件不存在、审批被拒）。
        #[serde(default)]
        is_error: bool,
    },
}

impl ContentBlock {
    /// 构造 [`ContentBlock::Text`] 的快捷方法。
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// 构造内联 Base64 图片 [`ContentBlock::Image`] 的快捷方法。
    pub fn image_base64(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Image {
            media_type: media_type.into(),
            source: MediaSource::Base64 { data: data.into() },
            detail: None,
        }
    }

    /// 构造文档 [`ContentBlock::Document`] 的快捷方法。
    pub fn document_base64(
        media_type: impl Into<String>,
        data: impl Into<String>,
        title: Option<String>,
        extracted_text: Option<String>,
    ) -> Self {
        Self::Document {
            media_type: media_type.into(),
            source: MediaSource::Base64 { data: data.into() },
            title,
            extracted_text,
        }
    }

    /// 构造包含单段文本的 [`ContentBlock::ToolResult`] 快捷方法。
    pub fn tool_result_text(
        tool_use_id: ToolCallId,
        text: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_use_id,
            content: vec![ToolOutputBlock::text(text)],
            is_error,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MediaSourceTag {
    Base64,
    BlobRef,
    Url,
}

impl MediaSource {
    fn de_base64<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            SourceType,
            Data,
            #[serde(other)]
            Ignore,
        }
        let mut data: Option<String> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::SourceType => return Err(de::Error::duplicate_field("source_type")),
                Field::Data => {
                    if data.is_some() {
                        return Err(de::Error::duplicate_field("data"));
                    }
                    data = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Base64 {
            data: data.ok_or_else(|| de::Error::missing_field("data"))?,
        })
    }

    fn de_blob_ref<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            SourceType,
            BlobId,
            ByteLen,
            Path,
            #[serde(other)]
            Ignore,
        }
        let mut blob_id: Option<String> = None;
        let mut byte_len: Option<usize> = None;
        let mut path: Option<Option<String>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::SourceType => return Err(de::Error::duplicate_field("source_type")),
                Field::BlobId => {
                    if blob_id.is_some() {
                        return Err(de::Error::duplicate_field("blob_id"));
                    }
                    blob_id = Some(map.next_value()?);
                }
                Field::ByteLen => {
                    if byte_len.is_some() {
                        return Err(de::Error::duplicate_field("byte_len"));
                    }
                    byte_len = Some(map.next_value()?);
                }
                Field::Path => {
                    if path.is_some() {
                        return Err(de::Error::duplicate_field("path"));
                    }
                    path = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::BlobRef {
            blob_id: blob_id.ok_or_else(|| de::Error::missing_field("blob_id"))?,
            byte_len: byte_len.ok_or_else(|| de::Error::missing_field("byte_len"))?,
            path: path.flatten(),
        })
    }

    fn de_url<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            SourceType,
            Url,
            #[serde(other)]
            Ignore,
        }
        let mut url: Option<String> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::SourceType => return Err(de::Error::duplicate_field("source_type")),
                Field::Url => {
                    if url.is_some() {
                        return Err(de::Error::duplicate_field("url"));
                    }
                    url = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Url {
            url: url.ok_or_else(|| de::Error::missing_field("url"))?,
        })
    }
}

impl<'de> tagged::TaggedVariant<'de> for MediaSource {
    type Tag = MediaSourceTag;

    fn deserialize_variant<A: MapAccess<'de>>(
        tag: Self::Tag,
        map: &mut A,
    ) -> Result<Self, A::Error> {
        match tag {
            MediaSourceTag::Base64 => Self::de_base64(map),
            MediaSourceTag::BlobRef => Self::de_blob_ref(map),
            MediaSourceTag::Url => Self::de_url(map),
        }
    }
}

impl<'de> Deserialize<'de> for MediaSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MediaSourceVisitor;

        impl<'de> Visitor<'de> for MediaSourceVisitor {
            type Value = MediaSource;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tagged MediaSource object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                tagged::deserialize_tagged_map(map, "source_type")
            }
        }

        deserializer.deserialize_map(MediaSourceVisitor)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolOutputBlockTag {
    Text,
    Image,
    Resource,
    TruncatedNotice,
}

impl ToolOutputBlock {
    fn de_text<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            Text,
            #[serde(other)]
            Ignore,
        }
        let mut text: Option<String> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::Text => {
                    if text.is_some() {
                        return Err(de::Error::duplicate_field("text"));
                    }
                    text = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Text {
            text: text.ok_or_else(|| de::Error::missing_field("text"))?,
        })
    }

    fn de_image<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            MediaType,
            Source,
            AltText,
            #[serde(other)]
            Ignore,
        }
        let mut media_type: Option<String> = None;
        let mut source: Option<MediaSource> = None;
        let mut alt_text: Option<Option<String>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::MediaType => {
                    if media_type.is_some() {
                        return Err(de::Error::duplicate_field("media_type"));
                    }
                    media_type = Some(map.next_value()?);
                }
                Field::Source => {
                    if source.is_some() {
                        return Err(de::Error::duplicate_field("source"));
                    }
                    source = Some(map.next_value()?);
                }
                Field::AltText => {
                    if alt_text.is_some() {
                        return Err(de::Error::duplicate_field("alt_text"));
                    }
                    alt_text = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Image {
            media_type: media_type.ok_or_else(|| de::Error::missing_field("media_type"))?,
            source: source.ok_or_else(|| de::Error::missing_field("source"))?,
            alt_text: alt_text.flatten(),
        })
    }

    fn de_resource<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            Uri,
            MediaType,
            Title,
            Text,
            Source,
            #[serde(other)]
            Ignore,
        }
        let mut uri: Option<String> = None;
        let mut media_type: Option<String> = None;
        let mut title: Option<Option<String>> = None;
        let mut text: Option<Option<String>> = None;
        let mut source: Option<Option<MediaSource>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::Uri => {
                    if uri.is_some() {
                        return Err(de::Error::duplicate_field("uri"));
                    }
                    uri = Some(map.next_value()?);
                }
                Field::MediaType => {
                    if media_type.is_some() {
                        return Err(de::Error::duplicate_field("media_type"));
                    }
                    media_type = Some(map.next_value()?);
                }
                Field::Title => {
                    if title.is_some() {
                        return Err(de::Error::duplicate_field("title"));
                    }
                    title = Some(map.next_value()?);
                }
                Field::Text => {
                    if text.is_some() {
                        return Err(de::Error::duplicate_field("text"));
                    }
                    text = Some(map.next_value()?);
                }
                Field::Source => {
                    if source.is_some() {
                        return Err(de::Error::duplicate_field("source"));
                    }
                    source = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Resource {
            uri: uri.ok_or_else(|| de::Error::missing_field("uri"))?,
            media_type: media_type.ok_or_else(|| de::Error::missing_field("media_type"))?,
            title: title.flatten(),
            text: text.flatten(),
            source: source.flatten(),
        })
    }

    fn de_truncated_notice<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            OriginalBytes,
            KeptBytes,
            SpillPath,
            #[serde(other)]
            Ignore,
        }
        let mut original_bytes: Option<usize> = None;
        let mut kept_bytes: Option<usize> = None;
        let mut spill_path: Option<Option<String>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::OriginalBytes => {
                    if original_bytes.is_some() {
                        return Err(de::Error::duplicate_field("original_bytes"));
                    }
                    original_bytes = Some(map.next_value()?);
                }
                Field::KeptBytes => {
                    if kept_bytes.is_some() {
                        return Err(de::Error::duplicate_field("kept_bytes"));
                    }
                    kept_bytes = Some(map.next_value()?);
                }
                Field::SpillPath => {
                    if spill_path.is_some() {
                        return Err(de::Error::duplicate_field("spill_path"));
                    }
                    spill_path = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::TruncatedNotice {
            original_bytes: original_bytes
                .ok_or_else(|| de::Error::missing_field("original_bytes"))?,
            kept_bytes: kept_bytes.ok_or_else(|| de::Error::missing_field("kept_bytes"))?,
            spill_path: spill_path.flatten(),
        })
    }
}

impl<'de> tagged::TaggedVariant<'de> for ToolOutputBlock {
    type Tag = ToolOutputBlockTag;

    fn deserialize_variant<A: MapAccess<'de>>(
        tag: Self::Tag,
        map: &mut A,
    ) -> Result<Self, A::Error> {
        match tag {
            ToolOutputBlockTag::Text => Self::de_text(map),
            ToolOutputBlockTag::Image => Self::de_image(map),
            ToolOutputBlockTag::Resource => Self::de_resource(map),
            ToolOutputBlockTag::TruncatedNotice => Self::de_truncated_notice(map),
        }
    }
}

impl<'de> Deserialize<'de> for ToolOutputBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ToolOutputBlockVisitor;

        impl<'de> Visitor<'de> for ToolOutputBlockVisitor {
            type Value = ToolOutputBlock;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tagged ToolOutputBlock object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                tagged::deserialize_tagged_map(map, "type")
            }
        }

        deserializer.deserialize_map(ToolOutputBlockVisitor)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContentBlockTag {
    Text,
    Image,
    Document,
    Thinking,
    ToolUse,
    ToolResult,
}

impl ContentBlock {
    fn de_text<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            Text,
            #[serde(other)]
            Ignore,
        }
        let mut text: Option<String> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::Text => {
                    if text.is_some() {
                        return Err(de::Error::duplicate_field("text"));
                    }
                    text = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Text {
            text: text.ok_or_else(|| de::Error::missing_field("text"))?,
        })
    }

    fn de_image<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            MediaType,
            Source,
            Detail,
            #[serde(other)]
            Ignore,
        }
        let mut media_type: Option<String> = None;
        let mut source: Option<MediaSource> = None;
        let mut detail: Option<Option<String>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::MediaType => {
                    if media_type.is_some() {
                        return Err(de::Error::duplicate_field("media_type"));
                    }
                    media_type = Some(map.next_value()?);
                }
                Field::Source => {
                    if source.is_some() {
                        return Err(de::Error::duplicate_field("source"));
                    }
                    source = Some(map.next_value()?);
                }
                Field::Detail => {
                    if detail.is_some() {
                        return Err(de::Error::duplicate_field("detail"));
                    }
                    detail = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Image {
            media_type: media_type.ok_or_else(|| de::Error::missing_field("media_type"))?,
            source: source.ok_or_else(|| de::Error::missing_field("source"))?,
            detail: detail.flatten(),
        })
    }

    fn de_document<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            MediaType,
            Source,
            Title,
            ExtractedText,
            #[serde(other)]
            Ignore,
        }
        let mut media_type: Option<String> = None;
        let mut source: Option<MediaSource> = None;
        let mut title: Option<Option<String>> = None;
        let mut extracted_text: Option<Option<String>> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::MediaType => {
                    if media_type.is_some() {
                        return Err(de::Error::duplicate_field("media_type"));
                    }
                    media_type = Some(map.next_value()?);
                }
                Field::Source => {
                    if source.is_some() {
                        return Err(de::Error::duplicate_field("source"));
                    }
                    source = Some(map.next_value()?);
                }
                Field::Title => {
                    if title.is_some() {
                        return Err(de::Error::duplicate_field("title"));
                    }
                    title = Some(map.next_value()?);
                }
                Field::ExtractedText => {
                    if extracted_text.is_some() {
                        return Err(de::Error::duplicate_field("extracted_text"));
                    }
                    extracted_text = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Document {
            media_type: media_type.ok_or_else(|| de::Error::missing_field("media_type"))?,
            source: source.ok_or_else(|| de::Error::missing_field("source"))?,
            title: title.flatten(),
            extracted_text: extracted_text.flatten(),
        })
    }

    fn de_thinking<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            Text,
            Signature,
            Redacted,
            #[serde(other)]
            Ignore,
        }
        let mut text: Option<String> = None;
        let mut signature: Option<Option<String>> = None;
        let mut redacted: Option<bool> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::Text => {
                    if text.is_some() {
                        return Err(de::Error::duplicate_field("text"));
                    }
                    text = Some(map.next_value()?);
                }
                Field::Signature => {
                    if signature.is_some() {
                        return Err(de::Error::duplicate_field("signature"));
                    }
                    signature = Some(map.next_value()?);
                }
                Field::Redacted => {
                    if redacted.is_some() {
                        return Err(de::Error::duplicate_field("redacted"));
                    }
                    redacted = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::Thinking {
            text: text.ok_or_else(|| de::Error::missing_field("text"))?,
            signature: signature.flatten(),
            redacted: redacted.unwrap_or(false),
        })
    }

    fn de_tool_use<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            Id,
            Name,
            Input,
            #[serde(other)]
            Ignore,
        }
        let mut id: Option<ToolCallId> = None;
        let mut name: Option<String> = None;
        let mut input: Option<Value> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::Id => {
                    if id.is_some() {
                        return Err(de::Error::duplicate_field("id"));
                    }
                    id = Some(map.next_value()?);
                }
                Field::Name => {
                    if name.is_some() {
                        return Err(de::Error::duplicate_field("name"));
                    }
                    name = Some(map.next_value()?);
                }
                Field::Input => {
                    if input.is_some() {
                        return Err(de::Error::duplicate_field("input"));
                    }
                    input = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ToolUse {
            id: id.ok_or_else(|| de::Error::missing_field("id"))?,
            name: name.ok_or_else(|| de::Error::missing_field("name"))?,
            input: input.ok_or_else(|| de::Error::missing_field("input"))?,
        })
    }

    fn de_tool_result<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Self, A::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            ToolUseId,
            Content,
            IsError,
            #[serde(other)]
            Ignore,
        }
        let mut tool_use_id: Option<ToolCallId> = None;
        let mut content: Option<Vec<ToolOutputBlock>> = None;
        let mut is_error: Option<bool> = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => return Err(de::Error::duplicate_field("type")),
                Field::ToolUseId => {
                    if tool_use_id.is_some() {
                        return Err(de::Error::duplicate_field("tool_use_id"));
                    }
                    tool_use_id = Some(map.next_value()?);
                }
                Field::Content => {
                    if content.is_some() {
                        return Err(de::Error::duplicate_field("content"));
                    }
                    content = Some(map.next_value()?);
                }
                Field::IsError => {
                    if is_error.is_some() {
                        return Err(de::Error::duplicate_field("is_error"));
                    }
                    is_error = Some(map.next_value()?);
                }
                Field::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Self::ToolResult {
            tool_use_id: tool_use_id.ok_or_else(|| de::Error::missing_field("tool_use_id"))?,
            content: content.ok_or_else(|| de::Error::missing_field("content"))?,
            is_error: is_error.unwrap_or(false),
        })
    }
}

impl<'de> tagged::TaggedVariant<'de> for ContentBlock {
    type Tag = ContentBlockTag;

    fn deserialize_variant<A: MapAccess<'de>>(
        tag: Self::Tag,
        map: &mut A,
    ) -> Result<Self, A::Error> {
        match tag {
            ContentBlockTag::Text => Self::de_text(map),
            ContentBlockTag::Image => Self::de_image(map),
            ContentBlockTag::Document => Self::de_document(map),
            ContentBlockTag::Thinking => Self::de_thinking(map),
            ContentBlockTag::ToolUse => Self::de_tool_use(map),
            ContentBlockTag::ToolResult => Self::de_tool_result(map),
        }
    }
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentBlockVisitor;

        impl<'de> Visitor<'de> for ContentBlockVisitor {
            type Value = ContentBlock;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tagged ContentBlock object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                tagged::deserialize_tagged_map(map, "type")
            }
        }

        deserializer.deserialize_map(ContentBlockVisitor)
    }
}

/// 投影后准备发送给模型的单条标准对话消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// 消息角色。
    pub role: Role,
    /// 组成该消息的有序内容块列表。
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// 显式指定角色与内容块构造消息。
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self { role, content }
    }

    /// 构造纯文本用户消息。
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::text(text)])
    }

    /// 构造助手回复消息。
    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Assistant, content)
    }

    /// 构造工具结果消息。
    pub fn tool_results(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Tool, content)
    }
}

/// Token 消耗统计，显式拆分常规输入、输出以及 Prompt Cache 命中/写入量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// 未命中缓存的新增输入 Token 数。
    #[serde(default)]
    pub input_tokens: u64,
    /// 模型生成的输出 Token 数（含计入输出的推理 Token）。
    #[serde(default)]
    pub output_tokens: u64,
    /// 命中厂商 Prompt Cache 读取的 Token 数。
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// 写入厂商 Prompt Cache 的 Token 数。
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    /// 返回本次请求消耗的总输入 Token（未缓存 + 缓存读取 + 缓存写入）。
    pub const fn total_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// 返回输入与输出合计总 Token 数。
    pub const fn total_tokens(&self) -> u64 {
        self.total_input_tokens().saturating_add(self.output_tokens)
    }

    /// 若所有 Token 计数均为 0 则返回 `true`。
    pub const fn is_empty(&self) -> bool {
        self.total_tokens() == 0
    }

    /// 以饱和加法累加另一份 [`TokenUsage`]，防止极端长会话发生整数溢出。
    pub fn accumulate(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
    }
}

/// 归一化后的模型生成 / Turn 终止原因。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// 模型自然完成回复。
    EndTurn,
    /// 模型因发出工具调用而暂停，等待工具结果回传。
    ToolUse,
    /// 输出触及配置的 `max_tokens` 上限。
    MaxTokens,
    /// 命中预设停止序列。
    StopSequence,
    /// 模型因安全或内容合规边界拒绝继续作答（例如 Anthropic `refusal`、OpenAI `content_filter`）。
    Refusal,
    /// 服务端内部多步工具循环触及单轮迭代上限而暂停，需回传上下文由模型续跑（例如 Anthropic `pause_turn`）。
    PauseTurn,
    /// 单轮 Turn 触及配置的最大推理迭代步数上限（`max_turn_steps`）。
    MaxSteps,
    /// 本轮因运行时错误而失败，具体错误见对应的 `AgentEvent::Error`。
    Failed,
    /// 被调用方主动取消或超时中断。
    Cancelled,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn content_blocks_round_trip_with_tag() {
        let call_id = ToolCallId::new("call_42").unwrap();
        let msg = Message::assistant(vec![
            ContentBlock::Thinking {
                text: "analyzing".to_owned(),
                signature: Some("sig_xyz".to_owned()),
                redacted: false,
            },
            ContentBlock::ToolUse {
                id: call_id.clone(),
                name: "read_file".to_owned(),
                input: json!({ "path": "Cargo.toml" }),
            },
        ]);

        let raw = serde_json::to_string(&msg).unwrap();
        assert!(raw.contains(r#""type":"thinking""#));
        assert!(raw.contains(r#""type":"tool_use""#));

        let decoded: Message = serde_json::from_str(&raw).unwrap();
        assert_eq!(msg, decoded);

        let result = ContentBlock::tool_result_text(call_id, "ok", false);
        let result_json = serde_json::to_string(&result).unwrap();
        let decoded_result: ContentBlock = serde_json::from_str(&result_json).unwrap();
        assert_eq!(result, decoded_result);
    }

    #[test]
    fn token_usage_accumulates_saturating() {
        let mut total = TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 800,
            cache_write_tokens: 200,
        };
        assert_eq!(total.total_input_tokens(), 1100);
        assert_eq!(total.total_tokens(), 1150);

        total.accumulate(&TokenUsage {
            input_tokens: u64::MAX,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        });
        assert_eq!(total.input_tokens, u64::MAX);
        assert_eq!(total.output_tokens, 60);
    }

    #[test]
    fn stop_reason_refusal_and_pause_turn_round_trip() {
        let refusal = serde_json::to_string(&StopReason::Refusal).unwrap();
        assert_eq!(refusal, r#""refusal""#);
        assert_eq!(
            serde_json::from_str::<StopReason>(&refusal).unwrap(),
            StopReason::Refusal
        );

        let pause = serde_json::to_string(&StopReason::PauseTurn).unwrap();
        assert_eq!(pause, r#""pause_turn""#);
        assert_eq!(
            serde_json::from_str::<StopReason>(&pause).unwrap(),
            StopReason::PauseTurn
        );

        let max_steps = serde_json::to_string(&StopReason::MaxSteps).unwrap();
        assert_eq!(max_steps, r#""max_steps""#);
        assert_eq!(
            serde_json::from_str::<StopReason>(&max_steps).unwrap(),
            StopReason::MaxSteps
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn tagged_message_enums_handle_out_of_order_keys_nulls_unknown_and_malformed_inputs() {
        let call_id = ToolCallId::new("call_99").unwrap();
        let samples = vec![
            ContentBlock::Text {
                text: "hello\n\"world\"\t\\".to_owned(),
            },
            ContentBlock::Image {
                media_type: "image/png".to_owned(),
                source: MediaSource::BlobRef {
                    blob_id: "a".repeat(64),
                    byte_len: 4096,
                    path: Some("/tmp/a.png".to_owned()),
                },
                detail: Some("high".to_owned()),
            },
            ContentBlock::Document {
                media_type: "application/pdf".to_owned(),
                source: MediaSource::Url {
                    url: "https://example.com/doc.pdf".to_owned(),
                },
                title: Some("spec.pdf".to_owned()),
                extracted_text: Some("body".to_owned()),
            },
            ContentBlock::Thinking {
                text: "step 1".to_owned(),
                signature: Some("sig".to_owned()),
                redacted: true,
            },
            ContentBlock::ToolUse {
                id: call_id.clone(),
                name: "edit_file".to_owned(),
                input: json!({"nested": [1, true, null, {"k": "v"}]}),
            },
            ContentBlock::ToolResult {
                tool_use_id: call_id,
                content: vec![
                    ToolOutputBlock::Text {
                        text: "ok".to_owned(),
                    },
                    ToolOutputBlock::Image {
                        media_type: "image/webp".to_owned(),
                        source: MediaSource::Base64 {
                            data: "AQID".to_owned(),
                        },
                        alt_text: Some("img".to_owned()),
                    },
                    ToolOutputBlock::Resource {
                        uri: "file:///a.pdf".to_owned(),
                        media_type: "application/pdf".to_owned(),
                        title: Some("a".to_owned()),
                        text: Some("txt".to_owned()),
                        source: Some(MediaSource::BlobRef {
                            blob_id: "b".repeat(64),
                            byte_len: 12,
                            path: None,
                        }),
                    },
                    ToolOutputBlock::TruncatedNotice {
                        original_bytes: 1000,
                        kept_bytes: 200,
                        spill_path: Some("/tmp/spill".to_owned()),
                    },
                ],
                is_error: true,
            },
        ];

        for block in samples {
            let encoded = serde_json::to_string(&block).unwrap();
            let decoded: ContentBlock = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, block);
        }

        // Out-of-order tag (tag last) + nested out-of-order MediaSource + unknown fields + nulls
        let reordered = r#"{
            "extra_ignored": {"a": [1, 2, 3]},
            "detail": null,
            "source": {"path": null, "byte_len": 10, "blob_id": "abc", "source_type": "blob_ref", "unused": true},
            "media_type": "image/png",
            "type": "image"
        }"#;
        let decoded: ContentBlock = serde_json::from_str(reordered).unwrap();
        assert_eq!(
            decoded,
            ContentBlock::Image {
                media_type: "image/png".to_owned(),
                source: MediaSource::BlobRef {
                    blob_id: "abc".to_owned(),
                    byte_len: 10,
                    path: None,
                },
                detail: None,
            }
        );

        // Out-of-order ToolResult containing out-of-order ToolOutputBlock
        let reordered_tr = r#"{
            "content": [{"text": "done", "unknown_inner": 1, "type": "text"}],
            "tool_use_id": "c7",
            "type": "tool_result"
        }"#;
        let decoded_tr: ContentBlock = serde_json::from_str(reordered_tr).unwrap();
        assert_eq!(
            decoded_tr,
            ContentBlock::tool_result_text(ToolCallId::new("c7").unwrap(), "done", false)
        );

        // Malformed inputs must fail cleanly
        for bad in [
            "{}",
            r#"{"text":"no tag"}"#,
            r#"{"type":"unknown_variant","text":"x"}"#,
            r#"{"type":"text"}"#,
            r#"{"type":"text","text":"a","text":"b"}"#,
            r#"{"type":"text","text":"a","type":"image"}"#,
            r#"{"text":"a","type":"text","type":"image"}"#,
            r#"{"type":"thinking","text":"a","redacted":null}"#,
            r#"{"type":"tool_result","tool_use_id":"c1","content":[],"is_error":null}"#,
            "123",
            "[]",
            "null",
        ] {
            assert!(
                serde_json::from_str::<ContentBlock>(bad).is_err(),
                "expected error for {bad}"
            );
        }

        // Duplicate tag keys must also fail on MediaSource and ToolOutputBlock
        for bad_media in [
            r#"{"source_type":"url","url":"https://a","source_type":"base64"}"#,
            r#"{"url":"https://a","source_type":"url","source_type":"url"}"#,
        ] {
            assert!(
                serde_json::from_str::<MediaSource>(bad_media).is_err(),
                "expected error for {bad_media}"
            );
        }
        for bad_out in [
            r#"{"type":"text","text":"a","type":"image"}"#,
            r#"{"text":"a","type":"text","type":"text"}"#,
        ] {
            assert!(
                serde_json::from_str::<ToolOutputBlock>(bad_out).is_err(),
                "expected error for {bad_out}"
            );
        }

        // Duplicate keys inside nested objects must be rejected on out-of-order fallback too
        for bad_nested in [
            r#"{
                "media_type": "image/png",
                "source": {"source_type": "base64", "data": "a", "data": "b"},
                "type": "image"
            }"#,
            r#"{
                "content": [{"type": "text", "text": "a", "text": "b"}],
                "tool_use_id": "c1",
                "type": "tool_result"
            }"#,
        ] {
            assert!(
                serde_json::from_str::<ContentBlock>(bad_nested).is_err(),
                "expected duplicate-key error for {bad_nested}"
            );
        }

        // Out-of-order ToolUse with nested JSON object and EntryPayload with externally tagged enum
        let reordered_tool_use = r#"{
            "input": {"nested": [1, true, null, {"k": "v"}]},
            "name": "read_file",
            "id": "c42",
            "type": "tool_use"
        }"#;
        let decoded_tool_use: ContentBlock = serde_json::from_str(reordered_tool_use).unwrap();
        assert_eq!(
            decoded_tool_use,
            ContentBlock::ToolUse {
                id: ToolCallId::new("c42").unwrap(),
                name: "read_file".to_owned(),
                input: serde_json::json!({"nested": [1, true, null, {"k": "v"}]}),
            }
        );

        // Truncated JSON preserves is_eof() in both tag-first and out-of-order inputs
        let eof_fast =
            serde_json::from_str::<ContentBlock>(r#"{"type":"text","text":"unterminated"#)
                .unwrap_err();
        assert!(eof_fast.is_eof());
        let eof_slow =
            serde_json::from_str::<ContentBlock>(r#"{"text":"first","type":"te"#).unwrap_err();
        assert!(eof_slow.is_eof());
    }
}
