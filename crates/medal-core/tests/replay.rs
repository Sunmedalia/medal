//! 按领域拆分的确定性零网络全链路回放测试套件。

mod replay {
    mod compaction;
    pub(crate) mod harness;
    mod policy;
    mod streaming;
    mod subagent;
    mod tools;
}
