//! Measure a short preview of one large replacement block.
use medal_tui::{ThemePalette, diff::render_unified_diff};
use std::time::Instant;

fn main() {
    let theme = ThemePalette::adaptive(true);
    let mut text = String::with_capacity(5_000_100);
    text.push_str("--- a\n+++ b\n@@ -1,500000 +1,500000 @@\n");
    for line in ["-old\n", "+new\n"] {
        for _ in 0..500_000 {
            text.push_str(line);
        }
    }
    let mut samples = Vec::new();
    for i in 0..12 {
        let start = Instant::now();
        let lines = render_unified_diff(&text, Some(12), &theme);
        let elapsed = start.elapsed();
        assert_eq!(lines.len(), 13);
        if i > 0 {
            samples.push(elapsed);
        }
    }
    samples.sort_unstable();
    println!("preview_12_p50_us={}", samples[5].as_micros());
}
