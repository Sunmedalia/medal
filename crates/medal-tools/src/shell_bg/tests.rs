use super::ring::{BG_STREAM_BUFFER_BYTES, PATTERN_SCAN_OVERLAP_BYTES, StreamRing};

#[test]
fn stream_ring_supports_peek_tail_and_oversized_chunk_direct_trim() {
    let mut ring = StreamRing::default();
    ring.push("line1\nline2\nline3\n");

    // peek 不推进游标
    let (peeked, dropped) = ring.read_output(1024, None, true);
    assert_eq!(peeked, "line1\nline2\nline3\n");
    assert_eq!(dropped, 0);
    assert!(ring.has_unread());

    // tail_bytes + peek 读取尾缀且不推进游标
    let (tail_peek, _) = ring.read_output(1024, Some(6), true);
    assert_eq!(tail_peek, "line3\n");
    assert!(ring.has_unread());

    // 非 peek 正常推进游标
    let (consumed, _) = ring.read_output(1024, None, false);
    assert_eq!(consumed, "line1\nline2\nline3\n");
    assert!(!ring.has_unread());

    // 超大单块直接裁至 BG_STREAM_BUFFER_BYTES 尾部而不超限
    let huge = format!("{}{}", "x".repeat(BG_STREAM_BUFFER_BYTES + 100), "TAIL");
    ring.push(&huge);
    let (kept, _) = ring.read_output(usize::MAX, None, true);
    assert_eq!(kept.len(), BG_STREAM_BUFFER_BYTES);
    assert!(kept.ends_with("TAIL"));
}

#[test]
fn stream_ring_extract_scan_slice_is_incremental_with_overlap() {
    let mut ring = StreamRing::default();
    let mut scan_pos = None;

    // 写入大段前置数据 + 跨分块拆分的模式前缀
    ring.push(&"a".repeat(20_000));
    ring.push("READ");
    let first = ring.extract_scan_slice(&mut scan_pos, None);
    assert_eq!(first.len(), 20_004);
    assert_eq!(scan_pos, Some(20_004));

    // 无新增数据时返回空串，避免重复拷贝/重扫
    assert_eq!(ring.extract_scan_slice(&mut scan_pos, None), "");

    // 追加剩余模式后缀：只拷贝重叠窗口 + 新片段，而非整段 20 KiB
    ring.push("Y port=8080\n");
    let second = ring.extract_scan_slice(&mut scan_pos, None);
    assert!(second.contains("READY port=8080"));
    assert!(second.len() <= PATTERN_SCAN_OVERLAP_BYTES + 32);
}

#[test]
fn ring_preserves_utf8_across_wrap_and_eviction() {
    let mut ring = StreamRing::default();
    ring.push("中");
    ring.push(&"a".repeat(BG_STREAM_BUFFER_BYTES - 5));
    ring.push("🦀"); // 物理环尾在 emoji 内，淘汰时跳过整个首字符
    let (prefix, dropped) = ring.read_output(BG_STREAM_BUFFER_BYTES - 2, None, false);
    assert_eq!(dropped, 3);
    assert_eq!(prefix, "a".repeat(BG_STREAM_BUFFER_BYTES - 5));
    assert_eq!(ring.read_output(3, None, false).0, "");
    assert_eq!(ring.read_output(3, Some(3), true).0, "");
    assert_eq!(ring.extract_scan_slice(&mut None, None), "🦀");
    assert_eq!(ring.read_output(4, None, false), ("🦀".into(), 0));
    assert!(!ring.has_unread());
}
